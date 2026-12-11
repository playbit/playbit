#![allow(clippy::unwrap_used, reason = "Tests assert successful fixture operations.")]
use super::*;

#[test]
fn install_and_reopen_preserves_the_requesting_gui_profile_and_mode() {
    use crate::engine::profile::Selection;
    use ReleaseChannel::{Public, Testing};
    let relative_file = Path::new("private Testing credentials.json");
    for (name, channel, explicit, credentials) in [
        (".playbit", Public, false, None),
        (".playbit-testing", Testing, false, None),
        (".playbit-testing", Public, false, None),
        (".playbit-testing", Public, true, None),
        ("my profile", Testing, true, None),
        ("namespaced profile", Testing, true, Some(relative_file)),
    ] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let profile = home.join(name);
        let legacy = name == ".playbit-testing" && channel == Public;
        if legacy {
            installation::private_directory(&profile).unwrap();
            fs::write(profile.join(crate::paths::PROFILE_DB), b"retained Public data").unwrap();
        }
        let selected = Selection::open(
            &home,
            explicit.then_some(profile.as_path()),
            (!legacy).then_some(channel),
        )
        .unwrap();
        let mut worker = Command::new("installer");
        let request = selected.configure_update_handoff(&mut worker, credentials).unwrap();
        assert!(
            worker.get_envs().any(|(key, value)| key == "HOME" && value == Some(home.as_os_str()))
        );
        assert!(
            worker
                .get_envs()
                .any(|(k, v)| k == "PLAYBIT_PROFILE" && v == Some(profile.as_os_str()))
        );

        let app = home.join("Playbit Testing.app");
        let installation = Installation { app: app.clone(), state: home.join("updater") };
        assert_eq!(reserve_reopen(&installation, &request, || Ok(())).unwrap(), Handoff::Accepted);
        // Another profile's waiter consumes this client's request exactly once.
        let mut state = InstallState::Pending;
        let bytes = cutover(&installation, &mut state).unwrap().unwrap();
        let saved = serde_json::from_slice(&bytes).unwrap();
        let command = reopen_command(&app, Some(&saved)).unwrap();
        // Even a waiter with the opposite setting must launch this GUI with
        // the requester's file reference (or explicitly clear its own).
        let file = credentials.map(|path| std::env::current_dir().unwrap().join(path));
        assert!(command.get_envs().any(|(key, value)| {
            key == CREDENTIALS_ENV && value == file.as_deref().map(Path::as_os_str)
        }));
        assert!(cutover(&installation, &mut state).unwrap().is_none());
        assert_launch_settings_removed(&command);
        let mut args = command.get_args();
        assert_eq!(args.next().unwrap(), "-n");
        assert_eq!(args.next().unwrap(), "--env");
        assert_eq!(args.next().unwrap(), format!("HOME={}", home.display()).as_str());
        assert_eq!(args.next().unwrap(), "--env");
        assert_eq!(args.next().unwrap(), format!("PLAYBIT_CHANNEL={}", channel.name()).as_str());
        if explicit {
            assert_eq!(args.next().unwrap(), "--env");
            assert_eq!(
                args.next().unwrap(),
                format!("PLAYBIT_PROFILE={}", profile.display()).as_str()
            );
            assert_eq!(args.next().unwrap(), app.as_os_str());
        } else {
            assert!(command.get_envs().any(|(k, v)| k == "PLAYBIT_PROFILE" && v.is_none()));
            assert_eq!(args.next().unwrap(), app.as_os_str());
            assert_eq!(args.next().unwrap(), "--args");
            assert_eq!(args.next().unwrap(), REOPEN_DEFAULT_PROFILE);
            assert_eq!(args.next().unwrap(), profile.as_os_str());
        }
        assert!(args.next().is_none());
    }
}

/// The reopened version must not sign in or set up again from the
/// launch sign-in settings of the client that requested the update.
fn assert_launch_settings_removed(command: &Command) {
    for name in crate::ui::desktop::sign_in::automation::ENVIRONMENT {
        assert!(command.get_envs().any(|(key, value)| key == name && value.is_none()), "{name}");
    }
}

#[test]
fn released_empty_reopen_flag_keeps_its_launch_services_behavior() {
    let app = Path::new("/Applications/Playbit.app");
    let command = reopen_command(app, None).unwrap();
    assert!(command.get_args().eq([app.as_os_str()]));
    assert_launch_settings_removed(&command);
    assert!(reopen(app, b"{}").is_err());
}

