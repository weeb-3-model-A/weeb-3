# Weeb-3 - A Swarm client for browsers

This is the Model A viewer based on [Weeb-3](https://github.com/lat-murmeldjur/weeb-3)
by lat-murmeldjur and contributors. See [LICENSE](LICENSE). The source comes from
[the development fork](https://github.com/WILLFX/weeb-3/tree/8c72c3fe4e37d2980f624e2b708f03e139ccea8b)
with the local Model A release changes. The browser retrieves apps directly from Swarm.

## Distribution

[Open the viewer](https://weeb-3-model-a.github.io/weeb-3/).
The trusted origin is `https://weeb-3-model-a.github.io`. Keep that entire origin
under the same release controls. Only reviewed runtime files belong on `gh-pages`.
Keep Pages on the root of that branch. Never publish the source tree or the
contents of `static/` directly.

- [Moderator](https://weeb-3-model-a.github.io/weeb-3/#/testnet/bzz/0f103bafe6e623a05d59a7cee851eea277375bc308670b717df79b160f2d49aa/isolated-moderator)
- [Publisher](https://weeb-3-model-a.github.io/weeb-3/#/testnet/bzz/2095c4c3ea097fe9522e775d19d4600f00d6e589b6d7ab37cd3b2f7b643be3f8/isolated-publisher)
- [Search](https://weeb-3-model-a.github.io/weeb-3/#/testnet/bzz/ea77dda767ee87b069689a65002d60d8720464f5f972e60eef0dceccb275e18e/isolated-search)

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

## Upstream development files

The original Rust tests live in `src/` and `tests/`. Two suites read the upstream
Haxe and npm packaging instructions at their original paths. Both jobs in
`.github/workflows/plain.yml` are disabled. The Haxe helper omits automatic Git
operations. Use the pinned viewer instructions above for this distribution.
