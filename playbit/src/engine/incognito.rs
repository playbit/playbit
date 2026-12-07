//! A CLI-owned local execution. Only its authenticated instance binds to its private store.
#[derive(
    Debug,
    Clone,
    serde::Deserialize,
    serde::Serialize,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Selection {
    Bundle(#[rkyv(with = super::ipc::codec::UnixPath)] std::path::PathBuf),
    Build(String),
    App(crate::package::AppIdentity),
}

#[cfg(all(not(target_os = "ios"), feature = "process"))]
mod native;
#[cfg(all(not(target_os = "ios"), feature = "process"))]
pub(super) use native::{Registry, Stream};

/// Bound for a single progress, launch, or termination frame.
pub const FRAME_BYTES: usize = 32 * 1024;

/// Ordinary host-folder grants also protect this directory by inode before any run exists.
#[cfg(all(not(target_os = "ios"), feature = "process"))]
pub(super) fn directory(profile: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = crate::paths::private_directory(profile, crate::paths::INCOGNITO_RUNS)?;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}
