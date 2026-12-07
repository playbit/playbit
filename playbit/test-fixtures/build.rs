//! Build guest libraries separately so nested Cargo never takes the parent's build lock.

use std::{io, path::PathBuf, process::Command};

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    if !cfg!(feature = "wasm") {
        return Ok(());
    }

    let manifest =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo manifest directory"));
    let root = manifest.parent().and_then(|path| path.parent()).expect("workspace root");
    for input in [
        "Cargo.toml",
        "Cargo.lock",
        ".cargo/config.toml",
        "playbit-api",
        "guests/shared-note",
        "guests/ui-gallery",
        "playbit/test-fixtures/list",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(input).display());
    }

    let output = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo output directory"));
    let library = &["--lib", "--crate-type", "cdylib"][..];
    for (guest, target, args) in [
        ("shared-note", "target", library),
        ("ui-gallery", "target", library),
        (
            "playbit-test-fixtures",
            "target",
            &["--example", "session_list", "--features", "playbit-api"],
        ),
        (
            "playbit-test-fixtures",
            "target",
            &["--example", "world_list", "--features", "playbit-api"],
        ),
        (
            "shared-note",
            "root-target",
            &["--lib", "--crate-type", "cdylib", "--features", "fixture-root"],
        ),
    ] {
        let status = Command::new(std::env::var_os("CARGO").expect("Cargo executable"))
            .current_dir(root)
            .args([
                "rustc",
                "--locked",
                "--release",
                "--target",
                "wasm32-unknown-unknown",
                "--jobs",
                "1",
                "-p",
                guest,
                "--target-dir",
            ])
            .arg(output.join(target))
            .args(args)
            // The child cannot share its waiting parent's jobserver token or native flags.
            .env_remove("CARGO_MAKEFLAGS")
            .env_remove("MAKEFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .status()?;
        if !status.success() {
            return Err(io::Error::other(
                "Wasm test fixture build failed; run scripts/prepare-apps.sh and install the wasm32-unknown-unknown target",
            ));
        }
    }
    Ok(())
}
