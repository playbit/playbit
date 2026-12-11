//! Profile-local source folder hints written by the signed source build workflow.
use crate::{package, store::Id};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const DIRECTORY: &str = "cache/app-sources";
const MAX_PATH_BYTES: usize = 4096;

pub fn remember(profile: &Path, app: &package::AppIdentity, source: &Path) -> package::Result<()> {
    let name = key(app)?;
    let source = source.canonicalize()?;
    let path = source
        .to_str()
        .filter(|path| path.len() <= MAX_PATH_BYTES)
        .ok_or("source path must be UTF-8 and at most 4096 bytes")?;
    let directory = super::private_directory(profile, DIRECTORY)?;
    let temporary = directory.join(format!(".{}", Id::generate()?));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
    let result = file.write_all(path.as_bytes()).and_then(|()| {
        drop(file);
        fs::rename(&temporary, directory.join(name))
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(Into::into)
}

pub fn find(profile: &Path, app: &package::AppIdentity) -> Option<PathBuf> {
    let path = profile.join(DIRECTORY).join(key(app).ok()?);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut source = String::new();
    file.take(MAX_PATH_BYTES as u64 + 1).read_to_string(&mut source).ok()?;
    let path = PathBuf::from(&source);
    (source.len() <= MAX_PATH_BYTES
        && path.is_absolute()
        && fs::metadata(path.join(package::MANIFEST_FILE)).ok()?.is_file())
    .then_some(path)
}

fn key(app: &package::AppIdentity) -> package::Result<String> {
    if !package::valid_app_id(&app.app_id) {
        return Err("invalid app ID".into());
    }
    Ok(format!("{}_{}", app.publisher, app.filesystem_app_id()))
}
