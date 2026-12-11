//! Exercise the actual worker's close barrier and bounded UI bridge.
#![allow(unsafe_code, clippy::unwrap_used, reason = "Tests own static app callbacks and fixtures.")]
use super::*;
use crate::store::{Access, Id};
use std::{
    collections::BTreeMap,
    os::unix::net::UnixListener,
    time::{Duration, Instant},
};
// The native descriptor looks up this symbol in the linked test executable.
#[unsafe(no_mangle)]
pub fn playbit_app() -> playbit_api::App {
    playbit_test_fixtures::root_note_registration()
}

#[test]
fn fatal_output_and_completion_retain_the_failing_worker_call() {
    // Reject an empty launch inside run, before it unwinds to the output sender.
    // Both delivery paths must retain that same stack after the owner exits.
    let directory = tempfile::tempdir().unwrap();
    let mut worker = unsafe { Worker::start(directory.path().into(), |_| Ok(Vec::new())) }.unwrap();
    let output = worker.output();
    let completion = worker.completion();
    let Output::Failed(failure) = receive(&output) else { panic!("fatal startup output") };
    let completed = completion.recv_blocking().unwrap().expect_err("empty launch fails");
    worker.shutdown();
    assert_eq!(failure.details, "A native host must launch between one and four apps");
    let origin = failure.origin.to_string();
    assert!(origin.contains("native::worker::run"), "{origin}");
    assert_eq!(origin, completed.origin.to_string());
}

fn note(services: &Services, volume: Id) -> Vec<u8> {
    let access = Access::owner(services.store.account().id);
    let entry = services.store.resolve_entry(&access, volume, "note.txt").unwrap();
    services.store.read_blob_entry(&access, volume, entry.id).unwrap()
}
fn prepare(services: &Services) -> Result<Vec<Launch>, String> {
    let root = services.store.create_volume("Worker test", false).unwrap().id;
    let access = Access::owner(services.store.account().id);
    services.store.create_blob(&access, root, "note.txt", b"Initial").unwrap();
    Ok(vec![Launch { title: "Shared Note".into(), root, app: playbit_api::native_app() }])
}
fn receive(output: &async_channel::Receiver<Output>) -> Output {
    // Test-only observation timeout; production waits on channel readiness.
    let limit = Instant::now() + Duration::from_secs(10);
    loop {
        match output.try_recv() {
            Ok(Output::UiZoom { scale, .. }) => {
                // Startup now restores the local preference before opening a scene.
                assert_eq!(scale, crate::store::profile::UI_ZOOM_ONE);
            }
            Ok(output) => return output.resolve(),
            Err(async_channel::TryRecvError::Empty) if Instant::now() < limit => {
                std::thread::sleep(Duration::from_millis(1))
            }
            _ => panic!("native worker did not deliver its expected result"),
        }
    }
}
fn settle_native(apps: &mut Apps, generation: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while apps.drain_pending(generation).unwrap() {
        assert!(Instant::now() < deadline, "native dependency did not finish");
        if apps.step(generation, Instant::now()).unwrap().ready {
            apps.advance(generation, |_| {}).unwrap();
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
fn initialized(output: &async_channel::Receiver<Output>) -> Handle {
    let Output::Opened { handle, .. } = receive(output) else { panic!("opened") };
    loop {
        let Output::Frame { result: Ok(Some(view)), .. } = receive(output) else { continue };
        if note_ready_to_save(&view) {
            return handle;
        }
    }
}
fn note_ready_to_save(view: &ViewNode) -> bool {
    // The loaded note can already be visible during a follow-up refresh.
    let ViewNode::Theme { child, .. } = view else { return false };
    let ViewNode::Column(nodes) = child.as_ref() else { return false };
    nodes
        .iter()
        .any(|node| matches!(node, ViewNode::TextField { id: 1, value, .. } if value == "Initial"))
        && nodes.iter().any(|node| matches!(node, ViewNode::Button { id: 2, disabled: false, .. }))
}
fn submit(text: &str) -> Input {
    Input { kind: EventKind::Submit, target: 1, data: text.as_bytes().to_vec(), revision: Some(1) }
}
fn reopened_note(path: &std::path::Path) -> Vec<u8> {
    let services = Services::open(path, || {}).unwrap();
    note(&services, services.store.volumes().unwrap()[0].id)
}
#[test]
#[cfg(feature = "process")]
fn service_guest_owner_delivers_completions_and_drains_without_an_engine_scene_exchange() {
    use crate::engine::{Engine, Request, admission::AdmissionQueue, ipc, reply::Reply};

    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().to_owned();
    let owner_profile = profile.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let engine_stop = stop.clone();
    let (prepared, ready) = mpsc::sync_channel(1);
    let engine = std::thread::spawn(move || {
        let mut engine = Engine::open(&owner_profile).unwrap();
        let root =
            crate::engine::tests::kv_volume(&engine.services.store, "Guest worker fixture", false);
        let wasm = wat::parse_str(
            r#"(module
            (import "playbit" "pb_syscall" (func $sys (param i32 i64 i64 i64 i64 i64 i64)
                (result i64)))
            (memory (export "memory") 1)
            (global $began (mut i32) (i32.const 0))
            (global $pending (mut i64) (i64.const 0))
            (data (i32.const 528) "data")
            (data (i32.const 4096) "completed")
            (func (export "pb_main")
                (i32.store (i32.const 1024) (i32.const 24))
                (i32.store (i32.const 1028) (i32.const 0))
                (loop $events
                    (if (i64.ne (call $sys (i32.const 4) (i64.const 1024) (i64.const 1056)
                        (i64.const 1024) (i64.const 0) (i64.const 0) (i64.const 0))
                        (i64.const -6)) (then (br $events))))
                (if (i32.eqz (global.get $began)) (then
                    ;; Enumerate the fixture's root and bundle volumes, including root tags.
                    (i32.store (i32.const 64) (i32.const 64))
                    (i32.store (i32.const 80) (i32.const 1536))
                    (i32.store (i32.const 84) (i32.const 2))
                    (i32.store (i32.const 92) (i32.const 80))
                    (i32.store (i32.const 96) (i32.const 1728))
                    (i32.store (i32.const 100) (i32.const 1))
                    (i32.store (i32.const 108) (i32.const 16))
                    (i32.store (i32.const 112) (i32.const 1792))
                    (i32.store (i32.const 116) (i32.const 128))
                    (i32.store (i32.const 1536) (i32.const 80))
                    (i32.store (i32.const 1616) (i32.const 80))
                    (i32.store (i32.const 1728) (i32.const 16))
                    (if (i64.ne (call $sys (i32.const 7) (i64.const 64)
                        (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0)
                        (i64.const 0)) (i64.const 0)) (then unreachable))
                    (if (i32.eqz (i32.and (i32.load (i32.const 1588)) (i32.const 1)))
                        (then unreachable))
                    (global.set $pending (call $sys (i32.const 262) (i64.load (i32.const 1544))
                    (i64.const 528) (i64.const 4) (i64.const 0) (i64.const 0) (i64.const
                            0)))
                    (if (i64.le_s (global.get $pending) (i64.const 0)) (then unreachable))
                    (global.set $began (i32.const 1))
                    return))
                (i32.store (i32.const 256) (i32.const 32))
                (if (i64.eq (call $sys (i32.const 263) (global.get $pending) (i64.const 256)
                    (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0)) (i64.const 0))
                    (then
                    (drop (call $sys (i32.const 2) (i64.const 4096) (i64.const 9) (i64.const
                        0) (i64.const 0) (i64.const 0) (i64.const 0)))))))"#,
        )
        .unwrap();
        let package = crate::package::Package::new(
            "test".into(),
            "Guest worker".into(),
            wasm,
            BTreeMap::new(),
        )
        .unwrap();
        let session = engine.create_session(package, root.id).unwrap();
        let listener = UnixListener::bind(owner_profile.join(crate::paths::ENGINE_SOCKET)).unwrap();
        let mut queue = AdmissionQueue::new(listener, &engine).unwrap();
        prepared.send(session.id).unwrap();
        while !engine_stop.load(Ordering::Acquire) {
            // A bounded test observation deadline permits the fixture to retire.
            queue.run_until(&mut engine, Some(Instant::now() + Duration::from_millis(50))).unwrap();
        }
    });
    let session = ready.recv_timeout(Duration::from_secs(5)).unwrap();

    let Reply::InstanceStatus { incarnation, .. } =
        ipc::call_archive(&profile, &Request::InstanceInspect { request: None })
            .unwrap()
            .into_owned()
            .unwrap()
    else {
        panic!()
    };
    let Reply::Instance(instance) = ipc::call_archive(
        &profile,
        &Request::InstanceReserve {
            restore_host_mounts: false,
            request: Id::generate().unwrap(),
            incarnation,
            session,
            extra_volumes: Box::default(),
            host_mounts: Box::default(),
        },
    )
    .unwrap()
    .into_owned()
    .unwrap() else {
        panic!()
    };
    let mut worker =
        Worker::start_guest(profile, PathBuf::from("/nonexistent"), None, None, move || {
            Ok(Some(instance))
        })
        .unwrap();
    let output = worker.output();
    let completion = worker.completion();
    let Output::Opened { handle, title, .. } = receive(&output) else { panic!() };
    assert_eq!(title, "Guest worker");
    handle.close();
    worker.request_stop();
    let mut completed = false;
    loop {
        match receive(&output) {
            Output::Frame { logs, result, .. } => {
                assert!(result.is_ok());
                completed |= logs.iter().any(|line| line == "completed");
            }
            Output::Closed(generation) => {
                assert_eq!(generation, handle.generation);
                break;
            }
            _ => panic!("Unexpected service guest output"),
        }
    }
    assert!(completed);
    completion.recv_blocking().unwrap().unwrap();
    worker.shutdown();
    stop.store(true, Ordering::Release);
    engine.join().unwrap();
}

/// The button fixture, requiring a host feature no Playbit provides.
#[cfg(feature = "process")]
fn refused_package() -> crate::package::Package {
    use crate::package::codec::{self, Source};
    let original = crate::engine::tests::button_package();
    let mut sources = BTreeMap::new();
    for entry in &original.index().entries {
        let bytes = original.read(&entry.path, 0, entry.length as usize).unwrap();
        sources.insert(entry.path.clone(), Source::Bytes(bytes));
    }
    let manifest = serde_json::json!({
        "app_id": original.app_id(), "name": original.name(),
        "required_host_features": ["future.operation"],
    });
    sources.insert(codec::MANIFEST.into(), Source::Bytes(serde_json::to_vec(&manifest).unwrap()));
    let mut bytes = Vec::new();
    codec::write(&sources, &mut bytes).unwrap();
    crate::package::Package::from_bytes(&bytes).unwrap()
}

#[test]
#[cfg(feature = "process")]
fn admitted_app_that_cannot_open_reports_why_and_quits_through_its_controls() {
    // Launch a package this runtime refuses through the real guest worker and
    // engine admission. The owner must fail visibly, then keep serving its log
    // and Quit, and refuse to wait for or show an interface it cannot have.
    use crate::engine::{Engine, Request, admission::AdmissionQueue, ipc, reply::Reply};
    use crate::ui::app_control;
    use std::os::unix::net::UnixStream;

    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().to_owned();
    let owner_profile = profile.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let engine_stop = stop.clone();
    let (prepared, ready) = mpsc::sync_channel(1);
    let engine = std::thread::spawn(move || {
        let mut engine = Engine::open(&owner_profile).unwrap();
        let root =
            crate::engine::tests::kv_volume(&engine.services.store, "Unopened fixture", false);
        let session = engine.create_session(refused_package(), root.id).unwrap();
        let listener = UnixListener::bind(owner_profile.join(crate::paths::ENGINE_SOCKET)).unwrap();
        let mut queue = AdmissionQueue::new(listener, &engine).unwrap();
        prepared.send(session.id).unwrap();
        while !engine_stop.load(Ordering::Acquire) {
            // A bounded test observation deadline permits the fixture to retire.
            queue.run_until(&mut engine, Some(Instant::now() + Duration::from_millis(50))).unwrap();
        }
    });
    let session = ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let Reply::InstanceStatus { incarnation, .. } =
        ipc::call_archive(&profile, &Request::InstanceInspect { request: None })
            .unwrap()
            .into_owned()
            .unwrap()
    else {
        panic!()
    };
    let Reply::Instance(instance) = ipc::call_archive(
        &profile,
        &Request::InstanceReserve {
            restore_host_mounts: false,
            request: Id::generate().unwrap(),
            incarnation,
            session,
            extra_volumes: Box::default(),
            host_mounts: Box::default(),
        },
    )
    .unwrap()
    .into_owned()
    .unwrap() else {
        panic!()
    };
    let id = instance.id;
    let mut worker = Worker::start_guest(
        profile.clone(),
        PathBuf::from("/nonexistent"),
        None,
        None,
        move || Ok(Some(instance)),
    )
    .unwrap();
    let output = worker.output();
    let completion = worker.completion();
    let Output::Failed(failure) = receive(&output) else { panic!("the app cannot open") };
    assert!(
        failure.details.starts_with(crate::runtime::UNSUPPORTED_HOST_FEATURE),
        "{}",
        failure.details
    );
    // The tool that launched the instance addresses the owner the engine
    // admitted: the first claim of a reserved instance is generation 1.
    let call_as = |generation, operation| {
        let request = app_control::Request { instance: id, generation, operation };
        let mut stream =
            UnixStream::connect(app_control::socket_path(&profile, id).unwrap()).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let bytes = ipc::codec::encode(&request, app_control::REQUEST_LIMIT).unwrap();
        ipc::codec::write(&mut stream, &bytes).unwrap();
        let bytes = ipc::codec::read(&mut stream, app_control::REPLY_LIMIT).unwrap();
        rkyv::api::low::from_bytes::<app_control::Reply, rkyv::rancor::Error>(&bytes).unwrap()
    };
    let call = |operation| call_as(1, operation);
    let app_control::Reply::Logs(batch) = call(app_control::Operation::Logs { after: None }) else {
        panic!("the unopened owner serves its log")
    };
    assert_eq!(batch.lines.len(), 1);
    assert_eq!(batch.lines[0].message, failure.details);
    assert_eq!(batch.lines[0].severity, app_control::LogSeverity::Error);
    // Reopening the session reaches this owner. It must answer at once, for
    // its own generation and for the one a corrected build would be given.
    let build = crate::identifier::encode(&[0xcd; 32]);
    for (generation, operation) in [
        (1, app_control::Operation::WaitForBuild { build: build.clone() }),
        (2, app_control::Operation::WaitForBuild { build }),
        (1, app_control::Operation::Show { presentation: 0 }),
    ] {
        let app_control::Reply::Error { error: message } = call_as(generation, operation) else {
            panic!("an unopened owner has no interface to wait for or show")
        };
        assert!(message.starts_with("This app instance could not open."), "{message}");
        assert!(message.ends_with(&failure.details), "{message}");
    }
    assert!(matches!(
        call(app_control::Operation::Quit),
        app_control::Reply::Accepted { generation: 1, .. }
    ));
    assert!(matches!(receive(&output), Output::QuitRequested));
    assert!(completion.is_empty(), "the owner holds its controls until the app quits");
    worker.request_stop();
    completion.recv_blocking().unwrap().unwrap();
    worker.shutdown();
    stop.store(true, Ordering::Release);
    engine.join().unwrap();
}

#[cfg(feature = "process")]
fn opened_guest(generation: u64, replaces: Option<u64>) -> Output {
    let (handle, _inputs) = Handle::fixture(generation);
    Output::Opened {
        replaces,
        handle,
        errors: async_channel::bounded(1).1,
        title: "Guest".into(),
        view: None,
        logs: vec![],
        quit_on_last_window: true,
    }
}

#[cfg(feature = "process")]
fn window_before_guest_opens(
    cx: &mut gpui::TestAppContext,
    previous_guest: Option<u64>,
    acknowledged: std::rc::Rc<std::cell::Cell<bool>>,
) -> (async_channel::Sender<Output>, gpui::AnyWindowHandle) {
    cx.text_system()
        .add_fonts(vec![std::borrow::Cow::Borrowed(crate::ui::desktop::UI_FONT_DATA)])
        .unwrap();
    let (send, output) = async_channel::bounded(1);
    cx.update(|cx| {
        super::super::window::receive(output, acknowledged, Default::default(), true, cx)
    });
    if let Some(generation) = previous_guest {
        send.try_send(opened_guest(generation, None)).unwrap();
    } else {
        send.try_send(Output::Recovering {
            generation: 0,
            active: Arc::new(AtomicBool::new(true)),
            started: Instant::now(),
        })
        .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(crate::engine::restart::NOTICE_AFTER);
    }
    cx.run_until_parked();
    let windows = cx.update(|cx| cx.windows());
    assert_eq!(windows.len(), 1);
    (send, windows[0])
}

#[cfg(feature = "process")]
#[gpui::test]
fn disconnect_before_opened_closes_the_startup_status_or_previous_window(
    startup: &mut gpui::TestAppContext,
    replacement: &mut gpui::TestAppContext,
) {
    use std::{cell::Cell, rc::Rc};

    let directory = tempfile::tempdir().unwrap();
    for (cx, replaces) in [(startup, None), (replacement, Some(7))] {
        let acknowledged = Rc::new(Cell::new(false));
        let (send, _) = window_before_guest_opens(cx, replaces, acknowledged.clone());

        let presentation = GuestPresentation { profile: directory.path(), replaces, opened: false };
        let generation = presentation.presented_generation(8).unwrap_or(0);
        close_disconnected_guest(directory.path(), None, "event stream closed", generation, &send);
        drop(send);
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows().is_empty()));
        assert!(!acknowledged.get(), "a confirmed disconnect completes without a fatal alert");
    }
}

