//! Real guest artifacts compiled and embedded for native regression tests.

pub const WORLD_LIST_VOLUMES: &[u8] = include_bytes!("../list/world-volumes.json");
pub const SESSION_LIST_VOLUMES: &[u8] = include_bytes!("../list/session-volumes.json");

#[cfg(feature = "wasm")]
pub enum Guest {
    SharedNote,
    SharedNoteRoot,
    UiGallery,
    SessionList,
    WorldList,
}

#[cfg(feature = "wasm")]
impl Guest {
    pub fn wasm(self) -> &'static [u8] {
        match self {
            Self::SharedNote => include_bytes!(concat!(
                env!("OUT_DIR"),
                "/target/wasm32-unknown-unknown/release/shared_note.wasm"
            )),
            Self::SharedNoteRoot => include_bytes!(concat!(
                env!("OUT_DIR"),
                "/root-target/wasm32-unknown-unknown/release/shared_note.wasm"
            )),
            Self::UiGallery => include_bytes!(concat!(
                env!("OUT_DIR"),
                "/target/wasm32-unknown-unknown/release/ui_gallery.wasm"
            )),
            Self::WorldList => include_bytes!(concat!(
                env!("OUT_DIR"),
                "/target/wasm32-unknown-unknown/release/examples/world_list.wasm"
            )),
            Self::SessionList => include_bytes!(concat!(
                env!("OUT_DIR"),
                "/target/wasm32-unknown-unknown/release/examples/session_list.wasm"
            )),
        }
    }
}

#[cfg(feature = "wasm")]
const VOLUME_ROLE: playbit_api::context::VolumeRole = playbit_api::context::VolumeRole::Root;
#[cfg(feature = "wasm")]
#[path = "../../../guests/shared-note/src/app.rs"]
mod note;

#[cfg(feature = "wasm")]
pub use note::registration as root_note_registration;
