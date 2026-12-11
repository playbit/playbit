//! Installation preferences and isolated durable native profiles.
//! Explicit profiles have their own selection state and never change the user's
//! remembered channel. Every client of a profile shares its channel lease,
//! including clients launched through an alias or another installation.
use super::Result;
use crate::release_channel::ReleaseChannel;
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

const CHANNEL_BYTES_MAX: u64 = 7;
pub(crate) const PROFILE_MARKER: &str = "channel";
const PUBLIC_PROFILE_STATE: &str = "public-profile";
const CONFLICT: &str = "Another Playbit process is using a different channel. Close Playbit apps and commands before switching channels. Your profiles have been preserved.";
static CURRENT: OnceLock<Mutex<Option<Selection>>> = OnceLock::new();

pub(super) fn default_path(home: &Path, channel: ReleaseChannel) -> PathBuf {
    home.join(match channel {
        ReleaseChannel::Public => ".playbit",
        ReleaseChannel::Testing => ".playbit-testing",
        _ => unreachable!("personal Testing requires an explicit profile"),
    })
}

pub(crate) struct Selection {
    pub(crate) channel: ReleaseChannel,
    pub(crate) path: PathBuf,
    #[cfg(all(target_os = "macos", feature = "desktop"))]
    home: PathBuf,
    #[cfg(any(feature = "desktop", test))]
    mode: LaunchMode,
    _lease: Lease,
}

#[cfg(any(feature = "desktop", test))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum LaunchMode {
    Default,
    LegacyPublic,
    ExplicitProfile,
}

#[cfg(all(not(target_os = "ios"), feature = "desktop"))]
pub(crate) const REOPEN_DEFAULT_PROFILE: &str = "--reopen-default-profile";

/// The updater may be waiting for several clients of the same installation.
/// Reopen the account and launch mode of the GUI that requested it.
#[cfg(all(target_os = "macos", feature = "desktop"))]
#[derive(PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateReopen {
    pub(crate) home: PathBuf,
    pub(crate) path: PathBuf,
    pub(crate) channel: ReleaseChannel,
    pub(crate) explicit: bool,
    pub(crate) testing_credentials_file: Option<PathBuf>,
}

// A concurrent fork must not extend the owner's lock lifetime until exec.
// Helpers acquire independent leases when they initialize their own profile.
struct Lease(File);

impl Drop for Lease {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            crate::diagnostic!("Failed to release profile channel lease: {error}");
        }
    }
}

fn installation_path(executable: &Path) -> Result<PathBuf> {
    let executable = executable.canonicalize()?;
    let installation = executable
        .ancestors()
        .filter(|path| {
            path.extension().is_some_and(|ext| ext.as_encoded_bytes().eq_ignore_ascii_case(b"app"))
        })
        .last()
        .unwrap_or(&executable);
    if installation.as_os_str().len() > 4096 {
        return Err("Installation path exceeds 4096 bytes".into());
    }
    Ok(installation.to_path_buf())
}

fn installation_preference(home: &Path, executable: &Path) -> Result<PathBuf> {
    let installation = installation_path(executable)?;
    let id = crate::identifier::encode(
        blake3::hash(installation.as_os_str().as_encoded_bytes()).as_bytes(),
    );
    Ok(home.join(".playbit-installations").join(id))
}

// Installation location supplies defaults, never authority to reinterpret data.
fn launch_default(
    home: &Path,
    installation: &Path,
    remembered: Option<ReleaseChannel>,
) -> Result<(PathBuf, ReleaseChannel)> {
    #[cfg(target_os = "macos")]
    let home_app = installation == home.join("Applications/Playbit.app");
    #[cfg(target_os = "macos")]
    if installation != Path::new("/Applications/Playbit.app") && (!home_app || remembered.is_none())
    {
        let testing = default_path(home, ReleaseChannel::Testing);
        match fs::metadata(&testing) {
            Ok(metadata) if metadata.is_dir() => {
                if matches_default_profile(home, &testing, ReleaseChannel::Public)? {
                    return Ok((
                        default_path(home, ReleaseChannel::Public),
                        ReleaseChannel::Public,
                    ));
                }
                let channel = match read(&testing.join(PROFILE_MARKER))? {
                    Some(channel) => channel,
                    None if has_profile_data(&testing)? => ReleaseChannel::Public,
                    None => ReleaseChannel::Testing,
                };
                // The former standard locations always used the ordinary Public profile.
                // Other locations can retain an existing Public store at the Testing path.
                let use_testing_path = if channel == ReleaseChannel::Public {
                    !home_app
                } else {
                    !installation.starts_with("/Applications")
                };
                if use_testing_path {
                    return Ok((testing, channel));
                }
            }
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (installation, remembered);
    Ok((default_path(home, ReleaseChannel::Public), ReleaseChannel::Public))
}

fn resolve_selection(
    home: &Path,
    executable: &Path,
    profile: Option<&Path>,
    explicit: Option<ReleaseChannel>,
    remembered: Option<ReleaseChannel>,
    public_profile: Option<ReleaseChannel>,
) -> Result<(PathBuf, ReleaseChannel)> {
    if profile.is_none() && explicit.is_some_and(ReleaseChannel::is_personal) {
        return Err("Personal Testing requires an explicit isolated PLAYBIT_PROFILE".into());
    }
    let (path, channel) = if let Some(profile) = profile {
        let recorded = profile_binding(profile, remembered)?;
        if let (Some(explicit), Some(recorded)) = (explicit, recorded)
            && explicit != recorded
            && (explicit.is_personal() || recorded.is_personal())
        {
            return Err("Profile belongs to another channel".into());
        }
        let channel = match explicit.or(recorded) {
            Some(channel) => channel,
            None if cfg!(target_os = "macos")
                && default_profile_channel(home, profile)? == Some(ReleaseChannel::Testing)
                && !has_profile_data(profile)? =>
            {
                ReleaseChannel::Testing
            }
            None => ReleaseChannel::Public,
        };
        (profile.to_path_buf(), channel)
    } else if let Some(channel) = explicit {
        (default_path(home, channel), channel)
    } else if let Some(slot) = public_profile {
        (default_path(home, slot), ReleaseChannel::Public)
    } else {
        let (path, default) = launch_default(home, &installation_path(executable)?, remembered)?;
        let channel = remembered.unwrap_or(default);
        if channel.is_personal() {
            return Err("Personal Testing requires an explicit isolated PLAYBIT_PROFILE".into());
        }
        (if channel == default { path } else { default_path(home, channel) }, channel)
    };
    let path = canonical_profile(&path)?;
    if channel.is_personal() {
        require_personal_profile(home, &path)?;
    }
    Ok((path, channel))
}

fn read_public_profile(
    state: &Path,
    remembered: Option<ReleaseChannel>,
) -> Result<Option<ReleaseChannel>> {
    if !cfg!(target_os = "macos") || remembered != Some(ReleaseChannel::Public) {
        return Ok(None);
    }
    match read(&state.join(PUBLIC_PROFILE_STATE))? {
        slot @ (None | Some(ReleaseChannel::Public | ReleaseChannel::Testing)) => Ok(slot),
        Some(_) => Err("Invalid remembered Public profile".into()),
    }
}

// The state beside a custom profile survives removal of the profile itself.
fn profile_binding(
    profile: &Path,
    remembered: Option<ReleaseChannel>,
) -> Result<Option<ReleaseChannel>> {
    let recorded = read(&profile.join(PROFILE_MARKER))?;
    let personal = remembered.filter(|channel| channel.is_personal());
    if let (Some(recorded), Some(personal)) = (recorded, personal)
        && recorded != personal
    {
        return Err("Profile belongs to another channel".into());
    }
    Ok(recorded.or(personal))
}

fn require_personal_profile(home: &Path, profile: &Path) -> Result<()> {
    #[cfg(all(target_os = "macos", feature = "connected-engine"))]
    let os_home = credential_home()?;
    #[cfg(all(target_os = "macos", feature = "connected-engine"))]
    let homes = [home, os_home.as_path()];
    #[cfg(not(all(target_os = "macos", feature = "connected-engine")))]
    let homes = [home];
    for home in homes {
        for channel in [ReleaseChannel::Public, ReleaseChannel::Testing] {
            if matches_default_profile(home, profile, channel)? {
                return Err("Personal Testing requires an explicit isolated PLAYBIT_PROFILE".into());
            }
        }
    }
    Ok(())
}

/// A traced benchmark may retain output in a caller-supplied profile.
#[cfg(test)]
pub(crate) fn isolated_benchmark_profile(path: &Path) -> Result<PathBuf> {
    let profile = path.canonicalize()?;
    let home = dirs::home_dir().ok_or("Home directory is unavailable")?;
    for ancestor in profile.ancestors() {
        require_personal_profile(&home, ancestor)?;
    }
    Ok(profile)
}

pub(super) fn default_runtime_path(home: &Path, channel: ReleaseChannel) -> PathBuf {
    // Keep the established Public state for installed Public clients.
    if cfg!(target_os = "macos") && channel == ReleaseChannel::Testing {
        home.join(".playbit-runtime-testing")
    } else {
        home.join(".playbit-runtime")
    }
}

fn default_profile_channel(home: &Path, profile: &Path) -> Result<Option<ReleaseChannel>> {
    for channel in [ReleaseChannel::Public, ReleaseChannel::Testing] {
        if matches_default_profile(home, profile, channel)? {
            return Ok(Some(channel));
        }
    }
    Ok(None)
}

fn default_runtime(home: &Path, profile: &Path) -> Result<Option<PathBuf>> {
    Ok(default_profile_channel(home, profile)?.map(|channel| default_runtime_path(home, channel)))
}

fn selection_state(home: &Path, executable: &Path, profile: Option<&Path>) -> Result<PathBuf> {
    match profile {
        None => installation_preference(home, executable),
        Some(profile) => match default_runtime(home, profile)? {
            Some(runtime) => Ok(runtime),
            None => custom_state_path(profile),
        },
    }
}

fn custom_state_path(profile: &Path) -> Result<PathBuf> {
    let id =
        crate::identifier::encode(blake3::hash(profile.as_os_str().as_encoded_bytes()).as_bytes());
    Ok(profile
        .parent()
        .ok_or("Profile requires a parent directory")?
        .join(format!(".playbit-channel-{id}")))
}

fn matches_default_profile(home: &Path, profile: &Path, channel: ReleaseChannel) -> Result<bool> {
    let default = canonical_profile(&default_path(home, channel))?;
    matches_profile_path(profile, &default)
}

fn matches_profile_path(profile: &Path, default: &Path) -> Result<bool> {
    if profile == default {
        return Ok(true);
    }
    #[cfg(target_os = "macos")]
    if let (Some(parent), Some(default_parent)) = (profile.parent(), default.parent()) {
        if let (Ok(profile), Ok(default)) = (fs::metadata(profile), fs::metadata(default)) {
            return Ok(same_file(&profile, &default));
        }
        if let (Ok(parent), Ok(default_parent_metadata)) =
            (fs::metadata(parent), fs::metadata(default_parent))
            && same_file(&parent, &default_parent_metadata)
            && case_insensitive(&File::open(default_parent)?)?
        {
            return Ok(macos_names_equal(profile, default));
        }
    }
    Ok(false)
}

#[cfg(target_os = "macos")]
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "Read-only comparison of two live Core Foundation strings.")]
fn macos_names_equal(a: &Path, b: &Path) -> bool {
    use core_foundation::{
        base::{CFComparisonResult, TCFType},
        string::{CFString, CFStringCompare, kCFCompareCaseInsensitive, kCFCompareNonliteral},
    };
    let (Some(a), Some(b)) =
        (a.file_name().and_then(|s| s.to_str()), b.file_name().and_then(|s| s.to_str()))
    else {
        return false;
    };
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    let (a, b) = (CFString::new(a), CFString::new(b));
    // SAFETY: Both strings remain live during this read-only comparison.
    unsafe {
        CFStringCompare(
            a.as_concrete_TypeRef(),
            b.as_concrete_TypeRef(),
            kCFCompareCaseInsensitive | kCFCompareNonliteral,
        ) == CFComparisonResult::EqualTo
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "Read a directory's case sensitivity through a live descriptor.")]
fn case_insensitive(directory: &File) -> Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: fpathconf takes a live descriptor and a platform-defined option.
    match unsafe { libc::fpathconf(directory.as_raw_fd(), libc::_PC_CASE_SENSITIVE) } {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(std::io::Error::last_os_error().into()),
    }
}