#[cfg(feature = "process")]
#[gpui::test]
fn recovered_guest_opens_at_full_size_or_keeps_the_previous_guest_window(
    startup: &mut gpui::TestAppContext,
    replacement: &mut gpui::TestAppContext,
) {
    use gpui::{px, size};

    let directory = tempfile::tempdir().unwrap();
    for (cx, replaces) in [(startup, None), (replacement, Some(7))] {
        let (send, before) = window_before_guest_opens(cx, replaces, Default::default());
        let resized = size(px(750.), px(630.));
        if replaces.is_some() {
            cx.simulate_window_resize(before, resized);
        } else {
            assert_eq!(
                before.update(cx, |_, window, _| window.bounds().size).unwrap(),
                size(px(420.), px(108.)),
            );
        }

        // Only the second scenario presented generation 7. Generation 8 failed before Opened.
        let previous = GuestPresentation {
            profile: directory.path(),
            replaces: None,
            opened: replaces.is_some(),
        };
        let failed = GuestPresentation {
            replaces: previous.presented_generation(7),
            opened: false,
            ..previous
        };
        send.try_send(opened_guest(9, failed.presented_generation(8))).unwrap();
        cx.run_until_parked();
        let windows = cx.update(|cx| cx.windows());
        assert_eq!(windows.len(), 1);
        let after = windows[0];
        assert_eq!(before == after, replaces.is_some());
        assert_eq!(
            after.update(cx, |_, window, _| window.bounds().size).unwrap(),
            if replaces.is_some() { resized } else { size(px(640.), px(560.)) },
        );
        send.try_send(Output::Closed(9)).unwrap();
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows().is_empty()));
    }
}

#[test]
#[cfg(feature = "process")]
fn missing_engine_endpoint_preserves_the_classified_event_stream_end() {
    use crate::engine::{guest_host::EventEnd, service_events::StopReason};
    use std::io::ErrorKind;

    let directory = tempfile::tempdir().unwrap();
    for (event_end, close_after_success, close_after_failure) in [
        (None, false, true),
        (Some(EventEnd::Disconnected(ErrorKind::ConnectionReset)), true, true),
        (Some(EventEnd::Stopped(StopReason::SelectedBuildChanged)), false, false),
        (Some(EventEnd::Stopped(StopReason::ContextUnavailable)), false, false),
        (Some(EventEnd::Failed("invalid event frame".into())), false, false),
    ] {
        for (exchange_failed, close) in [(false, close_after_success), (true, close_after_failure)]
        {
            assert_eq!(
                disconnected_engine(directory.path(), event_end.as_ref(), exchange_failed)
                    .is_some(),
                close,
                "{event_end:?}, exchange_failed={exchange_failed}",
            );
        }
    }
}

