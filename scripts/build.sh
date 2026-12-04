#!/usr/bin/env bash
# Deterministically builds the QuickJS wasm guest, compresses it with gzip,
# and generates src/meta.rs and PROVENANCE.json.
#
# Usage:
#   scripts/build.sh [--stamp-version] [--update-lock]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"

STAMP_VERSION=false
UPDATE_LOCK=false
for arg in "$@"; do
    case "$arg" in
        --stamp-version) STAMP_VERSION=true ;;
        --update-lock) UPDATE_LOCK=true ;;
        *)
            echo "unknown argument: $arg" >&2
            exit 2
            ;;
    esac
done

toml_get() {
    python3 -c 'import pathlib, sys, tomllib; print(tomllib.loads(pathlib.Path(sys.argv[1]).read_text())[sys.argv[2]])' "$ROOT/UPSTREAM.toml" "$1"
}

ABI=$(toml_get abi)
RQUICKJS_REPO=$(toml_get rquickjs_repo)
RQUICKJS_REV=$(toml_get rquickjs_rev)
QUICKJS_REPO=$(toml_get quickjs_repo)
QUICKJS_REV=$(toml_get quickjs_rev)

for var in ABI RQUICKJS_REPO RQUICKJS_REV QUICKJS_REPO QUICKJS_REV; do
    if [ -z "${!var}" ]; then
        echo "UPSTREAM.toml is missing $var" >&2
        exit 1
    fi
done

if ! grep -q "rev = \"$RQUICKJS_REV\"" "$ROOT/guest/Cargo.toml"; then
    echo "guest/Cargo.toml rquickjs rev does not match UPSTREAM.toml ($RQUICKJS_REV)" >&2
    exit 1
fi

# Verify upstream commits and compute the monotonic upstream commit count.
CACHE_DIR="$ROOT/.upstream-cache/rquickjs"
if [ ! -d "$CACHE_DIR/.git" ]; then
    mkdir -p "$(dirname "$CACHE_DIR")"
    git clone --filter=blob:none --no-checkout "$RQUICKJS_REPO" "$CACHE_DIR" >/dev/null 2>&1
fi
if ! git -C "$CACHE_DIR" cat-file -e "${RQUICKJS_REV}^{commit}" 2>/dev/null; then
    git -C "$CACHE_DIR" fetch --filter=blob:none origin "$RQUICKJS_REV" >/dev/null 2>&1
fi

ACTUAL_QUICKJS_REV=$(git -C "$CACHE_DIR" rev-parse "${RQUICKJS_REV}:sys/quickjs")
if [ "$ACTUAL_QUICKJS_REV" != "$QUICKJS_REV" ]; then
    echo "UPSTREAM.toml quickjs_rev ($QUICKJS_REV) != rquickjs sys/quickjs ($ACTUAL_QUICKJS_REV)" >&2
    exit 1
fi

UPSTREAM_COUNT=$(git -C "$CACHE_DIR" rev-list --count "$RQUICKJS_REV")
UPSTREAM_DATE=$(git -C "$CACHE_DIR" show -s --format=%ct "$RQUICKJS_REV")

if git -C "$ROOT" rev-parse --verify HEAD >/dev/null 2>&1; then
    SOURCE_REV=$(git -C "$ROOT" rev-parse HEAD)
    PIN_COMMIT=$(git -C "$ROOT" log -n 1 --format=%H -- UPSTREAM.toml || true)
    if [ -n "$PIN_COMMIT" ]; then
        LOCAL_COUNT=$(git -C "$ROOT" rev-list --count "${PIN_COMMIT}..HEAD")
    else
        LOCAL_COUNT=0
    fi
else
    SOURCE_REV="uncommitted"
    LOCAL_COUNT=0
fi

PATCH=$((UPSTREAM_COUNT * 1000 + LOCAL_COUNT))
VERSION="0.${ABI}.${PATCH}"

# Locate a clang that supports wasm32-unknown-unknown.
find_wasm_clang() {
    local candidates=()
    if [ -n "${CC_wasm32_unknown_unknown:-}" ]; then
        candidates+=("$CC_wasm32_unknown_unknown")
    fi
    candidates+=(
        "clang-20"
        "clang-19"
        "clang-18"
        "/opt/homebrew/opt/llvm@20/bin/clang"
        "/opt/homebrew/opt/llvm/bin/clang"
        "clang"
    )
    local tmp
    tmp=$(mktemp -t wasm-probe.XXXXXX.c)
    printf 'int f(void) { return 0; }\n' > "$tmp"
    for c in "${candidates[@]}"; do
        if command -v "$c" >/dev/null 2>&1; then
            if "$c" --target=wasm32-unknown-unknown -c "$tmp" -o /dev/null 2>/dev/null; then
                rm -f "$tmp"
                command -v "$c"
                return 0
            fi
        fi
    done
    rm -f "$tmp"
    echo "no clang with wasm32-unknown-unknown support found; set CC_wasm32_unknown_unknown" >&2
    exit 1
}

