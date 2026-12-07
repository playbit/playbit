//! Fixed-layout volume records for operation arguments/results.
//! Output ranges index caller-owned arrays, never host memory.
use super::operations::Context;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(transparent)]
pub struct VolumeHandle(pub u64);
impl VolumeHandle {
    pub const fn new(generation: u32, slot: u32) -> Self {
        Self(super::dispatch::pack_handle(generation, slot))
    }
    pub const fn generation(self) -> u32 {
        (self.0 >> 32) as u32
    }
    pub const fn slot(self) -> u32 {
        self.0 as u32
    }
}

/// A stable entry ID inside an instance-scoped volume capability. The ID names
/// data and never adds authority; hosts recheck entry permissions on each call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct EntryHandle {
    pub size: u32,
    pub written: u32,
    pub volume: u64,
    pub entry_id: [u8; 15],
    pub reserved: u8,
}
impl EntryHandle {
    pub const fn volume_handle(&self) -> VolumeHandle {
        let (generation, slot) = super::dispatch::unpack_handle(self.volume);
        VolumeHandle::new(generation, slot)
    }
    pub fn valid(&self) -> bool {
        self.reserved == 0 && self.entry_id.iter().any(|byte| *byte != 0)
    }
}

/// # Safety
/// Context and all pointers obey the borrowed operation contract in playbit/sys/abi.h.
#[inline]
#[allow(unsafe_code, reason = "Typed lowering to the scalar C syscall boundary.")]
pub unsafe fn pb_entry_resolve_begin(
    context: *mut Context,
    volume: VolumeHandle,
    name: *const u8,
    length: u32,
) -> i64 {
    // SAFETY: the caller supplies valid native pointers or guest offsets for this call.
    unsafe {
        super::invocation::invoke(
            context,
            super::syscall::Opcode::EntryResolveBegin as u32,
            [volume.0, name as usize as u64, length as u64, 0, 0, 0],
        )
    }
}

