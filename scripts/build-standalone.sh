#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="$REPO_ROOT/dist"
TMP_DIR="$REPO_ROOT/.tmp"
OUT_BIN="$DIST_DIR/anymacfs-server"
BUNDLE_OUT="$TMP_DIR/runtime-bundle.amfs.zst"
DOCKERFILE="$REPO_ROOT/docker/Dockerfile.standalone"

mkdir -p "$DIST_DIR" "$TMP_DIR"

if [[ ! -s "$REPO_ROOT/ui/dist-web/index.html" ]]; then
    echo "[build-standalone] ui/dist-web/index.html missing; running scripts/build-ui.sh --web-only..."
    "$REPO_ROOT/scripts/build-ui.sh" --web-only
fi

if [[ -z "${CARGO_SPARSE_MIRROR:-}" && -f "$HOME/.cargo/config.toml" ]]; then
    if grep -q 'mirrors.ustc.edu.cn/crates.io-index' "$HOME/.cargo/config.toml" || grep -q 'mirrors.tuna.tsinghua.edu.cn/crates.io-index' "$HOME/.cargo/config.toml"; then
        CARGO_SPARSE_MIRROR="sparse+https://mirrors.ustc.edu.cn/crates.io-index/"
    fi
fi

BUILD_ARGS=()
if [[ -f "$REPO_ROOT/qemu/VERSION" ]]; then
    # shellcheck disable=SC1091
    source "$REPO_ROOT/qemu/VERSION"
    [[ -n "${QEMU_VERSION:-}" ]] && BUILD_ARGS+=(--build-arg "QEMU_VERSION=${QEMU_VERSION}")
    [[ -n "${QEMU_SHA256:-}" ]] && BUILD_ARGS+=(--build-arg "QEMU_SHA256=${QEMU_SHA256}")
    [[ -n "${LIBSLIRP_VERSION:-}" ]] && BUILD_ARGS+=(--build-arg "LIBSLIRP_VERSION=${LIBSLIRP_VERSION}")
fi
if [[ -n "${CARGO_SPARSE_MIRROR:-}" ]]; then
    echo "[build-standalone] Using CARGO_SPARSE_MIRROR=${CARGO_SPARSE_MIRROR}"
    BUILD_ARGS+=(--build-arg "CARGO_SPARSE_MIRROR=${CARGO_SPARSE_MIRROR}")
fi

if docker buildx version >/dev/null 2>&1; then
    echo "[build-standalone] Exporting static server binary via docker buildx..."
    docker buildx build \
        -f "$DOCKERFILE" \
        "${BUILD_ARGS[@]}" \
        --target export \
        --output "type=local,dest=$DIST_DIR" \
        "$REPO_ROOT"

    echo "[build-standalone] Exporting AMFSBNDL runtime bundle via docker buildx..."
    docker buildx build \
        -f "$DOCKERFILE" \
        "${BUILD_ARGS[@]}" \
        --target export-bundle \
        --output "type=local,dest=$TMP_DIR" \
        "$REPO_ROOT"
else
    echo "[build-standalone] docker buildx unavailable, falling back to docker build + docker cp..."
    TMP_TAG="anymacfs-standalone-export:$$"
    BUNDLE_TAG="anymacfs-standalone-bundle:$$"
    CID=""
    BUNDLE_CID=""
    cleanup() {
        if [[ -n "$CID" ]]; then
            docker rm -f "$CID" >/dev/null 2>&1 || true
        fi
        if [[ -n "$BUNDLE_CID" ]]; then
            docker rm -f "$BUNDLE_CID" >/dev/null 2>&1 || true
        fi
        docker rmi -f "$TMP_TAG" "$BUNDLE_TAG" >/dev/null 2>&1 || true
    }
    trap cleanup EXIT

    docker build -f "$DOCKERFILE" "${BUILD_ARGS[@]}" --target export -t "$TMP_TAG" "$REPO_ROOT"
    CID="$(docker create "$TMP_TAG" /anymacfs-server)"
    docker cp "$CID:/anymacfs-server" "$OUT_BIN"

    docker build -f "$DOCKERFILE" "${BUILD_ARGS[@]}" --target export-bundle -t "$BUNDLE_TAG" "$REPO_ROOT"
    BUNDLE_CID="$(docker create "$BUNDLE_TAG" /runtime-bundle.amfs.zst)"
    docker cp "$BUNDLE_CID:/runtime-bundle.amfs.zst" "$BUNDLE_OUT"
fi

chmod 0755 "$OUT_BIN"

if [[ ! -s "$OUT_BIN" ]]; then
    echo "[build-standalone] ERROR: missing or empty $OUT_BIN" >&2
    exit 1
fi
if [[ ! -s "$BUNDLE_OUT" ]]; then
    echo "[build-standalone] ERROR: missing or empty $BUNDLE_OUT" >&2
    exit 1
fi

echo "[build-standalone] Server artifact: $OUT_BIN"
ls -lh "$OUT_BIN"
echo "[build-standalone] Runtime bundle: $BUNDLE_OUT"
ls -lh "$BUNDLE_OUT"
if command -v file >/dev/null 2>&1; then
    file "$OUT_BIN"
fi
if command -v readelf >/dev/null 2>&1; then
    if readelf -d "$OUT_BIN" 2>/dev/null | grep -q 'NEEDED'; then
        echo "[build-standalone] ERROR: $OUT_BIN is not fully static (found NEEDED dynamic entries)" >&2
        readelf -d "$OUT_BIN" >&2
        exit 1
    fi
    echo "[build-standalone] readelf -d: zero NEEDED entries (static binary verified)"
fi
if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$OUT_BIN" "$BUNDLE_OUT"
fi

export PATH="$HOME/.local/bin:$HOME/.nsh/bin:$HOME/.cargo/bin:$PATH"
if [[ "${SKIP_DESKTOP_BUILD:-0}" != "1" ]]; then
    if command -v nsh >/dev/null 2>&1 \
        && command -v pkg-config >/dev/null 2>&1 \
        && pkg-config --exists gtk4; then
        echo "[build-standalone] Building unified desktop binary via scripts/build-ui.sh --desktop-only..."
        ANYMACFS_RUNTIME_BUNDLE="$BUNDLE_OUT" "$REPO_ROOT/scripts/build-ui.sh" --desktop-only
    else
        echo "[build-standalone] Skipping unified desktop build (requires nsh and gtk4 via pkg-config)"
    fi
else
    echo "[build-standalone] Skipping unified desktop build (SKIP_DESKTOP_BUILD=1)"
fi