WASM_CLANG=$(find_wasm_clang)
CLANG_VERSION=$("$WASM_CLANG" --version | head -n 1)
RUSTC_VERSION=$(rustc --version)

export CC_wasm32_unknown_unknown="$WASM_CLANG"
export SOURCE_DATE_EPOCH="$UPSTREAM_DATE"
export ZERO_AR_DATE=1
export CFLAGS_wasm32_unknown_unknown="-ffile-prefix-map=${ROOT}=/src -ffile-prefix-map=${CARGO_HOME:-$HOME/.cargo}=/cargo"

LOCK_FLAG="--locked"
if [ "$UPDATE_LOCK" = true ] || [ ! -f "$ROOT/guest/Cargo.lock" ]; then
    LOCK_FLAG=""
fi

CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
RUSTFLAGS_STR="-C link-arg=-zstack-size=8388608 -C link-arg=--stack-first --remap-path-prefix=${ROOT}=/src --remap-path-prefix=${CARGO_HOME_DIR}=/cargo"

echo "Building tessera-quickjs-wasm v${VERSION}"
echo "  rquickjs: ${RQUICKJS_REV} (commit #${UPSTREAM_COUNT}, local +${LOCAL_COUNT})"
echo "  quickjs:  ${QUICKJS_REV}"
echo "  clang:    ${CLANG_VERSION}"
echo "  rustc:    ${RUSTC_VERSION}"

RUSTFLAGS="$RUSTFLAGS_STR" cargo build \
    --manifest-path "$ROOT/guest/Cargo.toml" \
    --target wasm32-unknown-unknown \
    --release \
    $LOCK_FLAG

WASM_SRC="$ROOT/guest/target/wasm32-unknown-unknown/release/tessera_quickjs_wasm_guest.wasm"
mkdir -p "$ROOT/blob"
cp "$WASM_SRC" "$ROOT/blob/quickjs.wasm"
gzip -9 -n -c "$ROOT/blob/quickjs.wasm" > "$ROOT/blob/quickjs.wasm.gz"

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{ print $1 }'
    else
        shasum -a 256 "$1" | awk '{ print $1 }'
    fi
}