#[test]
fn concurrent_reopen_requests_reserve_one_selection_and_allow_identical_retries() {
    use std::sync::Barrier;
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let installation = Installation { app: root.join("Playbit.app"), state: root.join("update") };
    let requests = ["home A", "home B"].map(|name| {
        let home = root.join(name);
        UpdateReopen {
            path: home.join(".playbit"),
            home,
            channel: ReleaseChannel::Public,
            explicit: false,
            testing_credentials_file: None,
        }
    });
    assert!(
        reserve_reopen(&installation, &requests[0], || Err("waiter failed before READY".into()))
            .is_err()
    );
    assert!(!installation.state.join("reopen").exists());
    let barrier = Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let (barrier, installation) = (&barrier, &installation);
        requests
            .each_ref()
            .map(|request| {
                scope.spawn(move || {
                    barrier.wait();
                    let mut spawned = false;
                    let outcome = reserve_reopen(installation, request, || {
                        spawned = true;
                        Ok(())
                    })
                    .unwrap();
                    assert_eq!(spawned, outcome == Handoff::Accepted);
                    outcome
                })
            })
            .map(|thread| thread.join().unwrap())
    });
    assert_ne!(results[0], results[1]);
    for (request, result) in requests.iter().zip(results) {
        let mut spawned = false;
        let outcome = reserve_reopen(&installation, request, || {
            spawned = true;
            Ok(())
        })
        .unwrap();
        assert_eq!(spawned, result == Handoff::Accepted);
        assert_eq!(outcome, result);
    }
    let original = installation::read(&installation.state.join("reopen"), MAX_REOPEN).unwrap();
    let mut conflicting: UpdateReopen = serde_json::from_slice(&original).unwrap();
    conflicting.explicit = true;
    assert_eq!(
        reserve_reopen(&installation, &conflicting, || unreachable!("conflicting waiter spawned"))
            .unwrap(),
        Handoff::ReopenReserved
    );
    assert_eq!(
        installation::read(&installation.state.join("reopen"), MAX_REOPEN).unwrap(),
        original
    );
    installation.write("reopen", b"").unwrap();
    assert_eq!(
        reserve_reopen(&installation, &requests[0], || unreachable!(
            "legacy reservation spawned a waiter"
        ))
        .unwrap(),
        Handoff::ReopenReserved
    );
    assert!(installation::read(&installation.state.join("reopen"), MAX_REOPEN).unwrap().is_empty());
}

#[test]
fn installed_update_reports_the_failed_wrapper_or_reopen_operation() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let home = root.path().canonicalize().unwrap();
    let installation = Installation { app: home.join("Playbit.app"), state: home.join("updater") };
    fs::create_dir_all(installation.app.join("Contents")).unwrap();
    fs::write(installation.app.join("Contents/Info.plist"), b"<plist version=\"1.0\"><dict><key>PlaybitVersion</key><string>1.0.0</string><key>PlaybitReleaseSequence</key><string>2</string></dict></plist>").unwrap();
    installation.open().unwrap();
    let journal = Journal {
        channel: ReleaseChannel::Public,
        from: ReleaseIdentity { app_version: "1.0.0".into(), sequence: 1 },
        to: installation.release().unwrap(),
        phase: Phase::Installed,
        adjacent: None,
    };
    journal.write(&installation).unwrap();
    let request = UpdateReopen {
        path: home.join("moved account"),
        home: home.clone(),
        channel: ReleaseChannel::Public,
        explicit: true,
        testing_credentials_file: None,
    };
    assert_eq!(reserve_reopen(&installation, &request, || Ok(())).unwrap(), Handoff::Accepted);
    let message = finish(&installation).unwrap_err().to_string();
    assert!(message.starts_with("The update was installed"));
    assert!(message.contains(request.path.to_str().unwrap()));
    assert_eq!(fs::read_to_string(installation.state.join("error.txt")).unwrap(), message);
    assert_eq!(
        Journal::read(&installation, ReleaseChannel::Public).unwrap().as_ref(),
        Some(&journal)
    );
    assert!(!installation.state.join("reopen").exists());
    fs::remove_file(installation.state.join("journal.json")).unwrap();
    assert_eq!(reserve_reopen(&installation, &request, || Ok(())).unwrap(), Handoff::Accepted);
    assert!(finish(&installation).unwrap_err().to_string().starts_with("Playbit couldn’t reopen"));

    // A wrapper subprocess can fail after the update has installed, even
    // when no GUI requested a reopen.
    journal.write(&installation).unwrap();
    let profile = home.join("wrapper profile");
    installation::private_directory(&profile).unwrap();
    installation.register_profile(&profile).unwrap();
    let bin = installation.app.join("Contents/MacOS");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink("/usr/bin/false", bin.join("Playbit")).unwrap();
    let message = finish(&installation).unwrap_err().to_string();
    assert!(message.starts_with("The update was installed."));
    assert!(message.contains(profile.to_str().unwrap()));
    assert!(message.contains("Reopen Playbit to refresh them"));
    assert!(message.contains("exit status"));
    assert_eq!(fs::read_to_string(installation.state.join("error.txt")).unwrap(), message);
    assert_eq!(Journal::read(&installation, ReleaseChannel::Public).unwrap(), Some(journal));
}

