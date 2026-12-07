use super::*;
use crate::store::{InitialDatabase, InitialDatabaseKind};

const RETAINED: &str = "World has independent local data; its credentials and edits were kept";

impl LocalStore {
    pub(super) fn check_world_candidate(
        &self,
        volume: &Volume,
        credentials: &Credentials,
        scope: &AppScope,
    ) -> Result<()> {
        self.conflicting_hosted_world(WorldRecovery::new(volume, credentials, scope))?
            .map(|_| ())
            .ok_or(Error::AccessDenied("World recovery binding differs"))
    }

    pub(super) fn check_provisional_seed(&self, id: Id, scope: &AppScope) -> Result<EntryId> {
        let AppScope::World { build, initialization, .. } = scope else {
            return Err(Error::AccessDenied(RETAINED));
        };
        let index = self.db(id, DatabaseId::Index)?;
        let snapshot = volume_index::IndexSnapshot::new(index.begin_read()?);
        let page = snapshot.source_headers(None, 2)?;
        let [header] = page.entries.as_slice() else { return Err(Error::AccessDenied(RETAINED)) };
        let entry = snapshot.live_entry(header.id)?.info;
        if page.next.is_some()
            || entry.protocol != Some(volume_index::DatabaseProtocol::BlobLog)
            || entry.origin.installation != self.installation()
            || entry.initial_permissions != EntryAcl::Inherit
            || entry.namespace.parent.is_some()
        {
            return Err(Error::AccessDenied(RETAINED));
        }
        let mut keys = entry_policy_keys(Some(build))?;
        keys.push(volume_index::entry_key(header.id).to_vec());
        keys.sort();
        let tx = index.begin_read()?;
        let clock = snapshot.created_clock(header.id)?;
        let mut last = Vec::new();
        for key in keys {
            if tx.next_source_key(&last, !last.is_empty())?.as_ref() != Some(&key)
                || !tx.get_with_clock(&key)?.is_some_and(|(actual, _)| actual.as_u64() == clock)
            {
                return Err(Error::AccessDenied(RETAINED));
            }
            last = key;
        }
        if tx.next_source_key(&last, true)?.is_some() {
            return Err(Error::AccessDenied(RETAINED));
        }
        let log = InitialDatabase {
            id: header.id,
            name: entry.name,
            kind: InitialDatabaseKind::BlobLog {},
        };
        let backing = self.db(id, DatabaseId::Entry(log.id))?;
        if backing.begin_read()?.root_hash()?.is_some()
            || !log.backing_prepared(&backing, self.account.id)?
            || self.db(id, DatabaseId::Revocations)?.begin_read()?.root_hash()?.is_some()
        {
            return Err(Error::AccessDenied(RETAINED));
        }
        let policy = MetadataPolicy::read(&index)?;
        let declaration = RootInitialization {
            permissions: policy.permissions,
            databases: vec![log],
            blobs: vec![],
        };
        if declaration.fingerprint()? != *initialization {
            return Err(Error::AccessDenied(RETAINED));
        }
        self.check_seed_files(id, header.id)?;
        Ok(header.id)
    }

    fn check_seed_files(&self, id: Id, log: EntryId) -> Result<()> {
        let files = [DatabaseId::Index, DatabaseId::Revocations, DatabaseId::Entry(log)]
            .map(DatabaseId::file_name);
        let dir = self.path.join(crate::paths::VOLUMES).join(id.to_string());
        let mut count = 0;
        for item in fs::read_dir(dir).map_err(io)? {
            let item = item.map_err(io)?;
            if !item.file_type().map_err(io)?.is_file()
                || !files.iter().any(|name| item.file_name() == name.as_str())
            {
                return Err(Error::AccessDenied(RETAINED));
            }
            count += 1;
        }
        let profile = self.metadata.begin_read()?;
        for prefix in [format!("durable/{id}/"), format!("entry-durable/{id}/")] {
            if profile
                .next_key(prefix.as_bytes(), false)?
                .is_some_and(|k| k.starts_with(prefix.as_bytes()))
            {
                return Err(Error::AccessDenied(RETAINED));
            }
        }
        if count != files.len() {
            return Err(Error::AccessDenied(RETAINED));
        }
        Ok(())
    }
}
