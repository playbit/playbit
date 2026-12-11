//! One detached installer. The journal describes bundle replacement, never data rollback.
use super::{copy, package};
use crate::engine::{
    Result,
    installation::{self, Installation, ReleaseIdentity},
    launch_agent::{ServiceAction, control},
    profile::{REOPEN_DEFAULT_PROFILE, UpdateReopen, configure_update_handoff},
    testing_profile::CREDENTIALS_ENV,
};
use crate::release_channel::ReleaseChannel;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;

// Each of the three paths can expand from 4096 bytes to six times that in JSON.
const MAX_REOPEN: u64 = 80 * 1024;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    pub channel: ReleaseChannel,
    pub from: ReleaseIdentity,
    pub to: ReleaseIdentity,
    pub phase: Phase,
    /// A recorded random name authorizes only this transaction's temporary
    /// sibling directory. Absence uses profile staging directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjacent: Option<String>,
}
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Phase {
    Ready,
    Swapping,
    Installed,
}
impl Journal {
    pub fn read(installation: &Installation, channel: ReleaseChannel) -> Result<Option<Self>> {
        let path = installation.state.join("journal.json");
        let bytes = match installation::read(&path, 1024) {
            Ok(bytes) => bytes,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let journal: Self = serde_json::from_slice(&bytes)?;
        if let Some(nonce) = &journal.adjacent {
            let _: [u8; 16] = crate::identifier::decode(nonce)
                .map_err(|_| "Invalid temporary update directory identity")?;
        }
        journal.from.validate()?;
        journal.to.validate()?;
        if (journal.channel != channel && journal.phase != Phase::Installed)
            || !package::newer(&journal.to, &journal.from)?
        {
            return Err("Invalid update journal".into());
        }
        Ok(Some(journal))
    }
    pub fn write(&self, installation: &Installation) -> Result<()> {
        installation.write("journal.json", &serde_json::to_vec(self)?)
    }

    fn staging_directory(&self, installation: &Installation) -> Result<PathBuf> {
        let Some(nonce) = &self.adjacent else {
            return Ok(installation.state.clone());
        };
        let name = installation.app.file_name().ok_or("Missing installation name")?;
        let parent = installation.app.parent().ok_or("Missing installation parent")?;
        Ok(parent.join(format!(".{}.install-{nonce}", name.to_string_lossy())))
    }
}

pub fn arm(
    installation: &Installation,
    release: &ReleaseIdentity,
    channel: ReleaseChannel,
) -> Result<()> {
    let from = installation.release()?;
    if !package::newer(release, &from)? {
        return Err(
            "The prepared update is the same version as this installation or an earlier one."
                .into(),
        );
    }
    Journal { channel, from, to: release.clone(), phase: Phase::Ready, adjacent: None }
        .write(installation)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Handoff {
    Accepted,
    ReopenReserved,
}

/// Parent keeps its client lease until this child has acknowledged ownership.
/// A duplicate child acknowledges the existing waiter and exits.
pub(super) fn handoff(installation: &Installation, reopen: bool) -> Result<Handoff> {
    let mut command = Command::new(installation.app.join("Contents/MacOS/Playbit"));
    command
        .arg("--apply-update")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let credentials = if reopen { std::env::var_os(CREDENTIALS_ENV) } else { None };
    let selection = configure_update_handoff(&mut command, credentials.as_deref().map(Path::new))?;
    if reopen {
        return reserve_reopen(installation, &selection, || start_waiter(command));
    }
    start_waiter(command)?;
    Ok(Handoff::Accepted)
}

fn start_waiter(mut command: Command) -> Result<()> {
    let mut child = command.spawn()?;
    let mut ready = child.stdout.take().ok_or("Updater readiness pipe is missing")?;
    wait_readable(&ready, Duration::from_secs(5))?;
    let mut message = [0; 5];
    ready.read_exact(&mut message)?;
    if message != *b"READY" {
        return Err("The updater couldn’t accept this installation.".into());
    }
    Ok(())
}

fn reserve_reopen(
    installation: &Installation,
    selection: &UpdateReopen,
    start_waiter: impl FnOnce() -> Result<()>,
) -> Result<Handoff> {
    let _operation = installation.operation()?;
    let new_request = match installation::read(&installation.state.join("reopen"), MAX_REOPEN) {
        Ok(bytes) => {
            // An older client reserved reopening without recording its selection.
            if bytes.is_empty() || serde_json::from_slice::<UpdateReopen>(&bytes)? != *selection {
                return Ok(Handoff::ReopenReserved);
            }
            false
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            true
        }
        Err(error) => return Err(error),
    };
    // READY precedes the waiter's acquisition of client and operation leases.
    // A retry also needs a live waiter, even when its reservation already exists.
    start_waiter()?;
    if new_request {
        installation.write("reopen", &serde_json::to_vec(selection)?)?;
    }
    Ok(Handoff::Accepted)
}

pub fn requested() -> bool {
    std::env::args_os().nth(1).is_some_and(|arg| arg == "--apply-update")
}

/// After readiness the installer owns user feedback; earlier failures belong to
/// the waiting GUI, which must not race a second error dialog from this child.
pub fn run(admitted: &mut bool) -> Result<()> {
    if std::env::args_os().count() != 2 {
        return Err("Invalid updater invocation".into());
    }
    let installation = Installation::for_executable(&std::env::current_exe()?)?
        .ok_or(installation::LOCATION_ERROR)?;
    installation.open()?;
    let installer = installation.try_installer()?;
    std::io::stdout().write_all(b"READY")?;
    std::io::stdout().flush()?;
    if installer.is_none() {
        return Ok(());
    }
    *admitted = true;
    finish(&installation)
}

#[derive(Clone, Copy)]
enum InstallState {
    Pending,
    NoJournal,
    Installed,
}

fn finish(installation: &Installation) -> Result<()> {
    let mut state = InstallState::Pending;
    let request = cutover(installation, &mut state);
    let reopening = matches!(request, Ok(Some(_)));
    let result = request.and_then(|request| {
        if let Some(bytes) = request {
            reopen(&installation.app, &bytes)?;
        }
        Ok(())
    });
    if let Err(error) = result {
        let message = match state {
            InstallState::Installed if reopening => {
                format!("The update was installed, but Playbit couldn’t reopen.\n\n{error}")
            }
            InstallState::Installed => format!("The update was installed.\n\n{error}"),
            InstallState::NoJournal => format!("Playbit couldn’t reopen.\n\n{error}"),
            InstallState::Pending => format!(
                "Playbit couldn’t install the update automatically.\n\n{error}\n\nDownload and install the update manually, or choose Check for Updates to try again."
            ),
        };
        if let Err(write) = installation
            .write("error.txt", message.chars().take(2048).collect::<String>().as_bytes())
        {
            return Err(
                format!("{message}\n\nPlaybit couldn’t save the update notice: {write}").into()
            );
        }
        return Err(message.into());
    }
    Ok(())
}

/// Recovery always completes a successful exchange; it never launches older
/// code against data that the new engine might already have opened.
pub fn recover(installation: &Installation, journal: &mut Journal) -> Result<()> {
    recover_journal(installation, journal, &mut InstallState::Pending)
}

fn recover_journal(
    installation: &Installation,
    journal: &mut Journal,
    state: &mut InstallState,
) -> Result<()> {
    let current = installation.release()?;
    if current == journal.from && journal.phase != Phase::Installed {
        return Ok(());
    }
    if current != journal.to || journal.phase == Phase::Ready {
        return Err("Installation does not match the update journal".into());
    }
    if journal.phase == Phase::Swapping {
        package::verify(&installation.app, &journal.to)?;
        let staged = journal.staging_directory(installation)?.join("staged.app");
        let previous = installation.state.join("previous.app");
        if staged.exists() {
            package::verify(&staged, &journal.from)?;
            if journal.adjacent.is_some() {
                retain_previous(&staged, &previous, &journal.from)?;
            } else {
                if previous.exists() {
                    return Err("Ambiguous previous update bundle".into());
                }
                fs::rename(staged, &previous)?;
            }
        } else if !previous.exists() {
            return Err("The previous update bundle is missing".into());
        }
        package::verify(&previous, &journal.from)?;
        File::open(&installation.state)?.sync_all()?;
        journal.phase = Phase::Installed;
        journal.write(installation)?;
    }
    // The destination matched the installed version and the Installed journal
    // is durable. Staging cleanup and wrapper refresh can still fail.
    *state = InstallState::Installed;
    if journal.adjacent.is_some() {
        let temporary = journal.staging_directory(installation)?;
        if temporary.try_exists()? {
            installation::private_directory(&temporary)?;
            fs::remove_dir_all(&temporary)?;
            File::open(temporary.parent().ok_or("Missing temporary update parent")?)?.sync_all()?;
        }
        let staged = installation.state.join("staged.app");
        if staged.try_exists()? {
            package::verify(&staged, &journal.to)?;
            fs::remove_dir_all(staged)?;
        }
        journal.adjacent = None;
        journal.write(installation)?;
    }
    Ok(())
}

fn retain_previous(source: &Path, previous: &Path, identity: &ReleaseIdentity) -> Result<()> {
    if previous.try_exists()? {
        return package::verify(previous, identity);
    }
    let incoming = previous.with_extension("incoming");
    if incoming.try_exists()? {
        installation::private_directory(&incoming)?;
        fs::remove_dir_all(&incoming)?;
    }
    copy::bundle(source, &incoming)?;
    package::verify(&incoming, identity)?;
    fs::rename(&incoming, previous)?;
    File::open(previous.parent().ok_or("Missing previous update parent")?)?.sync_all()?;
    Ok(())
}

#[allow(
    unsafe_code,
    reason = "renameatx_np exchanges two owned directories atomically on one filesystem."
)]
pub(super) fn swap(first: &Path, second: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let first = std::ffi::CString::new(first.as_os_str().as_bytes())?;
    let second = std::ffi::CString::new(second.as_os_str().as_bytes())?;
    // SAFETY: terminated paths remain live throughout this synchronous syscall.
    let result = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            first.as_ptr(),
            libc::AT_FDCWD,
            second.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[allow(unsafe_code, reason = "poll borrows one live readiness descriptor for a bounded wait.")]
fn wait_readable(fd: &impl std::os::fd::AsRawFd, timeout: Duration) -> Result<()> {
    let mut event = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: initialized event and one borrowed descriptor; no ownership transfer.
    if unsafe { libc::poll(&mut event, 1, timeout.as_millis() as i32) } <= 0 {
        return Err("The updater didn’t confirm the request to quit.".into());
    }
    Ok(())
}

fn cutover(installation: &Installation, state: &mut InstallState) -> Result<Option<Vec<u8>>> {
    let interrupt = installation.interrupt_runs()?;
    let _exclusive = installation.exclusive()?;
    drop(interrupt);
    let _operation = installation.operation()?;
    let replacement = replace(installation, state);
    let reopen = installation.state.join("reopen");
    if !reopen.try_exists()? {
        return replacement.map(|_| None);
    }
    // Consume the request under the same installation leases as the exchange.
    let request = replacement.and_then(|_| installation::read(&reopen, MAX_REOPEN));
    fs::remove_file(reopen)?;
    request.map(Some)
}

fn reopen(app: &Path, bytes: &[u8]) -> Result<()> {
    let selection: Option<UpdateReopen> =
        if bytes.is_empty() { None } else { Some(serde_json::from_slice(bytes)?) };
    let result = reopen_command(app, selection.as_ref()).and_then(|mut command| {
        if command.status()?.success() {
            Ok(())
        } else {
            Err("macOS could not open Playbit".into())
        }
    });
    match (result, selection) {
        (Err(error), Some(selection)) => {
            Err(format!("Profile: {}\n{error}", selection.path.display()).into())
        }
        (result, _) => result,
    }
}

fn reopen_command(app: &Path, selection: Option<&UpdateReopen>) -> Result<Command> {
    let mut command = Command::new("/usr/bin/open");
    // Launch sign-in settings end with the process that read them.
    for name in crate::ui::desktop::sign_in::automation::ENVIRONMENT {
        command.env_remove(name);
    }
    let Some(selection) = selection else {
        // Released clients used an empty flag and the waiter's launch environment.
        command.arg(app);
        return Ok(command);
    };
    // Launch Services inherits open's environment. Engine admission will read
    // the requester's private file and check it against the isolated profile.
    if let Some(file) = &selection.testing_credentials_file {
        if selection.channel != ReleaseChannel::Testing
            || !selection.explicit
            || !file.is_absolute()
            || file.as_os_str().len() > 4096
        {
            return Err("Invalid Testing credential-file reference for reopening".into());
        }
        command.env(CREDENTIALS_ENV, file);
    } else {
        command.env_remove(CREDENTIALS_ENV);
    }
    if selection.home.as_os_str().len() > 4096
        || !selection.home.is_dir()
        || selection.home.canonicalize()? != selection.home
    {
        return Err("The selected home directory moved".into());
    }
    let mut home = std::ffi::OsString::from("HOME=");
    home.push(&selection.home);
    command
        .args(["-n", "--env"])
        .arg(home)
        .arg("--env")
        .arg(format!("PLAYBIT_CHANNEL={}", selection.channel.name()));
    if selection.explicit {
        if !selection.path.is_dir()
            || crate::engine::profile::canonical_profile(&selection.path)? != selection.path
            || crate::engine::profile::for_profile(&selection.path)? != selection.channel
        {
            return Err("The profile selected for reopening moved or changed channel".into());
        }
        let mut variable = std::ffi::OsString::from("PLAYBIT_PROFILE=");
        variable.push(&selection.path);
        command.arg("--env").arg(variable).arg(app);
    } else {
        crate::engine::profile::validate_default_reopen(
            &selection.home,
            &selection.path,
            selection.channel,
        )?;
        command
            .env_remove("PLAYBIT_PROFILE")
            .arg(app)
            .arg("--args")
            .arg(REOPEN_DEFAULT_PROFILE)
            .arg(&selection.path);
    }
    Ok(command)
}

fn replace(installation: &Installation, state: &mut InstallState) -> Result<()> {
    for profile in installation.profiles()? {
        let channel = crate::engine::profile::for_profile(&profile)?;
        if crate::engine::profile::is_default_profile(&profile, channel)?
            && crate::engine::launch_agent::owner(&profile)?
                .is_some_and(|owner| owner != installation.app)
        {
            continue;
        }
        crate::engine::launch::retire_profile_engine(&profile, &installation.engine(), channel)?;
    }
    let _engines = installation.drained_engines()?;
    let Some(mut journal) = Journal::read(installation, crate::engine::profile::current().1)?
    else {
        *state = InstallState::NoJournal;
        return Ok(());
    };
    recover_journal(installation, &mut journal, state)?;
    if journal.phase == Phase::Installed {
        return refresh_guest_apps(installation);
    }
    installation.ensure_installable()?;
    if installation.release()? != journal.from {
        return Err("The installed version changed while waiting to update".into());
    }
    // ServiceManagement retains the executable identity across launches. Retire
    // the stopped job before replacing its signed bundle; the next client
    // registers the new helper after cutover, while normal admission is held.
    for channel in [ReleaseChannel::Public, ReleaseChannel::Testing] {
        control(ServiceAction::RetireOwned, channel)?;
    }
    let previous = installation.state.join("previous.app");
    if previous.exists() {
        fs::remove_dir_all(&previous)?;
    }
    let staged = prepare_exchange(installation, &mut journal)?;
    journal.phase = Phase::Swapping;
    journal.write(installation)?;
    swap(&installation.app, &staged)?;
    File::open(installation.app.parent().ok_or("Missing installation parent")?)?.sync_all()?;
    File::open(&installation.state)?.sync_all()?;
    File::open(staged.parent().ok_or("Missing update staging parent")?)?.sync_all()?;
    recover_journal(installation, &mut journal, state)?;
    refresh_guest_apps(installation)
}

fn prepare_exchange(installation: &Installation, journal: &mut Journal) -> Result<PathBuf> {
    let staged = installation.state.join("staged.app");
    package::verify(&staged, &journal.to)?;
    if journal.adjacent.is_none()
        && fs::metadata(&installation.state)?.dev()
            == fs::metadata(installation.app.parent().ok_or("Missing installation parent")?)?.dev()
    {
        return Ok(staged);
    }
    if journal.adjacent.is_none() {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|error| error.to_string())?;
        journal.adjacent = Some(crate::identifier::encode(&nonce));
        let temporary = journal.staging_directory(installation)?;
        if temporary.try_exists()? {
            return Err("Temporary update directory already exists".into());
        }
        // Persist the name before creating any adjacent artifact, so every
        // interruption has one bounded, explicitly owned recovery location.
        journal.write(installation)?;
    }
    let temporary = journal.staging_directory(installation)?;
    installation::private_directory(&temporary)?;
    let incoming = temporary.join("staged.app");
    if incoming.try_exists()? {
        // With the source identity still installed, this can only be an
        // interrupted copy of the replacement, never the exchanged old app.
        installation::private_directory(&incoming)?;
        fs::remove_dir_all(&incoming)?;
    }
    copy::bundle(&staged, &incoming)?;
    package::verify(&incoming, &journal.to)?;
    File::open(&temporary)?.sync_all()?;
    File::open(temporary.parent().ok_or("Missing temporary update parent")?)?.sync_all()?;
    Ok(incoming)
}

/// The new runtime signs wrappers for its own CDHash while cutover still owns
/// the exclusive leases. No engine or client may enter during this operation.
fn refresh_guest_apps(installation: &Installation) -> Result<()> {
    for profile in installation.profiles()? {
        if !profile.exists() {
            continue;
        }
        let failure = match Command::new(installation.app.join("Contents/MacOS/Playbit"))
            .arg("--refresh-guest-apps")
            .arg(&profile)
            .stdin(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => continue,
            Ok(status) => status.to_string(),
            Err(error) => error.to_string(),
        };
        return Err(format!(
            "Playbit could not re-sign app wrappers for {} ({failure}). \
             Reopen Playbit to refresh them.",
            profile.display()
        )
        .into());
    }
    Ok(())
}
