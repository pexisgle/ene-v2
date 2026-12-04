#!/bin/sh
# Build and install one bundled Rust provider's Wasm from the workspace.
provider=${1:?expected a bundled provider ID}
set -eu
cd "$(dirname "$0")/.."
target=${CARGO_TARGET_DIR:-target}
# Keep developer-specific paths and unused symbol names out of distributable Wasm.
# Generic std code instantiated here points at the local rust-src copy, whose
# path depends on where rustup lives, so map it back to rustc's own prefix.
sysroot=$(rustc --print sysroot)
commit=$(rustc -vV | sed -n 's/^commit-hash: //p')
CARGO_ENCODED_RUSTFLAGS=$(printf '%s\037%s\037%s\037%s' \
    "-Cstrip=symbols" \
    "--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo" \
    "--remap-path-prefix=$(pwd)=/workspace" \
    "--remap-path-prefix=$sysroot/lib/rustlib/src/rust=/rustc/$commit")
export CARGO_ENCODED_RUSTFLAGS
cargo build --locked --release --manifest-path "plugins/bundled/$provider/Cargo.toml" \
    --target wasm32-unknown-unknown --target-dir "$target"
artifact=$(printf %s "$provider" | tr '-' '_')
install -m 644 "$target/wasm32-unknown-unknown/release/$artifact.wasm" "plugins/bundled/$provider/provider.wasm"
