#![cfg(target_arch = "wasm32")]

mod app;

use playbit_api::context::VolumeRole;
#[cfg(feature = "fixture-root")]
const VOLUME_ROLE: VolumeRole = VolumeRole::Root;
#[cfg(not(feature = "fixture-root"))]
const VOLUME_ROLE: VolumeRole = VolumeRole::Session;

#[allow(unsafe_code, reason = "The SDK resolves this app registration by its ABI name.")]
#[unsafe(no_mangle)]
pub fn playbit_app() -> playbit_api::App {
    app::registration()
}
