#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="$REPO_ROOT/dist"
OUT_BIN="$DIST_DIR/anymacfs"
DOCKERFILE="$REPO_ROOT/docker/Dockerfile.standalone"

mkdir -p "$DIST_DIR"

if [[ ! -s "$REPO_ROOT/ui/dist-web/index.html" ]]; then
    echo "[build-standalone] ui/dist-web/index.html missing; running scripts/build-ui.sh --web-only..."
    "$REPO_ROOT/scripts/build-ui.sh" --web-only
fi

if [[ -z "${CARGO_SPARSE_MIRROR:-}" && -f "$HOME/.cargo/config.toml" ]]; then
    if grep -q 'mirrors.tuna.tsinghua.edu.cn/crates.io-index' "$HOME/.cargo/config.toml"; then
        CARGO_SPARSE_MIRROR="sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/"
    fi
fi

BUILD_ARGS=()
if [[ -n "${CARGO_SPARSE_MIRROR:-}" ]]; then
    echo "[build-standalone] Using CARGO_SPARSE_MIRROR=${CARGO_SPARSE_MIRROR}"
    BUILD_ARGS+=(--build-arg "CARGO_SPARSE_MIRROR=${CARGO_SPARSE_MIRROR}")
fi

if docker buildx version >/dev/null 2>&1; then
    echo "[build-standalone] Building via docker buildx..."
    docker buildx build \
        -f "$DOCKERFILE" \
        "${BUILD_ARGS[@]}" \
        --target export \
        --output "type=local,dest=$DIST_DIR" \
        "$REPO_ROOT"
else
    echo "[build-standalone] docker buildx unavailable, falling back to docker build + docker cp..."
    TMP_TAG="anymacfs-standalone-export:$$"
    CID=""
    cleanup() {
        if [[ -n "$CID" ]]; then
            docker rm -f "$CID" >/dev/null 2>&1 || true
        fi
        docker rmi -f "$TMP_TAG" >/dev/null 2>&1 || true
    }
    trap cleanup EXIT

    docker build -f "$DOCKERFILE" "${BUILD_ARGS[@]}" --target export -t "$TMP_TAG" "$REPO_ROOT"
    CID="$(docker create "$TMP_TAG" /anymacfs)"
    docker cp "$CID:/anymacfs" "$OUT_BIN"
fi

chmod 0755 "$OUT_BIN"

if [[ ! -s "$OUT_BIN" ]]; then
    echo "[build-standalone] ERROR: missing or empty $OUT_BIN" >&2
    exit 1
fi

echo "[build-standalone] Artifact: $OUT_BIN"
ls -lh "$OUT_BIN"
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
    sha256sum "$OUT_BIN"
fi

export PATH="$HOME/.local/bin:$HOME/.nsh/bin:$HOME/.cargo/bin:$PATH"
if [[ "${SKIP_DESKTOP_BUILD:-0}" != "1" ]]; then
    if command -v nsh >/dev/null 2>&1 \
        && command -v pkg-config >/dev/null 2>&1 \
        && pkg-config --exists gtk4; then
        echo "[build-standalone] Building desktop client via scripts/build-ui.sh --desktop-only..."
        "$REPO_ROOT/scripts/build-ui.sh" --desktop-only
    else
        echo "[build-standalone] Skipping desktop build (requires nsh and gtk4 via pkg-config)"
    fi
else
    echo "[build-standalone] Skipping desktop build (SKIP_DESKTOP_BUILD=1)"
fi