WASM_LEN=$(wc -c < "$ROOT/blob/quickjs.wasm" | tr -d '[:space:]')
WASM_GZ_LEN=$(wc -c < "$ROOT/blob/quickjs.wasm.gz" | tr -d '[:space:]')
WASM_SHA256=$(sha256_file "$ROOT/blob/quickjs.wasm")
WASM_GZ_SHA256=$(sha256_file "$ROOT/blob/quickjs.wasm.gz")
SWC_TS_FAST_STRIP_VERSION=$(python3 -c '
import pathlib, sys, tomllib
lock = tomllib.loads(pathlib.Path(sys.argv[1]).read_text())
for pkg in lock.get("package", []):
    if pkg.get("name") == "swc_ts_fast_strip":
        print(pkg["version"])
        sys.exit(0)
sys.exit("swc_ts_fast_strip not found in guest/Cargo.lock")
' "$ROOT/guest/Cargo.lock")

WORKFLOW_RUN_URL=""
if [ -n "${GITHUB_SERVER_URL:-}" ] && [ -n "${GITHUB_REPOSITORY:-}" ] && [ -n "${GITHUB_RUN_ID:-}" ]; then
    WORKFLOW_RUN_URL="${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}/actions/runs/${GITHUB_RUN_ID}"
fi

cat > "$ROOT/src/meta.rs" <<EOF
// Generated by scripts/build.sh. Do not edit by hand.

/// Host/guest ABI version.
pub const ABI_VERSION: u32 = ${ABI};

/// Uncompressed \`quickjs.wasm\` byte length.
pub const WASM_LEN: usize = ${WASM_LEN};

/// Compressed \`quickjs.wasm.gz\` byte length.
pub const WASM_GZ_LEN: usize = ${WASM_GZ_LEN};

/// SHA-256 hex digest of the uncompressed \`quickjs.wasm\`.
pub const WASM_SHA256: &str = "${WASM_SHA256}";

/// SHA-256 hex digest of \`WASM_GZ\`.
pub const WASM_GZ_SHA256: &str = "${WASM_GZ_SHA256}";

/// Pinned \`DelSkayn/rquickjs\` git commit SHA.
pub const RQUICKJS_REV: &str = "${RQUICKJS_REV}";

/// Pinned \`quickjs-ng/quickjs\` git commit SHA.
pub const QUICKJS_REV: &str = "${QUICKJS_REV}";

/// Locked \`swc_ts_fast_strip\` version used for TypeScript stripping.
pub const SWC_TS_FAST_STRIP_VERSION: &str = "${SWC_TS_FAST_STRIP_VERSION}";

/// \`tessera-quickjs-wasm\` git commit SHA that produced this blob.
pub const SOURCE_REV: &str = "${SOURCE_REV}";

/// \`rustc --version\` used to compile the guest.
pub const RUSTC_VERSION: &str = "${RUSTC_VERSION}";

/// \`clang --version\` used to compile QuickJS C sources.
pub const CLANG_VERSION: &str = "${CLANG_VERSION}";
EOF

python3 - "$ROOT/PROVENANCE.json" \
    "$VERSION" "$ABI" "$SOURCE_REV" \
    "$RQUICKJS_REPO" "$RQUICKJS_REV" "$UPSTREAM_COUNT" "$LOCAL_COUNT" \
    "$QUICKJS_REPO" "$QUICKJS_REV" "$SWC_TS_FAST_STRIP_VERSION" \
    "$WASM_LEN" "$WASM_SHA256" "$WASM_GZ_LEN" "$WASM_GZ_SHA256" \
    "$RUSTC_VERSION" "$CLANG_VERSION" "$WORKFLOW_RUN_URL" <<'PY'
import json, pathlib, sys

(
    out_path, version, abi, source_rev,
    rquickjs_repo, rquickjs_rev, upstream_count, local_count,
    quickjs_repo, quickjs_rev, swc_ts_fast_strip_version,
    wasm_len, wasm_sha256, wasm_gz_len, wasm_gz_sha256,
    rustc_version, clang_version, workflow_run_url,
) = sys.argv[1:]

doc = {
    "crate": "tessera-quickjs-wasm",
    "version": version,
    "abi_version": int(abi),
    "source_repo": "https://github.com/kindlingai/tessera-quickjs-wasm",
    "source_rev": source_rev,
    "rquickjs_repo": rquickjs_repo,
    "rquickjs_rev": rquickjs_rev,
    "rquickjs_commit_count": int(upstream_count),
    "local_commit_offset": int(local_count),
    "quickjs_repo": quickjs_repo,
    "quickjs_rev": quickjs_rev,
    "swc_ts_fast_strip_version": swc_ts_fast_strip_version,
    "target": "wasm32-unknown-unknown",
    "wasm_len": int(wasm_len),
    "wasm_sha256": wasm_sha256,
    "wasm_gz_len": int(wasm_gz_len),
    "wasm_gz_sha256": wasm_gz_sha256,
    "rustc_version": rustc_version,
    "clang_version": clang_version,
}
if workflow_run_url:
    doc["workflow_run_url"] = workflow_run_url

pathlib.Path(out_path).write_text(json.dumps(doc, indent=2) + "\n")
PY

if [ "$STAMP_VERSION" = true ]; then
    python3 - "$ROOT/Cargo.toml" "$VERSION" <<'PY'
import pathlib, re, sys

path = pathlib.Path(sys.argv[1])
version = sys.argv[2]
text = path.read_text()
updated, count = re.subn(r'(?m)^version = "[^"]+"$', f'version = "{version}"', text, count=1)
assert count == 1, "failed to stamp version in Cargo.toml"
path.write_text(updated)
PY
fi

echo "Built blob/quickjs.wasm (${WASM_LEN} B, sha256=${WASM_SHA256})"
echo "Built blob/quickjs.wasm.gz (${WASM_GZ_LEN} B, sha256=${WASM_GZ_SHA256})"

if [ -n "${GITHUB_OUTPUT:-}" ]; then
    {
        echo "version=${VERSION}"
        echo "tag=v${VERSION}"
        echo "wasm_sha256=${WASM_SHA256}"
        echo "wasm_gz_sha256=${WASM_GZ_SHA256}"
        echo "rquickjs_rev=${RQUICKJS_REV}"
        echo "quickjs_rev=${QUICKJS_REV}"
        echo "swc_ts_fast_strip_version=${SWC_TS_FAST_STRIP_VERSION}"
        echo "source_rev=${SOURCE_REV}"
    } >> "$GITHUB_OUTPUT"
fi
