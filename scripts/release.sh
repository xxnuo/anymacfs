#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="$HOME/.nsh/bin:$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

DEFAULT_VERSION="$(awk -F'"' '/^version = / {print $2; exit}' "$REPO_ROOT/Cargo.toml")"
RAW_VERSION="${VERSION:-${GITHUB_REF_NAME:-$DEFAULT_VERSION}}"
VERSION="${RAW_VERSION#v}"
CLEAN_VER="$VERSION"

DIST_DIR="${DIST_DIR:-$REPO_ROOT/dist}"
[[ "$DIST_DIR" = /* ]] || DIST_DIR="$REPO_ROOT/$DIST_DIR"
RELEASE_DIR="${RELEASE_DIR:-$DIST_DIR/release}"
[[ "$RELEASE_DIR" = /* ]] || RELEASE_DIR="$REPO_ROOT/$RELEASE_DIR"
TMP_DIR="${TMP_DIR:-$REPO_ROOT/.tmp}"
[[ "$TMP_DIR" = /* ]] || TMP_DIR="$REPO_ROOT/$TMP_DIR"

IMAGE="${IMAGE:-anymacfs}"
RELEASE_FORMATS="${RELEASE_FORMATS:-auto}"
SKIP_TESTS="${SKIP_TESTS:-0}"
DOCKER_SAVE="${DOCKER_SAVE:-1}"
WEBUI_SOURCE="${WEBUI_SOURCE:-prebuilt}"
RUNTIME_BUNDLE="${ANYMACFS_RUNTIME_BUNDLE:-$TMP_DIR/runtime-bundle.amfs.zst}"
NSH_WPUI_REV="${NSH_WPUI_REV:-aebf5a700be979824cdafd9acc08ff95bfdabfb1}"

export TMPDIR="$TMP_DIR"
WORK_DIR="$TMP_DIR/release"
mkdir -p "$DIST_DIR" "$TMP_DIR"

cleanup() {
    rm -rf "$WORK_DIR"
}
trap cleanup EXIT

detect_sparse_mirror() {
    if [[ -n "${CARGO_SPARSE_MIRROR:-}" ]]; then
        return 0
    fi
    if [[ -f "$HOME/.cargo/config.toml" ]]; then
        if grep -q 'mirrors.ustc.edu.cn/crates.io-index' "$HOME/.cargo/config.toml" \
            || grep -q 'mirrors.tuna.tsinghua.edu.cn/crates.io-index' "$HOME/.cargo/config.toml"; then
            CARGO_SPARSE_MIRROR="sparse+https://mirrors.ustc.edu.cn/crates.io-index/"
        fi
    fi
}

detect_sparse_mirror
DOCKER_MIRROR_ARGS=()
if [[ -n "${CARGO_SPARSE_MIRROR:-}" ]]; then
    echo "[release] Using CARGO_SPARSE_MIRROR=${CARGO_SPARSE_MIRROR}"
    DOCKER_MIRROR_ARGS+=(--build-arg "CARGO_SPARSE_MIRROR=${CARGO_SPARSE_MIRROR}")
fi

DO_TAR=0
DO_DEB=0
DO_RPM=0
DO_ARCH=0
DO_DOCKER=0

parse_formats() {
    local normalized
    normalized="${RELEASE_FORMATS//,/ }"
    if [[ "$normalized" == "auto" ]]; then
        DO_TAR=1
        if command -v dpkg-deb >/dev/null 2>&1; then DO_DEB=1; fi
        if command -v rpmbuild >/dev/null 2>&1; then DO_RPM=1; fi
        if command -v makepkg >/dev/null 2>&1 && [[ "$(id -u)" -ne 0 ]]; then DO_ARCH=1; fi
        if command -v docker >/dev/null 2>&1; then DO_DOCKER=1; fi
        return 0
    fi

    local fmt
    for fmt in $normalized; do
        case "$fmt" in
            tar) DO_TAR=1 ;;
            deb)
                if ! command -v dpkg-deb >/dev/null 2>&1; then
                    echo "[release] ERROR: dpkg-deb not found for requested format 'deb'" >&2
                    exit 1
                fi
                DO_DEB=1
                ;;
            rpm)
                if ! command -v rpmbuild >/dev/null 2>&1; then
                    echo "[release] ERROR: rpmbuild not found for requested format 'rpm'" >&2
                    exit 1
                fi
                DO_RPM=1
                ;;
            arch)
                if ! command -v makepkg >/dev/null 2>&1; then
                    echo "[release] ERROR: makepkg not found for requested format 'arch'" >&2
                    exit 1
                fi
                if [[ "$(id -u)" -eq 0 ]]; then
                    echo "[release] ERROR: makepkg cannot run as root for requested format 'arch'" >&2
                    exit 1
                fi
                DO_ARCH=1
                ;;
            docker)
                if ! command -v docker >/dev/null 2>&1; then
                    echo "[release] ERROR: docker not found for requested format 'docker'" >&2
                    exit 1
                fi
                DO_DOCKER=1
                ;;
            *)
                echo "[release] ERROR: unknown release format: $fmt" >&2
                exit 1
                ;;
        esac
    done
}

build_webui() {
    if command -v nsh >/dev/null 2>&1; then
        echo "[release] Building WebAssembly WebUI via scripts/build-ui.sh --web-only..."
        "$REPO_ROOT/scripts/build-ui.sh" --web-only
        return 0
    fi

    if ! command -v docker >/dev/null 2>&1; then
        echo "[release] ERROR: neither nsh nor docker is available to build WebUI" >&2
        exit 1
    fi

    echo "[release] nsh not found on host; extracting WebUI from docker/Dockerfile webui-source..."
    local web_out="$WORK_DIR/webui-export"
    rm -rf "$web_out" "$REPO_ROOT/ui/dist-web"
    mkdir -p "$web_out" "$REPO_ROOT/ui/dist-web"
    if docker buildx version >/dev/null 2>&1; then
        docker buildx build \
            -f "$REPO_ROOT/docker/Dockerfile" \
            --build-arg WEBUI_SOURCE=source \
            "${DOCKER_MIRROR_ARGS[@]}" \
            --target webui-source \
            --output "type=local,dest=$web_out" \
            "$REPO_ROOT"
        cp -a "$web_out/webui/dist/." "$REPO_ROOT/ui/dist-web/"
    else
        local tag="anymacfs-webui-export:$$"
        local cid=""
        docker build \
            -f "$REPO_ROOT/docker/Dockerfile" \
            --build-arg WEBUI_SOURCE=source \
            "${DOCKER_MIRROR_ARGS[@]}" \
            --target webui-source \
            -t "$tag" \
            "$REPO_ROOT"
        cid="$(docker create "$tag" /bin/true)"
        docker cp "$cid:/webui/dist/." "$REPO_ROOT/ui/dist-web/"
        docker rm -f "$cid" >/dev/null 2>&1 || true
        docker rmi -f "$tag" >/dev/null 2>&1 || true
    fi
}

build_desktop_in_docker() {
    echo "[release] Host lacks gtk4/nsh; building unified desktop binary inside Docker..."
    local ctx="$WORK_DIR/desktop-docker"
    local df="$ctx/Dockerfile"
    rm -rf "$ctx"
    mkdir -p "$ctx"

    cat > "$df" <<'EOF'
FROM rust:bookworm AS builder
ARG NSH_WPUI_REV=aebf5a700be979824cdafd9acc08ff95bfdabfb1
ARG CARGO_SPARSE_MIRROR=""

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    pkg-config \
    libgtk-4-dev \
    libglib2.0-dev \
    libpango1.0-dev \
    libcairo2-dev \
    libgraphene-1.0-dev \
    libfontconfig1-dev \
    libharfbuzz-dev \
    libfuse3-dev \
    git \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN mkdir -p /workspace \
    && git clone https://github.com/xxnuo/nsh-wpui.git /workspace/nsh-wpui \
    && git -C /workspace/nsh-wpui checkout "${NSH_WPUI_REV}"

WORKDIR /workspace/anymacfs
COPY Cargo.toml Cargo.lock* ./
COPY crates/ ./crates/
COPY assets/ ./assets/
COPY ui/ ./ui/
COPY .tmp/runtime-bundle.amfs.zst /workspace/anymacfs/runtime-bundle.amfs.zst

RUN if [ -n "${CARGO_SPARSE_MIRROR}" ]; then \
        mkdir -p "${CARGO_HOME:-/usr/local/cargo}" \
        && printf '[source.crates-io]\nreplace-with = "mirror"\n[source.mirror]\nregistry = "%s"\n' "${CARGO_SPARSE_MIRROR}" > "${CARGO_HOME:-/usr/local/cargo}/config.toml"; \
    fi \
    && ANYMACFS_WEB_DIST=/workspace/anymacfs/ui/dist-web \
    ANYMACFS_RUNTIME_BUNDLE=/workspace/anymacfs/runtime-bundle.amfs.zst \
    cargo build --release --manifest-path /workspace/anymacfs/ui/Cargo.toml --bin anymacfs --features embedded-runtime \
    && rm -f "${CARGO_HOME:-/usr/local/cargo}/config.toml" \
    && mkdir -p /out \
    && cp /workspace/anymacfs/ui/target/release/anymacfs /out/anymacfs \
    && strip /out/anymacfs \
    && chmod 0755 /out/anymacfs

FROM scratch AS export
COPY --from=builder /out/anymacfs /anymacfs
EOF

    if docker buildx version >/dev/null 2>&1; then
        docker buildx build \
            -f "$df" \
            --build-arg "NSH_WPUI_REV=${NSH_WPUI_REV}" \
            "${DOCKER_MIRROR_ARGS[@]}" \
            --target export \
            --output "type=local,dest=$DIST_DIR" \
            "$REPO_ROOT"
    else
        local tag="anymacfs-desktop-export:$$"
        local cid=""
        docker build \
            -f "$df" \
            --build-arg "NSH_WPUI_REV=${NSH_WPUI_REV}" \
            "${DOCKER_MIRROR_ARGS[@]}" \
            --target export \
            -t "$tag" \
            "$REPO_ROOT"
        cid="$(docker create "$tag" /anymacfs)"
        docker cp "$cid:/anymacfs" "$DIST_DIR/anymacfs"
        docker rm -f "$cid" >/dev/null 2>&1 || true
        docker rmi -f "$tag" >/dev/null 2>&1 || true
    fi
    chmod 0755 "$DIST_DIR/anymacfs"
}

run_tests() {
    echo "[release] Running unified workspace, integration, UI, and cross-target test suites..."
    bash "$REPO_ROOT/scripts/run-test-suite.sh" --profile full
}

package_tarballs() {
    echo "[release] Packaging portable tar.gz archives..."
    local desktop_pkg="anymacfs-${CLEAN_VER}-linux-x86_64"
    local server_pkg="anymacfs-server-${CLEAN_VER}-linux-x86_64-musl"
    local webui_pkg="anymacfs-webui-${CLEAN_VER}-wasm32"

    mkdir -p "$WORK_DIR/$desktop_pkg" "$WORK_DIR/$server_pkg" "$WORK_DIR/$webui_pkg"

    install -m 0755 "$DIST_DIR/anymacfs" "$WORK_DIR/$desktop_pkg/anymacfs"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs.desktop" "$WORK_DIR/$desktop_pkg/anymacfs.desktop"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs.svg" "$WORK_DIR/$desktop_pkg/anymacfs.svg"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs-daemon.service" "$WORK_DIR/$desktop_pkg/anymacfs-daemon.service"
    install -m 0644 "$REPO_ROOT/LICENSE" "$WORK_DIR/$desktop_pkg/LICENSE"
    install -m 0644 "$REPO_ROOT/README.md" "$WORK_DIR/$desktop_pkg/README.md"
    install -m 0644 "$REPO_ROOT/README.zh-CN.md" "$WORK_DIR/$desktop_pkg/README.zh-CN.md"
    tar --owner=0 --group=0 -C "$WORK_DIR" -czf "$RELEASE_DIR/${desktop_pkg}.tar.gz" "$desktop_pkg"

    install -m 0755 "$DIST_DIR/anymacfs-server" "$WORK_DIR/$server_pkg/anymacfs-server"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs-server.service" "$WORK_DIR/$server_pkg/anymacfs-server.service"
    install -m 0644 "$REPO_ROOT/LICENSE" "$WORK_DIR/$server_pkg/LICENSE"
    install -m 0644 "$REPO_ROOT/README.md" "$WORK_DIR/$server_pkg/README.md"
    install -m 0644 "$REPO_ROOT/README.zh-CN.md" "$WORK_DIR/$server_pkg/README.zh-CN.md"
    tar --owner=0 --group=0 -C "$WORK_DIR" -czf "$RELEASE_DIR/${server_pkg}.tar.gz" "$server_pkg"

    cp -a "$REPO_ROOT/ui/dist-web/." "$WORK_DIR/$webui_pkg/"
    tar --owner=0 --group=0 -C "$WORK_DIR" -czf "$RELEASE_DIR/${webui_pkg}.tar.gz" "$webui_pkg"
}

package_deb() {
    local deb_ver="$CLEAN_VER"
    deb_ver="$(printf '%s' "$deb_ver" | tr -c '0-9A-Za-z.+~-' '.')"
    if [[ ! "$deb_ver" =~ ^[0-9] ]]; then
        deb_ver="0.${deb_ver}"
    fi
    local deb_root="$WORK_DIR/deb/anymacfs_${deb_ver}_amd64"
    echo "[release] Packaging Debian package anymacfs_${deb_ver}_amd64.deb..."

    mkdir -p \
        "$deb_root/DEBIAN" \
        "$deb_root/usr/bin" \
        "$deb_root/usr/lib/systemd/system" \
        "$deb_root/usr/share/applications" \
        "$deb_root/usr/share/icons/hicolor/scalable/apps" \
        "$deb_root/usr/share/doc/anymacfs"

    install -m 0755 "$DIST_DIR/anymacfs" "$deb_root/usr/bin/anymacfs"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs-daemon.service" "$deb_root/usr/lib/systemd/system/anymacfs-daemon.service"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs.desktop" "$deb_root/usr/share/applications/anymacfs.desktop"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs.svg" "$deb_root/usr/share/icons/hicolor/scalable/apps/anymacfs.svg"
    install -m 0644 "$REPO_ROOT/LICENSE" "$deb_root/usr/share/doc/anymacfs/LICENSE"

    local installed_kb
    installed_kb="$(du -sk "$deb_root" | awk '{print $1}')"
    cat > "$deb_root/DEBIAN/control" <<EOF
Package: anymacfs
Version: ${deb_ver}
Section: utils
Priority: optional
Architecture: amd64
Installed-Size: ${installed_kb}
Depends: libgtk-4-1, fuse3
Maintainer: AnyMacFS Contributors <noreply@anymacfs.io>
Description: Native macOS APFS and HFS+ mounter and Finder for Linux
 Mount and manage macOS APFS, HFS+, and FileVault encrypted drives on Linux
 using Apple's native recovery filesystem stack with zero-port desktop interop.
EOF

    cat > "$deb_root/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ] && [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
    if [ -z "$2" ]; then
        systemctl enable --now anymacfs-daemon.service >/dev/null 2>&1 || true
    else
        systemctl try-restart anymacfs-daemon.service >/dev/null 2>&1 || true
    fi
fi
EOF

    cat > "$deb_root/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
case "$1" in
    remove|deconfigure)
        if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
            systemctl disable --now anymacfs-daemon.service >/dev/null 2>&1 || true
        fi
        ;;
esac
EOF

    cat > "$deb_root/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
EOF

    chmod 0755 "$deb_root/DEBIAN/postinst" "$deb_root/DEBIAN/prerm" "$deb_root/DEBIAN/postrm"

    dpkg-deb --build --root-owner-group "$deb_root" "$RELEASE_DIR/anymacfs_${deb_ver}_amd64.deb"
}

package_rpm() {
    local rpm_ver="${CLEAN_VER%%-*}"
    local rpm_suffix="${CLEAN_VER#${rpm_ver}}"
    local rpm_rel="1"
    if [[ -n "$rpm_suffix" ]]; then
        rpm_suffix="${rpm_suffix#-}"
        rpm_suffix="${rpm_suffix//-/.}"
        rpm_rel="1.${rpm_suffix}"
    fi
    local rpm_top="$WORK_DIR/rpmbuild"
    echo "[release] Packaging RPM package anymacfs-${rpm_ver}-${rpm_rel}.x86_64.rpm..."

    mkdir -p "$rpm_top/BUILD" "$rpm_top/BUILDROOT" "$rpm_top/RPMS" "$rpm_top/SOURCES" "$rpm_top/SPECS" "$rpm_top/SRPMS"
    install -m 0755 "$DIST_DIR/anymacfs" "$rpm_top/SOURCES/anymacfs"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs-daemon.service" "$rpm_top/SOURCES/anymacfs-daemon.service"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs.desktop" "$rpm_top/SOURCES/anymacfs.desktop"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs.svg" "$rpm_top/SOURCES/anymacfs.svg"
    install -m 0644 "$REPO_ROOT/LICENSE" "$rpm_top/SOURCES/LICENSE"

    cat > "$rpm_top/SPECS/anymacfs.spec" <<EOF
%global debug_package %{nil}
%global _build_id_links none
%define __strip /bin/true

Name:           anymacfs
Version:        ${rpm_ver}
Release:        ${rpm_rel}
Summary:        Native macOS APFS and HFS+ mounter and Finder for Linux
License:        Apache-2.0
BuildArch:      x86_64
AutoReqProv:    no
Requires:       gtk4, fuse3

%description
Mount and manage macOS APFS, HFS+, and FileVault encrypted drives on Linux
using Apple's native recovery filesystem stack with zero-port desktop interop.

%install
mkdir -p %{buildroot}/usr/bin
mkdir -p %{buildroot}/usr/lib/systemd/system
mkdir -p %{buildroot}/usr/share/applications
mkdir -p %{buildroot}/usr/share/icons/hicolor/scalable/apps
mkdir -p %{buildroot}/usr/share/licenses/anymacfs
install -m 0755 %{_sourcedir}/anymacfs %{buildroot}/usr/bin/anymacfs
install -m 0644 %{_sourcedir}/anymacfs-daemon.service %{buildroot}/usr/lib/systemd/system/anymacfs-daemon.service
install -m 0644 %{_sourcedir}/anymacfs.desktop %{buildroot}/usr/share/applications/anymacfs.desktop
install -m 0644 %{_sourcedir}/anymacfs.svg %{buildroot}/usr/share/icons/hicolor/scalable/apps/anymacfs.svg
install -m 0644 %{_sourcedir}/LICENSE %{buildroot}/usr/share/licenses/anymacfs/LICENSE

%post
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
    if [ "\$1" -eq 1 ]; then
        systemctl enable --now anymacfs-daemon.service >/dev/null 2>&1 || true
    else
        systemctl try-restart anymacfs-daemon.service >/dev/null 2>&1 || true
    fi
fi

%preun
if [ "\$1" -eq 0 ] && [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    systemctl disable --now anymacfs-daemon.service >/dev/null 2>&1 || true
fi

%postun
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi

%files
/usr/bin/anymacfs
/usr/lib/systemd/system/anymacfs-daemon.service
/usr/share/applications/anymacfs.desktop
/usr/share/icons/hicolor/scalable/apps/anymacfs.svg
/usr/share/licenses/anymacfs/LICENSE
EOF

    rpmbuild --define "_topdir $rpm_top" -bb "$rpm_top/SPECS/anymacfs.spec"
    cp "$rpm_top/RPMS/x86_64/"*.rpm "$RELEASE_DIR/"
}

package_arch() {
    local arch_ver="${CLEAN_VER//-/_}"
    local arch_dir="$WORK_DIR/arch"
    echo "[release] Packaging Arch Linux package anymacfs-${arch_ver}-1-x86_64.pkg.tar.zst..."

    mkdir -p "$arch_dir/build" "$arch_dir/src"
    install -m 0755 "$DIST_DIR/anymacfs" "$arch_dir/anymacfs"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs-daemon.service" "$arch_dir/anymacfs-daemon.service"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs.desktop" "$arch_dir/anymacfs.desktop"
    install -m 0644 "$REPO_ROOT/packaging/anymacfs.svg" "$arch_dir/anymacfs.svg"
    install -m 0644 "$REPO_ROOT/LICENSE" "$arch_dir/LICENSE"

    cat > "$arch_dir/anymacfs.install" <<'EOF'
post_install() {
    if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        systemctl daemon-reload >/dev/null 2>&1 || true
        systemctl enable --now anymacfs-daemon.service >/dev/null 2>&1 || true
    fi
}

post_upgrade() {
    if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        systemctl daemon-reload >/dev/null 2>&1 || true
        systemctl try-restart anymacfs-daemon.service >/dev/null 2>&1 || true
    fi
}

pre_remove() {
    if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        systemctl disable --now anymacfs-daemon.service >/dev/null 2>&1 || true
    fi
}

post_remove() {
    if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        systemctl daemon-reload >/dev/null 2>&1 || true
    fi
}
EOF

    cat > "$arch_dir/PKGBUILD" <<EOF
pkgname=anymacfs
pkgver=${arch_ver}
pkgrel=1
pkgdesc='Native macOS APFS and HFS+ mounter and Finder for Linux'
arch=('x86_64')
license=('Apache-2.0')
depends=('gtk4' 'fuse3')
install=anymacfs.install
options=('!strip' '!debug')
source=('anymacfs' 'anymacfs.desktop' 'anymacfs.svg' 'anymacfs-daemon.service' 'LICENSE')
sha256sums=('SKIP' 'SKIP' 'SKIP' 'SKIP' 'SKIP')

package() {
    install -Dm755 "\$srcdir/anymacfs" "\$pkgdir/usr/bin/anymacfs"
    install -Dm644 "\$srcdir/anymacfs-daemon.service" "\$pkgdir/usr/lib/systemd/system/anymacfs-daemon.service"
    install -Dm644 "\$srcdir/anymacfs.desktop" "\$pkgdir/usr/share/applications/anymacfs.desktop"
    install -Dm644 "\$srcdir/anymacfs.svg" "\$pkgdir/usr/share/icons/hicolor/scalable/apps/anymacfs.svg"
    install -Dm644 "\$srcdir/LICENSE" "\$pkgdir/usr/share/licenses/\$pkgname/LICENSE"
}
EOF

    (
        cd "$arch_dir"
        PKGEXT='.pkg.tar.zst' \
        BUILDDIR="$arch_dir/build" \
        PKGDEST="$RELEASE_DIR" \
        SRCDEST="$arch_dir/src" \
        makepkg -f --clean --nodeps
    )
}

build_and_save_docker() {
    echo "[release] Building Docker image ${IMAGE}:${VERSION} and ${IMAGE}:latest..."
    docker build \
        -f "$REPO_ROOT/docker/Dockerfile" \
        --build-arg "WEBUI_SOURCE=${WEBUI_SOURCE}" \
        "${DOCKER_MIRROR_ARGS[@]}" \
        -t "${IMAGE}:${VERSION}" \
        -t "${IMAGE}:latest" \
        "$REPO_ROOT"

    if [[ "$DOCKER_SAVE" == "1" ]]; then
        local out_archive="$RELEASE_DIR/anymacfs-docker-${CLEAN_VER}-linux-amd64.tar.zst"
        echo "[release] Saving Docker image archive to $out_archive..."
        docker save "${IMAGE}:${VERSION}" "${IMAGE}:latest" | zstd -T0 -3 -f -o "$out_archive"
    fi
}

parse_formats

echo "[release] Version=${VERSION} Formats: tar=$DO_TAR deb=$DO_DEB rpm=$DO_RPM arch=$DO_ARCH docker=$DO_DOCKER"

if [[ "$SKIP_TESTS" != "1" ]]; then
    run_tests
else
    echo "[release] Skipping tests (SKIP_TESTS=1)"
fi

rm -rf "$RELEASE_DIR" "$WORK_DIR"
mkdir -p "$RELEASE_DIR" "$WORK_DIR"

build_webui

echo "[release] Building static musl server binary and runtime bundle..."
SKIP_DESKTOP_BUILD=1 "$REPO_ROOT/scripts/build-standalone.sh"

if [[ "$(uname -s)" == "Linux" ]] && command -v pkg-config >/dev/null 2>&1 && pkg-config --exists gtk4 && command -v nsh >/dev/null 2>&1; then
    echo "[release] Building unified desktop binary on host..."
    ANYMACFS_RUNTIME_BUNDLE="$RUNTIME_BUNDLE" "$REPO_ROOT/scripts/build-ui.sh" --desktop-only
elif command -v docker >/dev/null 2>&1; then
    build_desktop_in_docker
else
    echo "[release] ERROR: cannot build unified desktop binary (missing host gtk4/nsh and docker)" >&2
    exit 1
fi

if [[ "$DO_DOCKER" -eq 1 ]]; then
    build_and_save_docker
fi

if [[ "$DO_TAR" -eq 1 ]]; then
    package_tarballs
fi
if [[ "$DO_DEB" -eq 1 ]]; then
    package_deb
fi
if [[ "$DO_RPM" -eq 1 ]]; then
    package_rpm
fi
if [[ "$DO_ARCH" -eq 1 ]]; then
    package_arch
fi

echo "[release] Generating and verifying SHA256SUMS..."
(
    cd "$RELEASE_DIR"
    mapfile -t artifacts < <(find . -maxdepth 1 -type f ! -name 'SHA256SUMS' -printf '%f\n' | LC_ALL=C sort)
    if [[ "${#artifacts[@]}" -eq 0 ]]; then
        echo "[release] ERROR: no release artifacts produced in $RELEASE_DIR" >&2
        exit 1
    fi
    sha256sum "${artifacts[@]}" > SHA256SUMS
    sha256sum -c SHA256SUMS
)

echo "[release] Release artifacts ready in $RELEASE_DIR:"
ls -lh "$RELEASE_DIR"
