#!/bin/bash
set -u

PATH="/usr/bin:/bin:/usr/sbin:/sbin"
export PATH

SHARE_DIR="/Volumes/anymacfs"
if [ -f "/tmp/anymacfs/env.sh" ] || [ -f "/tmp/anymacfs/anymacfs-agent" ]; then
  SHARE_DIR="/tmp/anymacfs"
fi
ENV_FILE="$SHARE_DIR/env.sh"
AGENT_SRC="$SHARE_DIR/anymacfs-agent"
AGENT_DST="/tmp/anymacfs-agent"
LOCK_DIR="/tmp/anymacfs-launch.lock"
LOG_FILE="/var/log/anymacfs-launch.log"

# Prevent duplicate concurrent launch if already running.
if ! /bin/mkdir "$LOCK_DIR" 2>/dev/null; then
  exit 0
fi

# Clean up lock if we exit early before exec replaces this shell process.
cleanup_lock() {
  /bin/rmdir "$LOCK_DIR" 2>/dev/null || true
}
trap cleanup_lock EXIT

fail() {
  echo "[anymacfs-launch] ERROR: $1"
  exit 1
}

# Keep all scratch work off the 9p mount so STAGE_TO_RAM unmount always succeeds.
cd /tmp || fail "failed to chdir /tmp"

exec >> "$LOG_FILE" 2>&1
echo "[anymacfs-launch] starting in macOS Recovery ($(uname -a))"

# Wait briefly for env.sh and agent binary to be visible over virtio-9p.
waited=0
while [ ! -f "$ENV_FILE" ] || [ ! -f "$AGENT_SRC" ]; do
  waited=$((waited + 1))
  if [ "$waited" -ge 50 ]; then
    echo "[anymacfs-launch] WARN: timed out waiting for $ENV_FILE or $AGENT_SRC"
    break
  fi
  sleep 0.2
done

# Default runtime configuration (overridden by /Volumes/anymacfs/env.sh).
TRANSPORT="tcp"
ANYMACFS_LISTEN_VSOCK=""
AGENT_IP="10.99.0.2"
AGENT_NETMASK="255.255.255.252"
AGENT_PORT="19999"
AGENT_TOKEN=""
MTU="9000"
DEBUG="0"
STAGE_TO_RAM="0"

if [ -f "$ENV_FILE" ]; then
  # shellcheck disable=SC1090
  . "$ENV_FILE"
fi

if [ "$DEBUG" = "1" ] || [ "$DEBUG" = "true" ]; then
  if [ -w /dev/console ]; then
    exec > >(/usr/bin/tee -a "$LOG_FILE" >/dev/console 2>&1) 2>&1
  fi
fi

# Mandatory AppleVirtIOSocket credit-window fix: macOS defaults net.vsock.recvspace=524288
# while the virtio-vsock credit window caps at 262144, causing >256 KiB H->G stalls unless
# recvspace is set to 262144 BEFORE any vsock listener is bound.
/usr/sbin/sysctl -w net.vsock.recvspace=262144 >/dev/null 2>&1 || true
/usr/sbin/sysctl -w net.vsock.sendspace=2097152 >/dev/null 2>&1 || true

ACTIVE_MTU="0"
if [ "$TRANSPORT" = "vsock" ] || [ -n "$ANYMACFS_LISTEN_VSOCK" ]; then
  TRANSPORT="vsock"
  ANYMACFS_LISTEN_VSOCK="${ANYMACFS_LISTEN_VSOCK:-$AGENT_PORT}"
  echo "[anymacfs-launch] transport=vsock port=$ANYMACFS_LISTEN_VSOCK (skipping en* network config)"
