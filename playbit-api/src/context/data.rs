//! Borrowed object inputs and caller-owned output storage. Volume roots are owned.
extern crate alloc;
use super::{Context, Error, buffer, range, status};
use crate::abi::{data as ffi, syscall::Id};

pub use ffi::VolumeHandle;
impl Context<'_> {
    /// Request one VolumesChanged event if roots change after this enumeration.
    /// A change already observed by the host is reported without a polling loop.
    pub fn observe_volumes(&mut self, revision: u64) -> Result<(), Error> {
        // SAFETY: Context owns the live host binding; no guest memory is borrowed.
        status(unsafe { ffi::pb_volumes_observe(self.raw.as_ptr(), revision) })
    }

    pub fn begin_resolve_entry(
        &mut self,
        volume: VolumeHandle,
        name: &str,
    ) -> Result<super::OperationHandle, Error> {
        if name.is_empty() || name.len() > crate::abi::files::MAX_FILE_PATH_BYTES {
            return Err(Error::InvalidArgument);
        }
        // SAFETY: the context and borrowed input spans remain live and stable for this call.
        let result = unsafe {
            ffi::pb_entry_resolve_begin(self.raw.as_ptr(), volume, name.as_ptr(), name.len() as u32)
        };
        super::pending::admitted(result)
    }

    pub fn take_resolve_entry(
        &mut self,
        handle: super::OperationHandle,
    ) -> Result<super::Completion<ffi::EntryHandle>, Error> {
        let mut output = ffi::EntryHandle::default();
        // SAFETY: the initialized output is exclusively borrowed for this take.
        let result = unsafe { ffi::pb_entry_resolve_take(self.raw.as_ptr(), handle, &mut output) };
        if result == Error::WouldBlock as i64 {
            return Ok(super::Completion::Pending);
        }
        status(result)?;
        if output.volume_handle().slot() == 0 || !output.valid() {
            return Err(Error::Internal);
        }
        Ok(super::Completion::Ready(output))
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadError {
    Host(Error),
    BufferTooSmall { records: usize, values: usize, bytes: usize },
}
impl From<Error> for ReadError {
    fn from(value: Error) -> Self {
        Self::Host(value)
    }
}
pub struct Volumes<'a> {
    pub revision: u64,
    files: alloc::vec::Vec<Option<super::File>>,
    records: &'a [ffi::Volume],
    tags: &'a [ffi::Range],
    bytes: &'a [u8],
}
pub struct Volume<'a> {
    pub grant_id: Id,
    pub backing: u32,
    pub handle: VolumeHandle,
    pub id: Id,
    pub name: &'a str,
    pub rights: u32,
    pub is_root: bool,
    pub role: Option<ffi::VolumeRole>,
    tags: &'a [ffi::Range],
    bytes: &'a [u8],
}
impl<'a> Volume<'a> {
    pub fn tags(&self) -> impl ExactSizeIterator<Item = &'a str> + '_ {
        self.tags.iter().map(|tag| {
            core::str::from_utf8(range(self.bytes, *tag).expect("validated tag range"))
                .expect("validated tag UTF-8")
        })
    }
}
impl<'a> Volumes<'a> {
    pub fn volume(&self, role: ffi::VolumeRole) -> Option<Volume<'a>> {
        self.iter().find(|volume| volume.role == Some(role))
    }
    /// Transfer the selected scope's independently owned File root.
    pub fn take_volume_file(&mut self, role: ffi::VolumeRole) -> Option<super::File> {
        let index = self.records.iter().position(|volume| volume_role(volume) == Some(role))?;
        self.take_file(index)
    }
    /// Transfer one independently owned root out of this enumeration.
    pub fn take_file(&mut self, index: usize) -> Option<super::File> {
        self.files.get_mut(index)?.take()
    }
    pub fn file(&self, index: usize) -> Option<&super::File> {
        self.files.get(index)?.as_ref()
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = Volume<'a>> + '_ {
        self.records.iter().map(|volume| Volume {
            grant_id: volume.grant_id,
            backing: volume.flags & ffi::VOLUME_BACKING_MASK,
            handle: volume.handle(),
            id: volume.id,
            name: core::str::from_utf8(
                range(self.bytes, volume.name()).expect("validated volume name"),
            )
            .expect("validated name UTF-8"),
            rights: volume.rights,
            is_root: volume.flags & ffi::VOLUME_ROOT != 0,
            role: volume_role(volume),
            tags: range(self.tags, volume.tags()).expect("validated volume tags"),
            bytes: self.bytes,
        })
    }
}
impl Context<'_> {
    pub fn available_volumes<'a>(
        &mut self,
        records: &'a mut [ffi::Volume],
        tags: &'a mut [ffi::Range],
        bytes: &'a mut [u8],
    ) -> Result<Volumes<'a>, ReadError> {
        // Probe metadata without allocating handles, then reserve ownership for
        // the whole result. Restrict the real call to that count: a concurrent
        // grant-set increase reports BufferTooSmall instead of transferring
        // unreserved roots. Metadata and roots still come from one actual call.
        let mut probe = ffi::Volumes::new(buffer(&mut [])?, buffer(&mut [])?, buffer(&mut [])?);
        // SAFETY: three empty initialized descriptors borrow no payload storage.
        let code = unsafe { ffi::pb_volumes(self.raw.as_ptr(), &mut probe) };
        if code != Error::BufferTooSmall as i64 {
            status(code)?;
        }
        let count = probe.volumes_count as usize;
        if count > records.len()
            || probe.tags_count as usize > tags.len()
            || probe.bytes_count as usize > bytes.len()
        {
            return Err(ReadError::BufferTooSmall {
                records: count,
                values: probe.tags_count as usize,
                bytes: probe.bytes_count as usize,
            });
        }
        let tokens = self.reserve_files(count)?;
        let mut output =
            ffi::Volumes::new(buffer(&mut records[..count])?, buffer(tags)?, buffer(bytes)?);
        // SAFETY: independent mutable borrows establish all output lifetimes and disjointness.
        let result = unsafe { ffi::pb_volumes(self.raw.as_ptr(), &mut output) };
        if result == Error::BufferTooSmall as i64 {
            return Err(ReadError::BufferTooSmall {
                records: output.volumes_count as usize,
                values: output.tags_count as usize,
                bytes: output.bytes_count as usize,
            });
        }
        status(result)?;
        let records = records.get(..output.volumes_count as usize).ok_or(Error::Internal)?;
        let files = tokens
            .into_iter()
            .zip(records)
            .map(|(token, record)| Some(super::File::adopt(token, record.file())))
            .collect();
        let owned = Volumes { revision: output.revision, files, records, tags: &[], bytes: &[] };
        let tags = tags.get(..output.tags_count as usize).ok_or(Error::Internal)?;
        let bytes = bytes.get(..output.bytes_count as usize).ok_or(Error::Internal)?;
        validate_volumes(output.revision, records, tags, bytes)?;
        Ok(Volumes { tags, bytes, ..owned })
    }
}