#[test]
#[cfg(feature = "process")]
fn private_worker_reclassifies_a_stale_syscall_and_retires_after_lease_loss() {
    // Drive a private run's recovery owner against real engine admission:
    // a stale syscall adopts the newly selected build with the run's data, a
    // selected build this runtime refuses ends recovery with the owner that
    // tools address, and the lease's end retires the run.
    use crate::engine::{
        Engine, Request, admission::AdmissionQueue, incognito::Selection, ipc, reply::Reply,
        service_events::StopReason, session_instance::Context,
    };
    use crate::runtime::host::{DataCall, DataOperation, DataResult};
    use crate::store::{
        PersonalVolumeGrant,
        volume_index::{EntryAddress, EntryKind},
    };
    use std::os::unix::net::UnixStream;

    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().to_owned();
    let mut engine = Engine::open(&profile).unwrap();
    let store = engine.services.store.clone();
    let sign = |package| crate::package::signature::testing::signed(&store, package).unwrap();
    let initial = sign(crate::engine::tests::button_package());
    let replacement = sign(crate::engine::tests::counted_button_package(false));
    let selected = replacement.id().unwrap();
    let refused = sign(refused_package());
    let refused_build = refused.id().unwrap();
    let bundle = directory.path().join("original.pbapp");
    let updated = directory.path().join("changed.pbapp");
    let unsupported = directory.path().join("refused.pbapp");
    std::fs::write(&bundle, initial.to_bytes().unwrap()).unwrap();
    std::fs::write(&updated, replacement.to_bytes().unwrap()).unwrap();
    std::fs::write(&unsupported, refused.to_bytes().unwrap()).unwrap();
    let volume = store.create_volume("Personal", false).unwrap().id;
    let owner = Access::owner(store.account().id);
    let entry = store.create_database(&owner, volume, "notes", EntryKind::KvDb {}).unwrap().id;
    let address = EntryAddress { volume, entry };
    store.kv_put(&owner, address, b"k", b"source").unwrap();
    let socket = profile.join(crate::paths::ENGINE_SOCKET);
    let listener = UnixListener::bind(&socket).unwrap();
    let mut queue = AdmissionQueue::new(listener, &engine).unwrap();
    let test = std::thread::spawn(move || {
        let mut lease = UnixStream::connect(socket).unwrap();
        let launch = Request::StartIncognito {
            selector: Box::new(Selection::Bundle(bundle)),
            root: None,
            user: None,
            grants: vec![PersonalVolumeGrant { volume, write: true }],
        };
        ipc::write(&mut lease, &ipc::codec::encode(&launch, 4096).unwrap()).unwrap();
        let (id, path) = loop {
            let bytes = ipc::read(&mut lease).unwrap();
            match ipc::Response::new(bytes).unwrap().into_owned().unwrap() {
                Reply::IncognitoProgress { .. } => {}
                Reply::IncognitoReady { instance, path, .. } => break (instance.id, path),
                other => panic!("unexpected run event {other:?}"),
            }
        };
        let call = |request| ipc::call_archive(&profile, &request).unwrap().into_owned().unwrap();
        let Reply::InstanceAdmission(prior) = call(Request::InstanceClaim { instance: id }) else {
            panic!("expected a private owner")
        };
        let syscall = |context: Context, op, mutation, operation| {
            let data = DataCall { volume: *volume.as_bytes(), operation };
            let Reply::Syscall(out) = call(Request::Syscall {
                context: context.into(),
                operation: op,
                mutation,
                call: Box::new(data.clone()),
            }) else {
                panic!("expected a syscall reply")
            };
            out.take(context, op, mutation, &data)
        };
        let put = DataOperation::KvPut {
            entry_id: *entry.as_bytes(),
            key: b"k".to_vec(),
            value: b"private".to_vec(),
        };
        let read = || DataOperation::KvRead {
            entry_id: *entry.as_bytes(),
            key: b"k".to_vec(),
            offset: 0,
            limit: 16,
            root: None,
        };
        assert_eq!(syscall(prior.context, 1, 1, put), Ok(DataResult::KvWritten));
        assert!(matches!(
            call(Request::UpdateIncognito { instance: id, bundle: updated }),
            Reply::Developer(_)
        ));
        assert_eq!(
            syscall(prior.context, 2, 0, read()),
            Err(playbit_api::abi::syscall::Error::StaleHandle)
        );

        // The syscall stopped the old guest before an ordered build-change event.
        let (wake, wakes) = mpsc::sync_channel(1);
        let (send, output) = async_channel::bounded(4);
        let stop = AtomicBool::new(false);
        let mut recovery = GuestRecovery {
            profile: &profile,
            private_path: Some(&path),
            unopened: None,
            engine: std::path::Path::new("/nonexistent"),
            child: None,
            wake: &wake,
            receive: &wakes,
            output: &send,
            stop: &stop,
            backoff: Default::default(),
            fuel_limit: None,
        };
        let stale = Some(StopReason::ContextUnavailable);
        let guest =
            recovery.recover(&prior, "stale syscall".into(), Some(1), stale).unwrap().unwrap();
        let fresh = guest.admission().clone();
        assert_eq!(fresh.instance.build, selected);
        assert!(fresh.context.owner_generation > prior.context.owner_generation);
        assert!(
            matches!(syscall(fresh.context, 1, 0, read()), Ok(DataResult::KvRead(chunk)) if chunk.bytes == b"private")
        );
        assert!(matches!(output.try_recv(), Ok(Output::Recovering { .. })));
        drop(guest);
        // A selected build this runtime refuses is admitted without opening.
        assert!(matches!(
            call(Request::UpdateIncognito { instance: id, bundle: unsupported }),
            Reply::Developer(_)
        ));
        // The stale-syscall ordering reports ContextUnavailable. Recovery must
        // end with the refusal, where retrying from the superseded context
        // would be refused by the engine without end.
        let failure = recovery.reconstruct(&fresh, "stale syscall".into(), 2, stale).err().unwrap();
        assert!(
            failure.details.starts_with(crate::runtime::UNSUPPORTED_HOST_FEATURE),
            "{}",
            failure.details
        );
        let unopened = recovery.unopened.clone().unwrap();
        assert!(unopened.0 > fresh.context.owner_generation);
        assert_eq!(unopened.1, refused_build);
        drop(lease);
        while !matches!(call(Request::IncognitoInstance { instance: id }), Reply::IncognitoEnded) {
            std::thread::yield_now();
        }
        assert!(recovery.reconstruct(&fresh, "lease ended".into(), 2, stale).unwrap().is_none());
        assert!(matches!(output.try_recv(), Ok(Output::Closed(2))));
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    while !test.is_finished() {
        assert!(Instant::now() < deadline, "private worker recovery completed");
        queue.run_until(&mut engine, Some(Instant::now() + Duration::from_millis(20))).unwrap();
    }
    test.join().unwrap();
    assert_eq!(store.kv_read(&owner, address, b"k", 0, 16, None).unwrap().bytes, b"source");
}

#[test]
#[cfg(feature = "process")]
fn quit_after_guest_reconstruction_checks_the_new_event_stream() {
    use crate::engine::{Engine, admission::AdmissionQueue, gui_guest};
    for disconnect in [false, true] {
        let (directory, original, prior, _) = gui_guest::tests::fixture();
        drop(original);
        let profile = directory.path().to_owned();
        let (ready, started) = mpsc::sync_channel(1);
        let (shutdown, shutdown_request) = mpsc::channel::<()>();
        let service = std::thread::spawn(move || {
            let mut engine = Engine::open(&profile).unwrap();
            let listener = UnixListener::bind(profile.join(crate::paths::ENGINE_SOCKET)).unwrap();
            let mut queue = AdmissionQueue::new(listener, &engine).unwrap();
            ready.send(()).unwrap();
            while matches!(shutdown_request.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                queue
                    .run_until(&mut engine, Some(Instant::now() + Duration::from_millis(50)))
                    .unwrap();
            }
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let (wake, receive) = mpsc::sync_channel(1);
        let (send, output) = async_channel::bounded(1);
        let quit = AtomicBool::new(false);
        let mut recovery = GuestRecovery {
            private_path: None,
            unopened: None,
            profile: directory.path(),
            engine: std::path::Path::new("/nonexistent"),
            child: None,
            wake: &wake,
            receive: &receive,
            output: &send,
            stop: &quit,
            backoff: Default::default(),
            fuel_limit: None,
        };
        let mut attempted = (prior.context.incarnation, prior.instance.build.clone());
        let guest = recovery.attempt(&prior, &mut attempted, None).unwrap();
        assert_ne!(guest.admission().context.incarnation, prior.context.incarnation);
        quit.store(true, Ordering::Release);
        let previous_window_generation = 41;
        let prior_failure = Failure::from("prior guest stopped");
        let cancel = || {
            recovery.cancel_recovered_guest(
                guest,
                prior_failure.clone(),
                previous_window_generation,
            )
        };
        if disconnect {
            // The kernel has closed the new guest's event peer before cancellation begins.
            drop(shutdown);
            service.join().unwrap();
            cancel().unwrap();
            assert!(
                matches!(output.try_recv(), Ok(Output::Closed(g)) if g == previous_window_generation)
            );
        } else {
            let failure = cancel().unwrap_err();
            assert_eq!(failure.details, prior_failure.details);
            assert_eq!(failure.origin.to_string(), prior_failure.origin.to_string());
            drop(shutdown);
            service.join().unwrap();
        }
        assert!(output.is_empty());
    }
}

#[test]
#[cfg(feature = "process")]
fn established_engine_disconnect_closes_the_guest_and_revocation_retires_its_context() {
    use crate::engine::{Engine, Request, admission::AdmissionQueue, ipc, reply::Reply};

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Scenario {
        Disconnect,
        DisconnectDuringQuit,
        Revoke,
    }

    let mut view_state = playbit_api::context::ContextState::default();
    let mut view = view_state.view();
    view.column_start();
    view.button(1, "Press", playbit_api::ui::ButtonStyle::Default, false);
    view.column_end();
    let view = view.finish();
    let bytes: String = view.iter().map(|byte| format!("\\{byte:02x}")).collect();
    let wasm = wat::parse_str(format!(
        r#"(module
        (import "playbit" "pb_syscall" (func $sys (param i32 i64 i64 i64 i64 i64 i64)
            (result i64)))
        (memory (export "memory") 1)
        (data (i32.const 1024) "{bytes}")
        (data (i32.const 8) "clicked")
        (func (export "pb_main")
            (i32.store (i32.const 8192) (i32.const 24))
            (i32.store (i32.const 8196) (i32.const 0))
            (loop $events
                (if (i64.eq (call $sys (i32.const 4) (i64.const 8192) (i64.const 8224)
                    (i64.const 1024) (i64.const 0) (i64.const 0) (i64.const 0)) (i64.const
                    -6)) (then return))
                (if (i32.eq (i32.load offset=16 (i32.const 8192)) (i32.const 2)) (then
                    (drop (call $sys (i32.const 2) (i64.const 8) (i64.const 7) (i64.const 0)
                        (i64.const 0) (i64.const 0) (i64.const 0)))))
                (drop (call $sys (i32.const 3) (i64.const 1024) (i64.const {length})
                    (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0)))
                (br $events))))"#,
        length = view.len()
    ))
    .unwrap();
    let package = crate::package::Package::new(
        "test".into(),
        "Disconnect fixture".into(),
        wasm,
        BTreeMap::new(),
    )
    .unwrap();
    for scenario in [Scenario::Disconnect, Scenario::DisconnectDuringQuit, Scenario::Revoke] {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().to_owned();
        let engine_profile = profile.clone();
        let package = package.clone();
        let (prepared, ready) = mpsc::sync_channel(1);
        let (trigger, action) = mpsc::channel();
        let (stopped, engine_stopped) = mpsc::channel();
        let engine = std::thread::spawn(move || {
            let mut engine = Engine::open(&engine_profile).unwrap();
            let root = engine.services.store.create_volume("Disconnect fixture", false).unwrap();
            let session = engine.create_session(package, root.id).unwrap();
            let listener =
                UnixListener::bind(engine_profile.join(crate::paths::ENGINE_SOCKET)).unwrap();
            let mut queue = AdmissionQueue::new(listener, &engine).unwrap();
            prepared.send(session.id.clone()).unwrap();
            loop {
                match action.try_recv() {
                    Ok(Scenario::Revoke) => {
                        let store = &engine.services.store;
                        let session = store.session(&session.id).unwrap();
                        assert!(
                            store.record_session_denial(&session, "fixture revocation").unwrap()
                        );
                    }
                    Ok(_) | Err(mpsc::TryRecvError::Disconnected) => break,
                    Err(mpsc::TryRecvError::Empty) => (),
                }
                queue
                    .run_until(&mut engine, Some(Instant::now() + Duration::from_millis(50)))
                    .unwrap();
            }
            drop(queue);
            drop(engine);
            let _ = stopped.send(());
        });
        let session = ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let Reply::InstanceStatus { incarnation, .. } =
            ipc::call_archive(&profile, &Request::InstanceInspect { request: None })
                .unwrap()
                .into_owned()
                .unwrap()
        else {
            panic!()
        };
        let Reply::Instance(instance) = ipc::call_archive(
            &profile,
            &Request::InstanceReserve {
                restore_host_mounts: false,
                request: Id::generate().unwrap(),
                incarnation,
                session,
                extra_volumes: Box::default(),
                host_mounts: Box::default(),
            },
        )
        .unwrap()
        .into_owned()
        .unwrap() else {
            panic!()
        };

        // The one-slot test output holds the worker at its next input receipt while
        // the engine closes. The GUI can already have requested Quit at that point.
        let (send, output) = async_channel::bounded(1);
        let (wake, receive_wake) = mpsc::sync_channel(1);
        let (completed, done) = mpsc::channel();
        let quit = Arc::new(AtomicBool::new(false));
        let owner_quit = quit.clone();
        let instance_id = instance.id;
        let owner = std::thread::spawn(move || {
            let result = own_guest(
                profile,
                (PathBuf::from("/nonexistent"), None),
                GuestLaunch { instance, fuel_limit: None, private_path: None },
                wake,
                receive_wake,
                &send,
                owner_quit,
            );
            let _ = completed.send(result);
        });
        let Output::Opened { handle, .. } = receive(&output) else { panic!("guest must open") };
        let click = || Input { kind: EventKind::Click, target: 1, data: vec![], revision: None };
        assert!(handle.send(click(), None));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "the open guest must process input");
            let Output::Frame { logs, .. } = receive(&output) else { panic!("expected a frame") };
            if logs.iter().any(|line| line == "clicked") {
                break;
            }
        }
        if scenario != Scenario::Revoke {
            for _ in 0..MAX_INPUTS {
                assert!(handle.send(click(), None));
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while !output.is_full() {
                assert!(Instant::now() < deadline, "guest must publish a pending input receipt");
                std::thread::yield_now();
            }
            assert!(!handle.inputs.is_empty(), "accepted clicks still await the worker");
            if scenario == Scenario::DisconnectDuringQuit {
                quit.store(true, Ordering::Release);
                handle.close();
            }
        }
        trigger.send(scenario).unwrap();
        if scenario != Scenario::Revoke {
            engine_stopped.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "guest must retire after {scenario:?}");
            match receive(&output) {
                Output::Frame { generation, .. } => assert_eq!(generation, handle.generation),
                Output::Recovering { generation, .. } if scenario == Scenario::Revoke => {
                    assert_eq!(generation, handle.generation);
                }
                Output::ContextUnavailable(generation) if scenario == Scenario::Revoke => {
                    assert_eq!(generation, handle.generation);
                    break;
                }
                Output::Closed(generation) if scenario != Scenario::Revoke => {
                    assert_eq!(generation, handle.generation);
                    break;
                }
                _ => panic!("unexpected worker output after {scenario:?}"),
            }
        }
        done.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert!(!handle.send(click(), None));
        owner.join().unwrap();
        if scenario != Scenario::Revoke {
            let log = crate::paths::Paths::diagnostic_log(directory.path()).unwrap();
            let diagnostics = std::fs::read_to_string(log).unwrap();
            assert!(
                diagnostics.contains(&format!(
                    "The connection to the local engine closed for instance {instance_id}"
                )),
                "{scenario:?}: {diagnostics}"
            );
        }
        drop(trigger);
        engine.join().unwrap();
    }
}

#[test]
fn shutdown_drains_admitted_edits_even_with_full_ui_output() {
    // Stop reading UI output, enqueue edits, then join. Closing the output channel
    // must unblock the owner without dropping already admitted durable effects.
    let directory = tempfile::tempdir().unwrap();
    let mut worker =
        unsafe { Worker::start_with_capacity(directory.path().into(), prepare, 1) }.unwrap();
    let output = worker.output();
    let handle = initialized(&output);
    // The first receipt fills the channel. The second cannot be delivered until
    // shutdown closes it, leaving Save in the input queue at the close barrier.
    for (revision, draft) in [(1, "First draft"), (2, "Saved before Quit")] {
        let edit = Input {
            kind: EventKind::TextChanged,
            target: 1,
            revision: Some(revision),
            data: playbit_api::abi::text::TextInput::encode(draft, &[]).unwrap(),
        };
        assert!(handle.send(edit, None));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !output.is_full() {
        assert!(Instant::now() < deadline, "input receipt must fill the output queue");
        std::thread::yield_now();
    }
    let save = Input { kind: EventKind::Click, target: 2, data: vec![], revision: None };
    assert!(handle.send(save, None));
    assert!(!handle.inputs.is_empty(), "Save waits behind the blocked receipt");
    let completion = worker.completion();
    worker.shutdown();
    completion.recv_blocking().unwrap().unwrap();
    assert!(!handle.send(submit("After close"), None));
    assert_eq!(reopened_note(directory.path()), b"Saved before Quit");
    assert!(!directory.path().join(crate::paths::ENGINE_SOCKET).exists());
    worker.shutdown(); // Idempotent; no second callback or join.
}
#[test]
fn rejected_close_drains_another_windows_accepted_edit_before_returning_failure() {
    // Drive two actual Shared Note instances after queuing their input. The rejected
    // close occurs while the sibling save is still behind its typing event.
    let directory = tempfile::tempdir().unwrap();
    let services = Services::open(directory.path(), || {}).unwrap();
    let mut launches = prepare(&services).unwrap();
    launches.push(Launch {
        title: "Second window".into(),
        root: launches[0].root,
        app: playbit_api::native_app(),
    });
    let (wake, wake_events) = mpsc::sync_channel(1);
    let storage_wake = wake.clone();
    let mut apps = Apps::new(Arc::new(move || {
        let _ = storage_wake.try_send(());
    }));
    let (output, events) = async_channel::bounded(OUTPUT_CAPACITY);
    let slots = unsafe { attach(&mut apps, &services, launches, &wake, &output) }.unwrap();
    let failed = slots[0].handle.clone();
    let sibling = slots[1].handle.clone();
    settle_native(&mut apps, failed.generation);
    settle_native(&mut apps, sibling.generation);
    assert!(
        failed.send(
            Input { kind: EventKind::Click, target: 999, data: vec![], revision: None },
            None
        )
    );
    failed.close();
    let mut typing = submit("Saved by sibling");
    typing.kind = EventKind::TextChanged;
    typing.data = playbit_api::abi::text::TextInput::encode("Saved by sibling", &[]).unwrap();
    assert!(sibling.send(typing, None));
    assert!(sibling.send(submit("Saved by sibling"), None));

    let error =
        drive(&mut apps, slots, wake_events, &output, &AtomicBool::new(false), |_| Ok(false))
            .unwrap_err();
    assert!(error.details.contains("InvalidArgument"), "{}", error.details);
    let mut closed = Vec::new();
    while let Ok(output) = events.try_recv() {
        if let Output::Closed(generation) = output.resolve() {
            closed.push(generation);
        }
    }
    assert_eq!(closed, [sibling.generation], "only the successful window confirmed its close");
    assert!(!sibling.send(submit("After fatal close"), None));
    drop(apps);
    drop(services);
    assert_eq!(reopened_note(directory.path()), b"Saved by sibling");
}

#[test]
fn window_close_rejects_new_input_and_confirms_after_durable_drain() {
    // The close barrier is ordered after admitted input, including input whose
    // UI response is still queued. It closes every sender clone atomically.
    let directory = tempfile::tempdir().unwrap();
    let mut worker = unsafe { Worker::start(directory.path().into(), prepare) }.unwrap();
    let output = worker.output();
    let handle = initialized(&output);
    let cloned = handle.clone();
    assert!(handle.send(submit("Before window close"), None));
    handle.close();
    assert!(!cloned.send(submit("After window close"), None));
    loop {
        match receive(&output) {
            Output::Closed(generation) => {
                assert_eq!(generation, handle.generation);
                break;
            }
            Output::Frame { result, .. } => {
                assert!(result.is_ok());
            }
            Output::Failed(error) => panic!("native worker failed during close: {error}"),
            _ => panic!("unexpected worker output"),
        }
    }
    worker.shutdown();
    assert_eq!(reopened_note(directory.path()), b"Before window close");
}
#[test]
fn admission_is_bounded_and_close_keeps_the_accepted_queue() {
    use playbit_api::abi::{
        syscall::MAX_EVENT_BYTES,
        text::{MAX_TEXT_BYTES, MAX_TEXT_EDITS, TextEdit, TextInput},
    };
    // Exercise queue admission without a consumer so capacity and payload limits
    // are deterministic; close retains accepted work and prohibits all later work.
    let (inputs, receive) = async_channel::bounded(MAX_INPUTS);
    let (wake, _) = mpsc::sync_channel(1);
    let (errors, error_receive) = async_channel::bounded(1);
    let handle = Handle {
        object_id: Arc::new(AtomicU32::new(1)),
        #[cfg(feature = "process")]
        tool_pointer: Default::default(),
        #[cfg(all(feature = "native-audio", target_os = "macos"))]
        audio_instance: None,
        session: None,
        generation: 1,
        #[cfg(all(target_os = "macos", feature = "process"))]
        startup: None,
        inputs,
        wake,
        failures: Arc::new(AtomicU64::new(0)),
        pending: Arc::new(AtomicUsize::new(0)),
        errors,
    };
    assert!(!handle.send(submit(&"x".repeat(MAX_TEXT_BYTES + 1)), None));
    assert!(receive.is_empty());
    let maximum = "x".repeat(MAX_TEXT_BYTES);
    assert!(handle.send(submit(&maximum), None));
    assert_eq!(receive.try_recv().unwrap().input.data.len(), MAX_TEXT_BYTES);
    // Native edits may include their full metadata budget in addition to the text.
    let mut changed = submit(&maximum);
    changed.kind = EventKind::TextChanged;
    changed.data = TextInput::encode(
        &maximum,
        &[TextEdit { start: 0, end: 0, inserted_len: 1 }; MAX_TEXT_EDITS],
    )
    .unwrap();
    assert_eq!(changed.data.len(), MAX_EVENT_BYTES);
    assert!(handle.send(changed, None));
    let mut changed = receive.try_recv().unwrap().input;
    assert_eq!(changed.data.len(), MAX_EVENT_BYTES);
    changed.data.push(b'x');
    assert!(!handle.send(changed, None));
    assert!(receive.is_empty());
    for _ in 0..MAX_INPUTS {
        assert!(handle.send(submit("Accepted"), None));
    }
    assert!(!handle.send(submit("Over capacity"), None));
    assert_eq!(error_receive.len(), 1, "one retained actionable admission error");
    handle.close();
    assert!(!handle.send(submit("Closed"), None));
    for _ in 0..MAX_INPUTS {
        assert_eq!(receive.try_recv().unwrap().input.data, b"Accepted");
    }
    assert!(receive.is_closed());
    assert!(receive.is_empty());
}

#[test]
fn display_callback_after_owner_retirement_does_not_report_a_failed_action() {
    // The worker retires its receiver before the GUI has adopted Recovering.
    let (mut handle, inputs) = Handle::fixture(1);
    let (errors, notices) = async_channel::bounded(1);
    handle.errors = errors;
    inputs.close();
    let frame = Input {
        kind: EventKind::Frame,
        target: 1,
        data: 16667u32.to_le_bytes().to_vec(),
        revision: None,
    };
    assert!(!handle.send(frame, None));
    assert!(notices.is_empty());
    assert!(!handle.send(submit("User action"), None));
    assert_eq!(notices.try_recv().unwrap(), ADMISSION_ERROR);
}

#[test]
fn display_input_waits_until_previous_input_response_is_adopted() {
    // The real native worker completes a Shared Note edit. Keeping that response on
    // the GUI side must still prevent an obsolete frame from entering the queue.
    let directory = tempfile::tempdir().unwrap();
    let mut worker = unsafe { Worker::start(directory.path().into(), prepare) }.unwrap();
    let output = worker.output();
    // Wait for the initial file read before editing the displayed note.
    let handle = initialized(&output);
    let frame = || Input {
        kind: EventKind::Frame,
        target: 99,
        data: 16667u32.to_le_bytes().to_vec(),
        revision: None,
    };
    let surface = || Input {
        kind: EventKind::SurfaceChanged,
        target: 0,
        data: playbit_api::abi::environment::Surface {
            width: 640,
            height: 480,
            pixel_scale: 2.0,
            inputs: 3,
        }
        .encode()
        .unwrap()
        .to_vec(),
        revision: None,
    };
    let edit = Input {
        kind: EventKind::TextChanged,
        target: 1,
        data: playbit_api::abi::text::TextInput::encode("Updated note", &[]).unwrap(),
        revision: Some(1),
    };
    assert!(handle.send(edit, None));
    assert!(!handle.send(frame(), None), "no frame queued behind ordinary input");
    for _ in 0..MAX_INPUTS * 2 {
        assert!(
            !handle.send_scene_input(surface()),
            "resize waits without filling the action queue"
        );
    }
    assert!(handle.errors.is_empty(), "deferred geometry is not a failed action");
    let response = (0..32)
        .find_map(|_| {
            let response = receive(&output);
            match &response {
                Output::Frame { ack: InputAck { target: 1, .. }, .. } => Some(response),
                Output::Frame { result: Ok(_), .. } => None,
                _ => panic!("unexpected native output"),
            }
        })
        .expect("edit response");
    assert!(matches!(&response, Output::Frame { result: Ok(Some(view)), .. }
        if format!("{view:?}").contains("Updated note")));
    assert!(handle.input_pending(), "queue drain is not GUI acknowledgment");
    assert!(!handle.send(frame(), None));
    assert!(!handle.send_scene_input(surface()));
    drop(response);
    assert!(!handle.input_pending());
    assert!(handle.send_scene_input(surface()), "layout can retry after GUI adoption");
    worker.shutdown();
}

#[test]
fn slow_ui_does_not_stop_native_input_execution_and_receipts_remain_ordered() {
    let directory = tempfile::tempdir().unwrap();
    let mut worker = unsafe { Worker::start(directory.path().into(), prepare) }.unwrap();
    let output = worker.output();
    let handle = initialized(&output);
    for n in 1..=MAX_INPUTS {
        assert!(
            handle.send(
                Input {
                    kind: EventKind::TextChanged,
                    target: 1,
                    data: playbit_api::abi::text::TextInput::encode(&format!("draft-{n}"), &[])
                        .expect("fixture edit"),
                    revision: Some(n as u64),
                },
                None
            )
        );
    }
    // Do not consume UI output until every queued input reaches the worker.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.inputs.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let drained = handle.inputs.is_empty();
    if !drained {
        worker.shutdown();
    }
    assert!(drained, "worker must not wait for the UI to consume a prior response");
    assert!(!handle.send(submit("Over capacity"), None));
    for n in 1..=MAX_INPUTS {
        loop {
            match receive(&output) {
                Output::Frame { ack, result: Ok(view), .. } if ack.target == 1 => {
                    assert_eq!(ack.revision, n as u64);
                    assert!(format!("{view:?}").contains(&format!("draft-{n}")));
                    break;
                }
                Output::Frame { result: Ok(_), .. } => {}
                _ => panic!("unexpected native output"),
            }
        }
    }
    assert!(!handle.input_pending());
    worker.shutdown();
}

#[test]
fn a_missing_owner_scene_keeps_its_menu_input_for_normal_error_handling() {
    let (handle, queue) = Handle::fixture(1);
    let action = Input { kind: EventKind::Click, target: 7, data: Vec::new(), revision: None };
    assert!(handle.send_menu(action, 0, crate::ui::desktop::popup::menu_digest(&[])));
    let message =
        queue.try_recv().unwrap().if_current(|| None).expect("only a known newer scene cancels");
    assert_eq!(message.input.target, 7);
    drop(message);
    assert!(!handle.input_pending());
}

#[test]
fn failed_input_invalidates_already_queued_effects_without_replay() {
    // Force an invalid input before a queued submission. It must invalidate that
    // submission's epoch; only a later explicit action may save the note.
    let directory = tempfile::tempdir().unwrap();
    let services = Services::open(directory.path(), || {}).unwrap();
    let launches = prepare(&services).unwrap();
    let mut apps = Apps::new(std::sync::Arc::new(|| {}));
    let (wake, wake_events) = mpsc::sync_channel(1);
    let (output, receive) = async_channel::bounded(1);
    let slots = unsafe { attach(&mut apps, &services, launches, &wake, &output) }.unwrap();
    assert!(matches!(receive.try_recv().unwrap(), Output::Opened { .. }));
    let slot = &slots[0];
    settle_native(&mut apps, slot.handle.generation);
    let invalid = Input { kind: EventKind::Click, target: 999, data: vec![], revision: None };
    for input in [invalid, submit("Must not be replayed")] {
        advance(
            &mut apps,
            slot,
            Some(Message {
                object_id: 1,
                pending: PendingInput::new(&slot.handle.pending),
                input,
                epoch: 0,
                source: InputSource::Window,
            }),
            &output,
        );
        assert!(matches!(receive.try_recv().unwrap(), Output::Frame { result: Err(_), .. }));
    }
    let root = services.store.volumes().unwrap()[0].id;
    assert_eq!(note(&services, root), b"Initial");
    advance(
        &mut apps,
        slot,
        Some(Message {
            object_id: 1,
            pending: PendingInput::new(&slot.handle.pending),
            input: submit("Explicit retry"),
            epoch: slot.handle.epoch(),
            source: InputSource::Window,
        }),
        &output,
    );
    assert!(matches!(receive.try_recv().unwrap(), Output::Frame { result: Ok(_), .. }));
    settle_native(&mut apps, slot.handle.generation);
    assert_eq!(note(&services, root), b"Explicit retry");
    // Closing also drains an obsolete menu choice queued before that failure.
    // Its admission credit is released even though no window takes a receipt.
    let count = slot.handle.pending.clone();
    let digest = crate::ui::desktop::popup::menu_digest(&[]);
    let selection = Input { kind: EventKind::Click, target: 999, data: Vec::new(), revision: None };
    assert!(slot.handle.send_menu(selection, 0, digest));
    slot.handle.close();
    let (closing, closed) = async_channel::bounded(OUTPUT_CAPACITY);
    drive(&mut apps, slots, wake_events, &closing, &AtomicBool::new(false), |_| Ok(false)).unwrap();
    assert_eq!(count.load(Ordering::Acquire), 0);
    let mut confirmed = false;
    while let Ok(output) = closed.try_recv() {
        match output.resolve() {
            Output::Closed(_) => confirmed = true,
            Output::Frame { result: Ok(_), pending: None, .. } => {}
            _ => panic!("unexpected close output"),
        }
    }
    assert!(confirmed);
}

#[cfg(feature = "connected-engine")]
#[test]
fn connected_owner_preserves_local_input_and_shutdown_when_ap_is_unavailable() {
    // Use the real connected composition without enrollment. Network bootstrap
    // must fail visibly while native edits still commit through session authority.
    let directory = tempfile::tempdir().unwrap();
    let mut worker = unsafe {
        Worker::start_connected(directory.path().into(), |connected| {
            let services = &connected.services;
            let launch = prepare(services)?.remove(0);
            let package = crate::package::Package::new(
                "test".into(),
                "Connected Shared Note".into(),
                b"\0asm\x01\0\0\0".to_vec(),
                BTreeMap::new(),
            )
            .unwrap();
            let access = Access::owner(services.store.account().id);
            services.store.provision_version(&access, launch.root, &package.id().unwrap()).unwrap();
            let session = services.create_session(package.clone(), launch.root).unwrap();
            Ok(vec![super::super::SessionLaunch { session: session.id, package, app: launch.app }])
        })
    }
    .unwrap();
    let output = worker.output();
    let Output::Opened { handle, view, .. } = receive(&output) else { panic!() };
    assert!(view.is_some());
    // Consume exact completion readiness before submitting through an enabled
    // control. Observe network failure independently of local initialization.
    let mut saw_error = false;
    loop {
        match receive(&output) {
            Output::Connection(status) if status.message != "Connecting…" => saw_error = true,
            Output::Frame { result: Ok(Some(view)), .. } if note_ready_to_save(&view) => break,
            Output::Frame { result, .. } => assert!(result.is_ok()),
            Output::Connection(_) => {}
            _ => panic!("unexpected setup output"),
        }
    }
    assert!(handle.send(submit("Offline native edit"), None));
    let mut saw_frame = false;
    while !saw_error || !saw_frame {
        match receive(&output) {
            Output::Connection(status) => {
                if status.message != "Connecting…" {
                    assert!(status.message.contains("Playbit couldn’t sync"));
                    assert!(status.retry.is_none(), "unenrolled fixture cannot retry sign-in");
                    saw_error = true;
                }
            }
            Output::Frame { result, .. } => {
                assert!(result.is_ok());
                saw_frame = true;
            }
            _ => panic!("unexpected connected output"),
        }
    }
    worker.shutdown();
    let services = Services::open(directory.path(), || {}).unwrap();
    let session = services.store.sessions().unwrap().remove(0);
    assert_eq!(note(&services, session.root_volume), b"Offline native edit");
    assert!(!directory.path().join(crate::paths::ENGINE_SOCKET).exists());
}

#[cfg(feature = "connected-engine")]
#[test]
fn setup_close_and_quit_release_waiting_preparation() {
    // Both closing the setup window and quitting during an unanswered prompt
    // must wake the network preparation owner and join without opening an app.
    for quit in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut worker = unsafe {
            Worker::start_with_setup(directory.path().into(), |_, _, ui| {
                ui.ask(setup::Prompt {
                    id: 100,
                    title: "Sign In",
                    explanation: "Fixture",
                    field: Some(("", "Email")),
                    action: "Continue",
                    secondary: None,
                    error: "",
                })?;
                Err("Fixture must never pass setup".into())
            })
        }
        .unwrap();
        let output = worker.output();
        let Output::Opened { handle, .. } = receive(&output) else { panic!() };
        assert_eq!(handle.generation, 0);
        if !quit {
            handle.close();
            assert!(matches!(receive(&output), Output::Closed(0)));
        }
        worker.shutdown();
        assert!(
            Services::open(directory.path(), || {}).unwrap().store.sessions().unwrap().is_empty()
        );
    }
}

#[cfg(feature = "connected-engine")]
#[test]
fn setup_acknowledges_drafts_and_rejects_stale_actions() {
    // A second click queued for the first page must not submit the second page.
    // Oversized text reports an editable error instead of terminating setup.
    let directory = tempfile::tempdir().unwrap();
    let (answers, received) = mpsc::sync_channel(1);
    let mut worker = unsafe {
        Worker::start_with_setup(directory.path().into(), move |_, _, ui| {
            let first = ui.ask(setup::Prompt {
                id: 100,
                title: "Email",
                explanation: "Fixture",
                field: Some(("", "Email")),
                action: "Continue",
                secondary: None,
                error: "",
            })?;
            let second = ui.ask(setup::Prompt {
                id: 200,
                title: "Code",
                explanation: "Fixture",
                field: Some(("", "Code")),
                action: "Continue",
                secondary: None,
                error: "",
            })?;
            answers.send((first.value, second.value)).unwrap();
            Err("Fixture completed".into())
        })
    }
    .unwrap();
    let output = worker.output();
    let Output::Opened { handle, .. } = receive(&output) else { panic!() };
    let epoch = handle.epoch();
    assert!(
        handle.send(
            Input {
                kind: EventKind::TextChanged,
                target: 100,
                data: playbit_api::abi::text::TextInput::encode(&"x".repeat(4097), &[])
                    .expect("fixture edit"),
                revision: Some(1)
            },
            Some(epoch)
        )
    );
    assert!(matches!(receive(&output), Output::Frame { result: Ok(_), .. }));
    assert!(
        handle.send(
            Input {
                kind: EventKind::TextChanged,
                target: 100,
                data: playbit_api::abi::text::TextInput::encode("test@example.invalid", &[])
                    .expect("fixture edit"),
                revision: Some(2)
            },
            Some(epoch)
        )
    );
    assert!(matches!(
        receive(&output),
        Output::Frame { ack: InputAck { target: 100, revision: 2, .. }, result: Ok(_), .. }
    ));
    for _ in 0..2 {
        assert!(handle.send(
            Input { kind: EventKind::Click, target: 101, data: vec![], revision: None },
            Some(epoch)
        ));
    }
    assert!(matches!(receive(&output), Output::Frame { result: Ok(_), .. }));
    assert!(received.try_recv().is_err());
    assert!(handle.send(
        Input { kind: EventKind::Submit, target: 200, data: b"123456".to_vec(), revision: Some(1) },
        None
    ));
    let values = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(values, ("test@example.invalid".into(), "123456".into()));
    worker.shutdown();
}

#[path = "frame_input_tests.rs"]
mod frame_input_tests;
#[cfg(feature = "process")]
#[test]
#[allow(deprecated, reason = "Tests cover released canvas input.")]
fn tool_pointer_uses_window_layout_and_releases_removed_canvas() {
    use playbit_api::abi::input::Input as RawInput;
    use playbit_api::abi::input::{self, Pointer, Source};
    let (handle, queue) = Handle::fixture(7);
    let canvas = |id, width, height| ViewNode::Canvas {
        id,
        width,
        height,
        frames: playbit_api::ui::CanvasFrames::Static,
        extent: playbit_api::ui::CanvasExtent::Inline,
        clear_color: None,
        items: vec![],
    };
    let root = |child| ViewNode::Theme {
        theme: playbit_api::ui::Theme::light(),
        window_background_specified: false,
        window_style: None,
        window_input: Some(input::POINTER),
        legacy_canvas: 0,
        window_size_constraints: None,
        child: Box::new(child),
    };
    let scene = |width, height| {
        root(ViewNode::Row(vec![
            canvas(1, 300, 200),
            ViewNode::Column(vec![canvas(7, width, height)]),
        ]))
    };
    handle.object_id.store(7, Ordering::Release);
    handle.update_tool_canvas_offsets([(1, [0., 0.])]);
    handle.update_tool_canvas_offsets([(7, [18., 24.])]);
    let press = Pointer {
        canvas_x: 90.,
        canvas_y: 50.,
        phase: input::POINTER_DOWN,
        buttons: 1,
        id: 1,
        kind: input::MOUSE,
        button: 0,
        click_count: 1,
        flags: input::PRIMARY,
        x: 0.,
        y: 0.,
        dx: 0.,
        dy: 0.,
        pen: None,
    };
    let release = Pointer { phase: input::POINTER_UP, buttons: 0, ..press };
    let input = |pointer| Input {
        kind: EventKind::WindowPointer,
        target: 7,
        data: RawInput::Pointer(pointer).encode(Source::default()),
        revision: None,
    };
    let execute = |scene: &ViewNode| {
        let message = queue.try_recv().unwrap();
        let event = message.source.event(message.input, message.object_id, || Some(scene));
        crate::runtime::syscall::validate_input(scene, &event).unwrap();
        let (_, RawInput::Pointer(pointer)) = RawInput::decode(event.kind, &event.data).unwrap()
        else {
            panic!("expected pointer")
        };
        (event.object_id, pointer)
    };
    let send =
        |packet| handle.send_tool_input(packet, handle.object_id.load(Ordering::Acquire), false);
    assert!(send(input(press)));
    assert_eq!(execute(&scene(100, 60)), (7, Pointer { x: 108., y: 74., ..press }));
    assert!(send(input(release)));
    handle.object_id.store(8, Ordering::Release);
    handle.update_tool_canvas_offsets([(7, [30., 40.])]);
    let current = scene(64, 32);
    assert_eq!(
        execute(&current),
        (7, Pointer { x: 82., y: 56., canvas_x: 64., canvas_y: 32., ..release })
    );
    assert!(handle.send(input(release), None));
    assert_eq!(execute(&current), (8, release));

    assert!(send(input(press)));
    assert_eq!(
        execute(&current),
        (8, Pointer { x: 94., y: 72., canvas_x: 64., canvas_y: 32., ..press })
    );
    let second = Pointer { button: 1, buttons: 3, ..press };
    let partial = Pointer { button: 1, buttons: 1, ..release };
    assert!(send(input(second)));
    assert_eq!(execute(&current).1.buttons, 3);
    assert!(send(input(partial)));
    assert_eq!(execute(&current).1.buttons, 1);
    handle.update_tool_canvas_offsets([(1, [0., 0.])]);
    assert!(!send(input(press)));
    assert!(send(input(release)));
    assert_eq!(execute(&root(canvas(1, 300, 200))), (8, Pointer { x: 120., y: 90., ..release }));
    assert!(!send(input(release)));
    // The same released tool packets address the named canvas in a legacy guest
    // and its corresponding window subscription after the guest migrates.
    use playbit_api::abi::syscall::{KeyInput, PointerInput};
    let mut legacy = scene(64, 32);
    let ViewNode::Theme { window_input, legacy_canvas, .. } = &mut legacy else { unreachable!() };
    *window_input = None;
    *legacy_canvas = 1;
    let old_key = KeyInput { key: 3, pressed: true };
    let old_pointer = PointerInput { x: 70, y: 16, phase: 1, buttons: 1 };
    handle.update_tool_canvas_offsets([(7, [30., 40.])]);
    let send_old = |kind, data, view: &ViewNode| {
        assert!(handle.send_tool_input(
            Input { kind, target: 7, data, revision: None },
            8,
            view.legacy_canvas() != 0
        ));
        let queued = queue.try_recv().unwrap();
        queued.source.event(queued.input, queued.object_id, || Some(view))
    };
    let event = send_old(EventKind::Key, old_key.encode().to_vec(), &legacy);
    assert_eq!((event.kind, event.target), (EventKind::Key, 7));
    assert_eq!(KeyInput::decode(&event.data).unwrap(), old_key);
    let event = send_old(EventKind::Pointer, old_pointer.encode().to_vec(), &legacy);
    assert_eq!((event.kind, event.target), (EventKind::Pointer, 7));
    assert_eq!(PointerInput::decode(&event.data).unwrap(), PointerInput { x: 64, ..old_pointer });
    let event = send_old(EventKind::Key, old_key.encode().to_vec(), &current);
    assert_eq!((event.kind, event.target), (EventKind::WindowKeyboard, 0));
    let (_, RawInput::Keyboard(key)) = RawInput::decode(event.kind, &event.data).unwrap() else {
        unreachable!()
    };
    assert_eq!((key.device_key, key.pressed), (input::Key::Up, true));
    let event = send_old(EventKind::Pointer, old_pointer.encode().to_vec(), &current);
    assert_eq!((event.kind, event.target), (EventKind::WindowPointer, 7));
    let (_, RawInput::Pointer(p)) = RawInput::decode(event.kind, &event.data).unwrap() else {
        unreachable!()
    };
    assert_eq!((p.x, p.y, p.canvas_x, p.canvas_y), (94., 56., 64., 16.));
}

#[cfg(feature = "process")]
#[test]
#[allow(deprecated, reason = "Tests cover released canvas input.")]
fn gui_owner_controls_bound_identity_logs_input_and_quit_without_replay() {
    use super::super::control::Server;
    use crate::{
        engine::session_instance::{LaunchOwner, SessionInstance, State},
        ui::app_control::{self, Exchange, Operation, Reply},
    };
    use std::{net::Shutdown, os::unix::net::UnixStream};
    // The fixture has no consumer: accepted input stays in the actual bounded
    // UI queue, making admission, lost replies and cancellation observable.
    let directory = tempfile::tempdir().unwrap();
    let id = Id::generate().unwrap();
    let (inputs, admitted) = async_channel::bounded(MAX_INPUTS);
    let (wake, awakened) = mpsc::sync_channel(1);
    let (errors, _) = async_channel::bounded(1);
    let handle = Handle {
        object_id: Arc::new(AtomicU32::new(1)),
        #[cfg(feature = "process")]
        tool_pointer: Default::default(),
        #[cfg(all(feature = "native-audio", target_os = "macos"))]
        audio_instance: None,
        session: None,
        generation: 7,
        #[cfg(all(target_os = "macos", feature = "process"))]
        startup: None,
        pending: Arc::new(AtomicUsize::new(0)),
        inputs,
        wake,
        failures: Arc::new(AtomicU64::new(0)),
        errors,
    };
    handle.update_tool_canvas_offsets([(7, [18., 24.])]);
    let (outputs, lifecycle) = async_channel::bounded(1);
    let server = Server::start(directory.path(), id, outputs, false).unwrap();
    let publisher = server.publisher();
    let (peer, _other_peer) = UnixStream::pair().unwrap();
    let identity = crate::engine::process_owner::Owner::capture(&peer).unwrap().identity;
    let mut owner = LaunchOwner {
        presentation: 0,
        instance: SessionInstance {
            restore_host_mounts: false,
            id,
            launch_request: Id::generate().unwrap(),
            account: Id::from_bytes([1; 16]),
            session: crate::identifier::encode(&[0xab; 32]),
            build: crate::identifier::encode(&[0xcd; 32]),
            root: Id::from_bytes([2; 16]),

            extra_volumes: vec![],
            host_mounts: Box::default(),
            owner_generation: 1,
            state: State::Owned,
        },
        process: Some(identity),
    };
    let call = |owner: &LaunchOwner, operation| {
        Exchange::connect(directory.path(), owner, operation).unwrap().receive()
    };
    // Claim can be visible before the first admitted turn. Force that window
    // without sleeps: the same verified generation refuses controls until open.
    for operation in [
        Operation::Frame,
        Operation::Input { kind: 3, target: 100, data: b"Before open".to_vec() },
        Operation::Show { presentation: 0 },
        Operation::Quit,
    ] {
        assert_eq!(
            call(&owner, operation).unwrap_err().to_string(),
            "The app controls are not ready yet; this request was not applied"
        );
        assert!(admitted.is_empty() && lifecycle.is_empty());
    }
    publisher.opened(1, crate::identifier::encode(&[0xcd; 32]), handle.clone());
    publisher.frame(Some(vec![0x80; 1024]), None, &["Initial owner log".into()]);
    let Reply::Frame { scene, generation, instance, .. } = call(&owner, Operation::Frame).unwrap()
    else {
        panic!()
    };
    assert_eq!(scene, vec![0x80; 1024]);
    assert_eq!((generation, instance), (1, id));
    // A fragmented or oversized peer occupies only its bounded socket slot;
    // other controls and the local input owner remain usable.
    use std::io::{Read, Write};
    let mut partial =
        UnixStream::connect(app_control::socket_path(directory.path(), id).unwrap()).unwrap();
    partial
        .write_all(
            &((app_control::REQUEST_LIMIT + crate::engine::ipc::codec::PREFIX_LEN + 1) as u32)
                .to_le_bytes(),
        )
        .unwrap();
    assert!(matches!(call(&owner, Operation::Frame).unwrap(), Reply::Frame { .. }));
    drop(partial);
    for request in [
        app_control::Request {
            instance: Id::generate().unwrap(),
            generation: 1,
            operation: Operation::Quit,
        },
        app_control::Request {
            instance: id,
            generation: 1,
            operation: Operation::Input {
                kind: 3,
                target: 100,
                data: vec![0; playbit_api::abi::syscall::MAX_EVENT_BYTES + 1],
            },
        },
    ] {
        let mut stream =
            UnixStream::connect(app_control::socket_path(directory.path(), id).unwrap()).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let bytes =
            crate::engine::ipc::codec::encode(&request, app_control::REQUEST_LIMIT).unwrap();
        crate::engine::ipc::codec::write(&mut stream, &bytes).unwrap();
        let bytes = crate::engine::ipc::codec::read(&mut stream, app_control::REPLY_LIMIT).unwrap();
        let reply = rkyv::api::low::from_bytes::<Reply, rkyv::rancor::Error>(&bytes).unwrap();
        assert!(matches!(reply, Reply::Error { .. }));
    }
    assert!(admitted.is_empty() && lifecycle.is_empty());
    let Reply::Logs(batch) = call(&owner, Operation::Logs { after: None }).unwrap() else {
        panic!()
    };
    assert_eq!(batch.lines[0].message, "Initial owner log");
    assert!(batch.lines[0].timestamp_micros.is_some());
    assert_eq!(batch.lines[0].severity, app_control::LogSeverity::Info);
    let cursor = batch.cursor;
    let wait = Exchange::connect(directory.path(), &owner, Operation::Logs { after: Some(cursor) })
        .unwrap();
    let waiting = std::thread::spawn(move || wait.receive().unwrap());
    publisher.frame(None, None, &["Readiness wakes logs".into()]);
    let Reply::Logs(batch) = waiting.join().unwrap() else { panic!() };
    assert_eq!(batch.lines[0].message, "Readiness wakes logs");
    assert_eq!(batch.cursor.next, 2);
    // A silent stream cancels by socket readiness, without a polling deadline.
    let silent =
        Exchange::connect(directory.path(), &owner, Operation::Logs { after: Some(batch.cursor) })
            .unwrap();
    silent.cancellation_handle().unwrap().shutdown(Shutdown::Both).unwrap();
    assert!(silent.receive().is_err());
    let many: Vec<String> = (0..300).map(|n| format!("Log {n}")).collect();
    publisher.frame(None, None, &many);
    let Reply::Logs(batch) = call(&owner, Operation::Logs { after: None }).unwrap() else {
        panic!()
    };
    assert_eq!(batch.lines.len(), 256);
    assert_eq!(batch.dropped, 46);
    assert_eq!(batch.lines[0].message, "Log 44");
    let mut wrong = owner.clone();
    wrong.instance.owner_generation = 2;
    assert!(
        call(&wrong, Operation::Input { kind: 3, target: 100, data: b"Wrong generation".to_vec() })
            .is_err()
    );
    assert!(admitted.is_empty());
    #[cfg(target_os = "macos")]
    {
        assert!(call(&wrong, Operation::Screenshot).is_err());
        let pending = Exchange::connect(directory.path(), &owner, Operation::Screenshot).unwrap();
        let Output::Screenshot { owner_generation: 1, capture, .. } =
            lifecycle.recv_blocking().unwrap()
        else {
            panic!("expected selected generation to receive capture")
        };
        assert!(call(&owner, Operation::Screenshot).is_err(), "a capture is already in flight");
        assert!(matches!(call(&owner, Operation::Frame).unwrap(), Reply::Frame { .. }));
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(app_control::MAX_SCENE_BYTES + 64, 0);
        capture.complete(Ok(png.clone()));
        assert!(matches!(pending.receive().unwrap(), Reply::Screenshot {
            instance, generation: 1, png: result
        } if instance == id && result == png));
    }
    // A first guest frame can precede AppKit window creation. Both released
    // tool packet shapes need a window only when the admitted scene uses window input.
    let scene = |legacy| ViewNode::Theme {
        theme: playbit_api::ui::Theme::light(),
        window_background_specified: false,
        window_style: None,
        window_input: if legacy {
            None
        } else {
            Some(playbit_api::abi::input::POINTER | playbit_api::abi::input::KEYBOARD)
        },
        legacy_canvas: if legacy { 7 } else { 0 },
        window_size_constraints: None,
        child: Box::new(ViewNode::Canvas {
            id: 7,
            width: 100,
            height: 80,
            frames: playbit_api::ui::CanvasFrames::Static,
            extent: playbit_api::ui::CanvasExtent::Inline,
            clear_color: None,
            items: vec![],
        }),
    };
    let targeted = || {
        [
            Operation::key(Some(7), "up", true).unwrap(),
            Operation::pointer(7, "down", 24, 16, None).unwrap(),
        ]
    };
    handle.object_id.store(0, Ordering::Release);
    let modern = scene(false);
    publisher.frame(Some(vec![1]), Some(&modern), &[]);
    for operation in targeted() {
        assert!(
            call(&owner, operation).unwrap_err().to_string().contains("guest window is closed")
        );
    }
    assert!(admitted.is_empty());
    let legacy = scene(true);
    publisher.frame(Some(vec![2]), Some(&legacy), &[]);
    for operation in targeted() {
        assert!(matches!(call(&owner, operation).unwrap(), Reply::Accepted { .. }));
        awakened.recv_timeout(Duration::from_secs(5)).unwrap();
        let message = admitted.try_recv().unwrap();
        let event = message.source.event(message.input, message.object_id, || Some(&legacy));
        assert!(matches!(event.kind, EventKind::Key | EventKind::Pointer));
        assert_eq!((event.target, event.object_id), (7, 0));
        crate::runtime::syscall::validate_input(&legacy, &event).unwrap();
    }

    handle.object_id.store(1, Ordering::Release);
    handle.update_tool_canvas_offsets([]);
    publisher.frame(Some(vec![3]), Some(&modern), &[]);
    assert!(call(&owner, Operation::pointer(7, "down", 24, 16, None).unwrap()).is_err());
    assert!(admitted.is_empty(), "window input needs a layout for the selected canvas");
    handle.update_tool_canvas_offsets([(7, [18., 24.])]);
    for operation in [
        Operation::key(Some(7), "up", true).unwrap(),
        Operation::key(None, "up", true).unwrap(),
        Operation::pointer(7, "down", 24, 16, None).unwrap(),
        Operation::key(None, "up", false).unwrap(),
    ] {
        let Operation::Input { kind, target, ref data } = operation else { unreachable!() };
        let expected = data.clone();
        assert!(matches!(call(&owner, operation).unwrap(), Reply::Accepted { .. }));
        awakened.recv_timeout(Duration::from_secs(5)).unwrap();
        let message = admitted.try_recv().unwrap();
        assert!(matches!(message.source, InputSource::Tool { .. }));
        let input = message.input;
        assert_eq!((input.kind as u32, input.target, input.data), (kind, target, expected));
    }
    // A sequence opens one exchange per step and encodes each key when it is
    // sent, so the guest sees the planned wait between the two timestamps.
    let mut sequence = app_control::sequence::Sequence::default();
    for (origin, pressed) in [(1, true), (3, false)] {
        let key = app_control::sequence::Input::Key { target: None, key: "space".into(), pressed };
        sequence.input(origin, key).unwrap();
        sequence.wait(Duration::from_millis(20)).unwrap();
    }
    let before = playbit_trace::clock_ns();
    sequence.execute("step", |operation| call(&owner, operation), |_, _| Ok(())).unwrap();
    awakened.recv_timeout(Duration::from_secs(5)).unwrap();
    let [down, up] = [true, false].map(|pressed| {
        use playbit_api::abi::input::Input as RawInput;
        let input = admitted.try_recv().unwrap().input;
        let (source, RawInput::Keyboard(key)) = RawInput::decode(input.kind, &input.data).unwrap()
        else {
            panic!("expected window keyboard input")
        };
        assert_eq!((key.key, key.pressed), (playbit_api::abi::input::Key::Space, pressed));
        source.timestamp_ns
    });
    // Both bounds are measured from one reading taken before the sequence began.
    assert!(down >= before && up >= before + 20_000_000, "the release is encoded after the wait");
    for kind in [EventKind::WindowKeyboard, EventKind::WindowPointer] {
        assert!(
            call(&owner, Operation::Input { kind: kind as u32, target: 7, data: vec![] }).is_err()
        );
    }
    assert!(admitted.is_empty());
    wrong.process = None;
    assert!(Exchange::connect(directory.path(), &wrong, Operation::Quit).is_err());
    assert!(lifecycle.is_empty());
    assert!(matches!(
        call(&owner, Operation::Input { kind: 3, target: 100, data: b"Accepted once".to_vec() })
            .unwrap(),
        Reply::Accepted { .. }
    ));
    awakened.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(admitted.try_recv().unwrap().input.data, b"Accepted once");
    // Discard the acknowledgment through a cloned stream. The exchange then
    // sees EOF after actual admission, even if the reply was already buffered;
    // it must not claim a pre-send failure or submit a replacement request.
    let lost = Exchange::connect(
        directory.path(),
        &owner,
        Operation::Input { kind: 3, target: 100, data: b"Lost acknowledgment".to_vec() },
    )
    .unwrap();
    let mut discarded = lost.cancellation_handle().unwrap();
    crate::engine::ipc::codec::read(&mut discarded, app_control::REPLY_LIMIT).unwrap();
    drop(discarded);
    let error = lost.receive().unwrap_err();
    assert!(
        !error.to_string().contains("no request was sent"),
        "Losing a reply after admission must not claim the request was unsent"
    );
    awakened.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(admitted.try_recv().unwrap().input.data, b"Lost acknowledgment");
    assert!(admitted.is_empty());
    let mut other = owner.clone();
    other.instance.id = Id::generate().unwrap();
    assert!(app_control::select(vec![owner.clone(), other.clone()], None).is_err());
    assert_eq!(app_control::select(vec![owner.clone(), other], Some(id)).unwrap().instance.id, id);
    let mut old_generation = owner.clone();
    old_generation.instance.owner_generation = 2;
    assert!(call(&old_generation, Operation::Show { presentation: 0 }).is_err());
    assert!(matches!(
        call(&owner, Operation::Show { presentation: 0 }).unwrap(),
        Reply::Accepted { .. }
    ));
    assert!(matches!(
        lifecycle.recv_blocking().unwrap(),
        Output::ShowRequested { owner_generation: 1, presentation: 0 }
    ));
    assert!(admitted.is_empty(), "Show is local UI admission, never guest input");
    assert!(matches!(call(&owner, Operation::Quit).unwrap(), Reply::Accepted { .. }));
    assert!(matches!(lifecycle.recv_blocking().unwrap(), Output::QuitRequested));
    assert!(call(&owner, Operation::Quit).is_err());
    assert!(call(&owner, Operation::Show { presentation: 0 }).is_err());
    assert!(lifecycle.is_empty(), "Show rejected after Quit admission");
    assert!(call(&owner, Operation::Input { kind: 2, target: 101, data: vec![] }).is_err());
    assert!(admitted.is_empty());
    // Reconstruction is explicit and gives tools a new generation; an old log
    // cursor can report reset without admitting an old input or another Quit.
    publisher.stopped(Some("Waiting for explicit reconstruction"));
    let Reply::Logs(failure) = call(&owner, Operation::Logs { after: Some(batch.cursor) }).unwrap()
    else {
        panic!()
    };
    assert_eq!(failure.lines[0].severity, app_control::LogSeverity::Error);
    assert!(failure.lines[0].timestamp_micros.is_some());
    let Reply::Logs(replayed) =
        call(&owner, Operation::Logs { after: Some(batch.cursor) }).unwrap()
    else {
        panic!()
    };
    assert_eq!(failure.lines, replayed.lines, "source metadata survives rereading");
    let paused = Exchange::connect(
        directory.path(),
        &owner,
        Operation::Logs { after: Some(failure.cursor) },
    )
    .unwrap();
    let paused_reader = std::thread::spawn(move || paused.receive());
    assert!(call(&owner, Operation::Frame).is_err());
    let prior_owner = owner.clone();
    owner.instance.owner_generation = 2;
    owner.instance.build = crate::identifier::encode(&[0xef; 32]);
    let readiness = Operation::WaitForBuild { build: owner.instance.build.clone() };
    let ready = Exchange::connect(directory.path(), &owner, readiness).unwrap();
    assert!(call(&owner, Operation::Show { presentation: 1 }).is_err());
    let mut probe = ready.cancellation_handle().unwrap();
    probe.set_nonblocking(true).unwrap();
    assert!(
        matches!(probe.read(&mut [0]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "the old generation must leave the read-only observation pending"
    );
    probe.set_nonblocking(false).unwrap();
    publisher.opened(2, owner.instance.build.clone(), handle);
    assert!(
        matches!(ready.receive().unwrap(), Reply::Accepted { instance, generation: 2 } if instance == id)
    );
    assert!(
        call(&prior_owner, Operation::WaitForBuild { build: prior_owner.instance.build.clone() })
            .is_err()
    );
    assert!(
        call(&owner, Operation::WaitForBuild { build: prior_owner.instance.build.clone() })
            .is_err()
    );
    assert!(lifecycle.is_empty(), "waiting for a build does not request Show");
    assert!(matches!(
        call(&owner, Operation::Show { presentation: 1 }).unwrap(),
        Reply::Accepted { .. }
    ));
    assert!(matches!(
        lifecycle.try_recv().unwrap(),
        Output::ShowRequested { owner_generation: 2, presentation: 1 }
    ));
    assert!(lifecycle.is_empty());
    publisher.frame(Some(vec![1, 2, 3]), None, &["Fresh owner".into()]);
    let Reply::Logs(resumed) = paused_reader.join().unwrap().unwrap() else { panic!() };
    assert!(resumed.reset && resumed.cursor.generation == 2);
    let Reply::Logs(batch) = call(&owner, Operation::Logs { after: Some(cursor) }).unwrap() else {
        panic!()
    };
    assert!(batch.reset);
    assert_eq!(batch.lines[0].message, "Fresh owner");
    let Reply::Logs(batch) = call(&prior_owner, Operation::Logs { after: Some(cursor) }).unwrap()
    else {
        panic!()
    };
    assert!(batch.reset && batch.cursor.generation == 2);
    assert!(
        call(
            &prior_owner,
            Operation::Input { kind: 3, target: 100, data: b"Retired input".to_vec() }
        )
        .is_err()
    );
    drop(server);
    let socket = app_control::socket_path(directory.path(), id).unwrap();
    assert!(!socket.exists());
    // A surviving verified process can lose its scoped endpoint. Both missing
    // and refused connections fail before a request, without another Quit.
    assert!(
        crate::engine::process_owner::Owner::recover(owner.process.as_ref().unwrap())
            .unwrap()
            .is_some()
    );
    for kind in [std::io::ErrorKind::NotFound, std::io::ErrorKind::ConnectionRefused] {
        if kind == std::io::ErrorKind::ConnectionRefused {
            drop(UnixListener::bind(&socket).unwrap());
            assert!(socket.exists());
        }
        let error = Exchange::connect(directory.path(), &owner, Operation::Quit).err().unwrap();
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), kind);
        assert!(error.to_string().contains("control endpoint is unavailable; no request was sent"));
        assert!(lifecycle.is_empty(), "Failed connect must not admit another Quit");
    }
    std::fs::remove_file(socket).unwrap();
}

#[test]
#[cfg(feature = "process")]
fn guest_startup_retries_transient_failure_and_cancels_without_a_window() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().to_owned();
    let paths = crate::paths::Paths::for_profile(&profile).unwrap();
    std::fs::create_dir_all(paths.launch_lock.parent().unwrap()).unwrap();
    let lock = std::fs::File::create(paths.launch_lock).unwrap();
    lock.try_lock().unwrap();
    let (wake, receive_wake) = mpsc::sync_channel(1);
    let (send, output) = async_channel::bounded(1);
    let stop = Arc::new(AtomicBool::new(false));
    let owner_stop = stop.clone();
    let owner_wake = wake.clone();
    let owner = std::thread::spawn(move || {
        initialize_guest_engine(
            &profile,
            &std::env::current_exe().unwrap(),
            &owner_wake,
            &receive_wake,
            &send,
            &owner_stop,
        )
    });
    let Output::Recovering { generation, active, .. } = receive(&output) else { panic!() };
    assert_eq!(generation, 0);
    assert!(active.load(Ordering::Acquire));
    stop.store(true, Ordering::Release);
    wake.try_send(()).unwrap();
    assert!(matches!(owner.join().unwrap(), Ok(GuestEngine::Canceled)));
    assert!(!active.load(Ordering::Acquire));
    assert!(output.is_empty(), "retry notices are emitted once per outage");
}

