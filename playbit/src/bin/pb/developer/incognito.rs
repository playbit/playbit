//! The open socket owns the run from snapshot preparation through the last guest turn.
use super::*;
use playbit::engine::{incognito::Selection, ipc};
use std::{os::unix::net::UnixStream, time::Duration};

fn notice(stream: &mut UnixStream) -> Result<Reply> {
    ipc::Response::new(ipc::codec::read(stream, playbit::engine::incognito::FRAME_BYTES)?)?
        .into_owned()
}

fn running(stream: &mut UnixStream) -> Result<bool> {
    match notice(stream)? {
        Reply::IncognitoProgress { message } => {
            playbit::diagnostic!("{message}");
            Ok(true)
        }
        Reply::IncognitoEnded => Ok(false),
        _ => Err("Unexpected incognito run event".into()),
    }
}

fn wait_for_claim(stream: &mut UnixStream) -> Result<()> {
    loop {
        match notice(stream)? {
            Reply::IncognitoProgress { message } => playbit::diagnostic!("{message}"),
            Reply::IncognitoClaimed => return Ok(()),
            Reply::IncognitoEnded => {
                return Err("Incognito app ended before its GUI claimed the launch".into());
            }
            _ => return Err("Unexpected incognito launch reply".into()),
        }
    }
}

fn start(profile: &Path, request: Request, options: &Options) -> Result<UnixStream> {
    let selector = match request {
        Request::CreateSession { bundle, .. } => Selection::Bundle(bundle),
        Request::CreateBuildSession { build, .. } => Selection::Build(build),
        Request::CreateAppSession { app, .. } => Selection::App(app),
        _ => return Err("Expected a new incognito run selection".into()),
    };
    let request = Request::StartIncognito {
        selector: Box::new(selector),
        root: options.root,
        user: options.user,
        grants: options.mounts.clone(),
    };
    let mut stream = UnixStream::connect(profile.join(playbit::paths::ENGINE_SOCKET))?;
    ipc::verify_peer(&stream)?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    ipc::write(&mut stream, &ipc::codec::encode(&request, 16 * 1024)?)?;
    Ok(stream)
}

pub(super) fn run(
    profile: &Path,
    directory: &Path,
    options: &Options,
    request: Request,
    watcher: Option<crate::watch::SourceWatch>,
    (started, compiler_us, watch_setup_us): (Instant, u128, u128),
    call: &impl Fn(Request) -> Result<Reply>,
) -> Result<()> {
    let prepare = Instant::now();
    // The injected transport starts the matching engine on its first call.
    // A prebuilt bundle can reach this point without asking it to sign anything.
    let Reply::InstanceStatus { .. } = call(Request::InstanceInspect { request: None })? else {
        return Err("Unexpected engine incarnation reply".into());
    };
    let mut owner = start(profile, request, options)?;
    let (session, instance, incarnation, path) = loop {
        match notice(&mut owner)? {
            Reply::IncognitoProgress { message } => playbit::diagnostic!("{message}"),
            Reply::IncognitoReady { session, instance, incarnation, path } => {
                break (session, instance, incarnation, path);
            }
            _ => return Err("Unexpected incognito preparation reply".into()),
        }
    };
    let preparation_us = prepare.elapsed().as_micros();
    let launch = Instant::now();
    playbit::desktop::guest_app::launch_incognito(
        profile,
        &path,
        &session,
        &instance,
        incarnation,
        options.gas_limit,
    )?;
    wait_for_claim(&mut owner)?;
    let launch_us = launch.elapsed().as_micros();
    if options.trace {
        crate::trace::start(&path, instance.id)?;
    }
    println!(
        "{}",
        json!({
            "instance":instance.id, "build_id":session.resolved_build_id, "incognito":true,
            "timing_us":{"total":started.elapsed().as_micros(),"compiler":compiler_us,
                "watch_setup":watch_setup_us,"preparation":preparation_us,"launch":launch_us}
        })
    );
    std::io::stdout().flush()?;
    playbit::diagnostic!("Running incognito. Ctrl-C stops the app and discards its changes.");
    if let Some(mut watcher) = watcher {
        let gui = crate::control::wait_owner(&session.id, instance.id, call)?;
        let _logs = crate::logs::Follow::start(profile, &gui)?;
        watcher.watch_owner(&owner)?;
        return watch_updates(
            directory,
            options,
            UpdateTarget::Incognito(instance.id),
            session.resolved_build_id,
            &mut watcher,
            call,
            || running(&mut owner),
        );
    }
    while running(&mut owner)? {}
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert fixture IPC frames.")]
mod tests {
    use super::*;

    #[test]
    fn owner_stream_reports_progress_and_distinguishes_exit_from_transport_loss() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        let report = Reply::IncognitoProgress { message: "Prepared World".into() };
        ipc::write(&mut sender, &ipc::codec::encode(&report, 4096).unwrap()).unwrap();
        ipc::write(&mut sender, &ipc::codec::encode(&Reply::IncognitoClaimed, 4096).unwrap())
            .unwrap();
        ipc::write(&mut sender, &ipc::codec::encode(&Reply::IncognitoEnded, 4096).unwrap())
            .unwrap();
        ipc::write(&mut sender, &ipc::codec::encode(&Reply::IncognitoEnded, 4096).unwrap())
            .unwrap();
        drop(sender);
        wait_for_claim(&mut receiver).unwrap();
        assert!(!running(&mut receiver).unwrap());
        assert!(wait_for_claim(&mut receiver).is_err());
        assert!(running(&mut receiver).is_err());
    }
}
