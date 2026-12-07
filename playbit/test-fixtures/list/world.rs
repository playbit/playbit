//! World-backed guest for shared document tests.
#![cfg(target_arch = "wasm32")]

mod schema;
mod ui;

use playbit_api::{context::VolumeRole, shared_doc::SharedDoc};

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub fn playbit_app() -> playbit_api::App {
    ui::registration(SharedDoc::new(VolumeRole::Root, "docdb", b"list.snapshot"))
}
