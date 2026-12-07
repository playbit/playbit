//! Only a committed account tombstone authorizes reclaiming this installation's
//! volume backings. Shared content, recovery credentials and the tombstone have
//! independent lifetimes. Interrupted batches leave the same local intent.
use super::*;

const PREFIX: &str = "reclaim-volume/";

pub(super) fn intent(volume: Id) -> String {
    format!("{PREFIX}{volume}")
}

#[cfg(any(
    test,
    feature = "process",
    feature = "ios",
    all(target_os = "ios", feature = "file-provider")
))]
impl LocalStore {
    /// Release the metadata snapshot before touching any files. Appending NUL
    /// seeks just past the last full key even after its row has been removed.
    pub(crate) fn next_volume_reclamation(&self, after: Option<Id>) -> Result<Option<Id>> {
        let start = after.map(|id| format!("{}\0", intent(id)));
        let snapshot = self.metadata.begin_read()?;
        let mut rows = snapshot.iter_from(start.as_deref().unwrap_or(PREFIX).as_bytes());
        let Some((key, value)) = rows.next().transpose()? else { return Ok(None) };
        let Some(suffix) = key.strip_prefix(PREFIX.as_bytes()) else { return Ok(None) };
        if !value.is_empty() {
            return Err(Error::corrupt("invalid volume reclamation intent"));
        }
        let text = std::str::from_utf8(suffix).map_err(|_| Error::corrupt("invalid volume ID"))?;
        Ok(Some(Id::parse(text)?))
    }

    /// The volume directory contains a flat set of named databases. No
    /// profile writer is held during backend retirement, unlink or directory
    /// sync. Each turn relinquishes the gate after at most 16 unlinks.
    pub(crate) fn reclaim_volume_backings(&self, volume: Id) -> Result<bool> {
        use rustix::fs::{AtFlags, Dir, Mode, OFlags, openat, unlinkat};
        const FILES_PER_TURN: usize = 16;
        let key = intent(volume);
        let gate = self.volume_operation(volume)?;
        let _guard = gate.try_lock().map_err(|error| match error {
            operation_gate::TryLockError::WouldBlock => {
                Error::LocalContention("volume backing is still in use")
            }
            operation_gate::TryLockError::Poisoned => Error::Internal("volume gate is poisoned"),
        })?;
        let read = self.metadata.begin_read()?;
        if !read.has(key.as_bytes())? {
            return Ok(true);
        }
        if !read.has(format!("deleted-volume/{volume}").as_bytes())? {
            return Err(Error::corrupt("volume reclamation requires a permanent account deletion"));
        }
        drop(read);
        self.retire_app_volume_backings(volume, &[])?;
        if !self.reclaim_volume_blob_uploads(volume, FILES_PER_TURN)? {
            return Ok(false);
        }
        let parent = fs::File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(self.path.join(crate::paths::VOLUMES))
            .map_err(io)?;
        let name = volume.to_string();
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match openat(&parent, name.as_str(), flags, Mode::empty()) {
            Ok(directory) => {
                let files = Dir::read_from(&directory).map_err(|e| io(e.into()))?;
                let mut removed = 0;
                for entry in files {
                    let entry = entry.map_err(|e| io(e.into()))?;
                    let file = entry.file_name();
                    if file == c"." || file == c".." {
                        continue;
                    }
                    // Never descend into a directory or follow a link.
                    unlinkat(&directory, file, AtFlags::empty()).map_err(|e| io(e.into()))?;
                    removed += 1;
                    if removed == FILES_PER_TURN {
                        return Ok(false);
                    }
                }
                match unlinkat(&parent, name.as_str(), AtFlags::REMOVEDIR) {
                    Ok(()) => {}
                    // A directory iterator may skip entries when it is modified.
                    Err(rustix::io::Errno::NOTEMPTY) if removed != 0 => return Ok(false),
                    Err(error) => return Err(io(error.into())),
                }
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(io(error.into())),
        }
        parent.sync_all().map_err(io)?;
        let _profile = self.lock_profile()?;
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        tx.del(key.as_bytes())?;
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests own isolated stores and fixture files.")]
mod tests {
    use super::*;

    #[test]
    fn interrupted_reclamation_resumes_without_touching_a_shared_blob() {
        use crate::store::volume_index::EntryAddress;
        let profile = tempfile::tempdir().unwrap();
        let store = LocalStore::open(profile.path()).unwrap();
        store.set_cache_budget(0).unwrap();
        let target = store.create_volume("Target", false).unwrap().id;
        let retained = store.create_volume("Retained", false).unwrap().id;
        let owner = Access::owner(store.account.id);
        for volume in [target, retained] {
            store.create_blob(&owner, volume, "shared", b"identical content").unwrap();
        }
        let unrelated = store.create_blob(&owner, retained, "another", b"independent").unwrap();
        let unique = store.create_blob(&owner, target, "unique", b"never uploaded").unwrap();
        let unique_version = store
            .blob_version(&owner, EntryAddress { volume: target, entry: unique.id }, None)
            .unwrap();
        let unique_file = store.blob_path(&unique_version.digest, false);
        let reader = store.lease_blob_version(&owner, &unique_version).unwrap();
        let files = profile.path().join(crate::paths::VOLUMES).join(target.to_string());
        // An open backing defers deletion. More than a batch of files then
        // leaves an interrupted pass with both a permanent fence and work.
        let index = store.db(target, crate::store::DatabaseId::Index).unwrap();
        for _ in 0..17 {
            store
                .create_database(
                    &owner,
                    target,
                    &Id::generate().unwrap().to_string(),
                    crate::store::volume_index::EntryKind::KvDb {},
                )
                .unwrap();
        }
        store.delete_volume(target).unwrap();
        assert!(matches!(store.reclaim_volume_backings(target), Err(Error::LocalContention(_))));
        drop(index);
        assert!(matches!(store.reclaim_volume_backings(target), Err(Error::LocalContention(_))));
        assert!(unique_file.is_file());
        drop(reader);
        assert!(!store.reclaim_volume_backings(target).unwrap());
        assert!(!unique_file.exists());
        assert!(files.is_dir());
        drop(store);
        let store = LocalStore::open(profile.path()).unwrap();
        assert!(store.volume_deleted(target).unwrap());
        assert_eq!(store.next_volume_reclamation(None).unwrap(), Some(target));
        assert!(!store.reclaim_volume_backings(target).unwrap());
        assert!(store.reclaim_volume_backings(target).unwrap());
        assert!(!files.exists());
        assert_eq!(store.next_volume_reclamation(None).unwrap(), None);
        let shared = store.resolve_entry(&owner, retained, "shared").unwrap();
        assert_eq!(
            store.read_blob_entry(&owner, retained, shared.id).unwrap(),
            b"identical content"
        );
        assert_eq!(store.read_blob_entry(&owner, retained, unrelated.id).unwrap(), b"independent");
    }
}