#[cfg(feature = "process")]
#[test]
fn guest_startup_quit_during_engine_probe_skips_instance_admission() {
    use crate::engine::{ipc, reply::Reply};

    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().to_owned();
    let paths = crate::paths::Paths::for_profile(&profile).unwrap();
    std::fs::create_dir_all(paths.launch_lock.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(profile.join(crate::paths::ENGINE_SOCKET)).unwrap();
    let mut worker =
        Worker::start_guest(profile, PathBuf::from("/nonexistent"), None, None, || {
            panic!("Quit during the engine probe must precede session resolution")
        })
        .unwrap();
    let (mut connection, _) = listener.accept().unwrap();
    ipc::read(&mut connection).unwrap();
    worker.request_stop();
    let reply = Reply::Protocol { protocol: ipc::LOCAL_PROTOCOL, version: crate::VERSION.into() };
    ipc::write(&mut connection, &ipc::codec::encode(&reply, 512).unwrap()).unwrap();
    assert!(matches!(receive(&worker.output()), Output::Closed(0)));
    worker.completion().recv_blocking().unwrap().unwrap();
    worker.shutdown();
}

#[cfg(feature = "connected-engine")]
#[test]
fn setup_reset_releases_store_and_reopens_an_independent_empty_profile() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let other = root.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("data"), b"keep").unwrap();
    let (done, receive) = std::sync::mpsc::sync_channel(1);
    // SAFETY: this fixture admits no callbacks or sessions.
    let mut worker = unsafe {
        Worker::start_with_setup(profile.clone(), move |owner, reset, _| {
            let old = owner.as_ref().unwrap().services.store.account().id;
            reset(owner, crate::ui::desktop::sign_in::flow::ProfileChange::Reset)?;
            let fresh = owner.as_ref().unwrap();
            assert!(!fresh.enrolled());
            assert_ne!(fresh.services.store.account().id, old);
            done.send(()).unwrap();
            Err("Fixture completed".into())
        })
        .unwrap()
    };
    receive.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    worker.shutdown();
    assert_eq!(std::fs::read(other.join("data")).unwrap(), b"keep");
}