fn sign(app: &Path, sequence: u64) {
    let identity = std::env::var_os("PLAYBIT_TEST_SIGN_IDENTITY").expect("test signing identity");
    fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    fs::create_dir_all(app.join("Contents/Resources")).unwrap();
    fs::copy("/bin/echo", app.join("Contents/MacOS/Playbit")).unwrap();
    fs::write(app.join("Contents/Resources/data"), b"retained resource").unwrap();
    fs::write(
        app.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>\
             CFBundleIdentifier</key><string>playbit.engine</string><key>\
             CFBundleExecutable</key><string>Playbit</string><key>\
             CFBundlePackageType</key><string>APPL</string><key>PlaybitVersion</key>\
             <string>1.0.0</string><key>PlaybitReleaseSequence</key><string>\
             {sequence}</string><key>LSMinimumSystemVersion</key><string>15.0</string>\
             </dict></plist>"
        ),
    )
    .unwrap();
    assert!(
        Command::new("/usr/bin/codesign")
            .args(["--force", "--timestamp=none", "--sign"])
            .arg(identity)
            .arg(app)
            .output()
            .unwrap()
            .status
            .success()
    );
}

fn exchange_case(parent: &Path, interruption: u8) {
    let root = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir_in(parent).unwrap();
    let installation = Installation {
        app: destination.path().join("Playbit.app"),
        state: root.path().join("state"),
    };
    sign(&installation.app, 1);
    installation.open().unwrap();
    let staged = installation.state.join("staged.app");
    sign(&staged, 2);
    let to = ReleaseIdentity { app_version: "1.0.0".into(), sequence: 2 };
    arm(&installation, &to, ReleaseChannel::Testing).unwrap();
    let mut journal = Journal::read(&installation, ReleaseChannel::Testing).unwrap().unwrap();
    let candidate = prepare_exchange(&installation, &mut journal).unwrap();
    let cross = fs::metadata(&installation.state).unwrap().dev()
        != fs::metadata(destination.path()).unwrap().dev();
    assert_eq!(journal.adjacent.is_some(), cross);
    let temporary = journal.staging_directory(&installation).unwrap();
    if cross {
        // A crash in the first copy keeps the installed original authoritative.
        fs::remove_file(candidate.join("Contents/Info.plist")).unwrap();
        recover(&installation, &mut journal).unwrap();
        assert_eq!(installation.release().unwrap().sequence, 1);
        prepare_exchange(&installation, &mut journal).unwrap();
    }
    journal.phase = Phase::Swapping;
    journal.write(&installation).unwrap();
    recover(&installation, &mut journal).unwrap();
    assert_eq!(installation.release().unwrap().sequence, 1);
    swap(&installation.app, &candidate).unwrap();
    simulate_retention_interruption(&installation, &candidate, &mut journal, interruption);
    recover(&installation, &mut journal).unwrap();
    assert_eq!(journal.phase, Phase::Installed);
    assert!(journal.adjacent.is_none());
    assert_eq!(installation.release().unwrap(), to);
    package::verify(&installation.state.join("previous.app"), &journal.from).unwrap();
    if cross {
        assert!(!temporary.exists());
        assert!(!staged.exists());
    }
    recover(&installation, &mut journal).unwrap();
}

fn simulate_retention_interruption(
    installation: &Installation,
    source: &Path,
    journal: &mut Journal,
    interruption: u8,
) {
    let previous = installation.state.join("previous.app");
    match interruption {
        0 => (),
        1 => {
            let incoming = previous.with_extension("incoming");
            installation::private_directory(&incoming).unwrap();
            fs::write(incoming.join("partial"), b"partial copy").unwrap();
        }
        2 | 3 => {
            retain_previous(source, &previous, &journal.from).unwrap();
            if interruption == 3 {
                journal.phase = Phase::Installed;
                journal.write(installation).unwrap();
            }
        }
        _ => unreachable!(),
    }
}

#[test]
#[ignore = "requires PLAYBIT_TEST_SIGN_IDENTITY"]
fn signed_profile_exchange_recovers_after_swap() {
    exchange_case(&std::env::temp_dir(), 0);
}

#[test]
#[ignore = "requires PLAYBIT_TEST_SIGN_IDENTITY and PLAYBIT_TEST_UPDATE_VOLUME"]
fn signed_cross_filesystem_exchange_recovers_each_copy_and_cleanup_boundary() {
    let volume = std::env::var_os("PLAYBIT_TEST_UPDATE_VOLUME").expect("test update volume");
    assert_ne!(
        fs::metadata(&volume).unwrap().dev(),
        fs::metadata(std::env::temp_dir()).unwrap().dev()
    );
    for interruption in 0..=3 {
        exchange_case(Path::new(&volume), interruption);
    }
}
