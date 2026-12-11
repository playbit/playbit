//! Process-wide offline mode for automation. Playbit starts without sign-in and
//! its engine never connects to AP. No account or profile data records it.
use super::Result;
use std::path::Path;

pub const ENV: &str = "PLAYBIT_OFFLINE_MODE";

/// Present while the profile's running engine is in offline mode. Only the
/// engine holding the profile's lifetime lease writes or removes it.
const RUNNING: &str = "control/offline-mode";

pub const ERROR: &str =
    "Playbit was started with PLAYBIT_OFFLINE_MODE=1. Relaunch without it to connect.";
pub const ISOLATED_ERROR: &str = "PLAYBIT_OFFLINE_MODE=1 requires an isolated PLAYBIT_PROFILE";
pub const MISMATCH_ERROR: &str = "Playbit's engine for this profile uses a different \
    PLAYBIT_OFFLINE_MODE. Use the same setting as the running app, or reopen the app.";

/// `1` enables offline mode; unset or `0` disables it.
pub fn from_environment() -> Result<bool> {
    parse(std::env::var_os(ENV).as_deref())
}

/// Return offline mode for an explicitly selected profile, before any profile
/// I/O. Offline mode never selects or changes an ordinary profile.
pub fn for_profile(explicit: Option<&Path>) -> Result<bool> {
    if !from_environment()? {
        return Ok(false);
    }
    let Some(profile) = explicit else { return Err(ISOLATED_ERROR.into()) };
    // A default profile's engine is a launchd service, which cannot inherit
    // this process's environment.
    #[cfg(all(target_os = "macos", feature = "connected-engine"))]
    for channel in [
        crate::release_channel::ReleaseChannel::Public,
        crate::release_channel::ReleaseChannel::Testing,
    ] {
        if super::profile::is_default_profile(profile, channel)? {
            return Err(ISOLATED_ERROR.into());
        }
    }
    #[cfg(not(all(target_os = "macos", feature = "connected-engine")))]
    let _ = profile;
    Ok(true)
}

/// Record the mode of the engine that is about to accept clients.
#[cfg(unix)]
pub fn record(profile: &Path, enabled: bool) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    crate::paths::private_directory(profile, "control")?;
    let marker = profile.join(RUNNING);
    if enabled {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(marker)?;
        return Ok(());
    }
    match std::fs::remove_file(marker) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Whether the running engine's mode is the one this process requests.
pub fn matches_running(profile: &Path) -> Result<bool> {
    let running = match std::fs::symlink_metadata(profile.join(RUNNING)) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    Ok(running == from_environment()?)
}

fn parse(value: Option<&std::ffi::OsStr>) -> Result<bool> {
    match value {
        None => Ok(false),
        Some(value) if value == "0" => Ok(false),
        Some(value) if value == "1" => Ok(true),
        Some(_) => Err("PLAYBIT_OFFLINE_MODE must be 0 or 1".into()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert parsed values.")]
mod tests {
    use super::*;

    #[test]
    fn only_zero_and_one_are_accepted() {
        assert!(!parse(None).unwrap());
        assert!(!parse(Some("0".as_ref())).unwrap());
        assert!(parse(Some("1".as_ref())).unwrap());
        for value in ["", "true", "yes", " 1"] {
            assert!(parse(Some(value.as_ref())).is_err(), "{value:?}");
        }
    }
}