/// # Safety
/// Context and the disjoint writable entry obey the borrowed C contract.
#[inline]
#[allow(unsafe_code, reason = "Typed lowering to the scalar C syscall boundary.")]
pub unsafe fn pb_entry_resolve_take(
    context: *mut Context,
    handle: super::pending::OperationHandle,
    output: *mut EntryHandle,
) -> i64 {
    // SAFETY: the caller owns the live output and context for this call.
    unsafe {
        super::invocation::invoke(
            context,
            super::syscall::Opcode::EntryResolveTake as u32,
            [handle.0, output as usize as u64, 0, 0, 0, 0],
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct Range {
    pub size: u32,
    pub written: u32,
    pub offset: u32,
    pub count: u32,
}
pub const VOLUME_ROOT: u32 = 1;
pub const VOLUME_BACKING_MASK: u32 = 0xff00;
pub const VOLUME_PLAYBIT: u32 = 0x100;
pub const VOLUME_HOST_FS: u32 = 0x200;
pub const VOLUME_BUNDLE: u32 = 0x300;
pub const SESSION_VOLUME_FEATURE: &str = "session-volume.v1";
pub const AUTOMATIC_VOLUMES_FEATURE: &str = "automatic-volumes.v1";

/// Host-assigned automatic scope. Zero in the ABI means an explicit mount.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum VolumeRole {
    Root = 1,
    Session = 2,
    User = 3,
    UserSession = 4,
    Local = 5,
    LocalSession = 6,
}
impl VolumeRole {
    pub const fn from_raw(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Root),
            2 => Some(Self::Session),
            3 => Some(Self::User),
            4 => Some(Self::UserSession),
            5 => Some(Self::Local),
            6 => Some(Self::LocalSession),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct Volume {
    pub size: u32,
    pub written: u32,
    pub handle: u64,
    pub id: [u8; 16],
    pub name_offset: u32,
    pub name_count: u32,
    pub tags_offset: u32,
    pub tags_count: u32,
    pub rights: u32,
    pub flags: u32,
    pub file: u64,
    pub grant_id: [u8; 16],
    pub role: u32,
}
#[derive(Clone, Copy, Debug)]
pub struct Buffer<T> {
    pub data: *mut T,
    pub capacity: u32,
    pub count: u32,
    pub stride: u32,
}

impl<T> Buffer<T> {
    pub const fn new(data: *mut T, capacity: u32) -> Self {
        Self { data, capacity, count: 0, stride: core::mem::size_of::<T>() as u32 }
    }
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Volumes {
    pub size: u32,
    pub written: u32,
    pub revision: u64,
    pub volumes_data: *mut Volume,
    pub volumes_capacity: u32,
    pub volumes_count: u32,
    pub volumes_stride: u32,
    pub tags_data: *mut Range,
    pub tags_capacity: u32,
    pub tags_count: u32,
    pub tags_stride: u32,
    pub bytes_data: *mut u8,
    pub bytes_capacity: u32,
    pub bytes_count: u32,
}

/// # Safety
/// Context and all pointers obey the borrowed operation contract in playbit/sys/abi.h.
#[inline]
#[allow(unsafe_code, reason = "Typed lowering to the scalar C syscall boundary.")]
pub unsafe fn pb_volumes(context: *mut Context, output: *mut Volumes) -> i64 {
    // SAFETY: the caller supplies valid native pointers or guest offsets for this call.
    unsafe {
        super::invocation::invoke(
            context,
            super::syscall::Opcode::AvailableVolumes as u32,
            [output as usize as u64, 0, 0, 0, 0, 0],
        )
    }
}

/// Register one root-set notification after `revision`. Re-register after enumeration.
/// # Safety
/// Context obeys the borrowed C operation contract.
#[inline]
#[allow(unsafe_code, reason = "Typed lowering to the scalar C syscall boundary.")]
pub unsafe fn pb_volumes_observe(context: *mut Context, revision: u64) -> i64 {
    // SAFETY: the caller supplies a live context; there are no borrowed buffers.
    unsafe {
        super::invocation::invoke(
            context,
            super::syscall::Opcode::VolumesObserve as u32,
            [revision, 0, 0, 0, 0, 0],
        )
    }
}

impl Default for EntryHandle {
    fn default() -> Self {
        Self {
            size: core::mem::size_of::<Self>() as u32,
            written: 0,
            volume: 0,
            entry_id: [0; 15],
            reserved: 0,
        }
    }
}

super::record::record!(EntryHandle, 32, { volume: u64, entry_id: [u8; 15], reserved: u8 });

impl Default for Range {
    fn default() -> Self {
        Self { size: core::mem::size_of::<Self>() as u32, written: 0, offset: 0, count: 0 }
    }
}

super::record::record!(Range, 16, { offset: u32, count: u32 });

impl Default for Volume {
    fn default() -> Self {
        Self {
            size: core::mem::size_of::<Self>() as u32,
            written: 0,
            handle: 0,
            id: [0; 16],
            name_offset: 0,
            name_count: 0,
            tags_offset: 0,
            tags_count: 0,
            rights: 0,
            flags: 0,
            file: 0,
            grant_id: [0; 16],
            role: 0,
        }
    }
}

super::record::record!(Volume, 80, { handle: u64, id: [u8; 16], name_offset: u32, name_count: u32, tags_offset: u32, tags_count: u32, rights: u32, flags: u32, file: u64, grant_id: [u8; 16], role: u32 });

super::record::record!(Volumes, if cfg!(target_pointer_width = "64") { 80 } else { 64 }, { revision: u64, volumes_data: *mut Volume, volumes_capacity: u32, volumes_count: u32, volumes_stride: u32, tags_data: *mut Range, tags_capacity: u32, tags_count: u32, tags_stride: u32, bytes_data: *mut u8, bytes_capacity: u32, bytes_count: u32 });
