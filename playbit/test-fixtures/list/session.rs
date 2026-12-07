//! Session-backed guest for shared document tests.
#![cfg(any(target_arch = "wasm32", test))]

pub(crate) mod schema;
mod ui;

use playbit_api::shared_doc::SharedDoc;

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub fn playbit_app() -> playbit_api::App {
    ui::registration(SharedDoc::session("docdb", b"list.snapshot"))
}