#[cfg(target_os = "macos")]
const NAME_NAMESPACE: &str = ".playbit-profile-names";

#[cfg(target_os = "macos")]
fn require_unreserved_profile_name(home: &Path, profile: &Path) -> Result<()> {
    // A missing parent can still sit below an existing alias into runtime
    // state. Resolve that prefix before creating any of its descendants.
    let resolved;
    let profile = if profile.parent().is_some_and(|parent| !parent.exists()) {
        let prefix =
            profile.ancestors().find(|parent| parent.is_dir()).ok_or("Missing profile parent")?;
        resolved = prefix.canonicalize()?.join(profile.strip_prefix(prefix)?);
        resolved.as_path()
    } else {
        profile
    };
    for path in profile.ancestors() {
        for name in [".playbit-runtime", ".playbit-runtime-testing", ".playbit-installations"] {
            if !macos_names_equal(path, Path::new(name)) {
                continue;
            }
            if matches_profile_path(path, &home.join(name))? {
                return Err("Profile path is reserved for Playbit channel state".into());
            }
            #[cfg(feature = "connected-engine")]
            if matches_profile_path(path, &credential_home()?.join(name))? {
                return Err("Profile path is reserved for Playbit channel state".into());
            }
        }
    }
    let namespace = Path::new(NAME_NAMESPACE);
    for path in profile.ancestors().filter(|path| macos_names_equal(path, namespace)) {
        if path.file_name() == namespace.file_name()
            || case_insensitive(&File::open(
                path.ancestors()
                    .skip(1)
                    .find(|parent| parent.is_dir())
                    .ok_or("Profile requires an accessible parent directory")?,
            )?)?
        {
            return Err("Profile path is reserved for Playbit profile state".into());
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn profile_name_slot(profile: &Path) -> Result<PathBuf> {
    // Keep the basename intact so the filesystem's actual name lookup rules
    // decide which paths identify the same profile, even after its removal.
    let parent = profile.parent().ok_or("Profile requires a parent directory")?;
    Ok(parent.join(NAME_NAMESPACE).join(profile.file_name().ok_or("Profile needs a name")?))
}

#[cfg(target_os = "macos")]
fn register_profile_name(home: &Path, profile: &Path) -> Result<PathBuf> {
    for channel in [ReleaseChannel::Public, ReleaseChannel::Testing] {
        if matches_default_profile(home, profile, channel)? {
            return canonical_profile(&default_path(home, channel));
        }
    }
    // Preserve an existing lease key when first recording an older profile.
    // If no state matches the requested spelling, the existing directory's
    // physical name may still identify the legacy lease.
    let actual;
    let name = if profile.is_dir() && !custom_state_path(profile)?.exists() {
        actual = macos_path_for_directory(profile)?;
        &actual
    } else {
        profile
    };
    let slot = profile_name_slot(name)?;
    private_directory(slot.parent().expect("profile name namespace"))?;
    private_directory(&slot)?;
    canonical_profile(profile)
}

pub(crate) fn private_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
        || metadata.uid() != current_uid()
    {
        return Err("Unsafe channel state file".into());
    }
    Ok(file)
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    validate_private_directory(&fs::symlink_metadata(path)?)
}

fn validate_private_directory(metadata: &fs::Metadata) -> Result<()> {
    if !metadata.is_dir() || metadata.mode() & 0o077 != 0 || metadata.uid() != current_uid() {
        return Err("Unsafe channel state directory".into());
    }
    Ok(())
}

pub fn read(path: &Path) -> Result<Option<ReleaseChannel>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() || file.metadata()?.len() > CHANNEL_BYTES_MAX {
        return Err("Invalid channel selection record".into());
    }
    let mut text = String::new();
    file.take(CHANNEL_BYTES_MAX + 1).read_to_string(&mut text)?;
    Ok(Some(ReleaseChannel::parse(&text)?))
}

pub fn for_profile(profile: &Path) -> Result<ReleaseChannel> {
    Ok(read(&profile.join(PROFILE_MARKER))?.unwrap_or_default())
}

#[cfg(all(target_os = "macos", feature = "connected-engine"))]
pub(crate) fn is_default_profile(profile: &Path, channel: ReleaseChannel) -> Result<bool> {
    if channel.is_personal() {
        return Ok(false);
    }
    // HOME overrides isolate launches but never grant access to the OS user's
    // distribution recovery namespace. Resolve that authority from the OS.
    let home = credential_home()?.canonicalize()?;
    matches_default_profile(&home, &canonical_profile(profile)?, channel)
}

#[cfg(all(target_os = "macos", feature = "connected-engine"))]
#[allow(unsafe_code, reason = "The OS user record is copied from one bounded getpwuid_r buffer.")]
pub(crate) fn credential_home() -> Result<PathBuf> {
    use std::{ffi::CStr, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let mut record = MaybeUninit::<libc::passwd>::uninit();
    let mut storage = [0u8; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: record, storage and output pointer are writable and remain live
    // through the call. Successful pointers borrow this same storage.
    let status = unsafe {
        libc::getpwuid_r(
            current_uid(),
            record.as_mut_ptr(),
            storage.as_mut_ptr().cast(),
            storage.len(),
            &mut found,
        )
    };
    if status != 0 {
        return Err(std::io::Error::from_raw_os_error(status).into());
    }
    if found.is_null() {
        return Err("OS account home is unavailable".into());
    }
    // SAFETY: successful getpwuid_r initialized record and its terminated fields.
    let record = unsafe { record.assume_init() };
    if record.pw_dir.is_null() || record.pw_uid != current_uid() {
        return Err("OS account home is unavailable".into());
    }
    // SAFETY: pw_dir is a terminated field in the successful bounded lookup.
    let bytes = unsafe { CStr::from_ptr(record.pw_dir) }.to_bytes();
    if bytes.is_empty() || bytes.len() > 4096 {
        return Err("Invalid OS account home".into());
    }
    let home = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
    if !home.is_absolute() {
        return Err("OS account home must be absolute".into());
    }
    Ok(home)
}

pub(super) fn write_state(state: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let temporary = state.join(format!("{name}.tmp"));
    let mut file = private_file(&temporary)?;
    file.set_len(0)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(temporary, state.join(name))?;
    File::open(state)?.sync_all()?;
    Ok(())
}

fn lock_admission(state: &Path) -> Result<Lease> {
    let admission = private_file(&state.join("admission.lock"))?;
    match admission.try_lock() {
        Ok(()) => Ok(Lease(admission)),
        Err(TryLockError::WouldBlock) => {
            Err("Another Playbit channel selection is in progress".into())
        }
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

fn prepare_requested_path(
    home: &Path,
    requested: &Path,
    explicit: Option<ReleaseChannel>,
) -> Result<PathBuf> {
    let path = canonical_profile(requested)?;
    #[cfg(target_os = "macos")]
    require_unreserved_profile_name(home, &path)?;
    if explicit.is_some_and(ReleaseChannel::is_personal) {
        require_personal_profile(home, &path)?;
    }
    fs::create_dir_all(path.parent().ok_or("Profile requires a parent directory")?)?;
    let path = canonical_profile(&path)?;
    #[cfg(target_os = "macos")]
    let path = register_profile_name(home, &path)?;
    Ok(path)
}

impl Selection {
    pub fn open(
        home: &Path,
        profile: Option<&Path>,
        explicit: Option<ReleaseChannel>,
    ) -> Result<Self> {
        Self::open_at(home, profile, explicit, profile.is_none())
    }

    // A normal GUI can restore its exact physical profile while retaining
    // both the installation preference and the profile's admission lease.
    fn open_at(
        home: &Path,
        requested: Option<&Path>,
        explicit: Option<ReleaseChannel>,
        default_launch: bool,
    ) -> Result<Self> {
        let home = home.canonicalize()?;
        let profile =
            requested.map(|path| prepare_requested_path(&home, path, explicit)).transpose()?;
        let executable = std::env::current_exe()?;
        let state = if default_launch {
            private_directory(&home.join(".playbit-installations"))?;
            installation_preference(&home, &executable)?
        } else {
            selection_state(&home, &executable, profile.as_deref())?
        };
        private_directory(&state)?;
        let _admission = lock_admission(&state)?;
        let remembered = read(&state.join("selected"))?;
        let public_profile = if default_launch && explicit != Some(ReleaseChannel::Testing) {
            let slot = read_public_profile(&state, remembered);
            if explicit.is_some() { slot.unwrap_or(None) } else { slot? }
        } else {
            None
        };
        let (path, channel) = resolve_selection(
            &home,
            &executable,
            profile.as_deref(),
            explicit,
            remembered,
            public_profile,
        )?;
        if default_launch && requested.is_some_and(|previous| previous != path) {
            return Err("The selected default Playbit profile moved. Reopen Playbit.".into());
        }
        if channel == ReleaseChannel::Testing
            && matches_default_profile(&home, &path, ReleaseChannel::Public)?
        {
            return Err(
                "Testing requires its own profile; ~/.playbit is reserved for Public".into()
            );
        }
        // An ordinary launch serializes its installation preference and then
        // admits the selected profile. Bound helpers only need the profile lock.
        let runtime;
        let _profile_admission;
        let (active_state, active_channel) = if default_launch {
            runtime = default_runtime(&home, &path)?
                .ok_or("The selected default Playbit profile moved. Reopen Playbit.")?;
            private_directory(&runtime)?;
            _profile_admission = lock_admission(&runtime)?;
            (&runtime, read(&runtime.join("selected"))?)
        } else {
            (&state, remembered)
        };
        let active =
            admit(&home, active_state, &path, channel, active_channel.unwrap_or_default())?;
        if cfg!(target_os = "macos") && default_launch && channel == ReleaseChannel::Public {
            // The two names can temporarily be aliases. Keep the recorded name on
            // ordinary launches and on an exact relaunch of its physical store.
            let keep_slot = if let Some(slot) = public_profile
                && requested.is_some()
            {
                matches_default_profile(&home, &path, slot)?
            } else {
                public_profile.is_some() && explicit.is_none()
            };
            if !keep_slot {
                let slot = if active_state == &default_runtime_path(&home, ReleaseChannel::Public) {
                    ReleaseChannel::Public
                } else {
                    ReleaseChannel::Testing
                };
                // Save the admitted slot before publishing a change to the Public channel.
                if public_profile != Some(slot) {
                    write_state(&state, PUBLIC_PROFILE_STATE, slot.name().as_bytes())?;
                }
            }
        }
        if default_launch && remembered != Some(channel) {
            write_state(&state, "selected", channel.name().as_bytes())?;
        }
        Ok(Self {
            channel,
            path,
            #[cfg(any(feature = "desktop", test))]
            mode: if !default_launch {
                LaunchMode::ExplicitProfile
            } else if channel == ReleaseChannel::Public
                && active_state != &default_runtime_path(&home, channel)
            {
                LaunchMode::LegacyPublic
            } else {
                LaunchMode::Default
            },
            #[cfg(all(target_os = "macos", feature = "desktop"))]
            home,
            _lease: active,
        })
    }
}

fn admit(
    home: &Path,
    state: &Path,
    path: &Path,
    channel: ReleaseChannel,
    remembered: ReleaseChannel,
) -> Result<Lease> {
    let active = Lease(private_file(&state.join("active.lock"))?);
    let exclusive = match active.0.try_lock() {
        Ok(()) => true,
        Err(TryLockError::WouldBlock) if channel != remembered => return Err(CONFLICT.into()),
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(error)) => return Err(error.into()),
    };
    // The caller retains admission during conversion and the profile recheck.
    match active.0.try_lock_shared() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => {
            return Err("Another Playbit profile admission is in progress".into());
        }
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    // Admission serializes profile preparation even when same-channel clients
    // retain leases. A deleted profile must be recreated, not interpreted as
    // Public solely because its channel marker disappeared.
    prepare_at(path, channel, Some(home))?;
    if exclusive && (channel != remembered || !state.join("selected").exists()) {
        write_state(state, "selected", channel.name().as_bytes())?;
    }
    Ok(active)
}

/// Use the same Launch Services arguments that admitted this GUI bundle.
#[cfg(all(not(target_os = "ios"), feature = "desktop"))]
pub(crate) fn initialize_gui_with_arguments(args: &[std::ffi::OsString]) -> Result<()> {
    if args.is_empty() {
        return initialize_gui();
    }
    let [flag, path] = args else {
        return Err("Invalid Playbit profile relaunch".into());
    };
    if flag != REOPEN_DEFAULT_PROFILE || std::env::var_os("PLAYBIT_PROFILE").is_some() {
        return Err("Invalid Playbit profile relaunch".into());
    }
    let channel = channel_from_environment()?.ok_or("Missing Playbit relaunch channel")?;
    let home = dirs::home_dir().ok_or("Home directory is unavailable")?.canonicalize()?;
    let current = CURRENT.get_or_init(|| Mutex::new(None));
    let mut current = current.lock().expect("profile selection lock");
    if current.is_some() {
        return Err("Playbit already selected a profile before relaunch".into());
    }
    *current = Some(reopen_default_profile(&home, Path::new(path), channel)?);
    Ok(())
}

/// Recover an orphan for the selected profile before acquiring the GUI lease.
#[cfg(all(not(target_os = "ios"), feature = "process"))]
pub fn initialize_gui() -> Result<()> {
    let (path, channel) = resolve_environment()?;
    let home = dirs::home_dir().ok_or("Home directory is unavailable")?;
    recover_gui_profile(&home.canonicalize()?, &path, channel)?;
    initialize()
}

#[cfg(all(not(target_os = "ios"), feature = "desktop"))]
fn reopen_default_profile(home: &Path, path: &Path, channel: ReleaseChannel) -> Result<Selection> {
    validate_default_reopen(home, path, channel)?;
    recover_gui_profile(home, path, channel)?;
    Selection::open_at(home, Some(path), Some(channel), true)
}

#[cfg(all(not(target_os = "ios"), feature = "desktop"))]
pub(crate) fn validate_default_reopen(
    home: &Path,
    path: &Path,
    channel: ReleaseChannel,
) -> Result<()> {
    let default = default_profile_channel(home, path)?;
    if path.canonicalize()? != path
        || for_profile(path)? != channel
        || !(default == Some(channel)
            || (default == Some(ReleaseChannel::Testing) && channel == ReleaseChannel::Public))
    {
        return Err(
            "The selected default Playbit profile moved or changed channel. Reopen Playbit.".into(),
        );
    }
    Ok(())
}

#[cfg(all(not(target_os = "ios"), feature = "process"))]
pub(super) fn recover_gui_profile(home: &Path, path: &Path, channel: ReleaseChannel) -> Result<()> {
    let path = canonical_profile(path)?;
    if default_runtime(home, &path)?.is_some() {
        return super::recovery_endpoint::retire_if_stale(&path, channel);
    }
    let state = custom_state_path(&path)?;
    // Keep the retained owner stable while retiring its peer when the sibling
    // state exists. A missing sibling directory is never created by recovery.
    let _admission = match fs::symlink_metadata(&state) {
        Ok(_) => {
            private_directory(&state)?;
            Some(lock_admission(&state)?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let remembered = read(&state.join("selected"))?;
    let binding = profile_binding(&path, remembered)?;
    if let Some(binding) = binding
        && binding != channel
        && (binding.is_personal() || channel.is_personal())
    {
        return Err("Profile belongs to another channel".into());
    }
    if channel.is_personal() && binding != Some(channel) {
        return Ok(());
    }
    super::recovery_endpoint::retire_if_stale(&path, channel)
}

pub(crate) fn canonical_profile(path: &Path) -> Result<PathBuf> {
    let profile = std::path::absolute(path)?;
    if profile.as_os_str().len() > 4096 {
        return Err("Profile path exceeds 4096 bytes".into());
    }
    let parent = profile.parent().ok_or("Profile requires a parent directory")?;
    let profile = if profile.exists() {
        profile.canonicalize()?
    } else if !parent.exists() {
        profile
    } else {
        parent.canonicalize()?.join(profile.file_name().ok_or("Profile needs a name")?)
    };
    #[cfg(target_os = "macos")]
    if let Some(name) = registered_profile_name(&profile)? {
        return Ok(name);
    }
    Ok(profile)
}

#[cfg(target_os = "macos")]
fn registered_profile_name(profile: &Path) -> Result<Option<PathBuf>> {
    let slot = profile_name_slot(profile)?;
    let namespace = slot.parent().expect("profile name namespace");
    for directory in [namespace, &slot] {
        match fs::symlink_metadata(directory) {
            Ok(metadata) => validate_private_directory(&metadata)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    let slot = macos_path_for_directory(&slot)?;
    let parent = slot.ancestors().nth(2).ok_or("Profile name has no parent directory")?;
    let name = slot.file_name().ok_or("Profile name is missing")?;
    Ok(Some(parent.join(name)))
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "F_GETPATH writes a bounded path for a live directory descriptor.")]
fn macos_path_for_directory(path: &Path) -> Result<PathBuf> {
    use std::{
        ffi::{CStr, OsStr},
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)?;
    let mut bytes = [0; libc::PATH_MAX as usize];
    // SAFETY: the descriptor is live and F_GETPATH writes at most PATH_MAX bytes.
    if unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_GETPATH, bytes.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let path = CStr::from_bytes_until_nul(&bytes)?.to_bytes();
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

pub fn initialize() -> Result<()> {
    let mut current =
        CURRENT.get_or_init(|| Mutex::new(None)).lock().expect("profile selection lock");
    if current.is_some() {
        return Ok(());
    }
    let explicit = channel_from_environment()?;
    let profile = profile_from_environment()?;
    let home = dirs::home_dir().ok_or("Home directory is unavailable")?;
    *current = Some(Selection::open(&home, profile.as_deref(), explicit)?);
    Ok(())
}

/// Join the profile the client already admitted. Each launchd job names its
/// channel. Isolated Launch Services requests also carry a bound profile path.
#[cfg(all(target_os = "macos", feature = "process"))]
pub(super) fn initialize_agent(channel: ReleaseChannel, isolated: Option<&Path>) -> Result<()> {
    let home = dirs::home_dir().ok_or("Home directory is unavailable")?;
    let path = if let Some(path) = isolated {
        if !path.is_absolute()
            || std::env::var_os(super::testing_profile::CREDENTIALS_ENV).is_some()
        {
            return Err("Invalid isolated background engine startup request".into());
        }
        let path = path.canonicalize()?;
        let os_home = credential_home()?.canonicalize()?;
        validate_isolated_agent_profile(&os_home, &path, channel)?;
        path
    } else {
        if channel.is_personal() {
            return Err("Personal Testing requires an isolated background engine request".into());
        }
        let path = canonical_profile(&default_path(&home, channel))?;
        let state = default_runtime(&home, &path)?.ok_or("Default profile state is unavailable")?;
        if read(&state.join("selected"))? != Some(channel) {
            return Err("Open Playbit before starting its background service".into());
        }
        path
    };
    let mut current =
        CURRENT.get_or_init(|| Mutex::new(None)).lock().expect("profile selection lock");
    if let Some(selected) = current.as_ref() {
        return if selected.path == path && selected.channel == channel {
            Ok(())
        } else {
            Err("This process is already using another profile or channel".into())
        };
    }
    // Join like a bound guest, without overwriting the installation's remembered
    // GUI channel.
    *current = Some(Selection::open(&home, Some(&path), Some(channel))?);
    Ok(())
}

#[cfg(all(target_os = "macos", feature = "process"))]
fn validate_isolated_agent_profile(
    home: &Path,
    profile: &Path,
    channel: ReleaseChannel,
) -> Result<()> {
    let isolated = match default_profile_channel(home, profile)? {
        None => true,
        // A Public store at the historical Testing path has no default service.
        // Join only after the launcher has admitted Public under this path's lease.
        Some(ReleaseChannel::Testing) if channel == ReleaseChannel::Public => {
            read(&default_runtime_path(home, ReleaseChannel::Testing).join("selected"))?
                == Some(channel)
        }
        Some(_) => false,
    };
    if !isolated || for_profile(profile)? != channel {
        return Err(
            "Background engine profile or channel does not match the isolated request".into()
        );
    }
    Ok(())
}

#[cfg(not(test))]
fn profile_from_environment() -> Result<Option<PathBuf>> {
    let profile = std::env::var_os("PLAYBIT_PROFILE").map(PathBuf::from);
    if profile.as_ref().is_some_and(|path| path.as_os_str().is_empty()) {
        return Err("PLAYBIT_PROFILE must not be empty".into());
    }
    profile.as_deref().map(canonical_profile).transpose()
}

#[cfg(test)]
fn profile_from_environment() -> Result<Option<PathBuf>> {
    Ok(Some(tests::fallback_profile()))
}

/// Resolve once before admitting native work. Discovery/source-only CLI
/// commands may inspect this choice without creating a profile or state files.
pub fn resolve_environment() -> Result<(PathBuf, ReleaseChannel)> {
    let explicit = channel_from_environment()?;
    let profile = profile_from_environment()?;
    super::offline_mode::for_profile(profile.as_deref())?;
    let home = dirs::home_dir().ok_or("Home directory is unavailable")?.canonicalize()?;
    let executable = std::env::current_exe()?;
    let state = selection_state(&home, &executable, profile.as_deref())?;
    let remembered = read(&state.join("selected"))?;
    let public_profile = if profile.is_none() && explicit.is_none() {
        read_public_profile(&state, remembered)?
    } else {
        None
    };
    resolve_selection(&home, &executable, profile.as_deref(), explicit, remembered, public_profile)
}

pub fn channel_from_environment() -> Result<Option<ReleaseChannel>> {
    Ok(match std::env::var("PLAYBIT_CHANNEL") {
        Ok(value) => Some(ReleaseChannel::parse(&value)?),
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => return Err("PLAYBIT_CHANNEL must be UTF-8".into()),
    })
}

pub fn initialize_selected(path: &Path, channel: ReleaseChannel) -> Result<()> {
    let mut selected =
        CURRENT.get_or_init(|| Mutex::new(None)).lock().expect("profile selection lock");
    let path = canonical_profile(path)?;
    if let Some(current) = selected.as_ref() {
        return if current.path == path && current.channel == channel {
            Ok(())
        } else {
            Err("This process is already using another profile or channel".into())
        };
    }
    let home = dirs::home_dir().ok_or("Home directory is unavailable")?;
    let normal = !channel.is_personal()
        && std::env::var_os("PLAYBIT_PROFILE").is_none()
        && matches_default_profile(&home.canonicalize()?, &path, channel)?;
    // A channel override deliberately selects its conventional name. Otherwise
    // admit the physical path the caller already resolved, including aliased names.
    let requested = if normal && std::env::var_os("PLAYBIT_CHANNEL").is_some() {
        None
    } else {
        Some(path.as_path())
    };
    *selected = Some(Selection::open_at(&home, requested, Some(channel), normal)?);
    Ok(())
}

pub fn current() -> (PathBuf, ReleaseChannel) {
    #[cfg(test)]
    if CURRENT.get().is_none() {
        return (tests::fallback_profile(), ReleaseChannel::Public);
    }
    let selected = CURRENT
        .get()
        .expect("profile selection initialized at process entry")
        .lock()
        .expect("profile selection lock");
    let selected = selected.as_ref().expect("profile selection initialized at process entry");
    (selected.path.clone(), selected.channel)
}

/// Preserve the selected launch mode as well as its channel.
#[cfg(feature = "desktop")]
pub(crate) fn configure_relaunch(command: &mut std::process::Command) -> Result<()> {
    with_selection(|selection| {
        selection.configure_relaunch(command);
        Ok(())
    })
}

#[cfg(feature = "desktop")]
fn with_selection<T>(f: impl FnOnce(&Selection) -> Result<T>) -> Result<T> {
    let selected = CURRENT
        .get()
        .ok_or("Profile selection is not initialized")?
        .lock()
        .expect("profile selection lock");
    f(selected.as_ref().ok_or("Profile selection is not initialized")?)
}

#[cfg(all(target_os = "macos", feature = "desktop"))]
pub(crate) fn configure_update_handoff(
    command: &mut std::process::Command,
    testing_credentials_file: Option<&Path>,
) -> Result<UpdateReopen> {
    with_selection(|selection| {
        selection.configure_update_handoff(command, testing_credentials_file)
    })
}

#[cfg(all(not(target_os = "ios"), feature = "desktop"))]
pub(crate) fn gui_relaunch_command() -> Result<std::process::Command> {
    with_selection(Selection::gui_relaunch_command)
}

impl Selection {
    #[cfg(all(target_os = "macos", feature = "desktop"))]
    pub(crate) fn configure_update_handoff(
        &self,
        command: &mut std::process::Command,
        testing_credentials_file: Option<&Path>,
    ) -> Result<UpdateReopen> {
        self.configure_relaunch(command);
        // This child is a headless worker. Bind it to the physical profile even
        // if a different GUI changes the installation's selected environment.
        command.env("HOME", &self.home).env("PLAYBIT_PROFILE", &self.path);
        // The detached waiter may have a different working directory. Keep the
        // reference absolute without following a symlink to a credential file.
        let testing_credentials_file =
            testing_credentials_file.map(std::path::absolute).transpose()?;
        Ok(UpdateReopen {
            home: self.home.clone(),
            path: self.path.clone(),
            channel: self.channel,
            explicit: self.mode == LaunchMode::ExplicitProfile,
            testing_credentials_file,
        })
    }

    // The default name may point to a different account by the time the new
    // GUI starts. Carry the admitted physical path and retain normal launch mode.
    #[cfg(all(not(target_os = "ios"), feature = "desktop"))]
    fn gui_relaunch_command(&self) -> Result<std::process::Command> {
        let mut command = std::process::Command::new(std::env::current_exe()?);
        self.configure_relaunch(&mut command);
        if self.mode != LaunchMode::ExplicitProfile {
            command.env_remove("PLAYBIT_PROFILE").arg(REOPEN_DEFAULT_PROFILE).arg(&self.path);
        }
        Ok(command)
    }
    #[cfg(any(feature = "desktop", test))]
    #[allow(
        unsafe_code,
        reason = "The child restores ordinary process signal delivery before exec."
    )]
    fn configure_relaunch(&self, command: &mut std::process::Command) {
        use std::os::unix::process::CommandExt;
        command.env("PLAYBIT_CHANNEL", self.channel.name());
        if self.mode == LaunchMode::Default {
            command.env_remove("PLAYBIT_PROFILE");
        } else {
            command.env("PLAYBIT_PROFILE", &self.path);
        }
        // Dispatch workers block signals, including child-exit notifications.
        // A new GUI and its helpers must not inherit a worker's private mask.
        // SAFETY: only async-signal-safe functions run between fork and exec;
        // the closure neither allocates nor borrows state from another thread.
        unsafe {
            command.pre_exec(|| {
                let mut signals = std::mem::zeroed();
                libc::sigemptyset(&mut signals);
                if libc::sigprocmask(libc::SIG_SETMASK, &signals, std::ptr::null_mut()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

/// A prepared guest's descriptor is already bound to a profile. A launch
/// override cannot redirect that capability into a different environment.
fn bound_channel(path: &Path, explicit: Option<ReleaseChannel>) -> Result<ReleaseChannel> {
    let channel = for_profile(path)?;
    if explicit.is_some_and(|explicit| explicit != channel) {
        return Err("PLAYBIT_CHANNEL conflicts with this app's bound profile".into());
    }
    Ok(channel)
}

/// Admit an owner whose descriptor already names its profile and channel.
pub fn initialize_at(path: &Path) -> Result<()> {
    #[cfg(test)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(test))]
    {
        let path = canonical_profile(path)?;
        let channel = bound_channel(&path, channel_from_environment()?)?;
        let mut selected =
            CURRENT.get_or_init(|| Mutex::new(None)).lock().expect("profile selection lock");
        if let Some(current) = selected.as_ref() {
            return if current.path == path && current.channel == channel {
                Ok(())
            } else {
                Err("This process is already using another profile".into())
            };
        }
        let home = dirs::home_dir().ok_or("Home directory is unavailable")?;
        *selected = Some(Selection::open(&home, Some(&path), Some(channel))?);
        Ok(())
    }
}

/// Called under exclusive selection or store admission. Never
/// reinterpret an existing ordinary profile as testing, even when signed out.
#[cfg(any(test, feature = "connected-engine"))]
pub(crate) fn prepare(profile: &Path, channel: ReleaseChannel) -> Result<()> {
    prepare_at(profile, channel, None)
}

fn prepare_at(profile: &Path, channel: ReleaseChannel, home: Option<&Path>) -> Result<()> {
    if let Some(existing) = read(&profile.join(PROFILE_MARKER))? {
        if existing != channel {
            return Err("Profile belongs to another channel".into());
        }
        return Ok(());
    }
    if channel == ReleaseChannel::Public {
        match fs::DirBuilder::new().mode(0o700).create(profile) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && profile.is_dir() => {
            }
            Err(error) => return Err(error.into()),
        }
        return Ok(());
    }
    if has_profile_data(profile)? {
        return Err("Testing requires its own profile; public data has been preserved".into());
    }
    #[cfg(all(target_os = "macos", feature = "process"))]
    if let Some(home) = home
        && channel == ReleaseChannel::Testing
        && profile.parent() == Some(home)
        && macos_names_equal(profile, Path::new(".playbit-testing"))
    {
        let default = default_path(home, channel);
        match fs::symlink_metadata(&default) {
            Ok(metadata) if metadata.is_dir() && matches_profile_path(profile, &default)? => {
                super::installation::repair_legacy_profile(&default)?;
            }
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    #[cfg(not(all(target_os = "macos", feature = "process")))]
    let _ = home;
    private_directory(profile)?;
    let mut file = private_file(&profile.join(PROFILE_MARKER))?;
    file.write_all(channel.name().as_bytes())?;
    file.sync_all()?;
    File::open(profile)?.sync_all()?;
    Ok(())
}

// Without a channel marker, existing account or database state belongs to Public.
fn has_profile_data(profile: &Path) -> Result<bool> {
    for name in [crate::paths::PROFILE_DB, "instance.json", "account.kvdb", "volumes", "blobs"] {
        match fs::symlink_metadata(profile.join(name)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

#[allow(unsafe_code, reason = "getuid takes no arguments and returns this process's real UID.")]
pub(crate) fn current_uid() -> u32 {
    // SAFETY: getuid has no pointer or memory preconditions.
    unsafe { libc::getuid() }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn fallback_profile() -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        static ROOT: OnceLock<tempfile::TempDir> = OnceLock::new();

        extern "C" fn cleanup() {
            if let Some(root) = ROOT.get()
                && let Err(error) = fs::remove_dir_all(root.path())
            {
                eprintln!(
                    "Could not remove temporary test profile {}: {error}",
                    root.path().display()
                );
            }
        }

        // Workers share one profile. Keep its sibling channel state under the same
        // private root, even when the shell points HOME or PLAYBIT_PROFILE at live data.
        let root = ROOT.get_or_init(|| {
            let root = tempfile::Builder::new()
                .prefix("playbit-test-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(Path::new("/tmp").canonicalize().expect("temporary directory"))
                .expect("isolated test profile root");
            private_directory(&root.path().join("profile")).expect("create test profile");
            // Statics do not run Drop at exit. The callback only removes this process's root.
            #[allow(unsafe_code, reason = "The process-exit callback and its state are static.")]
            let registered = unsafe { libc::atexit(cleanup) };
            assert_eq!(registered, 0, "register test profile cleanup");
            root
        });
        root.path().join("profile")
    }

    #[test]
    fn unit_test_profile_is_isolated_from_the_launch_environment() {
        // Give each child a disposable home containing both live profile names.
        const CHILD: &str = "PLAYBIT_TEST_PROFILE_RESULT";
        if let Some(result) = std::env::var_os(CHILD) {
            let (profile, channel) = current();
            let home =
                dirs::home_dir().expect("fixture home").canonicalize().expect("fixture home");
            assert!(!profile.starts_with(home));
            assert_eq!(channel, ReleaseChannel::Public);
            assert_eq!(std::thread::spawn(current).join().expect("profile worker").0, profile);
            assert_eq!(resolve_environment().expect("resolve test profile").0, profile);
            initialize().expect("initialize test profile");
            assert_eq!(current().0, profile);
            assert_eq!(
                isolated_benchmark_profile(&profile).expect("isolated trace output"),
                profile
            );
            if let Some(configured) = std::env::var_os("PLAYBIT_PROFILE") {
                assert!(isolated_benchmark_profile(Path::new(&configured)).is_err());
            }
            fs::write(result, profile.as_os_str().as_encoded_bytes()).expect("report profile");
            return;
        }

        let home = tempfile::tempdir().expect("isolated home");
        let result = home.path().join("result");
        let public = home.path().join(".playbit");
        let testing = home.path().join(".playbit-testing");
        fs::create_dir(&public).expect("public profile fixture");
        fs::create_dir(&testing).expect("testing profile fixture");
        for configured in [None, Some(&public), Some(&testing)] {
            let mut child =
                std::process::Command::new(std::env::current_exe().expect("test runner"));
            child
                .args([
                    "--exact",
                    "engine::profile::tests::unit_test_profile_is_isolated_from_the_launch_\
                     environment",
                ])
                .env(CHILD, &result)
                .env("HOME", home.path())
                .env_remove("PLAYBIT_CHANNEL")
                .env_remove("PLAYBIT_PROFILE");
            if let Some(configured) = configured {
                child.env("PLAYBIT_PROFILE", configured);
            }
            assert!(child.status().expect("profile test child").success());
            let profile = fs::read_to_string(&result).expect("child profile");
            assert!(!Path::new(&profile).exists(), "test profile must be cleaned up at exit");
            for reserved in [&public, &testing] {
                assert!(fs::read_dir(reserved).expect("protected profile").next().is_none());
            }
        }
    }

    #[test]
    fn personal_testing_binds_only_an_isolated_profile_to_one_owner() {
        let home = tempfile::tempdir().expect("temporary home");
        let home = home.path();
        let profile = home.join("personal");
        let executable = std::env::current_exe().expect("test executable");
        for reserved in [".playbit", ".playbit-testing"] {
            assert!(
                resolve_selection(
                    home,
                    &executable,
                    Some(&home.join(reserved)),
                    Some(ReleaseChannel::Julia),
                    None,
                    None,
                )
                .is_err()
            );
        }
        assert!(
            resolve_selection(home, &executable, None, Some(ReleaseChannel::Julia), None, None)
                .is_err()
        );
        let julia = Selection::open(home, Some(&profile), Some(ReleaseChannel::Julia))
            .expect("personal profile");
        assert_eq!(for_profile(&julia.path).expect("bound channel"), ReleaseChannel::Julia);
        assert_eq!(julia.channel.ap_hostname(), "ap.julia.testing.playbit.app");
        for other in [ReleaseChannel::Public, ReleaseChannel::Testing, ReleaseChannel::Edward] {
            assert!(
                resolve_selection(home, &executable, Some(&profile), Some(other), None, None)
                    .is_err()
            );
            assert!(Selection::open(home, Some(&profile), Some(other)).is_err());
        }
        let reopened = Selection::open(home, Some(&profile), None).expect("retained owner");
        assert_eq!(reopened.channel, ReleaseChannel::Julia);
        fs::write(profile.join("instance.json"), "retained identity").expect("profile data");
        fs::remove_file(profile.join(PROFILE_MARKER)).expect("remove inner owner marker");
        assert!(Selection::open(home, Some(&profile), None).is_err());
        assert_eq!(
            fs::read_to_string(profile.join("instance.json")).expect("preserved identity"),
            "retained identity"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn personal_profile_names_follow_macos_volume_case_rules() {
        let home = tempfile::tempdir().expect("temporary home");
        let home = home.path().canonicalize().expect("canonical home");
        let insensitive = case_insensitive(&File::open(&home).expect("temporary home"))
            .expect("volume case sensitivity");
        let namespace = home.join(NAME_NAMESPACE);
        let inside_state = namespace.join("uncreated/nested/profile");
        assert!(Selection::open(&home, Some(&inside_state), Some(ReleaseChannel::Julia)).is_err());
        if insensitive {
            let inside_alias = home.join(".PLAYBIT-PROFILE-NAMES/uncreated/nested/profile");
            assert!(
                Selection::open(&home, Some(&inside_alias), Some(ReleaseChannel::Julia)).is_err()
            );
        }
        assert!(!namespace.exists(), "rejected path created the name namespace");
        for name in [".PLAYBIT", ".PLAYBIT-TESTING", ".playbit-teſting", ".playbit-teﬆing"] {
            let path = home.join(name);
            let selection = Selection::open(&home, Some(&path), Some(ReleaseChannel::Julia));
            if insensitive {
                assert!(selection.is_err(), "reserved alias accepted: {name}");
                assert!(!path.exists());
            } else {
                assert_eq!(selection.expect("distinct custom name").channel, ReleaseChannel::Julia);
            }
        }
        let similar = home.join(".playbit-tésting");
        Selection::open(&home, Some(&similar), Some(ReleaseChannel::Julia))
            .expect("similar non-alias remains a valid personal profile");
        let public = Selection::open(&home, None, Some(ReleaseChannel::Public))
            .expect("ordinary Public profile can still start");
        assert_eq!(public.path, home.join(".playbit"));
        assert_eq!(for_profile(&public.path).expect("Public channel"), ReleaseChannel::Public);

        let path = home.join("PeRsOnAl");
        let original = Selection::open(&home, Some(&path), Some(ReleaseChannel::Julia))
            .expect("original personal profile");
        let alias = home.join("PERSONAL");
        fs::remove_dir_all(&original.path).expect("delete personal profile");
        let replacement = Selection::open(&home, Some(&alias), Some(ReleaseChannel::Edward));
        if insensitive {
            assert!(replacement.is_err());
            assert!(!path.exists());
            let reopened =
                Selection::open(&home, Some(&alias), None).expect("retained owner via alias");
            assert_eq!(reopened.channel, ReleaseChannel::Julia);
            assert_eq!(reopened.path, original.path, "one durable profile identity");
        } else {
            assert_eq!(replacement.expect("distinct custom name").channel, ReleaseChannel::Edward);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn custom_profile_cannot_replace_runtime_state_through_a_parent_alias() {
        let home = tempfile::tempdir().expect("temporary home");
        let runtime = home.path().join(".playbit-runtime-testing");
        private_directory(&runtime).expect("runtime");
        let link = home.path().join("alias");
        std::os::unix::fs::symlink(&runtime, &link).expect("runtime alias");
        for path in [&runtime, &link.join("missing/child")] {
            assert!(
                Selection::open(home.path(), Some(path), Some(ReleaseChannel::Testing)).is_err()
            );
        }
        assert!(!runtime.join("missing").exists());
        let unrelated = home.path().join("projects/.playbit-runtime-testing");
        Selection::open(home.path(), Some(&unrelated), Some(ReleaseChannel::Testing))
            .expect("unrelated project profile");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn case_aliases_cannot_take_over_an_active_ordinary_profile() {
        let home = tempfile::tempdir().expect("temporary home");
        let home = home.path().canonicalize().expect("canonical home");
        let profile = home.join("OrDiNaRy");
        let alias = home.join("ORDINARY");
        let state = custom_state_path(&profile).expect("legacy state path");
        private_directory(&state).expect("legacy state");
        // An older process holds this legacy lease. The first new selection
        // uses that identity even when the existing directory is opened by alias.
        let old = admit(&home, &state, &profile, ReleaseChannel::Public, ReleaseChannel::Public)
            .expect("legacy Public selection");
        let same_volume_name = alias.is_dir();
        let requested = if same_volume_name { &alias } else { &profile };
        let public = Selection::open(&home, Some(requested), Some(ReleaseChannel::Public))
            .expect("join existing legacy lease");
        assert_eq!(public.path, profile);
        drop(old);
        fs::remove_dir_all(&profile).expect("delete active ordinary profile");
        assert!(Selection::open(&home, Some(&profile), Some(ReleaseChannel::Julia)).is_err());
        if same_volume_name {
            assert!(Selection::open(&home, Some(&alias), Some(ReleaseChannel::Julia)).is_err());
        }
        assert!(!profile.exists());
    }

    #[test]
    fn deleted_profile_is_recreated_while_same_channel_clients_retain_leases() {
        // Keep an existing client admitted, delete its profile, and admit a new
        // client without losing the explicit channel or accepting Public data.
        let home = tempfile::tempdir().expect("home");
        let first = Selection::open(home.path(), None, Some(ReleaseChannel::Testing))
            .expect("first selection");
        fs::remove_dir_all(&first.path).expect("delete profile");
        let second = Selection::open(home.path(), None, Some(ReleaseChannel::Testing))
            .expect("recreate selected profile");
        assert_eq!(first.path, second.path);
        assert_eq!(for_profile(&second.path).expect("channel"), ReleaseChannel::Testing);
        fs::remove_file(second.path.join(PROFILE_MARKER)).expect("remove marker");
        fs::write(second.path.join(crate::paths::PROFILE_DB), b"unmarked data")
            .expect("existing data");
        assert!(Selection::open(home.path(), None, Some(ReleaseChannel::Testing)).is_err());
    }

    #[test]
    fn public_selection_is_ready_for_gui_logs_before_engine_startup() {
        use std::os::unix::fs::PermissionsExt;
        // Open GUI diagnostics before the engine, with fresh and existing default/explicit profiles.
        for (explicit, existing) in [(false, false), (true, false), (false, true), (true, true)] {
            let home = tempfile::tempdir().expect("home");
            let profile = home.path().join(if explicit { "custom" } else { ".playbit" });
            let mode = if existing { 0o755 } else { 0o700 };
            if existing {
                fs::create_dir(&profile).expect("existing profile");
                fs::set_permissions(&profile, fs::Permissions::from_mode(mode))
                    .expect("existing profile permissions");
            }
            let selected = Selection::open(
                home.path(),
                explicit.then_some(profile.as_path()),
                Some(ReleaseChannel::Public),
            )
            .expect("Public selection");
            let logs = crate::paths::private_directory(&selected.path, "logs")
                .expect("GUI log directory before engine startup");
            fs::write(logs.join("playbit-gui.log"), b"startup").expect("GUI startup log");
            assert_eq!(selected.channel, ReleaseChannel::Public);
            assert_eq!(fs::metadata(&selected.path).expect("profile").mode() & 0o777, mode);
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_launch_defaults_preserve_existing_profile_authority() {
        // Inspect disposable locations and retained markers/data; defaults must never reinterpret them.
        let home = tempfile::tempdir().expect("home");
        let home = home.path().canonicalize().expect("canonical home");
        let user_app = home.join("Applications/Playbit.app");
        let installed = Path::new("/Applications/Playbit.app");
        let nested = Path::new("/Applications/Tools/Playbit Debug.app");
        let default_for = |installation: &Path| {
            launch_default(&home, installation, None).expect("valid launch default")
        };
        let public = (home.join(".playbit"), ReleaseChannel::Public);
        assert_eq!(default_for(&user_app), public);
        let testing = home.join(".playbit-testing");
        fs::write(&testing, b"not a directory").expect("testing path file");
        assert_eq!(default_for(&user_app), public);
        fs::remove_file(&testing).expect("remove testing path file");
        private_directory(&testing).expect("fresh testing directory");
        for installation in [user_app.as_path(), Path::new("/Applications-backup/Playbit.app")] {
            assert_eq!(default_for(installation), (testing.clone(), ReleaseChannel::Testing));
        }
        for installation in [installed, nested] {
            assert_eq!(default_for(installation), public);
        }
        let retained = testing.join(crate::paths::PROFILE_DB);
        fs::write(&retained, b"unmarked Public state").expect("existing state");
        assert_eq!(default_for(&user_app), public);
        assert_eq!(default_for(nested), (testing.clone(), ReleaseChannel::Public));
        assert!(Selection::open(&home, None, Some(ReleaseChannel::Testing)).is_err());
        assert_eq!(fs::read(&retained).expect("preserved state"), b"unmarked Public state");
        let selected = Selection::open(&home, None, None).expect("existing Public selection");
        assert_eq!(
            (selected.path.clone(), selected.channel),
            (testing.clone(), ReleaseChannel::Public)
        );
        drop(selected);
        fs::write(testing.join(PROFILE_MARKER), b"public").expect("Public channel marker");
        assert_eq!(default_for(&user_app), public);
        assert_eq!(default_for(nested), (testing.clone(), ReleaseChannel::Public));
        fs::write(testing.join(PROFILE_MARKER), b"testing").expect("Testing channel marker");
        assert_eq!(default_for(&user_app), (testing.clone(), ReleaseChannel::Testing));
        assert_eq!(default_for(nested), public);
        fs::write(testing.join(PROFILE_MARKER), b"invalid").expect("corrupt marker");
        assert!(launch_default(&home, &user_app, None).is_err());
        assert_eq!(default_for(installed), public);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn remembered_public_launch_keeps_its_admitted_profile() {
        for legacy in [false, true] {
            let home = tempfile::tempdir().expect("home");
            let home = home.path().canonicalize().expect("canonical home");
            let public = home.join(".playbit");
            let testing = home.join(".playbit-testing");
            let executable = std::env::current_exe().expect("test executable");
            let state = installation_preference(&home, &executable).expect("installation state");
            if legacy {
                private_directory(&testing).expect("legacy directory");
                fs::write(testing.join(crate::paths::PROFILE_DB), b"legacy Public")
                    .expect("legacy store");
                private_directory(&home.join(".playbit-installations")).expect("preferences");
                private_directory(&state).expect("installation state");
                write_state(&state, "selected", b"public").expect("older channel-only choice");
            }
            let expected = if legacy { &testing } else { &public };
            let other = if legacy { &public } else { &testing };
            let first = Selection::open(&home, None, None).expect("first admission");
            assert_eq!(&first.path, expected);
            drop(first);
            if legacy {
                std::os::unix::fs::symlink(&testing, &public).expect("Public name aliases legacy");
                let aliased = Selection::open(&home, None, None).expect("reopen aliased store");
                assert_eq!(aliased.path, testing);
                drop(aliased);
                let exact =
                    Selection::open_at(&home, Some(&testing), Some(ReleaseChannel::Public), true)
                        .expect("exact relaunch through temporarily aliased names");
                assert_eq!(exact.path, testing);
                drop(exact);
                fs::remove_file(&public).expect("remove alias");
            }
            let alternate = Selection::open(&home, Some(other), Some(ReleaseChannel::Public))
                .expect("separate Public profile");
            fs::write(alternate.path.join(crate::paths::PROFILE_DB), b"another Public store")
                .expect("distinct data");
            drop(alternate);

            let reopened = Selection::open(&home, None, None).expect("reopen selected store");
            assert_eq!(&reopened.path, expected);
            assert_eq!(reopened.channel, ReleaseChannel::Public);
            drop(reopened);
            let overridden = Selection::open(&home, None, Some(ReleaseChannel::Public))
                .expect("explicit default Public selection");
            assert_eq!(overridden.path, public);
            drop(overridden);
            assert_eq!(
                Selection::open(&home, None, None).expect("remember new choice").path,
                public
            );
        }
    }

    #[test]
    #[cfg(all(target_os = "macos", feature = "process"))]
    fn explicit_testing_profile_and_helper_agree_on_fresh_and_legacy_channels() {
        use std::os::unix::fs::PermissionsExt;
        // A fresh Testing directory uses its service. A legacy Public database at the
        // same path keeps its data and joins its GUI through the isolated helper.
        let home = tempfile::tempdir().expect("temporary home");
        let home = home.path().canonicalize().expect("canonical home");
        let testing = home.join(".playbit-testing");
        let other = home.join("other-directory");
        fs::create_dir(&other).expect("unrelated profile directory");
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).expect("ordinary mode");
        std::os::unix::fs::symlink(&other, &testing).expect("Testing alias");
        assert!(Selection::open(&home, Some(&testing), None).is_err());
        assert_eq!(fs::metadata(&other).expect("untouched target").mode() & 0o777, 0o755);
        fs::remove_file(&testing).expect("remove alias");

        let physical = if case_insensitive(&File::open(&home).expect("home")).expect("case mode") {
            home.join(".PLAYBIT-TESTING")
        } else {
            testing.clone()
        };
        fs::create_dir(&physical).expect("user-created Testing directory");
        fs::set_permissions(&testing, fs::Permissions::from_mode(0o775)).expect("unsafe mode");
        assert!(Selection::open(&home, Some(&testing), None).is_err());
        assert_eq!(fs::metadata(&testing).expect("unchanged directory").mode() & 0o777, 0o775);
        fs::set_permissions(&testing, fs::Permissions::from_mode(0o755)).expect("mkdir mode");
        let fresh = Selection::open(&home, Some(&testing), None).expect("fresh Testing profile");
        assert_eq!(fs::metadata(&testing).expect("private directory").mode() & 0o777, 0o700);
        assert_eq!(fresh.channel, ReleaseChannel::Testing);
        assert_eq!(for_profile(&testing).expect("recorded channel"), fresh.channel);
        assert!(validate_isolated_agent_profile(&home, &testing, fresh.channel).is_err());
        drop(fresh);

        fs::remove_file(testing.join(PROFILE_MARKER)).expect("fixture has no channel marker");
        let store = testing.join(crate::paths::PROFILE_DB);
        fs::write(&store, b"retained Public data").expect("legacy Public database");
        assert!(validate_isolated_agent_profile(&home, &testing, ReleaseChannel::Public).is_err());
        let alias = home.join("relocated-profile");
        std::os::unix::fs::symlink(&testing, &alias).expect("profile alias");
        let legacy = Selection::open(&home, Some(&alias), None).expect("legacy Public profile");
        assert_eq!(legacy.channel, ReleaseChannel::Public);
        validate_isolated_agent_profile(&home, &legacy.path, legacy.channel)
            .expect("join the admitted Public profile");
        assert_eq!(fs::read(&store).expect("preserved database"), b"retained Public data");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn public_default_precedes_an_alias_from_the_testing_name() {
        // Either explicit spelling and the package's location default share the Public lease.
        let home = tempfile::tempdir().expect("temporary home");
        let home = home.path().canonicalize().expect("canonical home");
        let public = home.join(".playbit");
        let testing = home.join(".playbit-testing");
        private_directory(&public).expect("empty Public profile");
        std::os::unix::fs::symlink(&public, &testing).expect("Testing alias to Public");
        for path in [Some(public.as_path()), Some(testing.as_path()), None] {
            let selected = Selection::open(&home, path, None).expect("Public selection");
            assert_eq!(selected.path, public);
            assert_eq!(selected.channel, ReleaseChannel::Public);
        }
        assert!(Selection::open(&home, Some(&testing), Some(ReleaseChannel::Testing)).is_err());
    }

    #[test]
    #[cfg(all(target_os = "macos", feature = "desktop"))]
    fn legacy_public_gui_reopens_its_physical_profile() {
        // A subprocess owns CURRENT and the two default-profile leases in an isolated home.
        const CHILD: &str = "PLAYBIT_TEST_LEGACY_PUBLIC_RELAUNCH";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir_in("/tmp").expect("temporary home");
            let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "engine::profile::tests::legacy_public_gui_reopens_its_physical_profile",
                ])
                .env(CHILD, "1")
                .env("HOME", home.path())
                .env_remove("PLAYBIT_PROFILE")
                .env_remove("PLAYBIT_CHANNEL")
                .status()
                .expect("test child");
            assert!(status.success());
            return;
        }
        let home = dirs::home_dir().expect("fixture home").canonicalize().expect("canonical home");
        let public = home.join(".playbit");
        let legacy = home.join(".playbit-testing");
        for (path, data) in [(&public, b"first"), (&legacy, b"other")] {
            private_directory(path).expect("profile directory");
            fs::write(path.join(crate::paths::PROFILE_DB), data).expect("distinct Public database");
        }
        let original = Selection::open(&home, None, None).expect("normal developer launch");
        assert_eq!(original.path, legacy);
        let command = original.gui_relaunch_command().expect("Sign Out relaunch");
        let mut args = command.get_args();
        assert_eq!(args.next(), Some(std::ffi::OsStr::new(REOPEN_DEFAULT_PROFILE)));
        let path = Path::new(args.next().expect("captured physical path"));
        assert_eq!(path, legacy);
        assert_eq!(args.next(), None);
        let preference =
            installation_preference(&home, &std::env::current_exe().expect("test binary"))
                .expect("preference");
        write_state(&preference, "selected", b"testing").expect("intervening preference change");
        let reopened = reopen_default_profile(&home, path, ReleaseChannel::Public)
            .expect("ordinary GUI relaunch");
        assert_eq!(reopened.path, legacy);
        assert!(reopened.mode == LaunchMode::LegacyPublic);
        drop(original);
        *CURRENT.get_or_init(|| Mutex::new(None)).lock().expect("selection") = Some(reopened);
        assert_eq!(current(), (legacy.clone(), ReleaseChannel::Public));
        let runtime = default_runtime_path(&home, ReleaseChannel::Testing);
        let lock = private_file(&runtime.join("active.lock")).expect("profile lease");
        assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
        assert_eq!(
            read(&preference.join("selected")).expect("restored preference"),
            Some(ReleaseChannel::Public)
        );
        assert_eq!(fs::read(public.join(crate::paths::PROFILE_DB)).expect("other store"), b"first");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_default_selection_keeps_overrides_and_remembered_choices_isolated() {
        // Resolve override and remembered choices, then check conflicting admission.
        let home = tempfile::tempdir().expect("home");
        let home = home.path().canonicalize().expect("canonical home");
        let executable = home.join("Applications/Playbit.app/Contents/MacOS/Playbit");
        fs::create_dir_all(executable.parent().expect("parent")).expect("bundle");
        fs::write(&executable, b"fixture executable").expect("executable");
        let testing = home.join(".playbit-testing");
        private_directory(&testing).expect("testing profile");
        prepare(&testing, ReleaseChannel::Testing).expect("bind Testing");
        assert_eq!(
            resolve_selection(&home, &executable, None, None, None, None).expect("default"),
            (testing.clone(), ReleaseChannel::Testing)
        );
        for channel in [ReleaseChannel::Public, ReleaseChannel::Testing] {
            let expected = (default_path(&home, channel), channel);
            assert_eq!(
                resolve_selection(&home, &executable, None, Some(channel), None, None)
                    .expect("channel override"),
                expected
            );
            assert_eq!(
                resolve_selection(&home, &executable, None, None, Some(channel), None)
                    .expect("remembered choice"),
                expected
            );
        }
        let custom = home.join("custom");
        assert_eq!(
            resolve_selection(
                &home,
                &executable,
                Some(&custom),
                None,
                Some(ReleaseChannel::Testing),
                None,
            )
            .expect("profile override"),
            (custom.clone(), ReleaseChannel::Public)
        );
        assert_eq!(
            resolve_selection(
                &home,
                &executable,
                Some(&custom),
                Some(ReleaseChannel::Testing),
                None,
                None,
            )
            .expect("both overrides"),
            (custom, ReleaseChannel::Testing)
        );
        assert!(
            Selection::open(&home, Some(&home.join(".playbit")), Some(ReleaseChannel::Testing))
                .is_err()
        );
        assert!(Selection::open(&home, Some(&testing), Some(ReleaseChannel::Public)).is_err());
        assert_eq!(
            read(&testing.join(PROFILE_MARKER)).expect("preserved authority"),
            Some(ReleaseChannel::Testing)
        );
        for marker in ["public", "invalid"] {
            fs::write(testing.join(PROFILE_MARKER), marker).expect("other profile marker");
            assert_eq!(
                resolve_selection(
                    &home,
                    &executable,
                    None,
                    None,
                    Some(ReleaseChannel::Public),
                    None
                )
                .expect("remembered Public installation"),
                (home.join(".playbit"), ReleaseChannel::Public)
            );
        }
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "Only the child mask is changed; the child verifies its inherited mask."
    )]
    fn configured_relaunch_restores_signal_delivery_from_a_blocked_worker() {
        use std::os::unix::process::CommandExt;
        const CHILD: &str = "PLAYBIT_CHANNEL_SIGNAL_MASK_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let mut signals = unsafe { std::mem::zeroed() };
            // SAFETY: the query writes one owned mask and changes no mask.
            assert_eq!(unsafe { libc::pthread_sigmask(0, std::ptr::null(), &mut signals) }, 0);
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGCHLD, libc::SIGUSR1] {
                // SAFETY: signals is the initialized mask returned above.
                assert_eq!(unsafe { libc::sigismember(&signals, signal) }, 0);
            }
            return;
        }
        let home = tempfile::tempdir().expect("isolated home");
        let selected =
            Selection::open(home.path(), None, Some(ReleaseChannel::Testing)).expect("selection");
        let mut child =
            std::process::Command::new(std::env::current_exe().expect("test executable"));
        child
            .args([
                "--exact",
                "engine::profile::tests::configured_relaunch_restores_signal_delivery_from_a_\
                 blocked_worker",
            ])
            .env(CHILD, "1");
        // SAFETY: only async-signal-safe calls execute in the child before exec.
        unsafe {
            child.pre_exec(|| {
                let mut signals = std::mem::zeroed();
                libc::sigfillset(&mut signals);
                if libc::sigprocmask(libc::SIG_SETMASK, &signals, std::ptr::null_mut()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        selected.configure_relaunch(&mut child);
        assert!(child.status().expect("relaunch child").success());
    }

    #[test]
    fn short_admission_releases_while_an_inherited_descriptor_remains_open() {
        // try_clone shares the same file description as a fork-inherited descriptor.
        for fail in [false, true] {
            let home = tempfile::tempdir().expect("home");
            let path = home.path().join("admission.lock");
            let file = private_file(&path).expect("admission file");
            file.try_lock().expect("exclusive admission");
            let inherited = file.try_clone().expect("inherited descriptor");
            let peer = private_file(&path).expect("independent peer");
            assert!(matches!(peer.try_lock(), Err(TryLockError::WouldBlock)));
            let result: Result<()> = (|| {
                let _admission = Lease(file);
                if fail {
                    return Err("fixture selection failed".into());
                }
                Ok(())
            })();
            assert_eq!(result.is_err(), fail);
            peer.try_lock().expect("admission ends before the inherited descriptor closes");
            drop(peer);
            drop(inherited);
        }
    }

    #[test]
    fn ordinary_selections_retain_channel_and_helper_ownership() {
        // macOS can serve the two default profiles concurrently. A helper may
        // never reinterpret the profile it joined, even via another installation.
        let home = tempfile::tempdir().expect("home");
        let public = Selection::open(home.path(), None, None).expect("public");
        assert_eq!(public.channel, ReleaseChannel::Public);
        let helper = Selection::open(home.path(), Some(&public.path), Some(ReleaseChannel::Public))
            .expect("same-channel helper");
        assert_eq!(
            Selection::open(home.path(), None, Some(ReleaseChannel::Testing)).is_ok(),
            cfg!(target_os = "macos")
        );
        assert!(
            Selection::open(home.path(), Some(&public.path), Some(ReleaseChannel::Testing))
                .is_err()
        );
        drop(public);
        drop(helper);
        let testing =
            Selection::open(home.path(), None, Some(ReleaseChannel::Testing)).expect("testing");
        assert_eq!(for_profile(&testing.path).expect("profile channel"), ReleaseChannel::Testing);
        assert_eq!(
            testing.path,
            home.path().join(".playbit-testing").canonicalize().expect("path")
        );
        drop(testing);
        let remembered = Selection::open(home.path(), None, None).expect("Finder launch");
        assert_eq!(remembered.channel, ReleaseChannel::Testing);
        let mut reopen = std::process::Command::new("fixture");
        remembered.configure_relaunch(&mut reopen);
        let environment: Vec<_> = reopen.get_envs().collect();
        assert!(environment.contains(&(std::ffi::OsStr::new("PLAYBIT_PROFILE"), None)));
        assert!(environment.contains(&(
            std::ffi::OsStr::new("PLAYBIT_CHANNEL"),
            Some(std::ffi::OsStr::new("testing"))
        )));
    }

    #[test]
    #[cfg(all(target_os = "macos", feature = "process"))]
    fn agent_joins_bound_guest_without_changing_gui_preference() {
        const CHILD: &str = "PLAYBIT_AGENT_PROFILE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            initialize_agent(ReleaseChannel::Testing, None).expect("join admitted Testing guest");
            let home = dirs::home_dir().expect("fixture home");
            assert_eq!(current(), (home.join(".playbit-testing"), ReleaseChannel::Testing));
            return;
        }
        let home = tempfile::tempdir().expect("isolated home");
        let home = home.path().canonicalize().expect("canonical home");
        let _public =
            Selection::open(&home, None, Some(ReleaseChannel::Public)).expect("Public GUI");
        let testing = home.join(".playbit-testing");
        let guest = Selection::open(&home, Some(&testing), Some(ReleaseChannel::Testing))
            .expect("bound Testing guest");
        let executable = std::env::current_exe().expect("test executable");
        let child = std::process::Command::new(&executable)
            .args([
                "--exact",
                "engine::profile::tests::agent_joins_bound_guest_without_changing_gui_preference",
            ])
            .env(CHILD, "1")
            .env("HOME", &home)
            .env_remove("PLAYBIT_PROFILE")
            .env_remove("PLAYBIT_CHANNEL")
            .status()
            .expect("agent child");
        assert!(child.success());
        let preference = installation_preference(&home, &executable).expect("GUI preference");
        assert_eq!(
            read(&preference.join("selected")).expect("remembered channel"),
            Some(ReleaseChannel::Public)
        );
        drop(guest);
        let gui = Selection::open(&home, None, None).expect("next GUI launch");
        assert_eq!(gui.channel, ReleaseChannel::Public);
    }

    #[test]
    fn explicit_profiles_do_not_change_user_selection_or_reinterpret_existing_data() {
        // A fixture gets isolated state, and its data never gains new authority.
        let home = tempfile::tempdir().expect("home");
        let _public = Selection::open(home.path(), None, None).expect("public");
        let root = home.path().join("fixture");
        let isolated = Selection::open(home.path(), Some(&root), Some(ReleaseChannel::Testing))
            .expect("isolated testing");
        let mut reopen = std::process::Command::new("fixture");
        isolated.configure_relaunch(&mut reopen);
        assert!(reopen.get_envs().any(|(key, value)| {
            key == "PLAYBIT_PROFILE" && value == Some(isolated.path.as_os_str())
        }));
        let preference = installation_preference(
            home.path(),
            &std::env::current_exe().expect("fixture executable"),
        )
        .expect("installation");
        assert_eq!(
            read(&preference.join("selected")).expect("selection"),
            Some(ReleaseChannel::Public)
        );
        fs::write(isolated.path.join("retained"), b"unsynchronized").expect("data");
        drop(isolated);
        assert!(Selection::open(home.path(), Some(&root), Some(ReleaseChannel::Public)).is_err());
        assert_eq!(fs::read(root.join("retained")).expect("retained data"), b"unsynchronized");
        let root = home.path().join("old-public");
        private_directory(&root).expect("old profile");
        fs::write(root.join(crate::paths::PROFILE_DB), b"retained database").expect("data");
        assert!(Selection::open(home.path(), Some(&root), Some(ReleaseChannel::Testing)).is_err());
        assert_eq!(for_profile(&root).expect("ordinary profile"), ReleaseChannel::Public);
    }

    #[test]
    fn symlinks_share_ownership_and_malformed_selection_fails_explicitly() {
        // Aliases must not admit a second environment, and corrupt state is visible.
        let home = tempfile::tempdir().expect("home");
        let root = home.path().join("fixture");
        let first = Selection::open(home.path(), Some(&root), Some(ReleaseChannel::Testing))
            .expect("testing");
        let alias = home.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).expect("alias");
        assert!(Selection::open(home.path(), Some(&alias), Some(ReleaseChannel::Public)).is_err());
        let second = Selection::open(home.path(), Some(&alias), None).expect("same profile");
        assert_eq!(first.path, second.path);
        assert_eq!(
            bound_channel(&alias, None).expect("descriptor authority"),
            ReleaseChannel::Testing
        );
        assert!(bound_channel(&alias, Some(ReleaseChannel::Public)).is_err());
        assert_eq!(
            bound_channel(&alias, Some(ReleaseChannel::Testing)).expect("matching override"),
            ReleaseChannel::Testing
        );
        drop(first);
        drop(second);
        fs::write(root.join(PROFILE_MARKER), b"invalid channel").expect("corrupt marker");
        assert!(Selection::open(home.path(), Some(&root), None).is_err());
    }

    #[test]
    fn installation_preferences_use_the_outer_bundle_and_survive_helper_launches() {
        // Two downloaded copies remember their own choice; bundled helpers use
        // the same identity without discovering a machine address or file name.
        let home = tempfile::tempdir().expect("home");
        let app = home.path().join("first/Playbit.app");
        let gui = app.join("Contents/MacOS/Playbit");
        let helper = app.join("Contents/Helpers/playbit-engine.app/Contents/MacOS/playbit-engine");
        let other = home.path().join("second/Playbit.app/Contents/MacOS/Playbit");
        for path in [&gui, &helper, &other] {
            fs::create_dir_all(path.parent().expect("parent")).expect("bundle");
            fs::write(path, b"fixture executable").expect("executable");
        }
        assert_eq!(
            installation_preference(home.path(), &gui).expect("GUI"),
            installation_preference(home.path(), &helper).expect("helper")
        );
        assert_ne!(
            installation_preference(home.path(), &gui).expect("GUI"),
            installation_preference(home.path(), &other).expect("other installation")
        );
    }

    #[test]
    fn relocated_default_profile_retains_shared_process_ownership() {
        // The bound helper and normal GUI lock the same relocated profile.
        let home = tempfile::tempdir().expect("home");
        let actual = home.path().join("actual");
        private_directory(&actual).expect("profile");
        std::os::unix::fs::symlink(&actual, home.path().join(".playbit")).expect("link");
        let public = Selection::open(home.path(), None, None).expect("GUI");
        let helper = Selection::open(home.path(), Some(&public.path), Some(ReleaseChannel::Public))
            .expect("helper");
        #[cfg(all(target_os = "macos", feature = "desktop"))]
        {
            let command = public.gui_relaunch_command().expect("GUI relaunch");
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(
                args,
                [std::ffi::OsStr::new(REOPEN_DEFAULT_PROFILE), public.path.as_os_str()]
            );
            let link = home.path().join(".playbit");
            let other = home.path().join("second-account");
            private_directory(&other).expect("other profile");
            fs::remove_file(&link).expect("unlink default");
            std::os::unix::fs::symlink(other, link).expect("retarget default");
            assert!(
                reopen_default_profile(home.path(), Path::new(args[1]), public.channel).is_err()
            );
        }
        // A concurrent fork retains this file description until exec.
        let inherited = helper._lease.0.try_clone().expect("inherited lease");
        let peer = private_file(&home.path().join(".playbit-runtime/active.lock")).expect("lease");
        drop(public);
        assert!(matches!(peer.try_lock(), Err(TryLockError::WouldBlock)));
        drop(helper);
        peer.try_lock().expect("last helper released the profile lease");
        drop(inherited);
    }

    #[test]
    #[cfg(feature = "app-host")]
    fn testing_profiles_report_their_authorities_before_any_connection() {
        // Ordinary testing accounts do not need an integration key.
        let home = tempfile::tempdir().expect("home");
        for channel in [ReleaseChannel::Testing, ReleaseChannel::Julia] {
            let profile = home.path().join(channel.name());
            let selected = Selection::open(home.path(), Some(&profile), Some(channel))
                .expect("testing profile");
            let mut engine = crate::engine::Engine::open(&selected.path).expect("ordinary engine");
            let status = engine.status_snapshot().expect("local status");
            assert_eq!(status.ap_connection.hostname, channel.ap_hostname());
            assert_eq!(
                status.ap_connection.state,
                crate::engine::reply::ApConnectionState::Offline
            );
            assert!(!status.enrolled);
        }
    }

    #[test]
    #[ignore = "reference hardware: 1000 warm channel admissions per environment"]
    fn benchmark_runtime_channel_admission() -> Result<()> {
        // Includes installation/profile resolution, bounded records and kernel
        // leases. This is startup software work, not GUI input acceptance.
        if cfg!(debug_assertions) {
            return Err("Measure an optimized build".into());
        }
        let home = tempfile::tempdir().expect("isolated home");
        for channel in [ReleaseChannel::Public, ReleaseChannel::Testing] {
            let active = Selection::open(home.path(), None, Some(channel)).expect("active");
            let mut samples = Vec::with_capacity(1000);
            for index in 0..1100 {
                let start = std::time::Instant::now();
                let selected =
                    Selection::open(home.path(), None, None).expect("remembered default launch");
                assert_eq!(selected.channel, channel);
                drop(selected);
                if index >= 100 {
                    samples.push(start.elapsed().as_nanos() as u64);
                }
            }
            let raw = samples.clone();
            samples.sort_unstable();
            println!(
                "{}",
                serde_json::json!({"benchmark":"runtime_channel_admission",
                    "channel":channel.name(), "optimized":true, "count":samples.len(),
                    "p50_us":samples[499] as f64/1000.,
                    "p95_us":samples[949] as f64/1000.,
                    "p99_us":samples[989] as f64/1000.,
                    "max_us":samples[999] as f64/1000., "samples_ns":raw,
                    "boundary":"warm remembered/location-default selection including profile validation and process lease; excludes cold creation, GUI, OS dispatch and network"})
            );
            assert!(samples[989] < 1_000_000, "channel bookkeeping exceeds 1 ms p99");
            drop(active);
        }
        Ok(())
    }
}
