# tessera-quickjs-wasm

Prebuilt gzip-compressed QuickJS WebAssembly guest module for [Tessera](https://github.com/kindlingai/tessera).

The published crate contains only `blob/quickjs.wasm.gz` and build provenance metadata. It is `#![no_std]`, has zero dependencies, and needs no C compiler to build or consume.

## Usage

```rust
use flate2::read::GzDecoder;
use std::io::Read;

let mut wasm = Vec::with_capacity(tessera_quickjs_wasm::WASM_LEN);
GzDecoder::new(tessera_quickjs_wasm::WASM_GZ).read_to_end(&mut wasm)?;
```

Exported constants:
- `WASM_GZ: &[u8]` — gzip-compressed `wasm32-unknown-unknown` guest module
- `WASM_LEN: usize`, `WASM_GZ_LEN: usize` — uncompressed and compressed byte lengths
- `WASM_SHA256: &str`, `WASM_GZ_SHA256: &str` — SHA-256 digests
- `ABI_VERSION: u32` — host/guest ABI version
- `RQUICKJS_REV: &str`, `QUICKJS_REV: &str`, `SOURCE_REV: &str` — exact pinned upstream and source commit SHAs
- `PROVENANCE_JSON: &str` — full JSON provenance manifest embedded in the crate

## Versioning

Every change pushed to `main` automatically builds, verifies, attests, and publishes a crate version:

```
0.<abi>.<rquickjs_commit_count * 1000 + local_commit_offset>
```

- `abi` comes from `UPSTREAM.toml` and bumps only on breaking host/guest ABI changes.
- `rquickjs_commit_count` is `git rev-list --count <rquickjs_rev>` in `DelSkayn/rquickjs`.
- `local_commit_offset` is the number of commits in this repository since `UPSTREAM.toml` last changed (`0` on an upstream bump, `1+` on shim/build updates for the same upstream commit).

## Provenance verification

Every release attaches GitHub SLSA Build Provenance attestations (`actions/attest-build-provenance`) to `quickjs.wasm`, `quickjs.wasm.gz`, `tessera-quickjs-wasm-<version>.crate`, `PROVENANCE.json`, and `SHA256SUMS`:

```bash
gh attestation verify quickjs.wasm.gz -R kindlingai/tessera-quickjs-wasm
gh attestation verify tessera-quickjs-wasm-<version>.crate -R kindlingai/tessera-quickjs-wasm
```

## Local build and verification

Requires Rust `1.99.1` with `wasm32-unknown-unknown` and an LLVM `clang` supporting `--target=wasm32-unknown-unknown` (such as `clang-20` or `/opt/homebrew/opt/llvm@20/bin/clang`).

```bash
scripts/build.sh
cargo test --manifest-path verify/Cargo.toml
cargo package --allow-dirty
```