#[cfg(feature = "connected-engine")]
#[test]
fn portable_replacement_opens_the_choice_and_resumes_confirmed_retry() {
    // A restored mismatch enters the same portable setup window. An interrupted
    // confirmed choice must finish through the reset adapter, not consume its
    // journal before the adapter validates which account is being replaced.
    let (directory, original, identity) = replacement_profile();
    let profile = directory.path().canonicalize().unwrap();
    let incoming = Id::from_bytes(identity.account_id().unwrap());
    let initializers = crate::package::VolumeInitializers::from_json(include_bytes!(
        "../../../../../guests/shared-note/playbit-volumes.json"
    ))
    .unwrap();
    let package = crate::package::Package::create(
        "test".into(),
        "Replacement fixture".into(),
        b"\0asm\x01\0\0\0".to_vec(),
        Default::default(),
        &initializers,
    )
    .unwrap();
    let path = directory.path().join("app.pbapp");
    std::fs::write(&path, package.to_bytes().unwrap()).unwrap();
    let portable = super::super::portable::Portable {
        path,
        expected: package.digest(),
        app: playbit_api::native_app(),
    };
    // SAFETY: setup is canceled before this descriptor can execute callbacks.
    let mut worker = unsafe {
        Worker::start_with_setup(profile.clone(), move |owner, reset, ui| {
            portable.prepare(owner, reset, ui)
        })
        .unwrap()
    };
    let Output::SignIn { enrolled, profile: account, .. } = receive(&worker.output()) else {
        panic!("retained data must reach the account decision")
    };
    assert!(!enrolled);
    assert!(account.replacement_required);
    worker.shutdown();
    let (done, result) = mpsc::sync_channel(1);
    // SAFETY: the fixture never admits guest callbacks or a session.
    let mut worker = unsafe {
        Worker::start_with_setup(profile.clone(), move |owner, reset, _| {
            assert_eq!(owner.as_ref().unwrap().services.store.account().id, original);
            let pending = profile.join("control/sign-out-pending");
            let seed = owner.as_ref().unwrap().services.store.account_seed().unwrap();
            let intent = serde_json::json!({"Replace": {"seed": seed, "identity": identity, "account_key": null}});
            std::fs::write(&pending, serde_json::to_vec(&intent).unwrap()).unwrap();
            let outcome = reset(owner, crate::ui::desktop::sign_in::flow::ProfileChange::Replace(true)).map(|()| {
                let fresh = owner.as_ref().unwrap();
                assert_eq!(fresh.services.store.account().id, incoming);
                assert!(fresh.services.store.volumes().unwrap().is_empty());
                assert!(!pending.exists());
            });
            done.send(outcome).unwrap();
            Err("Fixture completed".into())
        })
        .unwrap()
    };
    let outcome = result.recv_timeout(Duration::from_secs(10)).unwrap();
    worker.shutdown();
    outcome.unwrap();
}

