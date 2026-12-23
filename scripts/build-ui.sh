#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
UI_DIR="$REPO_ROOT/ui"
WEB_TMP_OUT="$REPO_ROOT/.tmp/nsh-web-out"
WEB_DIST_DIR="$UI_DIR/dist-web"
DIST_DIR="$REPO_ROOT/dist"
DESKTOP_SRC_BIN="$UI_DIR/target/release/anymacfs"
DESKTOP_OUT_BIN="$DIST_DIR/anymacfs"
STALE_DESKTOP_BIN="$DIST_DIR/anymacfs-desktop"
DEFAULT_BUNDLE="$REPO_ROOT/.tmp/runtime-bundle.amfs.zst"

export PATH="$HOME/.local/bin:$HOME/.nsh/bin:$HOME/.cargo/bin:$PATH"

DO_WEB=1
DO_DESKTOP=1

usage() {
    echo "Usage: $0 [--web-only | --desktop-only]" >&2
}

if [[ $# -gt 1 ]]; then
    echo "[build-ui] ERROR: specify at most one of --web-only or --desktop-only" >&2
    usage
    exit 1
fi

if [[ $# -eq 1 ]]; then
    case "$1" in
        --web-only)
            DO_DESKTOP=0
            ;;
        --desktop-only)
            DO_WEB=0
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "[build-ui] ERROR: unknown option: $1" >&2
            usage
            exit 1
            ;;
    esac
fi

build_web() {
    if ! command -v nsh >/dev/null 2>&1; then
        echo "[build-ui] ERROR: nsh not found in PATH" >&2
        exit 1
    fi
    if [[ ! -f "$UI_DIR/Cargo.toml" ]]; then
        echo "[build-ui] ERROR: missing $UI_DIR/Cargo.toml" >&2
        exit 1
    fi

    echo "[build-ui] Building web bundle via nsh..."
    rm -rf "$WEB_TMP_OUT"
    mkdir -p "$WEB_TMP_OUT"
    rm -rf "$UI_DIR/target/wasm32-unknown-unknown/web" "$UI_DIR/.nsh/rust-describe/web-runtime/nsh-rust-browser.wasm"
    (cd "$UI_DIR" && nsh package --target web --out "$WEB_TMP_OUT")

    local index_html web_src_dir
    index_html="$(find "$WEB_TMP_OUT" -type f -name 'index.html' | sort | head -n 1)"
    if [[ -z "$index_html" ]]; then
        echo "[build-ui] ERROR: index.html not found under $WEB_TMP_OUT" >&2
        exit 1
    fi
    web_src_dir="$(dirname "$index_html")"

    echo "[build-ui] Syncing web bundle from $web_src_dir to $WEB_DIST_DIR (skipping *.br, *.gz)..."
    rm -rf "$WEB_DIST_DIR"
    mkdir -p "$WEB_DIST_DIR"
    if command -v rsync >/dev/null 2>&1; then
        rsync -a --delete --exclude='*.br' --exclude='*.gz' "$web_src_dir/" "$WEB_DIST_DIR/"
    else
        while IFS= read -r -d '' src_file; do
            local rel="${src_file#"$web_src_dir/"}"
            mkdir -p "$WEB_DIST_DIR/$(dirname "$rel")"
            cp -p "$src_file" "$WEB_DIST_DIR/$rel"
        done < <(find "$web_src_dir" -type f ! -name '*.br' ! -name '*.gz' -print0)
    fi

    local js_matches wasm_matches bindgen_matches compressed_matches
    if [[ ! -s "$WEB_DIST_DIR/index.html" ]]; then
        echo "[build-ui] ERROR: missing or empty $WEB_DIST_DIR/index.html" >&2
        exit 1
    fi
    js_matches="$(find "$WEB_DIST_DIR" -type f -name 'nsh.*.js')"
    if [[ -z "$js_matches" ]]; then
        echo "[build-ui] ERROR: missing nsh.*.js in $WEB_DIST_DIR" >&2
        exit 1
    fi
    wasm_matches="$(find "$WEB_DIST_DIR" -type f -name 'nsh.*.wasm')"
    if [[ -z "$wasm_matches" ]]; then
        echo "[build-ui] ERROR: missing nsh.*.wasm in $WEB_DIST_DIR" >&2
        exit 1
    fi
    bindgen_matches="$(find "$WEB_DIST_DIR" -type f -name 'nsh-bindgen.*.js')"
    if [[ -n "$bindgen_matches" ]]; then
        echo "[build-ui] ERROR: unexpected nsh-bindgen.*.js found in $WEB_DIST_DIR:" >&2
        echo "$bindgen_matches" >&2
        exit 1
    fi
    compressed_matches="$(find "$WEB_DIST_DIR" -type f \( -name '*.br' -o -name '*.gz' \))"
    if [[ -n "$compressed_matches" ]]; then
        echo "[build-ui] ERROR: unexpected precompressed files found in $WEB_DIST_DIR:" >&2
        echo "$compressed_matches" >&2
        exit 1
    fi

    echo "[build-ui] Web bundle verified: $WEB_DIST_DIR"
}

build_desktop() {
    if ! command -v cargo >/dev/null 2>&1; then
        echo "[build-ui] ERROR: cargo not found in PATH" >&2
        exit 1
    fi
    if [[ ! -f "$UI_DIR/Cargo.toml" ]]; then
        echo "[build-ui] ERROR: missing $UI_DIR/Cargo.toml" >&2
        exit 1
    fi

    local features="${ANYMACFS_UI_FEATURES:-embedded-runtime}"
    local bundle="${ANYMACFS_RUNTIME_BUNDLE:-$DEFAULT_BUNDLE}"

    if [[ "$features" == *"embedded-runtime"* ]]; then
        if [[ ! -s "$bundle" ]]; then
            echo "[build-ui] ERROR: missing runtime bundle at $bundle" >&2
            echo "[build-ui] Run scripts/build-standalone.sh first (or set ANYMACFS_RUNTIME_BUNDLE)." >&2
            exit 1
        fi
        echo "[build-ui] Building unified desktop binary (features=$features, bundle=$bundle)..."
        ANYMACFS_WEB_DIST="$WEB_DIST_DIR" \
        ANYMACFS_RUNTIME_BUNDLE="$bundle" \
        cargo build --release --manifest-path "$UI_DIR/Cargo.toml" --bin anymacfs --features "$features"
    else
        echo "[build-ui] Building desktop binary (features=$features)..."
        ANYMACFS_WEB_DIST="$WEB_DIST_DIR" \
        cargo build --release --manifest-path "$UI_DIR/Cargo.toml" --bin anymacfs --features "$features"
    fi

    if [[ ! -s "$DESKTOP_SRC_BIN" ]]; then
        echo "[build-ui] ERROR: missing or empty $DESKTOP_SRC_BIN" >&2
        exit 1
    fi

    mkdir -p "$DIST_DIR"
    cp "$DESKTOP_SRC_BIN" "$DESKTOP_OUT_BIN"
    chmod 0755 "$DESKTOP_OUT_BIN"
    rm -f "$STALE_DESKTOP_BIN"

    echo "[build-ui] Unified desktop artifact: $DESKTOP_OUT_BIN"
    ls -lh "$DESKTOP_OUT_BIN"
    if command -v readelf >/dev/null 2>&1; then
        echo "[build-ui] readelf -d NEEDED entries:"
        readelf -d "$DESKTOP_OUT_BIN" 2>/dev/null | grep 'NEEDED' || true
    fi
    sha256sum "$DESKTOP_OUT_BIN"
}

if [[ "$DO_WEB" -eq 1 ]]; then
    build_web
fi
if [[ "$DO_DESKTOP" -eq 1 ]]; then
    build_desktop
fi
