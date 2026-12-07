//! Backend-independent root declarations and transactional seed construction.
//! This is trusted host setup, not an app authorization endpoint. The host keeps
//! all new databases private until catalog, credentials and receipt publication
//! succeeds. Callers supply generated IDs before opening the short seed writer.
use super::{
    EntryId, Error, Id, Result,
    object_contract::{Acl, Grant, Permission, Subject},
    volume_index::{DatabaseProtocol, EntryKind, validate_name},
};
use kvdb::{Db, Storage};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io::Write};

/// Includes permissions, database declarations and seed blobs in canonical JSON form.
pub const MAX_ROOT_INITIALIZATION_BYTES: usize = 64 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub struct RootInitialization {
    pub permissions: Acl,
    pub databases: Vec<InitialDatabase>,
    pub blobs: Vec<InitialBlob>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub struct InitialBlob {
    pub id: EntryId,
    pub name: String,
    pub bytes: Vec<u8>,
}
/// Template identities are stable within each new volume. Cross-volume addressing
/// includes the volume ID, so copies of one template remain independent.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub struct InitialDatabase {
    pub id: EntryId,
    pub name: String,
    pub kind: InitialDatabaseKind,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub enum InitialDatabaseKind {
    KvDb {},
    BlobLog {},
}
impl RootInitialization {
    /// The host supplies this group only for the registered session's Shared volume.
    /// Signed app declarations still cannot choose grants for private roles.
    pub(crate) fn volume_permissions(&self, shared: bool) -> Acl {
        if shared {
            Acl {
                grants: vec![Grant {
                    subject: Subject::SessionParticipants,
                    permissions: vec![Permission::Read, Permission::Write],
                }],
            }
        } else {
            self.permissions.clone()
        }
    }

    /// Read a declaration only after bounding its source bytes. Typed callers
    /// receive the same canonical-size check at initialization admission.
    // fuzz: store_contract
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_ROOT_INITIALIZATION_BYTES {
            return Err(Error::LimitExceeded);
        }
        let declaration: Self = serde_json::from_slice(bytes)
            .map_err(|_| Error::InvalidInput("invalid root initialization JSON"))?;
        declaration.fingerprint()?;
        Ok(declaration)
    }
    pub(crate) fn fingerprint(&self) -> Result<[u8; 32]> {
        if self.databases.len().checked_add(self.blobs.len()).is_none_or(|count| count > 64) {
            return Err(Error::LimitExceeded);
        }
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        for database in &self.databases {
            validate_name(&database.name)?;
            if !ids.insert(database.id) || !names.insert(&database.name) {
                return Err(Error::InvalidInput("initial databases need distinct IDs and names"));
            }
        }
        for blob in &self.blobs {
            validate_name(&blob.name)?;
            if !ids.insert(blob.id) || !names.insert(&blob.name) {
                return Err(Error::InvalidInput("initial entries need distinct IDs and names"));
            }
            if blob.bytes.len() > MAX_ROOT_INITIALIZATION_BYTES {
                return Err(Error::LimitExceeded);
            }
        }
        let mut writer = DeclarationHash {
            remaining: MAX_ROOT_INITIALIZATION_BYTES,
            hash: blake3::Hasher::new(),
        };
        serde_json::to_writer(&mut writer, self).map_err(|_| Error::LimitExceeded)?;
        self.permissions.validate()?;
        Ok(*writer.hash.finalize().as_bytes())
    }
}

struct DeclarationHash {
    remaining: usize,
    hash: blake3::Hasher,
}
fn reserve_bytes(remaining: &mut usize, bytes: usize) -> bool {
    if bytes > *remaining {
        return false;
    }
    *remaining -= bytes;
    true
}
impl Write for DeclarationHash {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if !reserve_bytes(&mut self.remaining, bytes.len()) {
            return Err(std::io::Error::other("root initialization exceeds 64 KiB"));
        }
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl InitialDatabase {
    pub fn entry_kind(&self) -> EntryKind {
        EntryKind::KvDb {}
    }
    pub fn protocol(&self) -> DatabaseProtocol {
        match self.kind {
            InitialDatabaseKind::BlobLog {} => DatabaseProtocol::BlobLog,
            InitialDatabaseKind::KvDb {} => DatabaseProtocol::Kvdb,
        }
    }
    /// Prepare the empty backing and its retry receipt in one transaction.
    /// Publication of its index entry and credentials belongs to the host.
    pub fn prepare_backing(
        &self,
        database: &Db<impl Storage>,
        owner: Id,
        wall_time: u64,
    ) -> Result<()> {
        let mut tx = database.begin_write(wall_time)?;
        tx.visit::<Error>(b"", false, |_, _| Err(Error::AlreadyExists("initial database")))?;
        let preparation = (self.preparation_digest(owner)?, tx.root_hash()?);
        tx.local_indexes().put(
            b"initialization/prepared",
            &serde_json::to_vec(&preparation)
                .map_err(|_| Error::Internal("could not encode a root preparation marker"))?,
        )?;
        tx.commit()?;
        Ok(())
    }
    fn preparation_digest(&self, owner: Id) -> Result<[u8; 32]> {
        let bytes = serde_json::to_vec(&(self, owner))
            .map_err(|_| Error::Internal("could not encode root initialization"))?;
        if bytes.len() > MAX_ROOT_INITIALIZATION_BYTES {
            return Err(Error::LimitExceeded);
        }
        Ok(*blake3::hash(&bytes).as_bytes())
    }
    /// A private backing can survive a crash before index publication. Its local
    /// receipt binds both the exact declaration/owner and complete source root.
    #[cfg(any(test, target_arch = "wasm32", feature = "connected-engine"))]
    pub(crate) fn backing_prepared(&self, database: &Db<impl Storage>, owner: Id) -> Result<bool> {
        let snapshot = database.begin_read()?;
        let Some(bytes) = snapshot.local_get(b"initialization/prepared")? else {
            return Ok(false);
        };
        let (digest, root): ([u8; 32], super::ReplicaRoot) = serde_json::from_slice(&bytes)
            .map_err(|_| Error::corrupt("invalid root preparation marker"))?;
        if digest != self.preparation_digest(owner)? || root != snapshot.root_hash()? {
            return Err(Error::AccessDenied("prepared initialization changed"));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
