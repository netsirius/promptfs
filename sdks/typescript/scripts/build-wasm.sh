#!/usr/bin/env sh
# Compiles promptfs-wasm and generates its JS glue into wasm/. `--target web` emits an ES module
# that both entry points share: Node instantiates it synchronously, browsers asynchronously.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
root=$(cd "$here/../.." && pwd)
cargo build --manifest-path "$root/Cargo.toml" -p promptfs-wasm \
  --target wasm32-unknown-unknown --profile wasm --locked
wasm-bindgen --target web --out-dir "$here/wasm" \
  "$root/target/wasm32-unknown-unknown/wasm/promptfs_wasm.wasm"
node "$here/scripts/strip-names.mjs" "$here/wasm/promptfs_wasm_bg.wasm"
