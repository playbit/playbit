//! Schema file admission, validation, and atomic saves run off the UI thread.

use super::draft::Draft;
use crate::docdb_schema::{self, Schema};
use std::{
    ffi::CString,
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone)]
pub(super) struct Source {
    pub path: PathBuf,
    pub schema: Arc<Schema>,
    bytes: Arc<[u8]>,
}

pub(super) fn open_url(url: &str) -> io::Result<(Draft, Source)> {
    crate::desktop::file_document::with_path(url, |path| {
        open(path.to_path_buf()).map_err(|error| error.to_string())
    })
    .map_err(io::Error::other)
}

pub(super) fn open(path: PathBuf) -> io::Result<(Draft, Source)> {
    docdb_schema::check_path(&path)?;
    let path = path.canonicalize()?;
    let bytes = docdb_schema::read(&path)?;
    let schema = docdb_schema::decode(&bytes).map_err(|error| {
        let mut message = error.to_string();
        if message.len() > 320 {
            message.truncate(message.floor_char_boundary(320));
            message.push('…');
        }
        io::Error::other(message)
    })?;
    let draft = Draft::from_schema(schema.clone()).map_err(io::Error::other)?;
    Ok((draft, Source { path, schema: Arc::new(schema), bytes: bytes.into() }))
}

pub(super) fn save(
    path: PathBuf,
    schema: &Arc<Schema>,
    source: Option<&Source>,
) -> io::Result<Source> {
    Destination::open(path, source)?.save(schema)
}

pub(super) fn regenerate_bindings(source: &Source) -> io::Result<()> {
    let path = source.path.with_extension("rs");
    let parent = path.parent().ok_or_else(|| io::Error::other("Select a destination folder."))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    let existing = match File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) if file.metadata()?.is_file() => Some(file),
        Ok(_) => return Err(io::Error::other("The bindings destination is not a regular file.")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(file) = &existing {
        copy_metadata(file, staged.as_file())?;
    }
    staged.write_all(docdb_schema::generate_rust(&source.schema).as_bytes())?;
    staged.as_file().sync_all()?;
    if existing.is_some() {
        staged.persist(&path)?;
    } else {
        staged.persist_noclobber(&path)?;
    }
    File::open(parent)?.sync_all()
}

pub(super) struct Destination {
    pub path: PathBuf,
    original: Option<Original>,
}

impl Destination {
    pub fn open(path: PathBuf, source: Option<&Source>) -> io::Result<Self> {
        docdb_schema::check_path(&path)?;
        let original = Original::open(&path, source)?;
        Ok(Self { path, original })
    }

    pub fn replaces_file(&self) -> bool {
        self.original.is_some()
    }

    pub fn save(self, schema: &Arc<Schema>) -> io::Result<Source> {
        let Self { path, original } = self;
        let bytes = encode(schema)?;
        let parent =
            path.parent().ok_or_else(|| io::Error::other("Select a destination folder."))?;
        let directory = tempfile::Builder::new()
            .prefix(crate::package::DOCDB_SCHEMA_SAVE_DIRECTORY_PREFIX)
            .tempdir_in(parent)?;
        let staged_path = directory.path().join("previous.pbdoc-schema");
        let mut staged = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged_path)?;
        if let Some(original) = &original {
            copy_metadata(&original.file, &staged)?;
        }
        staged.write_all(&bytes)?;
        staged.sync_all()?;
        if let Some(original) = original {
            original.check_path(&path)?;
            replace_existing(directory, parent, &path, &original)?;
        } else {
            rename(&staged_path, &path, libc::RENAME_EXCL)?;
            File::open(parent)?.sync_all()?;
        }
        Ok(Source { path, schema: schema.clone(), bytes: bytes.into() })
    }
}

struct Original {
    file: File,
    metadata: Metadata,
    bytes: Vec<u8>,
}

impl Original {
    fn open(path: &Path, source: Option<&Source>) -> io::Result<Option<Self>> {
        let file = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path);
        let file = match file {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return if source.is_some() { Err(changed()) } else { Ok(None) };
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("Select a regular JSON file."));
        }
        let bytes = read_snapshot(&file)?;
        if source.is_some_and(|source| bytes != source.bytes.as_ref()) {
            return Err(changed());
        }
        let original = Self { file, metadata, bytes };
        original.check_path(path)?;
        Ok(Some(original))
    }

    fn check_path(&self, path: &Path) -> io::Result<()> {
        let current = fs::symlink_metadata(path)?;
        if self.same_file(&current)
            && current.ctime() == self.metadata.ctime()
            && current.ctime_nsec() == self.metadata.ctime_nsec()
        {
            Ok(())
        } else {
            Err(changed())
        }
    }

    fn same_file(&self, metadata: &Metadata) -> bool {
        metadata.is_file()
            && metadata.dev() == self.metadata.dev()
            && metadata.ino() == self.metadata.ino()
    }

    fn was_displaced(&self, path: &Path) -> io::Result<bool> {
        // Exchange updates ctime. The displaced identity, modification stamp
        // and contents distinguish the original from a concurrent write.
        let displaced = fs::symlink_metadata(path)?;
        Ok(self.same_file(&displaced)
            && displaced.mtime() == self.metadata.mtime()
            && displaced.mtime_nsec() == self.metadata.mtime_nsec()
            && read_snapshot(&self.file)? == self.bytes)
    }
}

