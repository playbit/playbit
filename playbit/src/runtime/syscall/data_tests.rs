//! Direct operation calls exercise the same checks without constructing a VM.
#![allow(clippy::unwrap_used, reason = "Tests assert successful fixture operations.")]
use super::*;
use std::sync::{Arc, Mutex};

const ROOT: Id = [1; 16];

#[derive(Default)]
struct Calls {
    mutations: usize,
    polls: usize,
}
struct RecordingHost(Arc<Mutex<Calls>>);
impl Host for RecordingHost {
    fn supported_operations(&self) -> &[Opcode] {
        &[Opcode::FileSelectBegin, Opcode::FileSelectPoll]
    }
    fn begin_file_selection(&mut self, _: u64) -> HostResult<u64> {
        self.0.lock().unwrap().mutations += 1;
        Ok(2)
    }
    fn poll_file_selection(&mut self, _: u64) -> HostResult<Option<FileSelection>> {
        self.0.lock().unwrap().polls += 1;
        Ok(Some(FileSelection { address: EntryAddress { volume_id: ROOT, entry_id: [5; 15] } }))
    }
}

fn fixture() -> (State, VolumeHandle, Arc<Mutex<Calls>>) {
    let calls = Arc::new(Mutex::new(Calls::default()));
    let state = State::new(
        GuestContext {
            app_name: "Test app".into(),
            app_build: None,
            identity: Identity {
                display_name: String::new(),
                account_id: [9; 16],
                is_service: false,
                device_id: [8; 16],
                instance_id: [7; 16],
                session_id: None,
            },
            volumes: vec![AvailableVolume {
                backing: playbit_api::abi::data::VOLUME_PLAYBIT,
                source_epoch: [0; 16],
                id: ROOT,
                name: "Root".into(),
                tags: vec![],
                rights: VolumeRights::ALL,
                is_root: true,
                role: 0,
            }],
            startup_arguments: BTreeMap::new(),
            trace_catalog: None,
            required_capabilities: BTreeSet::new(),
            participants: vec![],
        },
        Box::new(RecordingHost(calls.clone())),
    )
    .unwrap();
    let handle = state.volume_handle(state.context.volumes[0].id).unwrap();
    (state, handle, calls)
}
#[test]
fn typed_file_selection_consumes_once() {
    let (mut state, handle, calls) = fixture();
    let operation = file_ops::select_begin(&mut state).unwrap();
    assert_eq!(calls.lock().unwrap().polls, 0);
    let file = file_ops::select_poll(&mut state, operation).unwrap().unwrap();
    assert_eq!(file.volume, handle);
    assert_eq!(file_ops::select_poll(&mut state, operation), Err(HostError::StaleHandle));
}

#[test]
fn typed_metadata_and_event_reads_borrow_without_consuming_state() {
    let (mut state, handle, _) = fixture();
    assert!(environment::capabilities(&state).unwrap().iter().any(|name| name == "event.poll"));
    assert_eq!(environment::identity(&state).unwrap().0, u64::from(state.generation));
    assert!(environment::presence(&state).unwrap().is_empty());
    assert!(environment::startup_arguments(&state).unwrap().is_empty());
    let (root, volume) = environment::available_volumes(&state).unwrap().next().unwrap();
    assert_eq!(root, handle);
    assert_eq!(volume.id, ROOT);
    assert_eq!(events::peek_event(&state).unwrap().kind, EventKind::Started);
    assert_eq!(state.events.len(), 1);
    assert_eq!(events::take_event(&mut state).unwrap().kind, EventKind::Started);
    assert_eq!(events::take_event(&mut state), Err(HostError::WouldBlock));
    assert_eq!(state.queued_bytes, 0);
}

