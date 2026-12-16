# syntax=docker/dockerfile:1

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

RUN cargo build --release -p anymacfs --target x86_64-unknown-linux-musl \
    && MACOSX_DEPLOYMENT_TARGET=13.0 cargo zigbuild --release -p anymacfs-agent --target x86_64-apple-darwin \
    && mkdir -p /out \
    && cp /build/target/x86_64-unknown-linux-musl/release/anymacfs /out/anymacfs \
    && cp /build/target/x86_64-apple-darwin/release/anymacfs-agent /out/anymacfs-agent \
    && strip /out/anymacfs \
    && test -s /out/anymacfs \
    && test -s /out/anymacfs-agent

# -----------------------------------------------------------------------------
# Stage 1b: webui-builder
# Builds the React + TypeScript + xterm.js WebUI bundle with pnpm (never bun).
# -----------------------------------------------------------------------------
FROM node:22-alpine AS webui-builder

RUN corepack enable && corepack prepare pnpm@10 --activate

WORKDIR /webui
COPY webui/package.json webui/pnpm-lock.yaml webui/pnpm-workspace.yaml ./
RUN pnpm install --frozen-lockfile

COPY webui/ ./
RUN pnpm run build \
    && test -s /webui/dist/index.html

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
