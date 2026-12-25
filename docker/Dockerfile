ARG WEBUI_SOURCE=prebuilt

# -----------------------------------------------------------------------------
# Stage 1: rust-builder
# Builds static Linux musl `anymacfs` and cross-compiled macOS `anymacfs-agent`.
# -----------------------------------------------------------------------------
FROM rust:slim AS rust-builder

ARG ZIG_VERSION=0.17.1
ARG CARGO_ZIGBUILD_VERSION=0.25.0

RUN apt-get update && apt-get install -y --no-install-recommends \
    musl-tools \
    curl \
    xz-utils \
    ca-certificates \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

RUN curl -fsSL "https://ziglang.org/download/${ZIG_VERSION}/zig-x86_64-linux-${ZIG_VERSION}.tar.xz" -o /tmp/zig.tar.xz \
    && mkdir -p /usr/local/zig \
    && tar -xf /tmp/zig.tar.xz -C /usr/local/zig --strip-components=1 \
    && ln -sf /usr/local/zig/zig /usr/local/bin/zig \
    && rm -f /tmp/zig.tar.xz

RUN curl -fsSL "https://github.com/rust-cross/cargo-zigbuild/releases/download/v${CARGO_ZIGBUILD_VERSION}/cargo-zigbuild-x86_64-unknown-linux-gnu.tar.xz" -o /tmp/czb.tar.xz \
    && tar -xf /tmp/czb.tar.xz -C /usr/local/cargo/bin/ --strip-components=1 cargo-zigbuild-x86_64-unknown-linux-gnu/cargo-zigbuild \
    && chmod +x /usr/local/cargo/bin/cargo-zigbuild \
    && rm -f /tmp/czb.tar.xz

RUN rustup target add x86_64-unknown-linux-musl x86_64-apple-darwin

WORKDIR /build
COPY Cargo.toml Cargo.lock* ./
COPY crates/ ./crates/

ARG CARGO_SPARSE_MIRROR=""

RUN if [ -n "${CARGO_SPARSE_MIRROR}" ]; then \
        mkdir -p "${CARGO_HOME:-/usr/local/cargo}" \
        && printf '[source.crates-io]\nreplace-with = "mirror"\n[source.mirror]\nregistry = "%s"\n' "${CARGO_SPARSE_MIRROR}" > "${CARGO_HOME:-/usr/local/cargo}/config.toml"; \
    fi \
    && cargo build --release -p anymacfs --target x86_64-unknown-linux-musl \
    && MACOSX_DEPLOYMENT_TARGET=13.0 cargo zigbuild --release -p anymacfs-agent --target x86_64-apple-darwin \
    && rm -f "${CARGO_HOME:-/usr/local/cargo}/config.toml" \
    && mkdir -p /out \
    && cp /build/target/x86_64-unknown-linux-musl/release/anymacfs /out/anymacfs \
    && cp /build/target/x86_64-apple-darwin/release/anymacfs-agent /out/anymacfs-agent \
    && strip /out/anymacfs \
    && test -s /out/anymacfs \
    && test -s /out/anymacfs-agent

# -----------------------------------------------------------------------------
# Stage 1b: webui-prebuilt / webui-source -> webui-builder
# Uses prebuilt ui/dist-web/ by default (WEBUI_SOURCE=prebuilt) or builds the
# pure Rust NSH + WPUI web bundle from source (WEBUI_SOURCE=source).
# -----------------------------------------------------------------------------
FROM alpine:3.21 AS webui-prebuilt

COPY ui/dist-web/ /webui/dist/

RUN find /webui/dist -type f \( -name '*.br' -o -name '*.gz' \) -delete \
    && test -s /webui/dist/index.html \
    && test -n "$(find /webui/dist -type f -name 'nsh.*.js' -print -quit)" \
    && test -n "$(find /webui/dist -type f -name 'nsh.*.wasm' -print -quit)" \
    && test -z "$(find /webui/dist -type f -name 'nsh-bindgen.*.js' -print -quit)"

FROM rust:slim AS webui-source

ARG NSH_WPUI_REV=16640646ed233123def877011d4de37fe3b2dcff

ENV NSH_INSTALL_DIR=/root/.nsh \
    PATH="/root/.local/bin:/root/.nsh/bin:${PATH}"

RUN apt-get update && apt-get install -y --no-install-recommends \
    curl \
    ca-certificates \
    git \
    clang \
    llvm \
    pkg-config \
    xz-utils \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add wasm32-unknown-unknown

RUN curl -fsSL https://nsh.dev/install.sh -o /tmp/nsh-install.sh \
    && NSH_VERSION=v0.10.1 sh /tmp/nsh-install.sh \
    && rm -f /tmp/nsh-install.sh \
    && nsh --version

