#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${1:-$REPO_ROOT/.tmp/qemu-windows}"

# shellcheck disable=SC1091
source "$REPO_ROOT/qemu/VERSION"

mkdir -p "$OUT_DIR"

echo "[build-qemu-windows] Building trimmed WHPX-patched QEMU ${QEMU_VERSION} -> ${OUT_DIR}"

if docker buildx version >/dev/null 2>&1; then
    docker buildx build \
        -f "$REPO_ROOT/qemu/Dockerfile.windows" \
        --build-arg "QEMU_VERSION=${QEMU_VERSION}" \
        --build-arg "QEMU_SHA256=${QEMU_SHA256}" \
        --build-arg "LIBSLIRP_VERSION=${LIBSLIRP_VERSION}" \
        --target export \
        --output "type=local,dest=${OUT_DIR}" \
        "$REPO_ROOT"
else
    TMP_TAG="anymacfs-qemu-windows-export:$$"
    CID=""
    cleanup() {
        if [[ -n "$CID" ]]; then
            docker rm -f "$CID" >/dev/null 2>&1 || true
        fi
        docker rmi -f "$TMP_TAG" >/dev/null 2>&1 || true
    }
    trap cleanup EXIT

    docker build \
        -f "$REPO_ROOT/qemu/Dockerfile.windows" \
        --build-arg "QEMU_VERSION=${QEMU_VERSION}" \
        --build-arg "QEMU_SHA256=${QEMU_SHA256}" \
        --build-arg "LIBSLIRP_VERSION=${LIBSLIRP_VERSION}" \
        --target export \
        -t "$TMP_TAG" \
        "$REPO_ROOT"
    CID="$(docker create "$TMP_TAG" /qemu-system-x86_64.exe)"
    docker cp "$CID:/." "$OUT_DIR/"
fi

if [[ ! -s "$OUT_DIR/qemu-system-x86_64.exe" ]]; then
    echo "[build-qemu-windows] ERROR: missing $OUT_DIR/qemu-system-x86_64.exe" >&2
    exit 1
fi

echo "[build-qemu-windows] Done. Output directory:"
ls -lh "$OUT_DIR"