#[test]
fn named_presentation_features_participate_in_admission_and_discovery() {
    // A feature name is independent of opcodes; required unknown features fail
    // before instance creation, while discovery includes admitted feature names.
    use playbit_api::ui::{
        CANVAS_CLEAR_FEATURE, CANVAS_PIXELS_FEATURE, CANVAS_VIEWPORT_FEATURE,
        CANVAS_WINDOW_FEATURE, CanvasExtent, CanvasOptions, Color, WINDOW_SIZE_CONSTRAINTS_FEATURE,
        WINDOW_STYLE_FEATURE, WindowSizeConstraints, WindowStyle,
    };
    struct Features(&'static [&'static str]);
    impl Host for Features {
        fn supported_operations(&self) -> &[Opcode] {
            &[]
        }
        fn supported_features(&self) -> &[&str] {
            self.0
        }
    }
    let (baseline, _, _) = fixture();
    let mut context = baseline.context.clone();
    let features = &[
        CANVAS_CLEAR_FEATURE,
        CANVAS_PIXELS_FEATURE,
        CANVAS_VIEWPORT_FEATURE,
        CANVAS_WINDOW_FEATURE,
        WINDOW_STYLE_FEATURE,
        WINDOW_SIZE_CONSTRAINTS_FEATURE,
    ];
    context.required_capabilities.extend(features.iter().copied().map(str::to_owned));
    let mut admitted = State::new(context.clone(), Box::new(Features(features))).unwrap();
    let names = environment::capabilities(&admitted).unwrap();
    assert!(features.iter().all(|feature| names.iter().any(|name| name == feature)));
    let mut view_state = playbit_api::context::ContextState::default();
    let mut view = view_state.view();
    view.canvas_with_options(
        0,
        240,
        160,
        CanvasOptions { extent: CanvasExtent::Viewport, ..Default::default() },
        &[],
    );
    let scene = view.finish();
    assert_eq!(control::view_submit(&mut admitted, &scene), Ok(()));

    // The refusal names a feature this host lacks, not one it has.
    let refused = State::new(context.clone(), Box::new(Features(&[CANVAS_PIXELS_FEATURE])))
        .err()
        .unwrap()
        .to_string();
    assert!(
        features
            .iter()
            .any(|name| *name != CANVAS_PIXELS_FEATURE && refused.contains(&format!("`{name}`"))),
        "{refused}"
    );
    assert!(!refused.contains(&format!("`{CANVAS_PIXELS_FEATURE}`")), "{refused}");
    let pixels_only = Features(&[CANVAS_PIXELS_FEATURE]);
    let mut ordinary = State::new(baseline.context.clone(), Box::new(pixels_only)).unwrap();
    assert_eq!(control::view_submit(&mut ordinary, &scene), Err(HostError::Unsupported));

    // Each feature is checked even when it was omitted from the manifest.
    let mut view = view_state.view();
    view.column_start();
    view.column_end();
    let previous = view.finish();
    let mut view = view_state.view();
    view.window_style(WindowStyle::STANDARD);
    view.window_size_constraints(WindowSizeConstraints { min_width: 240.5, ..Default::default() });
    view.canvas_with_options(
        0,
        240,
        160,
        CanvasOptions {
            extent: CanvasExtent::Window,
            clear_color: Some(Color(0)),
            ..Default::default()
        },
        &[],
    );
    let styled = view.finish();
    assert_eq!(control::view_submit(&mut admitted, &styled), Ok(()));
    for supported in [
        &[CANVAS_WINDOW_FEATURE, CANVAS_CLEAR_FEATURE, WINDOW_SIZE_CONSTRAINTS_FEATURE][..],
        &[WINDOW_STYLE_FEATURE, CANVAS_CLEAR_FEATURE, WINDOW_SIZE_CONSTRAINTS_FEATURE],
        &[WINDOW_STYLE_FEATURE, CANVAS_WINDOW_FEATURE, WINDOW_SIZE_CONSTRAINTS_FEATURE],
        &[WINDOW_STYLE_FEATURE, CANVAS_WINDOW_FEATURE, CANVAS_CLEAR_FEATURE],
    ] {
        let mut partial =
            State::new(baseline.context.clone(), Box::new(Features(supported))).unwrap();
        assert_eq!(control::view_submit(&mut partial, &previous), Ok(()));
        assert_eq!(control::view_submit(&mut partial, &styled), Err(HostError::Unsupported));
        assert_eq!(partial.view_bytes.as_deref(), Some(previous.as_slice()));
    }
}

#[path = "limit_tests.rs"]
mod limits;
