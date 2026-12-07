#!/bin/bash
# Shared verification commands for local and GitHub execution.
set -euo pipefail

# Check evidence tooling correctness.
python3 scripts/test-process-capture.py
python3 scripts/test-performance-guard.py
python3 -m unittest discover -s scripts -p 'test_renderer.py'
python3 -m unittest discover -s scripts -p 'test_prepare_fixture.py'

# Prepare independent browser guest fixtures.
export PATH="/usr/lib/llvm-23/bin:$PATH"
test -x /usr/lib/llvm-23/bin/clang
test -x /usr/lib/llvm-23/bin/wasm-ld
clang --version
wasm-ld --version
sh playbit/platform/native/build-wasm-probe.sh --build-only
sh scripts/prepare-apps.sh
cargo build --locked --release --target wasm32-unknown-unknown -p shared-note

# Build the browser client.
sh playbit/platform/web/build.sh debug

# Check browser journal and streamed synchronization.
node playbit/platform/web/tests/opfs-stream.mjs
node playbit/platform/web/tests/streaming-sync.mjs target/wasm32-unknown-unknown/debug/playbit.wasm
node playbit/platform/web/tests/account-store.mjs target/wasm32-unknown-unknown/debug/playbit.wasm

sh playbit/platform/web/check.sh

node --test playbit/platform/web/src/*.test.mjs scripts/test-garden-invitation.mjs

# Check actual browser consent and account outbox transactions.
node scripts/check-browser-account-outbox.mjs