fn changed() -> io::Error {
    io::Error::other("The file changed on disk. Use Save As to keep your edits.")
}

fn read_snapshot(mut file: &File) -> io::Result<Vec<u8>> {
    file.rewind()?;
    let mut bytes = Vec::new();
    file.take(docdb_schema::MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > docdb_schema::MAX_BYTES {
        return Err(io::Error::other("The schema exceeds the 1 MiB limit."));
    }
    Ok(bytes)
}

fn replace_existing(
    directory: tempfile::TempDir,
    parent: &Path,
    path: &Path,
    original: &Original,
) -> io::Result<()> {
    // Retain an ordinary, user-findable path before exchanging names. Once the
    // exchange succeeds, cleanup must never discard an unexpected predecessor.
    let recovery = directory.keep();
    let previous = recovery.join("previous.pbdoc-schema");
    if let Err(error) = rename(&previous, path, libc::RENAME_SWAP) {
        let _ = fs::remove_file(&previous);
        let _ = fs::remove_dir(&recovery);
        return Err(error);
    }
    let sync = File::open(&recovery)
        .and_then(|directory| directory.sync_all())
        .and_then(|()| File::open(parent)?.sync_all());
    if let Err(error) = sync {
        return Err(io::Error::other(format!(
            "Playbit couldn’t finish saving the file. The previous version is at {}. {error}",
            previous.display()
        )));
    }
    if !original.was_displaced(&previous).unwrap_or(false) {
        return Err(io::Error::other(format!(
            "The file changed while Playbit was saving it. The other version is at {}.",
            previous.display()
        )));
    }
    fs::remove_file(&previous)?;
    fs::remove_dir(&recovery)
}

#[allow(unsafe_code, reason = "fcopyfile uses only two live regular-file descriptors.")]
fn copy_metadata(source: &File, destination: &File) -> io::Result<()> {
    // The source must have been opened for writing. The completed data and
    // security metadata are prepared in a private directory before exchange.
    let result = unsafe {
        libc::fcopyfile(
            source.as_raw_fd(),
            destination.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_METADATA,
        )
    };
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[allow(unsafe_code, reason = "renamex_np receives two live, NUL-terminated paths.")]
fn rename(source: &Path, destination: &Path, flags: u32) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())?;
    let destination = CString::new(destination.as_os_str().as_bytes())?;
    let result = unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), flags) };
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn encode(schema: &Schema) -> io::Result<Vec<u8>> {
    struct Output(Vec<u8>);
    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > docdb_schema::MAX_BYTES - self.0.len() {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut output = Output(Vec::new());
    match serde_json::to_writer_pretty(&mut output, schema) {
        Ok(()) => {}
        Err(error) if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) => {
            output.0.clear();
            serde_json::to_writer(&mut output, schema).map_err(|error| {
                if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
                    io::Error::other("The schema exceeds the 1 MiB limit.")
                } else {
                    error.into()
                }
            })?;
        }
        Err(error) => return Err(error.into()),
    }
    if output.0.len() < docdb_schema::MAX_BYTES {
        output.0.push(b'\n');
    }
    Ok(output.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_order_and_extra_properties_and_refuses_to_overwrite_external_edits() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("schema.pbdoc-schema");
        let input = br#"[{"name":"Note","mode":"root","custom":18446744073709551617,"fields":[
            {"key":"caf\u00e9","type":"utf8-string","custom":{"number":1.2345678901234567890}},
            {"key":"count","type":"u8"}]}]"#;
        fs::write(&path, input).expect("fixture");
        let (mut draft, source) = open(path.clone()).expect("load");
        draft.edit_field(0, 1, "revision", crate::docdb_schema::FieldKind::U8).expect("rename");
        let source = save(path.clone(), &draft.schema, Some(&source)).expect("save");
        let (saved, _) = open(path.clone()).expect("reopen");
        assert_eq!(saved.schema[0].extra["custom"].get(), "18446744073709551617");
        assert_eq!(
            saved.schema[0].fields[0].extra["custom"].get(),
            r#"{"number":1.2345678901234567890}"#
        );
        assert_eq!(saved.schema[0].fields[0].key, "café");
        assert_eq!(saved.schema[0].fields[1].key, "revision");
        fs::write(&path, b"[]").expect("external edit");
        assert!(save(path.clone(), &draft.schema, Some(&source)).is_err());
        assert_eq!(fs::read(&path).expect("schema"), b"[]");
    }

    #[test]
    fn keeps_the_file_displaced_by_a_concurrent_atomic_save() {
        // Perform the external replacement between the last preflight check
        // and the same atomic exchange used by the editor.
        let parent = tempfile::tempdir().expect("temporary parent");
        let path = parent.path().join("schema.pbdoc-schema");
        fs::write(&path, b"original").expect("original");
        let original = Original::open(&path, None).expect("snapshot").expect("existing file");
        let directory = tempfile::tempdir_in(parent.path()).expect("staging directory");
        let previous = directory.path().join("previous.pbdoc-schema");
        fs::write(&previous, b"editor version").expect("stage new version");
        original.check_path(&path).expect("final check");

        let other = parent.path().join("other");
        fs::write(&other, b"external version").expect("stage external edit");
        fs::rename(other, &path).expect("publish external edit");
        let result = replace_existing(directory, parent.path(), &path, &original);
        assert!(
            result.expect_err("conflict").to_string().contains("changed while Playbit was saving")
        );
        assert_eq!(fs::read(&path).expect("editor version"), b"editor version");
        assert_eq!(fs::read(previous).expect("recover external version"), b"external version");
    }

    #[test]
    fn saving_to_a_new_destination_never_replaces_a_file_that_appears_after_selection() {
        // Another writer creates the file after an exclusive destination is selected.
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("schema.pbdoc-schema");
        let destination = Destination::open(path.clone(), None).expect("select a new path");
        fs::write(&path, b"other schema").expect("file created concurrently");
        assert!(destination.save(&Arc::default()).is_err());
        assert_eq!(fs::read(path).expect("other file"), b"other schema");
    }

    #[test]
    fn existing_save_preserves_metadata_and_respects_a_write_denial() {
        use std::process::Command;

        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("schema.pbdoc-schema");
        fs::write(&path, b"[]").expect("schema");
        let set_acl = |entry| {
            assert!(
                Command::new("/bin/chmod")
                    .args(["+a", entry])
                    .arg(&path)
                    .status()
                    .expect("set ACL")
                    .success()
            );
        };
        set_acl("everyone deny execute");
        let read_acl = || {
            let output = Command::new("/bin/ls").arg("-le").arg(&path).output().expect("read ACL");
            assert!(output.status.success());
            String::from_utf8(output.stdout)
                .expect("ACL listing")
                .lines()
                .skip(1)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let original_acl = read_acl();
        assert!(original_acl.contains("deny execute"));
        assert!(
            Command::new("/usr/bin/xattr")
                .args(["-w", "com.playbit.test", "preserved"])
                .arg(&path)
                .status()
                .expect("set attribute")
                .success()
        );
        let (mut draft, source) = open(path.clone()).expect("load");
        draft.add_type().expect("edit");
        let source = save(path.clone(), &draft.schema, Some(&source)).expect("save");
        assert_eq!(read_acl(), original_acl);
        let attribute = Command::new("/usr/bin/xattr")
            .args(["-p", "com.playbit.test"])
            .arg(&path)
            .output()
            .expect("read attribute");
        assert!(attribute.status.success());
        assert_eq!(String::from_utf8_lossy(&attribute.stdout).trim_end(), "preserved");

        set_acl("everyone deny write");
        draft.add_type().expect("edit again");
        let failure = save(path.clone(), &draft.schema, Some(&source)).err().expect("write denied");
        assert_eq!(failure.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).expect("unchanged schema"), source.bytes.as_ref());
    }

    #[test]
    fn refuses_names_that_conflict_with_generated_methods_or_types() {
        for input in [
            r#"[{"name":"Vec","mode":"root","fields":[]}]"#,
            r#"[{"name":"Note","mode":"root","fields":[{"key":"root","type":"bytes"}]}]"#,
            r#"[{"name":"Note","mode":"root","fields":[
                {"key":"count","type":"u8"},{"key":"get_count","type":"bytes"}]}]"#,
            r#"[{"name":"Note","mode":"table","fields":[]},
                {"name":"NoteTable","mode":"root","fields":[]}]"#,
        ] {
            let schema = docdb_schema::decode(input.as_bytes()).expect("schema shape");
            assert!(Draft::from_schema(schema).is_err());
        }
    }
}