#[cfg(feature = "connected-engine")]
fn replacement_profile() -> (tempfile::TempDir, Id, crate::network::ap::ClientIdentity) {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().canonicalize().unwrap();
    let store = crate::store::LocalStore::open(&profile).unwrap();
    store.create_volume("Retained data", true).unwrap();
    let original = store.account().id;
    let seed = store.account_seed().unwrap();
    let incoming = Id::from_bytes([42; 16]);
    let mut identity =
        crate::network::ap::ClientIdentity::from_seed("b@example.test", "", seed).unwrap();
    identity.auth_token = vec![1; 72];
    identity.auth_token[..16].copy_from_slice(incoming.as_bytes());
    identity.instance_id = Id::from_bytes([2; 16]).to_string().into_bytes();
    identity.ca_certificate = vec![1];
    identity.instance_certificate = vec![2];
    identity.save(&profile.join("instance.json")).unwrap();
    drop(store);
    (directory, original, identity)
}

#[cfg(feature = "connected-engine")]
#[test]
fn profile_change_reopen_failure_retries_only_the_committed_choice() {
    // Fail the adapter's reopen dependency after each decision commits. Retrying
    // the same decision opens it without replay; the opposite choice cannot mutate it.
    use crate::ui::desktop::sign_in::flow::ProfileChange;
    for change in
        [ProfileChange::Replace(false), ProfileChange::Replace(true), ProfileChange::SignOut]
    {
        let (directory, original, identity) = replacement_profile();
        let profile = directory.path();
        let incoming = Id::from_bytes(identity.account_id().unwrap());
        let (pending, seed) = {
            let store = crate::store::LocalStore::open(profile).unwrap();
            (store.pending_operations().unwrap(), store.account_seed().unwrap())
        };
        assert!(!pending.is_empty());
        std::fs::create_dir_all(profile.join("blobs")).unwrap();
        std::fs::write(profile.join("blobs/unsynced"), b"Local-only data").unwrap();
        let mut owner = Some(crate::engine::connected::Connected::open(profile, || {}).unwrap());
        let mut committed = None;
        let result = super::super::network::change_profile(
            profile,
            &mut owner,
            change,
            &mut committed,
            || Err("Reopen dependency unavailable".into()),
        );
        assert_eq!(result.unwrap_err(), change.failure_message(true));
        let diagnostics =
            std::fs::read_to_string(crate::paths::Paths::diagnostic_log(profile).unwrap()).unwrap();
        assert!(diagnostics.contains("reopen changed sign-in profile"));
        assert!(diagnostics.contains("Reopen dependency unavailable"));
        assert!(owner.is_none());
        assert_eq!(committed, Some(change));
        let opposite = ProfileChange::Replace(change != ProfileChange::Replace(true));
        let result = super::super::network::change_profile(
            profile,
            &mut owner,
            opposite,
            &mut committed,
            || panic!("opposite choice must not reopen"),
        );
        assert_eq!(result.unwrap_err(), change.failure_message(true));
        super::super::network::change_profile(profile, &mut owner, change, &mut committed, || {
            crate::engine::connected::Connected::open(profile, || {}).map_err(|e| e.to_string())
        })
        .unwrap();
        assert!(committed.is_none());
        let owner = owner.unwrap();
        let replace = change == ProfileChange::Replace(true);
        assert_eq!(owner.services.store.account().id, if replace { incoming } else { original });
        assert_eq!(owner.enrolled(), replace);
        assert_eq!(owner.services.store.volumes().unwrap().len(), usize::from(!replace));
        if !replace {
            assert_eq!(owner.services.store.pending_operations().unwrap(), pending);
            assert_eq!(owner.services.store.account_seed().unwrap(), seed);
            assert_eq!(std::fs::read(profile.join("blobs/unsynced")).unwrap(), b"Local-only data");
        }
    }
}