RUN mkdir -p /home/xxnuo/projects \
    && git clone https://github.com/xxnuo/nsh-wpui.git /home/xxnuo/projects/nsh-wpui \
    && git -C /home/xxnuo/projects/nsh-wpui checkout "${NSH_WPUI_REV}"

WORKDIR /build/ui
COPY ui/Cargo.toml ui/Cargo.lock* ui/nsh.json ./
COPY ui/themes/ ./themes/
COPY ui/src/ ./src/

RUN rm -rf /tmp/nsh-web-out /webui/dist \
    && nsh package --target web --out /tmp/nsh-web-out \
    && INDEX_HTML="$(find /tmp/nsh-web-out -type f -name 'index.html' | sort | head -n 1)" \
    && test -n "${INDEX_HTML}" \
    && WEB_OUT_DIR="$(dirname "${INDEX_HTML}")" \
    && mkdir -p /webui/dist \
    && cp -a "${WEB_OUT_DIR}/." /webui/dist/ \
    && find /webui/dist -type f \( -name '*.br' -o -name '*.gz' \) -delete \
    && rm -rf /tmp/nsh-web-out \
    && test -s /webui/dist/index.html \
    && test -n "$(find /webui/dist -type f -name 'nsh.*.js' -print -quit)" \
    && test -n "$(find /webui/dist -type f -name 'nsh.*.wasm' -print -quit)" \
    && test -z "$(find /webui/dist -type f -name 'nsh-bindgen.*.js' -print -quit)"

FROM webui-${WEBUI_SOURCE} AS webui-builder

# -----------------------------------------------------------------------------
# Stage 2: qemu-builder
# Builds minimal x86_64-softmmu + qemu-img on Alpine 3.21 with KVM, vhost-net,
# virtio-9p, linux-aio, io_uring, slirp, dmg (zlib/bzip2), and zstd.
# -----------------------------------------------------------------------------
FROM alpine:3.21 AS qemu-builder

ARG QEMU_VERSION=10.2.4

RUN apk add --no-cache \
    build-base \
    meson \
    ninja \
    python3 \
    py3-packaging \
    py3-setuptools \
    glib-dev \
    pixman-dev \
    zlib-dev \
    bzip2-dev \
    zstd-dev \
    libaio-dev \
    liburing-dev \
    libslirp-dev \
    linux-headers \
    perl \
    bash \
    flex \
    bison \
    dtc-dev \
    libcap-ng-dev \
    attr-dev \
    pkgconf \
    curl \
    xz

WORKDIR /build
RUN curl -fsSL "https://download.qemu.org/qemu-${QEMU_VERSION}.tar.xz" -o qemu.tar.xz \
    && tar -xf qemu.tar.xz \
    && rm -f qemu.tar.xz \
    && mv "qemu-${QEMU_VERSION}" src

WORKDIR /build/src/build
RUN ../configure \
    --prefix=/usr/local \
    --target-list=x86_64-softmmu \
    --audio-drv-list= \
    --enable-kvm \
    --enable-vhost-net \
    --enable-vhost-kernel \
    --enable-virtfs \
    --enable-linux-aio \
    --enable-linux-io-uring \
    --enable-slirp \
    --enable-bzip2 \
    --enable-dmg \
    --enable-zstd \
    --enable-attr \
    --enable-cap-ng \
    --disable-gtk \
    --disable-sdl \
    --disable-spice \
    --disable-vnc \
    --disable-alsa \
    --disable-pa \
    --disable-oss \
    --disable-opengl \
    --disable-virglrenderer \
    --disable-xen \
    --disable-rbd \
    --disable-glusterfs \
    --disable-brlapi \
    --disable-docs \
    --disable-guest-agent \
    --disable-capstone \
    --disable-gnutls \
    --disable-curses \
    --disable-gtk-clipboard \
    --disable-spice-protocol \
    --disable-smartcard \
    --disable-libusb \
    --disable-usb-redir \
    --disable-tpm \
    --disable-vde \
    --disable-nettle \
    --disable-gcrypt \
    --disable-lzo \
    --disable-snappy \
    --disable-libssh \
    --disable-libnfs \
    --disable-vdi \
    --disable-vvfat \
    --disable-qcow1 \
    --disable-qed \
    --disable-parallels \
    --disable-bochs \
    --disable-cloop \
    --disable-libiscsi \
    --disable-mpath \
    --disable-passt \
    --disable-auth-pam \
    --disable-werror

RUN ninja -j"$(nproc)" qemu-system-x86_64 qemu-img \
    && mkdir -p /out/usr/local/bin /out/usr/local/share/qemu \
    && cp qemu-system-x86_64 qemu-img /out/usr/local/bin/ \
    && strip /out/usr/local/bin/qemu-system-x86_64 /out/usr/local/bin/qemu-img \
    && for f in bios-256k.bin efi-virtio.rom kvmvapic.bin linuxboot_dma.bin qboot.rom; do \
        cp "../pc-bios/$f" /out/usr/local/share/qemu/; \
    done

