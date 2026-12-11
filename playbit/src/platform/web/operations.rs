//! Named web host calls. Only admitted C-layout input records cross from the
//! guest's memory through JavaScript into INPUT; scalar arguments stay scalars.
//! Current grants, transactions and changesets stay in Rust.
use super::*;
use crate::runtime::linear_memory::{Memory, input};
impl Host {
    pub(super) fn entry_handle(
        &self,
        memory: &mut Memory<'_>,
        pointer: u32,
        kind: crate::runtime::host::DataKind,
    ) -> Result<(Rc<Volume>, EntryId)> {
        let (handle, _) = input::entry_handle(memory, pointer, None)?;
        work::capabilities(|capabilities| {
            capabilities.volume(crate::capability::Handle(handle.volume), kind.rights()).map(|_| ())
        })?;
        Ok((
            self.volume_handle(handle.volume >> 32, handle.volume as u32)?,
            EntryId::from_bytes(handle.entry_id).map_err(map_error)?,
        ))
    }
}

pub(super) fn call(operation: impl FnOnce(&Host, &mut Memory<'_>) -> Result<()>) -> i32 {
    call_with_limit(LIMIT, operation)
}

pub(super) fn call_with_limit(
    limit: usize,
    operation: impl FnOnce(&Host, &mut Memory<'_>) -> Result<()>,
) -> i32 {
    crate::platform::failure::guard();
    RESULT.with(|result| *result.borrow_mut() = None);
    let mut input = INPUT.lock().expect("mutex is not poisoned");
    if input.len() > limit {
        return Error::LimitExceeded as i32;
    }
    // No guest instruction runs while this synchronous export lends the input.
    let mut memory = Memory { data: &mut input, fuel: None };
    HOST.with(|host| {
        let host = host.borrow();
        operation(host.as_ref().ok_or(Error::Unavailable)?, &mut memory)
    })
    .map_or_else(|error| error as i32, |()| 0)
}

use playbit_api::abi::{data as abi, environment};

// Only one synchronous caller uses these results. Pointers borrow the retained
// arrays until the next named host operation; JavaScript copies them immediately.
thread_local! {
    static RESULT: RefCell<Option<Output>> = const { RefCell::new(None) };
}
enum Record {
    Capabilities(environment::Capabilities),
    Volumes(abi::Volumes),
}
struct Output {
    record: Record,
    _arrays: Arrays,
}
#[derive(Default)]
struct Arrays {
    volumes: Vec<abi::Volume>,
    ranges: Vec<abi::Range>,
    bytes: Vec<u8>,
}
fn extent<T: playbit_api::abi::record::Record>() -> u32 {
    playbit_api::abi::record::extent::<T>(size_of::<T>() as u32)
}
fn publish(record: Record, arrays: Arrays) {
    RESULT.with(|result| *result.borrow_mut() = Some(Output { record, _arrays: arrays }));
}
#[unsafe(no_mangle)]
pub extern "C" fn pb_web_result() -> *const u8 {
    crate::platform::failure::guard();
    RESULT.with(|result| match result.borrow().as_ref().map(|result| &result.record) {
        Some(Record::Capabilities(record)) => std::ptr::from_ref(record).cast(),
        Some(Record::Volumes(record)) => std::ptr::from_ref(record).cast(),
        None => std::ptr::null(),
    })
}
impl Arrays {
    fn bytes(&mut self, bytes: &[u8]) -> Result<abi::Range> {
        if bytes.len() > LIMIT - self.bytes.len() {
            return Err(Error::LimitExceeded);
        }
        let range = abi::Range {
            size: size_of::<abi::Range>() as u32,
            written: extent::<abi::Range>(),
            offset: self.bytes.len() as u32,
            count: bytes.len() as u32,
        };
        self.bytes.extend_from_slice(bytes);
        Ok(range)
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn pb_web_volumes() -> i32 {
    call(|host, _| {
        let mut arrays = Arrays::default();
        let mut files = host.files.borrow_mut();
        files.refresh(host)?;
        for (handle, volume, grant_id) in files.metadata() {
            let name = arrays.bytes(volume.name.as_bytes())?;
            let tags = abi::Range {
                size: size_of::<abi::Range>() as u32,
                written: extent::<abi::Range>(),
                offset: arrays.ranges.len() as u32,
                count: volume.tags.len() as u32,
            };
            for tag in &volume.tags {
                let tag = arrays.bytes(tag.as_bytes())?;
                arrays.ranges.push(tag);
            }
            arrays.volumes.push(abi::Volume {
                size: size_of::<abi::Volume>() as u32,
                written: extent::<abi::Volume>(),
                handle: handle.raw(),
                id: volume.id,
                name_offset: name.offset,
                name_count: name.count,
                tags_offset: tags.offset,
                tags_count: tags.count,
                rights: volume.public_rights().0,
                flags: u32::from(volume.is_root) | volume.backing,
                // Internal metadata only. Guest enumeration acquires aliases
                // after validating the complete destination in JavaScript.
                file: Default::default(),
                grant_id,
                role: volume.role,
            });
        }
        let record = abi::Volumes {
            size: size_of::<abi::Volumes>() as u32,
            written: extent::<abi::Volumes>(),
            revision: files.revision,
            volumes_data: arrays.volumes.as_mut_ptr(),
            volumes_capacity: arrays.volumes.len() as u32,
            volumes_count: arrays.volumes.len() as u32,
            volumes_stride: size_of::<abi::Volume>() as u32,
            tags_data: arrays.ranges.as_mut_ptr(),
            tags_capacity: arrays.ranges.len() as u32,
            tags_count: arrays.ranges.len() as u32,
            tags_stride: size_of::<abi::Range>() as u32,
            bytes_data: arrays.bytes.as_mut_ptr(),
            bytes_capacity: arrays.bytes.len() as u32,
            bytes_count: arrays.bytes.len() as u32,
        };
        publish(Record::Volumes(record), arrays);
        Ok(())
    })
}

// Capability ceilings are memory-only. Catalog authorization below is a
// separate operation because a selected entry may remain readable without it.
#[unsafe(no_mangle)]
pub extern "C" fn pb_web_volume_check(generation: u64, slot: u32, rights: u32) -> i32 {
    call(|_, _| {
        if rights == 0 || rights & !15 != 0 {
            return Err(Error::InvalidArgument);
        }
        let generation = u32::try_from(generation).map_err(|_| Error::StaleHandle)?;
        work::capabilities(|capabilities| {
            capabilities
                .volume(
                    crate::capability::Handle::new(generation, slot),
                    crate::capability::Rights(rights),
                )
                .map(|_| ())
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pb_web_volume_authorize(generation: u64, slot: u32, rights: u32) -> i32 {
    call(|host, _| {
        if rights == 0 || rights & !7 != 0 {
            return Err(Error::InvalidArgument);
        }
        let generation = u32::try_from(generation).map_err(|_| Error::StaleHandle)?;
        work::capabilities(|capabilities| {
            capabilities
                .volume(
                    crate::capability::Handle::new(generation, slot),
                    crate::capability::Rights(rights),
                )
                .map(|_| ())
        })?;
        let volume = host.volume_handle(u64::from(generation), slot)?;
        host.authorize(&volume, None, Permission::Read)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pb_web_entry_authorize(entry: u32) -> i32 {
    call(|host, memory| {
        let (volume, entry) =
            host.entry_handle(memory, entry, crate::runtime::host::DataKind::KvRead)?;
        host.authorize_entry_read(&volume, entry)?;
        Ok(())
    })
}
#[link(wasm_import_module = "opfs")]
unsafe extern "C" {
    // The trusted browser dispatcher reports its actual callback map, including
    // TypeScript-owned operations. This is internal host glue, not a guest ABI.
    fn operation_supported(opcode: u32) -> i32;
}

fn supported(opcode: Opcode) -> bool {
    // SAFETY: the synchronous browser import reads only its callback map; no
    // Rust memory or host export is lent to it or re-entered.
    unsafe { operation_supported(opcode as u32) == 1 }
}

const VIEW_FEATURES: &[&str] = &[
    playbit_api::ui::CANVAS_CLEAR_FEATURE,
    playbit_api::ui::CANVAS_PIXELS_FEATURE,
    playbit_api::abi::input::FEATURE,
    playbit_api::ui::CANVAS_VIEWPORT_FEATURE,
    playbit_api::ui::CANVAS_WINDOW_FEATURE,
    playbit_api::ui::WINDOW_SIZE_CONSTRAINTS_FEATURE,
    playbit_api::ui::WINDOW_STYLE_FEATURE,
];
const VIEW_BYTES_LIMIT: usize = 4 * 1024 * 1024;

pub(super) fn supports(feature: &str) -> bool {
    feature == abi::SESSION_VOLUME_FEATURE
        || feature == abi::AUTOMATIC_VOLUMES_FEATURE
        || feature == environment::DISPLAY_NAMES_FEATURE
        || (VIEW_FEATURES.contains(&feature) && supported(Opcode::ViewSubmit))
        || playbit_api::abi::syscall::REGISTRY
            .iter()
            .any(|(opcode, capability)| *capability == feature && supported(*opcode))
}

#[unsafe(no_mangle)]
pub extern "C" fn pb_web_capabilities() -> i32 {
    call(|host, _| {
        let mut arrays = Arrays::default();
        for (opcode, capability) in playbit_api::abi::syscall::REGISTRY {
            if supported(*opcode) {
                let name = arrays.bytes(capability.as_bytes())?;
                arrays.ranges.push(name);
            }
        }
        if host.has_automatic() {
            let name = arrays.bytes(abi::AUTOMATIC_VOLUMES_FEATURE.as_bytes())?;
            arrays.ranges.push(name);
        }
        if host.session.borrow().shared_volume.is_some() {
            let name = arrays.bytes(abi::SESSION_VOLUME_FEATURE.as_bytes())?;
            arrays.ranges.push(name);
        }
        if supported(Opcode::ViewSubmit) {
            for feature in VIEW_FEATURES {
                let name = arrays.bytes(feature.as_bytes())?;
                arrays.ranges.push(name);
            }
        }
        let name = arrays.bytes(environment::DISPLAY_NAMES_FEATURE.as_bytes())?;
        arrays.ranges.push(name);
        let record = environment::Capabilities {
            size: size_of::<environment::Capabilities>() as u32,
            written: extent::<environment::Capabilities>(),
            names_data: arrays.ranges.as_mut_ptr(),
            names_capacity: arrays.ranges.len() as u32,
            names_count: arrays.ranges.len() as u32,
            names_stride: size_of::<abi::Range>() as u32,
            bytes_data: arrays.bytes.as_mut_ptr(),
            bytes_capacity: arrays.bytes.len() as u32,
            bytes_count: arrays.bytes.len() as u32,
        };
        publish(Record::Capabilities(record), arrays);
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pb_web_host_limit(kind: u32) -> i32 {
    crate::platform::failure::guard();
    HOST.with(|host| {
        if host.borrow().is_none() {
            return Error::Unavailable as i32;
        }
        if kind == playbit_api::abi::environment::HostLimit::ViewBytes as u32 {
            return VIEW_BYTES_LIMIT as i32;
        }
        Error::Unsupported as i32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pb_web_entry_resolve(generation: u64, slot: u32, name: u32, length: u32) -> i32 {
    call(|host, memory| {
        let bytes = memory.admit(
            name,
            length,
            1,
            1,
            playbit_api::abi::files::MAX_FILE_PATH_BYTES as u32,
        )?;
        let name =
            std::str::from_utf8(bytes.bytes(memory.data)).map_err(|_| Error::InvalidArgument)?;
        let checked_generation = u32::try_from(generation).map_err(|_| Error::StaleHandle)?;
        work::capabilities(|capabilities| {
            capabilities
                .volume(
                    crate::capability::Handle::new(checked_generation, slot),
                    crate::capability::Rights::READ,
                )
                .map(|_| ())
        })?;
        let volume = host.volume_handle(generation, slot)?;
        host.authorize(&volume, None, Permission::Read)?;
        let snapshot = crate::store::volume_index::IndexSnapshot::new(
            volume.index.begin_read().map_err(map_error)?,
        );
        let entry = snapshot.lookup(name).map_err(store_error)?;
        host.authorize(&volume, Some(entry.id), Permission::Read)?;
        let mut output = OUTPUT.lock().expect("mutex is not poisoned");
        output.clear();
        output.extend_from_slice(&32u32.to_le_bytes());
        output.extend_from_slice(&32u32.to_le_bytes());
        output.extend_from_slice(
            &playbit_api::abi::dispatch::pack_handle(generation as u32, slot).to_le_bytes(),
        );
        output.extend_from_slice(entry.id.as_bytes());
        output.push(0);
        Ok(())
    })
}