else
  # Wait up to 30s (600 * 0.05s) for virtio-net interface (fast path checks en0 directly).
  IFACE=""
  if /sbin/ifconfig en0 >/dev/null 2>&1; then
    IFACE="en0"
  else
    i=0
    while [ "$i" -lt 600 ]; do
      for cand in en0 en1 $(/sbin/ifconfig -l 2>/dev/null || true); do
        case "$cand" in
          en[0-9]*)
            if /sbin/ifconfig "$cand" >/dev/null 2>&1; then
              IFACE="$cand"
              break 2
            fi
            ;;
        esac
      done
      sleep 0.05
      i=$((i + 1))
    done
  fi

  if [ -z "$IFACE" ]; then
    echo "[anymacfs-launch] diagnostics: ifconfig -l => $(/sbin/ifconfig -l 2>&1 || true)"
    /usr/sbin/ioreg -l 2>/dev/null | /usr/bin/grep -iE 'virtio|ethernet|net' | /usr/bin/head -n 40 || true
    fail "no network interface (en*) found within 30s"
  fi

  echo "[anymacfs-launch] configuring $IFACE at $AGENT_IP/$AGENT_NETMASK"
  /sbin/ifconfig "$IFACE" "$AGENT_IP" netmask "$AGENT_NETMASK" up || \
    fail "failed to configure $IFACE IP"

  ACTIVE_MTU="1500"
  for try_mtu in "$MTU" 4096 1500; do
    if /sbin/ifconfig "$IFACE" mtu "$try_mtu" >/dev/null 2>&1; then
      ACTIVE_MTU="$try_mtu"
      break
    fi
  done
  echo "[anymacfs-launch] $IFACE MTU set to $ACTIVE_MTU (requested $MTU)"

  # Apply high-throughput TCP/socket sysctl tunings in a single sysctl invocation
  # (maxsockbuf precedes sendspace/recvspace).
  /usr/sbin/sysctl -w \
    kern.ipc.maxsockbuf=33554432 \
    net.inet.tcp.sendspace=8388608 \
    net.inet.tcp.recvspace=8388608 \
    net.inet.tcp.autorcvbufmax=16777216 \
    net.inet.tcp.autosndbufmax=16777216 \
    net.inet.tcp.rfc1323=1 \
    net.inet.tcp.delayed_ack=0 \
    net.inet.tcp.sack=1 >/dev/null 2>&1 || true
fi

# Raise file descriptor soft limit when supported by Recovery kernel.
ulimit -n 65536 2>/dev/null || ulimit -n 10240 2>/dev/null || true

# Stage agent binary into guest RAM (/tmp) before optional 9p unmount.
[ -f "$AGENT_SRC" ] || fail "$AGENT_SRC not found"

if [ "$SHARE_DIR" = "/tmp/anymacfs" ]; then
  /bin/mv -f "$AGENT_SRC" "$AGENT_DST" || /bin/cp -f "$AGENT_SRC" "$AGENT_DST" || \
    fail "failed to stage $AGENT_SRC to $AGENT_DST"
else
  /bin/cp -f "$AGENT_SRC" "$AGENT_DST" || \
    fail "failed to copy $AGENT_SRC to $AGENT_DST"
fi
/bin/chmod 0755 "$AGENT_DST" || true

# Ad-hoc sign the guest agent with APFS snapshot entitlements so fs_snapshot_create(2)
# succeeds under apfs.kext in macOS Recovery (best-effort if codesign is unavailable).
if [ -x /usr/bin/codesign ]; then
  ENT_PLIST="/tmp/anymacfs-agent.ent.plist"
  /bin/cat > "$ENT_PLIST" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>com.apple.developer.vfs.snapshot</key>
  <true/>
  <key>com.apple.private.apfs.snapshot</key>
  <true/>
</dict>
</plist>
EOF
  if /usr/bin/codesign -f -s - --entitlements "$ENT_PLIST" "$AGENT_DST" >/dev/null 2>&1; then
    echo "[anymacfs-launch] ad-hoc signed $AGENT_DST with APFS snapshot entitlements"
  else
    echo "[anymacfs-launch] WARN: ad-hoc codesign failed for $AGENT_DST"
  fi
  /bin/rm -f "$ENT_PLIST" || true
fi

# Export runtime variables for anymacfs-agent (never log AGENT_TOKEN).
export TRANSPORT ANYMACFS_LISTEN_VSOCK AGENT_IP AGENT_NETMASK AGENT_PORT AGENT_TOKEN MTU ACTIVE_MTU DEBUG STAGE_TO_RAM
if [ "$TRANSPORT" != "vsock" ]; then
  export ANYMACFS_LISTEN_ADDR="${AGENT_IP}:${AGENT_PORT}"
fi
export ANYMACFS_TOKEN="$AGENT_TOKEN"
export ANYMACFS_DEBUG="$DEBUG"

if [ "$STAGE_TO_RAM" = "1" ] || [ "$STAGE_TO_RAM" = "true" ]; then
  echo "[anymacfs-launch] STAGE_TO_RAM enabled; detaching 9p script fd before unmounting $SHARE_DIR"
  exec /bin/sh -c '
    SHARE_DIR="$1"
    AGENT_DST="$2"
    /sbin/umount "$SHARE_DIR" >/dev/null 2>&1 || /sbin/umount -f "$SHARE_DIR" >/dev/null 2>&1 || true
    echo "[anymacfs-launch] exec $AGENT_DST after 9p unmount"
    exec "$AGENT_DST"
  ' _ "$SHARE_DIR" "$AGENT_DST"
fi

echo "[anymacfs-launch] exec $AGENT_DST on ${AGENT_IP}:${AGENT_PORT}"
exec "$AGENT_DST"