# -----------------------------------------------------------------------------
# Stage 3: assets
# Fetches open-source OpenCore + kexts + macserial.linux + matching 2M OVMF pair.
# Zero Apple proprietary assets are included.
# -----------------------------------------------------------------------------
FROM alpine:3.21 AS assets

ARG OSX_KVM_COMMIT=326053dd61f49375d5dfb28ee715d38b04b5cd8e

RUN apk add --no-cache curl unzip ca-certificates

COPY assets/opencore/ /assets/opencore/
COPY assets/guest/ /assets/guest/

RUN chmod +x /assets/opencore/fetch-opencore.sh /assets/guest/launch.sh \
    && ANYMACFS_TMP_DIR=/tmp /assets/opencore/fetch-opencore.sh /out/opencore \
    && mkdir -p /out/ovmf \
    && curl -fsSL --retry 3 "https://raw.githubusercontent.com/kholia/OSX-KVM/${OSX_KVM_COMMIT}/OVMF_CODE.fd" -o /out/ovmf/OVMF_CODE.fd \
    && curl -fsSL --retry 3 "https://raw.githubusercontent.com/kholia/OSX-KVM/${OSX_KVM_COMMIT}/OVMF_VARS.fd" -o /out/ovmf/OVMF_VARS.fd \
    && test -s /out/ovmf/OVMF_CODE.fd \
    && test -s /out/ovmf/OVMF_VARS.fd \
    && test "$(wc -c < /out/ovmf/OVMF_CODE.fd)" -le 2097152 \
    && test "$(wc -c < /out/ovmf/OVMF_VARS.fd)" -eq 131072

# -----------------------------------------------------------------------------
# Stage 4: runtime (< 200 MB)
# -----------------------------------------------------------------------------
FROM alpine:3.21 AS runtime

LABEL org.opencontainers.image.title="anymacfs" \
      org.opencontainers.image.description="Plug-and-play full read/write APFS, HFS+, FileVault & DMG mounting on Linux via Apple's native drivers (microVM) or VM-less Rust RO." \
      org.opencontainers.image.url="https://github.com/xxnuo/anymacfs" \
      org.opencontainers.image.source="https://github.com/xxnuo/anymacfs" \
      org.opencontainers.image.documentation="https://github.com/xxnuo/anymacfs#readme" \
      org.opencontainers.image.licenses="Apache-2.0"

RUN apk add --no-cache \
    tini \
    iproute2-minimal \
    sfdisk \
    mtools \
    fuse3 \
    ca-certificates \
    libaio \
    liburing \
    libslirp \
    glib \
    zstd \
    libbz2 \
    zlib \
    pixman \
    libfdt

COPY --from=qemu-builder /out/usr/local/bin/ /usr/local/bin/
COPY --from=qemu-builder /out/usr/local/share/qemu/ /usr/local/share/qemu/
COPY --from=rust-builder /out/anymacfs /usr/local/bin/anymacfs
COPY --from=rust-builder /out/anymacfs-agent /usr/local/share/anymacfs/guest/anymacfs-agent
COPY --from=webui-builder /webui/dist /usr/local/share/anymacfs/webui
COPY --from=assets /assets/guest/launch.sh /usr/local/share/anymacfs/guest/launch.sh
COPY --from=assets /out/opencore/ /usr/local/share/anymacfs/opencore/
COPY --from=assets /out/ovmf/ /usr/local/share/anymacfs/ovmf/
COPY --chmod=0755 docker/entrypoint.sh /usr/local/bin/entrypoint.sh

RUN chmod 0755 \
        /usr/local/bin/anymacfs \
        /usr/local/bin/entrypoint.sh \
        /usr/local/share/anymacfs/guest/anymacfs-agent \
        /usr/local/share/anymacfs/guest/launch.sh \
        /usr/local/share/anymacfs/opencore/macserial.linux \
    && ln -sf /usr/local/share/anymacfs/opencore/macserial.linux /usr/local/bin/macserial \
    && mkdir -p /cache /mnt/apfs /run/anymacfs \
    && if ldd /usr/local/bin/qemu-system-x86_64 /usr/local/bin/qemu-img | grep -q "not found"; then exit 1; fi \
    && /usr/local/bin/qemu-system-x86_64 --version >/dev/null \
    && /usr/local/bin/qemu-img --version >/dev/null

ENV CACHE_DIR="/cache" \
    MOUNT_POINT="/mnt/apfs" \
    MACOS_VERSION="sequoia"

VOLUME ["/cache"]

ENTRYPOINT ["/sbin/tini", "--", "/usr/local/bin/entrypoint.sh"]