fn validate_volumes(
    revision: u64,
    records: &[ffi::Volume],
    tags: &[ffi::Range],
    bytes: &[u8],
) -> Result<(), ReadError> {
    let mut roles = 0u8;
    for volume in records {
        if revision == 0
            || volume.grant_id == [0; 16]
            || volume.flags & !(ffi::VOLUME_ROOT | ffi::VOLUME_BACKING_MASK) != 0
            || !matches!(
                volume.flags & ffi::VOLUME_BACKING_MASK,
                ffi::VOLUME_PLAYBIT | ffi::VOLUME_HOST_FS | ffi::VOLUME_BUNDLE
            )
            || volume.rights & !7 != 0
        {
            return Err(Error::Internal.into());
        }
        if volume.written >= 84 && volume.role != 0 {
            let role = volume_role(volume).ok_or(Error::Internal)?;
            let bit = 1u8 << role as u32;
            if roles & bit != 0
                || volume.flags & ffi::VOLUME_BACKING_MASK != ffi::VOLUME_PLAYBIT
                || (role == ffi::VolumeRole::Root) != (volume.flags & ffi::VOLUME_ROOT != 0)
            {
                return Err(Error::Internal.into());
            }
            roles |= bit;
        }
        core::str::from_utf8(range(bytes, volume.name())?).map_err(|_| Error::Internal)?;
        range(tags, volume.tags())?;
    }
    for tag in tags {
        core::str::from_utf8(range(bytes, *tag)?).map_err(|_| Error::Internal)?;
    }
    Ok(())
}

fn volume_role(volume: &ffi::Volume) -> Option<ffi::VolumeRole> {
    if volume.written >= 84 { ffi::VolumeRole::from_raw(volume.role) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_roles_require_the_tail_and_reject_ambiguous_or_foreign_scopes() {
        let shared = ffi::Volume {
            written: 84,
            grant_id: [1; 16],
            flags: ffi::VOLUME_PLAYBIT,
            role: ffi::VolumeRole::Session as u32,
            ..ffi::Volume::default()
        };
        assert!(validate_volumes(1, &[shared], &[], &[]).is_ok());
        assert_eq!(volume_role(&shared), Some(ffi::VolumeRole::Session));
        let prefix = ffi::Volume { written: 80, role: u32::MAX, ..shared };
        assert!(validate_volumes(1, &[prefix], &[], &[]).is_ok());
        assert_eq!(volume_role(&prefix), None);
        for invalid in [
            ffi::Volume { role: 7, ..shared },
            ffi::Volume { flags: ffi::VOLUME_HOST_FS, ..shared },
            ffi::Volume { flags: ffi::VOLUME_PLAYBIT | ffi::VOLUME_ROOT, ..shared },
        ] {
            assert!(validate_volumes(1, &[invalid], &[], &[]).is_err());
        }
        assert!(validate_volumes(1, &[shared, shared], &[], &[]).is_err());
    }
}