#[cfg(feature = "connected-engine")]
#[test]
fn profile_change_failure_keeps_diagnostics_and_does_not_claim_completion() {
    // Hold the real launch lock to fail before mutation. The UI gets actionable
    // local guidance, while the bounded diagnostic sink records the lock error.
    use crate::ui::desktop::sign_in::flow::ProfileChange;
    for change in [ProfileChange::SignOut, ProfileChange::Reset, ProfileChange::Replace(true)] {
        let (directory, original, _) = replacement_profile();
        let profile = directory.path();
        let path = crate::paths::Paths::for_profile(profile).unwrap().launch_lock;
        let lock = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap();
        lock.try_lock().unwrap();
        let mut owner = None;
        let mut committed = None;
        let error = super::super::network::change_profile(
            profile,
            &mut owner,
            change,
            &mut committed,
            || panic!("uncommitted change cannot reopen"),
        )
        .unwrap_err();
        assert_eq!(error, change.failure_message(false));
        assert!(error.contains("Quit and reopen Playbit"));
        assert!(committed.is_none());
        let diagnostics =
            std::fs::read_to_string(crate::paths::Paths::diagnostic_log(profile).unwrap()).unwrap();
        assert!(diagnostics.contains("change sign-in profile"));
        assert!(diagnostics.contains(&format!("change={change:?} error=")));
        let store = crate::store::LocalStore::open(profile).unwrap();
        assert_eq!(store.account().id, original);
        assert_eq!(store.volumes().unwrap().len(), 1);
    }
}

