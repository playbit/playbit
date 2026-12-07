#!/bin/sh
# Compile independently, then execute both modules against a scalar-import observer.
# Requires LLVM 22 or newer (clang and wasm-ld on PATH).
set -eu
case "${1-}" in
    ""|--build-only) ;;
    *) echo "Usage: $0 [--build-only]" >&2; exit 2 ;;
esac
cd "$(dirname "$0")/../../.."
sh playbit/platform/native/check-abi-types.sh
mkdir -p target/wasm-lowering
clang --target=wasm32 -std=c17 -ffreestanding -nostdlib -Wall -Wextra -Werror -O2 \
    -I playbit-api/include -c playbit/platform/native/wasm-probe/app.c \
    -o target/wasm-lowering/app.o
wasm-ld --no-entry --export=probe_base --export=probe_layout --export=probe_imports \
    --export=probe_invalid target/wasm-lowering/app.o -o target/wasm-lowering/c.wasm
rustc --edition=2024 --target wasm32-unknown-unknown --crate-name playbit_api \
    --crate-type rlib -D warnings -C opt-level=2 -C panic=abort \
    playbit-api/src/lib.rs -o target/wasm-lowering/libplaybit_api.rlib
rustc --edition=2024 --target wasm32-unknown-unknown --crate-name lowering_probe \
    --crate-type cdylib -D warnings -C opt-level=2 -C panic=abort \
    --extern playbit_api=target/wasm-lowering/libplaybit_api.rlib \
    playbit/platform/native/wasm-probe/app.rs -o target/wasm-lowering/rust.wasm
rustc --edition=2024 --target wasm32-unknown-unknown --crate-name events_probe \
    --crate-type cdylib -D warnings -C opt-level=2 -C panic=abort \
    --extern playbit_api=target/wasm-lowering/libplaybit_api.rlib \
    playbit/platform/native/wasm-probe/events-app.rs -o target/wasm-lowering/events-rust.wasm

# The browser checks consume these same independent modules without native tests.
[ "${1-}" != --build-only ] || exit 0

# All fixtures exist before Cargo builds either test executable.
sh scripts/prepare-apps.sh
cargo test --locked -p playbit --test wasm_lowering -- --ignored --nocapture
