# Weeb-3 for decentralized moderation

[Search](https://weeb-3-model-a.github.io/weeb-3/#/testnet/bzz/a9cf332a706846fc1ba31eb7b288be5384a35c0a441e056c9f8d4174c4012e4a/isolated-search) · [Publish](https://weeb-3-model-a.github.io/weeb-3/#/testnet/bzz/f78e6cc3c76c506ecef10754410a24281740165513a8eae62b12da0ca63a7f9f/isolated-publisher) · [Review](https://weeb-3-model-a.github.io/weeb-3/#/testnet/bzz/62cee85f1499b9e5f634afd8770f6c3ba6fc58da7fb0b3b57ff3f22efed3d8cb/isolated-moderator)

This viewer loads [the three apps](https://github.com/WILLFX/decentralized-moderation) directly from Swarm. It checks each app against [approved references and hashes](tools/pins.json) before opening it in a sandbox. Search has read access only. Publisher and Moderator can request specific wallet actions for your approval.

Adapted from [Weeb-3](https://github.com/lat-murmeldjur/weeb-3) by lat-murmeldjur and contributors. [License](LICENSE) · [Browser runtime](static/README.md)

## Distribution

Keep the entire [viewer origin](https://weeb-3-model-a.github.io/weeb-3/) under the same release controls. Use `main` for source and the root of `gh-pages` for reviewed runtime files only. Never serve this source tree or `static/` as the public viewer.

## Build the pinned viewer

Use Linux with Rust 1.96.0, the wasm32-unknown-unknown target, clang, protoc
3.21.12, wasm-bindgen CLI 0.2.108 and Node 24.18.0. Run from this directory.
Use a fresh output directory outside the checkout. To reuse existing vendor
files, set `WEEB3_VENDOR_DIR` to their absolute directory. The packager checks
each dependency against its pinned SHA-256 in either mode.

```bash
set -eu
out="$(mktemp -d)"
unset RUSTFLAGS WEEB3_MODERATOR_SIGNING_ROOT WEEB3_PUBLISHER_SIGNING_ROOT
export CARGO_TARGET_DIR="$out/target"
export CARGO_PROFILE_RELEASE_LTO=thin
export CARGO_ENCODED_RUSTFLAGS="$(printf '%s\037%s\037%s\037%s' \
  "--remap-path-prefix=$HOME=/build" "--remap-path-prefix=$PWD=/workspace" \
  --cfg 'getrandom_backend="wasm_js"')"
export WEEB3_MODEL_A_PINS="$(cat tools/pins.json)"
cargo +1.96.0 build --locked --release --lib --target wasm32-unknown-unknown --features model-a-release
wasm-bindgen "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/weeb_3.wasm" \
  --target web --no-typescript --out-dir "$out/bindings" --out-name weeb_3
node tools/package-runtime.mjs "$out/bindings" "$out/viewer" tools/pins.json
echo "$out/viewer"
```

Review the complete file list, runtime manifest, origin and app pins before
publishing. A source commit alone does not update the viewer. The optional native
development server expects local TLS files in `static/`. Keep these out of Git.

The [upstream npm interface](README.npm.md) is separate. This repository has no automatic npm or Pages publishing job on `main`.