#[test]
#[cfg(feature = "process")]
fn owner_teardown_drains_data_through_a_late_context_stop_and_uncertain_reply() {
    // Exercise the exact owner barrier with real GuestHost lanes. The initial
    // failure is absent and File is idle; a later stale read must not let the
    // owner finish before its accepted mutation has a terminal outcome.
    use crate::engine::{
        ArchivedRequest, Request, guest_host::GuestHost, ipc, ipc::codec, reply::Reply,
        service_call::Outcome, service_events::StopReason, session_instance::Context,
    };
    use crate::runtime::{
        host::{DataCall, DataOperation, DataResult},
        syscall::{Host, HostError, HostResult},
    };
    use std::os::unix::net::UnixStream;

    fn request(listener: &UnixListener) -> (UnixStream, Request) {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "accepted Data fixture must progress");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let bytes = ipc::read(&mut stream).unwrap();
        let archived = codec::access::<ArchivedRequest>(&bytes).unwrap();
        let request =
            rkyv::api::low::deserialize::<Request, rkyv::rancor::Error>(archived).unwrap();
        (stream, request)
    }
    fn reply(mut stream: UnixStream, request: Request, result: HostResult<DataResult>) {
        let Request::Syscall { context, operation, mutation, call } = request else {
            panic!("accepted Data exchange")
        };
        let (status, result) = match result {
            Ok(result) => (0, Some(result)),
            Err(error) => (error as i32, None),
        };
        let bytes = codec::encode(
            &Reply::Syscall(Outcome {
                context,
                volume: Id::from_bytes(call.volume),
                operation,
                mutation,
                kind: call.operation.kind() as u32,
                revision: Some((
                    match context {
                        crate::engine::service_call::Context::SessionInstance(context) => {
                            context.incarnation
                        }
                        crate::engine::service_call::Context::Tool { incarnation, .. } => {
                            incarnation
                        }
                    },
                    1,
                )),
                status,
                result,
            }),
            codec::MAX_ARCHIVE,
        )
        .unwrap();
        ipc::write(&mut stream, &bytes).unwrap();
    }
    for uncertain in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        crate::paths::private_directory(directory.path(), "control").unwrap();
        let listener =
            UnixListener::bind(directory.path().join(crate::paths::ENGINE_SOCKET)).unwrap();
        let context = Context {
            instance: Id::from_bytes([1; 16]),
            handle: Id::from_bytes([2; 16]),
            incarnation: Id::from_bytes([3; 16]),
            owner_generation: 1,
        };
        let (wake, receive) = mpsc::sync_channel(1);
        let (mut host, inbox) = GuestHost::start(
            directory.path().into(),
            context,
            Arc::new(move || {
                let _ = wake.try_send(());
            }),
        )
        .unwrap();
        let (entered, started) = mpsc::sync_channel(1);
        let (mark, marking) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let server = std::thread::spawn(move || {
            let (mut events, event_request) = request(&listener);
            assert!(
                matches!(event_request, Request::InstanceEvents { context: actual } if actual == context)
            );
            let bytes = codec::encode(
                &Reply::InstanceEvents(crate::engine::service_events::Notice {
                    display_name: String::new(),
                    context,
                    sequence: 1,
                    revision: Some((context.incarnation, 1)),
                    data_revision: 1,
                    mount_revision: 0,
                    stop: None,
                    gap: false,
                    volumes: vec![crate::runtime::host::AvailableVolume {
                        backing: playbit_api::abi::data::VOLUME_PLAYBIT,
                        source_epoch: [0; 16],
                        id: [4; 16],
                        name: "Root".into(),
                        tags: vec!["root".into()],
                        rights: crate::runtime::host::VolumeRights::ALL,
                        is_root: true,
                        role: 0,
                    }],
                }),
                4096,
            )
            .unwrap();
            ipc::write(&mut events, &bytes).unwrap();
            let mut read = None;
            let mut edit = None;
            for _ in 0..2 {
                let exchange = request(&listener);
                let Request::Syscall { mutation, .. } = &exchange.1 else { panic!("Data request") };
                if *mutation == 0 {
                    read = Some(exchange);
                } else {
                    edit = Some(exchange);
                }
            }
            entered.send(()).unwrap();
            marking.recv_timeout(Duration::from_secs(5)).unwrap();
            let (stream, request) = read.unwrap();
            reply(stream, request, Err(HostError::StaleHandle));
            released.recv_timeout(Duration::from_secs(5)).unwrap();
            let (stream, request) = edit.unwrap();
            if uncertain {
                drop(stream);
            } else {
                reply(stream, request, Ok(DataResult::KvWritten));
            }
            (listener, events)
        });
        let first = host
            .begin_data(
                9,
                Arc::new(DataCall {
                    volume: [4; 16],
                    operation: DataOperation::ResolveEntry { name: "data".into() },
                }),
            )
            .unwrap();
        let second = host
            .begin_data(
                9,
                Arc::new(DataCall {
                    volume: [4; 16],
                    operation: DataOperation::KvPut {
                        entry_id: [5; 15],
                        key: b"key".to_vec(),
                        value: vec![1],
                    },
                }),
            )
            .unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(inbox.stop_reason(), None);
        assert_eq!(inbox.failure(), None);
        assert!(!inbox.files_executing());
        assert!(inbox.work_executing());
        host.release_data(first);
        host.release_data(second);
        drop(host);
        let (completed, completion) = mpsc::sync_channel(1);
        let draining = inbox.clone();
        let owner = std::thread::spawn(move || {
            completed.send(drain_guest_work(&draining, &receive)).unwrap();
        });
        mark.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while inbox.stop_reason() != Some(StopReason::ContextUnavailable) {
            assert!(Instant::now() < deadline, "late stale read must reach owner classification");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(inbox.work_executing());
        assert!(!inbox.files_executing());
        // A bounded observation deadline distinguishes an idle barrier from
        // an owner that has already returned through the File-only branch.
        let premature = completion.recv_timeout(Duration::from_millis(100)).ok();
        release.send(()).unwrap();
        if premature.is_none() {
            completion.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        }
        owner.join().unwrap();
        let (listener, _events) = server.join().unwrap();
        assert!(premature.is_none(), "owner completion must wait for accepted finite Data");
        assert!(!inbox.work_executing());
        assert_eq!(
            inbox.stop_reason(),
            if uncertain { None } else { Some(StopReason::ContextUnavailable) }
        );
        if uncertain {
            assert!(inbox.failure().unwrap().contains("Earlier changes may have been saved"));
        }
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }
}
