//! Typed host service contract and app context, independent of VM memory.
//!
//! Hosts bind a verified principal and recheck current store authority for
//! every operation. Runtime capability handles add an instance-scoped ceiling;
//! app-supplied IDs never establish authority. All work here is bounded local
//! work; long operations use generation-scoped completion notifications.

use std::collections::{BTreeMap, BTreeSet};

use playbit_api::abi::syscall::{Error as HostError, Id, Opcode};
pub type HostResult<T> = Result<T, HostError>;

mod data;
pub mod files;
mod generation;
#[cfg(any(target_arch = "wasm32", feature = "wasm-runtime", feature = "native-runtime"))]
pub(crate) use data::kv_stored_root;
#[cfg(feature = "app-host")]
pub use data::{ArchivedDataCall, ArchivedDataOperation};
pub use data::{DataCall, DataKind, DataOperation, DataResult};
/// Retained owned request/result payload per guest; transport credit is separate.
pub const MAX_RETAINED_DATA_BYTES: usize = 16 * 1024 * 1024;

/// Complete database identity in the volume addressing context. No authority is
/// carried by this value; every host operation checks the current entry ACL.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct EntryAddress {
    pub volume_id: Id,
    pub entry_id: [u8; 15],
}

pub use crate::capability::Rights as VolumeRights;

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(
    feature = "app-host",
    derive(serde::Serialize, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub struct AvailableVolume {
    /// One validated backing kind, using the public Volume flag encoding.
    pub backing: u32,
    /// Consent incarnation used by trusted File root admission, including a
    /// captured publisher World's source authority. Zero denotes a stable binding.
    #[cfg_attr(feature = "app-host", serde(with = "crate::identifier::serde"))]
    pub source_epoch: [u8; 16],
    #[cfg_attr(feature = "app-host", serde(with = "crate::identifier::serde"))]
    pub id: Id,
    pub name: String,
    pub tags: Vec<String>,
    pub rights: VolumeRights,
    pub is_root: bool,
    /// Public ABI VolumeRole tag, or zero for an explicit/embedding mount.
    pub role: u32,
}

impl AvailableVolume {
    pub(crate) fn data_rights(&self) -> VolumeRights {
        self.rights.for_data()
    }
    #[cfg(any(target_arch = "wasm32", feature = "wasm-runtime", feature = "native-runtime"))]
    pub(crate) fn public_rights(&self) -> VolumeRights {
        VolumeRights(self.rights.0 & VolumeRights::ALL.0)
    }
}

impl VolumeRights {
    /// Internal admission to an entry-addressed KV mutation. The store checks
    /// the current entry ACL. Guest-visible volume and file rights stay separate.
    pub(crate) const KV_WRITE: Self = Self(8);

    pub(crate) const fn for_data(self) -> Self {
        if self.contains(Self::WRITE) { Self(self.0 | Self::KV_WRITE.0) } else { self }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Identity {
    pub display_name: String,
    pub account_id: Id,
    pub is_service: bool,
    pub device_id: Id,
    pub instance_id: Id,
    pub session_id: Option<[u8; 32]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Participant {
    pub display_name: String,
    pub account_id: Id,
    pub device_id: Id,
    pub instance_id: Id,
    pub build_id: [u8; 32],
}

#[derive(Clone, Debug)]
pub struct GuestContext {
    /// Private display label supplied with this app's admitted package.
    pub app_name: String,
    /// Exact admitted package identity; unavailable for bare embedding.
    pub app_build: Option<[u8; 32]>,
    pub identity: Identity,
    pub volumes: Vec<AvailableVolume>,
    pub startup_arguments: BTreeMap<String, String>,
    pub trace_catalog: Option<std::sync::Arc<[u8]>>,
    pub required_capabilities: BTreeSet<String>,
    pub participants: Vec<Participant>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(
    feature = "app-host",
    derive(
        serde::Serialize,
        serde::Deserialize,
        rkyv::Archive,
        rkyv::Serialize,
        rkyv::Deserialize
    )
)]
pub struct FileChunk {
    pub total_bytes: u64,
    pub bytes: Vec<u8>,
}

/// Scoped source and existing blob destination. Mount handles are resolved by the
/// runtime; the host must recheck current entry authority before copying.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileCopyRequest {
    pub source: EntryAddress,
    pub destination: EntryAddress,
}

/// An explicitly selected blob. Selection confers no mount or Read grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileSelection {
    pub address: EntryAddress,
}

/// Local bounded operations only: do not wait for network I/O in a syscall.
/// Return WouldBlock/Unavailable and arrange a generation-scoped event instead.
/// The advertised set must contain only host operations actually implemented.
///
/// A host belongs to its execution adapter's owning thread. Native apps may
/// directly own thread-affine platform resources; adapters that move hosts must
/// impose Send at that transfer boundary instead of on every implementation.
pub trait Host {
    /// Shared frontend/helper quota, established before admitting backend roots.
    /// File-enabled hosts retain and return the same capacity for their lifetime.
    fn file_capacity(&self) -> std::sync::Arc<files::capacity::Capacity> {
        std::sync::Arc::new(files::capacity::Capacity::default())
    }

    /// Return the complete already-admitted root set (at most MAX_VOLUMES).
    /// Unchanged roots retain their engine/grant IDs; replacing rights requires
    /// fresh IDs and a File credit reserved before backend creation. New handles transfer to the runtime even if batch validation
    /// fails, and are discarded there. Existing handles remain runtime-owned.
    /// This callback only moves bounded memory; filesystem and namespace
    /// admission happen outside guest turns.
    fn file_roots(&mut self, _volumes: &[AvailableVolume]) -> HostResult<Vec<files::Root>> {
        Ok(Vec::new())
    }
    /// Allocate before any guest execution. A remote adapter obtains this from
    /// the parent, so a new child process cannot reuse an old generation.
    fn allocate_generation(&mut self) -> HostResult<u32> {
        generation::allocate()
    }

    /// Invitation seed for this instance's admitted session, captured before guest turns.
    /// Embedders with only a public session identity may leave the seed unavailable.
    fn session_key_secret(&self) -> HostResult<Option<[u8; 16]>> {
        Ok(None)
    }

    fn supported_operations(&self) -> &[Opcode];
    /// Presentation features are admitted independently of syscall identities.
    fn supported_features(&self) -> &[&str] {
        &[]
    }
    /// Only a local presentation owner may enable sound output.
    fn supports_audio(&self) -> bool {
        false
    }
    /// Existing owner readiness wake, used after audio device initialization.
    /// No guest code runs on the device worker.
    fn audio_wake(&self) -> Option<std::sync::Arc<dyn Fn() + Send + Sync>> {
        None
    }
    fn retire_channels(&mut self, _instance: Id) {}
    fn channel_consumed(
        &mut self,
        _recipient: Id,
        _account: Id,
        _sender: Id,
        _message: Id,
    ) -> HostResult<()> {
        Ok(())
    }

    /// Own a bounded request and enqueue it without doing I/O on this thread.
    /// Tokens never repeat within the generation. Notify data readiness after
    /// storing a terminal result; ordinary exchange closure does not retire
    /// this logical operation. Admitted mutations survive guest disposal.
    fn begin_data(&mut self, _generation: u64, _call: std::sync::Arc<DataCall>) -> HostResult<u64> {
        Err(HostError::Unsupported)
    }

    /// Inspect retained memory only. Recheck the locally applied policy epoch
    /// before delivery. WouldBlock retains the operation. Do not retry I/O here,
    /// including after a lost reply with an uncertain mutation outcome.
    fn peek_data(&mut self, _token: u64) -> HostResult<std::sync::Arc<DataResult>> {
        Err(HostError::Unsupported)
    }

    /// Finish an online append during teardown and retire an offline wait.
    fn drain_bloblog_append(&mut self, _token: u64) {}

    /// Release local request/result credit. This does not cancel engine-owned
    /// work or perform I/O. Hosts implementing begin_data own this lifecycle.
    fn release_data(&mut self, _token: u64) {}

    /// File admission and delivery touch retained memory only. The host orders
    /// submissions on each File and retains accepted mutations after disposal.
    fn begin_file(
        &mut self,
        _generation: u64,
        _call: std::sync::Arc<files::Call>,
        _retention: files::capacity::Retention,
    ) -> HostResult<u64> {
        Err(HostError::Unsupported)
    }
    fn peek_file(&mut self, _token: u64) -> HostResult<std::sync::Arc<files::Output>> {
        Err(HostError::Unsupported)
    }
    /// `claimed` transfers a returned File/List/recovery capability. Otherwise
    /// dispose it, including results that arrive after this call.
    fn release_file(&mut self, _token: u64, _claimed: bool) {}
    /// Enqueue descriptor cleanup without waiting. The runtime retires its local
    /// capability first. Accepted normal closes are never replaced by discard.
    fn discard_file(
        &mut self,
        _file: u64,
        _list: bool,
        _retention: files::capacity::Retention,
    ) -> HostResult<()> {
        Err(HostError::Unsupported)
    }

    /// Maximum encoded scene bytes, captured before app callbacks. The runtime
    /// rejects larger submissions before decoding or retaining the scene.
    /// Renderer feature, node and text admission remain separate constraints.
    fn view_bytes_limit(&self) -> u32 {
        playbit_api::abi::syscall::MAX_CALL_BYTES as u32
    }

    fn bloblog_append(
        &mut self,
        _entry: EntryAddress,
        _append_id: Id,
        _blobs: &[Vec<u8>],
    ) -> HostResult<crate::store::bloblog::Cursor> {
        Err(HostError::Unsupported)
    }
    fn bloblog_read_chunk(
        &mut self,
        _entry: EntryAddress,
        _cursor: Option<&crate::store::bloblog::Cursor>,
        _offset: u64,
    ) -> HostResult<Vec<u8>> {
        Err(HostError::Unsupported)
    }
    fn bloblog_read(
        &mut self,
        _entry: EntryAddress,
        _cursor: Option<&crate::store::bloblog::Cursor>,
    ) -> HostResult<crate::store::bloblog::Page> {
        Err(HostError::Unsupported)
    }
    fn kv_keys(
        &mut self,
        _entry: EntryAddress,
        _after: Option<&[u8]>,
        _root: Option<crate::store::key_value::Root>,
        _limit: u32,
    ) -> HostResult<crate::store::key_value::Page> {
        Err(HostError::Unsupported)
    }
    fn kv_read(
        &mut self,
        _entry: EntryAddress,
        _key: &[u8],
        _offset: u64,
        _limit: u32,
        _root: Option<crate::store::key_value::Root>,
    ) -> HostResult<crate::store::key_value::Chunk> {
        Err(HostError::Unsupported)
    }
    fn kv_put(&mut self, _entry: EntryAddress, _key: &[u8], _value: &[u8]) -> HostResult<()> {
        Err(HostError::Unsupported)
    }
    fn kv_delete(&mut self, _entry: EntryAddress, _key: &[u8]) -> HostResult<()> {
        Err(HostError::Unsupported)
    }
    fn resolve_entry(&mut self, _volume: Id, _name: &str) -> HostResult<[u8; 15]> {
        Err(HostError::Unsupported)
    }
    /// Enqueue a bounded copy worker; never wait for network or file transfer
    /// here. Tokens are unique within this operation kind and guest generation,
    /// including completed work. A destination object must already exist.
    fn begin_file_copy(&mut self, _generation: u64, _request: FileCopyRequest) -> HostResult<u64> {
        Err(HostError::Unsupported)
    }
    /// Inspect a local result and recheck delivery-time authorization. Success
    /// returns the original destination entry ID; WouldBlock retains the work.
    fn poll_file_copy(&mut self, _token: u64) -> HostResult<[u8; 15]> {
        Err(HostError::Unsupported)
    }
    /// Enqueue native selection without blocking or opening native UI here.
    /// Tokens must be unique within this kind and generation, including finished
    /// work. The native host obtains explicit user selection or cancellation.
    fn begin_file_selection(&mut self, _generation: u64) -> HostResult<u64> {
        Err(HostError::Unsupported)
    }
    /// Inspect a local result. None means user cancellation. Before returning a
    /// file, recheck its current entry Read permission.
    /// Selection must not implicitly add a guest mount or broaden access.
    fn poll_file_selection(&mut self, _token: u64) -> HostResult<Option<FileSelection>> {
        Err(HostError::Unsupported)
    }
    fn file_metadata(&mut self, _address: EntryAddress) -> HostResult<(u64, [u8; 32])> {
        Err(HostError::Unsupported)
    }
    fn read_file(
        &mut self,
        _address: EntryAddress,
        _offset: u64,
        _limit: u32,
    ) -> HostResult<FileChunk> {
        Err(HostError::Unsupported)
    }
    fn write_file(&mut self, _address: EntryAddress, _bytes: &[u8]) -> HostResult<()> {
        Err(HostError::Unsupported)
    }
}
