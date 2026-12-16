#!/usr/bin/env bash
set -euo pipefail

# 100-cycle mount / write / fsync / verify / SIGINT|SIGTERM unmount / eject consistency test
# followed by native macOS Recovery fsck_apfs -n verification (0 errors required).
# All temporary files and mount points reside under .tmp/ (never host /tmp).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

IMAGE="${ANYMACFS_IMAGE:-}"
CACHE_DIR="${CACHE_DIR:-}"
MACOS_VERSION="${MACOS_VERSION:-sequoia}"
TEST_DISKS_DIR="${TEST_DISKS_DIR:-$REPO_ROOT/.tmp/test-disks}"
CYCLES=100
PLAIN_CYCLES=""
FV_CYCLES=""
FAST_BOOT=1
FSCK_EVERY=0
BOOT_TIMEOUT_SECS="${CONSISTENCY_BOOT_TIMEOUT_SECS:-240}"
UNMOUNT_TIMEOUT_SECS="${CONSISTENCY_UNMOUNT_TIMEOUT_SECS:-45}"
PASS_SECRET="anymacfs-test-pass"

WORK_DIR="$REPO_ROOT/.tmp/consistency-work-$$"
MNT_DIR="$REPO_ROOT/.tmp/consistency-mnt-$$"

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Options:
  --image <DOCKER_IMAGE>   Docker image to test (default: auto-detect anymacfs:latest/m4/m3/m2/m1)
  --cache-dir <DIR>        Cache directory with BaseSystem.dmg, boot.img, and FAST_BOOT snapshots
  --macos-version <VER>    macOS Recovery version (default: sequoia)
  --cycles <N>             Total cycles when --plain-cycles/--fv-cycles are omitted (default: 100)
  --plain-cycles <N>       Number of apfs_plain.img cycles (default: 50)
  --fv-cycles <N>          Number of apfs_fv.img cycles (default: 50)
  --no-fast-boot           Disable FAST_BOOT=true (run cold boot every cycle)
  --fsck-every <N>         Also run intermediate fsck_apfs every N cycles (default: 0, final only)
  -h, --help               Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --image)
      IMAGE="$2"
      shift 2
      ;;
    --cache-dir)
      CACHE_DIR="$2"
      shift 2
      ;;
    --macos-version)
      MACOS_VERSION="$2"
      shift 2
      ;;
    --cycles)
      CYCLES="$2"
      shift 2
      ;;
    --plain-cycles)
      PLAIN_CYCLES="$2"
      shift 2
      ;;
    --fv-cycles)
      FV_CYCLES="$2"
      shift 2
      ;;
    --no-fast-boot)
      FAST_BOOT=0
      shift
      ;;
    --fsck-every)
      FSCK_EVERY="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "[consistency_100] ERROR: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [[ -z "$PLAIN_CYCLES" && -z "$FV_CYCLES" ]]; then
  PLAIN_CYCLES=$(( (CYCLES + 1) / 2 ))
  FV_CYCLES=$(( CYCLES / 2 ))
elif [[ -z "$PLAIN_CYCLES" ]]; then
  PLAIN_CYCLES=0
elif [[ -z "$FV_CYCLES" ]]; then
  FV_CYCLES=0
fi
TOTAL_CYCLES=$(( PLAIN_CYCLES + FV_CYCLES ))

if [[ "$TOTAL_CYCLES" -le 0 ]]; then
  echo "[consistency_100] ERROR: total cycles must be > 0" >&2
  exit 1
fi

ACTIVE_CONTAINER=""
HOST_UID="$(id -u)"
HOST_GID="$(id -g)"

log() {
  printf '[consistency_100] %s\n' "$*"
}

fail() {
  printf '[consistency_100] FAIL: %s\n' "$*" >&2
  exit 1
}

now_ms() {
  uv run python -c 'import time; print(int(time.monotonic() * 1000))'
}

force_unmount_mnt() {
  local target_mnt="${1:-$MNT_DIR}"
  if grep -Fqs " $target_mnt " /proc/self/mountinfo 2>/dev/null || mountpoint -q "$target_mnt" 2>/dev/null; then
    fusermount3 -uz "$target_mnt" 2>/dev/null || umount -l "$target_mnt" 2>/dev/null || true
    if grep -Fqs " $target_mnt " /proc/self/mountinfo 2>/dev/null && [[ -n "${IMAGE:-}" ]]; then
      docker run --rm --privileged --entrypoint /bin/sh \
        -v "$REPO_ROOT/.tmp:$REPO_ROOT/.tmp:rshared" \
        "$IMAGE" -c "fusermount3 -uz '$target_mnt' 2>/dev/null || umount -l '$target_mnt' 2>/dev/null || true" >/dev/null 2>&1 || true
    fi
  else
    fusermount3 -uz "$target_mnt" 2>/dev/null || true
  fi
}

cleanup() {
  set +e
  if [[ -n "$ACTIVE_CONTAINER" ]]; then
    docker rm -f "$ACTIVE_CONTAINER" >/dev/null 2>&1 || true
  fi
  force_unmount_mnt "$MNT_DIR"
  rm -rf "$MNT_DIR" "$WORK_DIR"
}
trap cleanup EXIT

resolve_docker_image() {
  if [[ -n "$IMAGE" ]]; then
    docker image inspect "$IMAGE" >/dev/null 2>&1 || fail "Docker image not found: $IMAGE"
    return 0
  fi
  for cand in "anymacfs:latest" "anymacfs:m4" "anymacfs:m3" "anymacfs:m2" "anymacfs:m1"; do
    if docker image inspect "$cand" >/dev/null 2>&1; then
      IMAGE="$cand"
      return 0
    fi
  done
  fail "no anymacfs Docker image found (tried anymacfs:latest, m4, m3, m2, m1)"
}

resolve_cache_dir() {
  if [[ -n "$CACHE_DIR" ]]; then
    mkdir -p "$CACHE_DIR"
    return 0
  fi
  if [[ -f "$REPO_ROOT/.tmp/cache/$MACOS_VERSION/BaseSystem.dmg" ]]; then
    CACHE_DIR="$REPO_ROOT/.tmp/cache"
  elif [[ -f "$REPO_ROOT/.tmp/m1-cache/$MACOS_VERSION/BaseSystem.dmg" ]]; then
    CACHE_DIR="$REPO_ROOT/.tmp/m1-cache"
  else
    CACHE_DIR="$REPO_ROOT/.tmp/cache"
    mkdir -p "$CACHE_DIR"
  fi
}

run_cycle_workload() {
  local mnt_dir="$1"
  local disk_label="$2"
  local cycle_idx="$3"
  local expected_prev="$4"

  uv run python - "$mnt_dir" "$disk_label" "$cycle_idx" "$expected_prev" <<'PY'
import os
import sys

mnt_dir = sys.argv[1]
label = sys.argv[2]
cycle_idx = int(sys.argv[3])
expected_prev = int(sys.argv[4])

base = os.path.join(mnt_dir, f"c100_{label}")
os.makedirs(base, exist_ok=True)

sentinel_path = os.path.join(base, "persist_state.txt")
if expected_prev > 0:
    if not os.path.isfile(sentinel_path):
        raise AssertionError(f"missing persistent sentinel {sentinel_path} from cycle {expected_prev}")
    with open(sentinel_path, "r", encoding="utf-8") as f:
        got = f.read().strip()
    want = f"{label}:{expected_prev}"
    if got != want:
        raise AssertionError(f"persistent sentinel mismatch: got={got!r}, expected={want!r}")

# Write a bounded rotating payload + unique cycle file, fsync, and verify readback.
cur_file = os.path.join(base, f"cycle_{cycle_idx:04d}.bin")
payload = (f"anymacfs-{label}-cycle-{cycle_idx}-".encode("ascii") * 2048)[:65536]
with open(cur_file, "wb") as f:
    f.write(payload)
    f.flush()
    os.fsync(f.fileno())

with open(cur_file, "rb") as f:
    if f.read() != payload:
        raise AssertionError(f"readback mismatch on {cur_file}")

# Overwrite fixed-size rolling file to exercise in-place block updates without growing disk usage.
rolling_file = os.path.join(base, "rolling_payload.bin")
roll_data = bytes([cycle_idx % 251]) * 65536
with open(rolling_file, "wb") as f:
    f.write(roll_data)
    f.flush()
    os.fsync(f.fileno())

# Update xattr + verify + remove + re-set + symlink on rolling file (strictly asserted on APFS).
attr_name = "user.anymacfs_cycle"
attr_val = f"{label}:{cycle_idx}".encode("ascii")
os.setxattr(rolling_file, attr_name, attr_val)
if os.getxattr(rolling_file, attr_name) != attr_val:
    raise AssertionError("xattr readback mismatch")
if attr_name not in os.listxattr(rolling_file):
    raise AssertionError("xattr missing from listxattr")
os.removexattr(rolling_file, attr_name)
if attr_name in os.listxattr(rolling_file):
    raise AssertionError("xattr still present after removexattr")
os.setxattr(rolling_file, attr_name, attr_val)

sym_path = os.path.join(base, "latest.link")
if os.path.lexists(sym_path):
    os.unlink(sym_path)
os.symlink(f"cycle_{cycle_idx:04d}.bin", sym_path)
if os.readlink(sym_path) != f"cycle_{cycle_idx:04d}.bin":
    raise AssertionError("symlink readlink mismatch")

# Prune older per-cycle files (keep at most previous 1) so 1 GiB test images never fill up.
for fname in os.listdir(base):
    if fname.startswith("cycle_") and fname.endswith(".bin"):
        try:
            num = int(fname[len("cycle_") : -len(".bin")])
        except ValueError:
            continue
        if num < cycle_idx - 1:
            os.unlink(os.path.join(base, fname))

# Atomically update sentinel for next cycle verification.
tmp_sentinel = os.path.join(base, ".persist_state.tmp")
with open(tmp_sentinel, "w", encoding="utf-8") as f:
    f.write(f"{label}:{cycle_idx}\n")
    f.flush()
    os.fsync(f.fileno())
os.replace(tmp_sentinel, sentinel_path)
PY
}

verify_images_fsck() {
  local phase_tag="$1"
  local check_plain="$2"
  local check_fv="$3"

  log "=== Recovery fsck_apfs verification ($phase_tag) ==="
  local fsck_work="$WORK_DIR/fsck-$phase_tag"
  local share_9p="$fsck_work/9p"
  rm -rf "$fsck_work"
  mkdir -p "$fsck_work" "$share_9p"

  local smc_osk
  smc_osk="$(uv run python -c 'import codecs; print(codecs.decode("bheuneqjbexolgurfrjbeqfthneqrqcyrnfrqbagfgrny(p)NccyrPbzchgreVap", "rot_13"))')"

  local cpu_arg
  cpu_arg="$(uv run python - <<'PY'
flags = set()
vendor = "Other"
with open("/proc/cpuinfo", "r", encoding="utf-8") as f:
    for line in f:
        if ":" not in line:
            continue
        k, v = [x.strip() for x in line.split(":", 1)]
        if k == "vendor_id" and vendor == "Other":
            vendor = "Intel" if v == "GenuineIntel" else ("Amd" if v == "AuthenticAMD" else "Other")
        elif k == "flags":
            flags.update(v.split())
            break
def has(q):
    m = {"invtsc": "nonstop_tsc", "sse4.2": "sse4_2", "tsc-deadline": "tsc_deadline_timer"}
    if q == "spec-ctrl":
        return "spec_ctrl" in flags or "ibrs" in flags
    return m.get(q, q) in flags
model = "Skylake-Client-v4" if ("avx2" in flags or not flags) else "Haswell-noTSX"
parts = [model, "vendor=GenuineIntel", "vmx=off", "vmware-cpuid-freq=on", "-pdpe1gb", "-hle", "-rtm"]
if vendor == "Intel":
    for f in ["invtsc", "aes", "pclmulqdq", "avx", "avx2", "fma", "bmi1", "bmi2",
              "ssse3", "sse4.2", "popcnt", "xsave", "xsaveopt", "xgetbv1", "movbe", "rdrand"]:
        if not flags or has(f):
            parts.append("+" + f)
else:
    if model == "Skylake-Client-v4":
        parts.append("+spec-ctrl" if has("spec-ctrl") else "-spec-ctrl")
    for f in ["pcid", "invpcid", "tsc-deadline", "xsavec", "xsaves"]:
        parts.append(("+" if has(f) else "-") + f)
    for f in ["ssse3", "sse4.2", "popcnt", "avx", "avx2", "aes", "fma", "bmi1", "bmi2",
              "smep", "xsave", "xsaveopt", "xgetbv1", "movbe", "rdrand"]:
        if not flags or has(f):
            parts.append("+" + f)
parts.append("check")
print(",".join(parts))
PY
)"

  local sz_plain sz_fv
  sz_plain="$(stat -c '%s' "$DISK_WORK_DIR/apfs_plain.img")"
  sz_fv="$(stat -c '%s' "$DISK_WORK_DIR/apfs_fv.img")"

  cat > "$share_9p/launch.sh" <<EOF
#!/bin/bash
set -u
PATH="/usr/bin:/bin:/usr/sbin:/sbin"
export PATH

LOCK_DIR="/tmp/anymacfs-c100-fsck.lock"
if ! /bin/mkdir "\$LOCK_DIR" 2>/dev/null; then
  exit 0
fi

SHARE_DIR="/Volumes/anymacfs"
LOG_FILE="/tmp/c100-fsck.log"
exec > >(/usr/bin/tee -a "\$LOG_FILE" >/dev/console 2>&1) 2>&1

write_status() {
  if [ -d "\$SHARE_DIR" ]; then
    printf '%s\n' "\$1" > "\$SHARE_DIR/fsck.status" 2>/dev/null || true
    /bin/cp -f "\$LOG_FILE" "\$SHARE_DIR/fsck.log" 2>/dev/null || true
  fi
}

fail_fsck() {
  echo "[guest-fsck] ERROR: \$1"
  write_status "FAILED: \$1"
  /bin/sync
  /sbin/halt -q
  exit 1
}

sleep 3

find_disk_by_bytes() {
  local target_bytes="\$1"
  for _ in \$(seq 1 30); do
    for cand in /dev/disk[0-9] /dev/disk[1-9][0-9]; do
      [ -e "\$cand" ] || continue
      local sz
      sz="\$(/usr/sbin/diskutil info "\$cand" 2>/dev/null | /usr/bin/awk -F'[()]' '/Disk Size:/ { for (i=1; i<=NF; i++) if (\$i ~ /Bytes/) { gsub(/[^0-9]/, "", \$i); print \$i; exit } }')"
      if [ "\$sz" = "\$target_bytes" ]; then
        echo "\$cand"
        return 0
      fi
    done
    sleep 0.5
  done
  return 1
}

find_part_dev() {
  local whole="\$1"
  local part
  part="\$(/usr/sbin/diskutil list "\$whole" | /usr/bin/awk '/Apple_APFS/ { print \$NF; exit }')"
  [ -n "\$part" ] || return 1
  echo "/dev/\$part"
}

unmount_disk_retry() {
  local disk="\$1"
  if /usr/sbin/diskutil unmountDisk "\$disk"; then
    return 0
  fi
  for _ in 1 2 3 4 5; do
    sleep 1
    if /usr/sbin/diskutil unmountDisk force "\$disk"; then
      return 0
    fi
  done
  return 1
}

if [ "$check_fv" = "1" ]; then
  DISK_FV="\$(find_disk_by_bytes "$sz_fv")" || fail_fsck "apfs_fv not found"
  FV_PART="\$(find_part_dev "\$DISK_FV")" || fail_fsck "apfs_fv partition not found"
  FV_STORE="\${FV_PART#/dev/}"
  FV_VOL="\$(/usr/sbin/diskutil apfs list | /usr/bin/awk -v s="\$FV_STORE" '(\$0 ~ ("(^|[[:space:]])" s "([[:space:]]|\$)")) { f=1 } f && /\+-> Volume / { for (i=1; i<=NF; i++) if (\$i ~ /^disk[0-9]+s[0-9]+\$/) { print \$i; exit } }')"
  [ -n "\$FV_VOL" ] || fail_fsck "could not locate FileVault APFS volume for \$FV_STORE"
  printf '%s\n' "$PASS_SECRET" | /usr/sbin/diskutil apfs unlockVolume "/dev/\$FV_VOL" -nomount -stdinpassphrase || fail_fsck "unlockVolume \$FV_VOL failed"
  echo "[guest-fsck] fsck_apfs -n -l \$FV_PART"
  /sbin/fsck_apfs -n -l "\$FV_PART" || fail_fsck "fsck_apfs -n -l failed on apfs_fv"
  unmount_disk_retry "\$DISK_FV" || fail_fsck "unmountDisk \$DISK_FV failed"
  /usr/sbin/diskutil eject "\$DISK_FV" || true
fi

if [ "$check_plain" = "1" ]; then
  DISK_PLAIN="\$(find_disk_by_bytes "$sz_plain")" || fail_fsck "apfs_plain not found"
  PLAIN_PART="\$(find_part_dev "\$DISK_PLAIN")" || fail_fsck "apfs_plain partition not found"
  unmount_disk_retry "\$DISK_PLAIN" || fail_fsck "unmountDisk \$DISK_PLAIN failed"
  echo "[guest-fsck] fsck_apfs -n \$PLAIN_PART"
  /sbin/fsck_apfs -n "\$PLAIN_PART" || fail_fsck "fsck_apfs -n failed on apfs_plain"
  /usr/sbin/diskutil eject "\$DISK_PLAIN" || true
fi

write_status "SUCCESS"
/bin/sync
sleep 1
/sbin/halt -q
exit 0
EOF
  chmod 0755 "$share_9p/launch.sh"

  cat > "$fsck_work/run-fsck.sh" <<EOF
#!/bin/sh
set -eu
cp /usr/local/share/anymacfs/ovmf/OVMF_VARS.fd /work/OVMF_VARS.fd
exec /usr/local/bin/qemu-system-x86_64 \\
  -machine "q35,accel=kvm,kernel-irqchip=on" \\
  -global ICH9-LPC.disable_s3=1 \\
  -global ICH9-LPC.disable_s4=1 \\
  -global ICH9-LPC.acpi-pci-hotplug-with-bridge-support=off \\
  -rtc base=utc -smbios type=2 -display none -vga none -audio none -no-reboot \\
  -device "isa-applesmc,osk=$smc_osk" \\
  -cpu "$cpu_arg" \\
  -smp "4,sockets=1,dies=1,cores=4,threads=1" -m 4096 \\
  -drive "if=pflash,format=raw,readonly=on,file=/usr/local/share/anymacfs/ovmf/OVMF_CODE.fd" \\
  -drive "if=pflash,format=raw,file=/work/OVMF_VARS.fd" \\
  -drive "id=opencore,if=none,file=/cache/boot.img,format=raw,cache=writeback,aio=threads" \\
  -device "virtio-blk-pci,drive=opencore,bootindex=1" \\
  -drive "id=recovery,if=none,file=/cache/$MACOS_VERSION/BaseSystem.dmg,format=dmg,readonly=on" \\
  -device "virtio-blk-pci,drive=recovery,bootindex=2" \\
  -drive "id=d0,if=none,file=/disks/apfs_plain.img,format=raw,readonly=on,cache=writeback,aio=threads" \\
  -device "nvme,drive=d0,serial=FSCKPLAIN01" \\
  -drive "id=d1,if=none,file=/disks/apfs_fv.img,format=raw,readonly=on,cache=writeback,aio=threads" \\
  -device "nvme,drive=d1,serial=FSCKFV00001" \\
  -fsdev "local,id=fsdev0,path=/work/9p,security_model=none,readonly=off" \\
  -device "virtio-9p-pci,fsdev=fsdev0,mount_tag=anymacfs" \\
  -netdev "user,id=net0" -device "virtio-net-pci,netdev=net0" \\
  -chardev "file,id=serial0,path=/work/serial.log" -serial "chardev:serial0"
EOF
  chmod 0755 "$fsck_work/run-fsck.sh"

  local ctr="anymacfs-c100-fsck-${phase_tag}-$$"
  ACTIVE_CONTAINER="$ctr"
  docker run --name "$ctr" --rm -d --entrypoint /bin/sh \
    --device /dev/kvm --security-opt apparmor:unconfined \
    -v "$CACHE_DIR:/cache" \
    -v "$DISK_WORK_DIR:/disks" \
    -v "$fsck_work:/work" \
    "$IMAGE" /work/run-fsck.sh >/dev/null

  local start_ts now_ts
  start_ts="$(date +%s)"
  while docker ps -q --filter "name=^${ctr}$" | grep -q .; do
    now_ts="$(date +%s)"
    if [[ $((now_ts - start_ts)) -ge 180 ]]; then
      cat "$share_9p/fsck.log" 2>/dev/null || true
      fail "fsck Recovery VM timed out ($phase_tag)"
    fi
    sleep 1
  done
  ACTIVE_CONTAINER=""

  local st=""
  [[ -f "$share_9p/fsck.status" ]] && st="$(tr -d '\r\n' < "$share_9p/fsck.status")"
  if [[ "$st" != "SUCCESS" ]]; then
    cat "$share_9p/fsck.log" 2>/dev/null || true
    fail "fsck_apfs failed ($phase_tag): ${st:-<missing>}"
  fi
  sed 's/^/  [fsck] /' "$share_9p/fsck.log"
  log "PASS: fsck_apfs ($phase_tag) reported 0 errors"
}

mkdir -p "$WORK_DIR" "$MNT_DIR"
resolve_docker_image
resolve_cache_dir

if [[ ! -f "$TEST_DISKS_DIR/apfs_plain.img" ]] || [[ ! -f "$TEST_DISKS_DIR/apfs_fv.img" ]] || [[ ! -f "$TEST_DISKS_DIR/fv.keyfile" ]]; then
  log "test disks missing in $TEST_DISKS_DIR; running tests/gen_test_disks.sh..."
  "$SCRIPT_DIR/gen_test_disks.sh" --image "$IMAGE" --cache-dir "$CACHE_DIR" --macos-version "$MACOS_VERSION"
fi

DISK_WORK_DIR="$WORK_DIR/disks"
mkdir -p "$DISK_WORK_DIR"
cp --sparse=always "$TEST_DISKS_DIR/apfs_plain.img" "$DISK_WORK_DIR/apfs_plain.img"
cp --sparse=always "$TEST_DISKS_DIR/apfs_fv.img" "$DISK_WORK_DIR/apfs_fv.img"
cp "$TEST_DISKS_DIR/fv.keyfile" "$DISK_WORK_DIR/fv.keyfile"
chmod 0600 "$DISK_WORK_DIR/fv.keyfile"

FAST_BOOT_VAL="false"
if [[ "$FAST_BOOT" -eq 1 ]]; then
  FAST_BOOT_VAL="true"
fi

log "Configuration:"
log "  image:         $IMAGE"
log "  cache_dir:     $CACHE_DIR"
log "  work_dir:      $WORK_DIR"
log "  mount_point:   $MNT_DIR"
log "  plain_cycles:  $PLAIN_CYCLES"
log "  fv_cycles:     $FV_CYCLES"
log "  total_cycles:  $TOTAL_CYCLES"
log "  fast_boot:     $FAST_BOOT_VAL"

PASS_CYCLES=0
FAIL_CYCLES=0
TOTAL_MOUNT_MS=0
TOTAL_UNMOUNT_MS=0
SIGINT_COUNT=0
SIGTERM_COUNT=0
LAST_PLAIN_OK=0
LAST_FV_OK=0
SUITE_START_MS="$(now_ms)"

run_single_cycle() {
  local global_idx="$1"
  local disk_kind="$2"
  local local_idx="$3"

  local img_in_ctr expected_prev is_fv=0
  if [[ "$disk_kind" == "plain" ]]; then
    img_in_ctr="/disks/apfs_plain.img"
    expected_prev="$LAST_PLAIN_OK"
  else
    img_in_ctr="/disks/apfs_fv.img"
    expected_prev="$LAST_FV_OK"
    is_fv=1
  fi

  local sig
  if (( RANDOM % 2 == 0 )); then
    sig="SIGINT"
  else
    sig="SIGTERM"
  fi
  # Ensure both signals are always exercised even on small cycle counts
  if [[ "$global_idx" -eq 1 ]]; then
    sig="SIGINT"
  elif [[ "$global_idx" -eq 2 ]]; then
    sig="SIGTERM"
  fi

  force_unmount_mnt "$MNT_DIR"
  mkdir -p "$MNT_DIR"

  local ctr="anymacfs-c100-${global_idx}-$$"
  local docker_args=(
    run -d
    --name "$ctr"
    --device /dev/kvm
    --device /dev/fuse
    --device /dev/net/tun
    --cap-add SYS_ADMIN
    --cap-add NET_ADMIN
    --security-opt apparmor:unconfined
    -v "$CACHE_DIR:/cache"
    -v "$DISK_WORK_DIR:/disks"
    -v "$MNT_DIR:$MNT_DIR:rshared"
    -e "TARGET=$img_in_ctr"
    -e "MOUNT_POINT=$MNT_DIR"
    -e "MACOS_VERSION=$MACOS_VERSION"
    -e "PUID=$HOST_UID"
    -e "PGID=$HOST_GID"
    -e "IGNORE_PERMISSIONS=true"
    -e "FAST_BOOT=$FAST_BOOT_VAL"
    -e "WEB_ENABLE=false"
  )
  if [[ -e /dev/vhost-net ]]; then
    docker_args+=(--device /dev/vhost-net)
  fi
  if [[ "$is_fv" -eq 1 ]]; then
    docker_args+=(-e "KEY_FILE=/disks/fv.keyfile")
  fi
  docker_args+=("$IMAGE" mount)

  local t_start_ms t_mount_done_ms mount_ms=0 unmount_ms=0
  local cycle_ok=1
  local err_reason=""

  t_start_ms="$(now_ms)"
  ACTIVE_CONTAINER="$ctr"
  if ! docker "${docker_args[@]}" >/dev/null; then
    err_reason="docker run failed"
    cycle_ok=0
  fi

  if [[ "$cycle_ok" -eq 1 ]]; then
    local start_s now_s
    start_s="$(date +%s)"
    while true; do
      if ! docker ps -q --filter "name=^${ctr}$" | grep -q .; then
        err_reason="container exited prematurely before mount ready"
        docker logs "$ctr" >&2 || true
        cycle_ok=0
        break
      fi
      if mountpoint -q "$MNT_DIR" 2>/dev/null && ls "$MNT_DIR" >/dev/null 2>&1; then
        t_mount_done_ms="$(now_ms)"
        mount_ms=$((t_mount_done_ms - t_start_ms))
        break
      fi
      now_s="$(date +%s)"
      if [[ $((now_s - start_s)) -ge "$BOOT_TIMEOUT_SECS" ]]; then
        err_reason="timed out waiting for mount (${BOOT_TIMEOUT_SECS}s)"
        docker logs "$ctr" >&2 || true
        cycle_ok=0
        break
      fi
      sleep 0.2
    done
  fi

  if [[ "$cycle_ok" -eq 1 ]]; then
    if ! run_cycle_workload "$MNT_DIR" "$disk_kind" "$local_idx" "$expected_prev"; then
      err_reason="workload/persistence verification failed"
      cycle_ok=0
    fi
  fi

  if [[ "$cycle_ok" -eq 1 ]]; then
    local t_sig_ms t_umount_done_ms rc
    t_sig_ms="$(now_ms)"
    docker kill --signal="$sig" "$ctr" >/dev/null 2>&1 || true
    rc="$(timeout "$UNMOUNT_TIMEOUT_SECS" docker wait "$ctr" 2>/dev/null || echo 124)"
    t_umount_done_ms="$(now_ms)"
    unmount_ms=$((t_umount_done_ms - t_sig_ms))

    if [[ "$rc" != "0" ]]; then
      err_reason="clean $sig unmount exited with status $rc"
      docker logs "$ctr" >&2 || true
      cycle_ok=0
    elif mountpoint -q "$MNT_DIR" 2>/dev/null || grep -Fqs " $MNT_DIR " /proc/self/mountinfo 2>/dev/null; then
      err_reason="mountpoint $MNT_DIR still mounted after container exit"
      cycle_ok=0
    elif [[ "$is_fv" -eq 1 ]] && docker logs "$ctr" 2>&1 | grep -Fq "$PASS_SECRET"; then
      err_reason="SECURITY VIOLATION: passphrase appeared in container logs"
      cycle_ok=0
    fi
  fi

  docker rm -f "$ctr" >/dev/null 2>&1 || true
  ACTIVE_CONTAINER=""
  force_unmount_mnt "$MNT_DIR"

  if [[ "$cycle_ok" -eq 1 ]]; then
    PASS_CYCLES=$((PASS_CYCLES + 1))
    TOTAL_MOUNT_MS=$((TOTAL_MOUNT_MS + mount_ms))
    TOTAL_UNMOUNT_MS=$((TOTAL_UNMOUNT_MS + unmount_ms))
    if [[ "$sig" == "SIGINT" ]]; then
      SIGINT_COUNT=$((SIGINT_COUNT + 1))
    else
      SIGTERM_COUNT=$((SIGTERM_COUNT + 1))
    fi
    if [[ "$disk_kind" == "plain" ]]; then
      LAST_PLAIN_OK="$local_idx"
    else
      LAST_FV_OK="$local_idx"
    fi
    printf '[consistency_100] [%03d/%03d] disk=%-5s iter=%03d sig=%-7s mount=%5dms unmount=%5dms status=PASS\n' \
      "$global_idx" "$TOTAL_CYCLES" "$disk_kind" "$local_idx" "$sig" "$mount_ms" "$unmount_ms"
  else
    FAIL_CYCLES=$((FAIL_CYCLES + 1))
    printf '[consistency_100] [%03d/%03d] disk=%-5s iter=%03d sig=%-7s status=FAIL (%s)\n' \
      "$global_idx" "$TOTAL_CYCLES" "$disk_kind" "$local_idx" "$sig" "$err_reason" >&2
  fi
}

GLOBAL_IDX=0
for i in $(seq 1 "$PLAIN_CYCLES"); do
  GLOBAL_IDX=$((GLOBAL_IDX + 1))
  run_single_cycle "$GLOBAL_IDX" "plain" "$i"
  if [[ "$FSCK_EVERY" -gt 0 ]] && (( GLOBAL_IDX % FSCK_EVERY == 0 )) && [[ "$GLOBAL_IDX" -lt "$TOTAL_CYCLES" ]]; then
    verify_images_fsck "mid-${GLOBAL_IDX}" 1 0
  fi
done

for i in $(seq 1 "$FV_CYCLES"); do
  GLOBAL_IDX=$((GLOBAL_IDX + 1))
  run_single_cycle "$GLOBAL_IDX" "fv" "$i"
  if [[ "$FSCK_EVERY" -gt 0 ]] && (( GLOBAL_IDX % FSCK_EVERY == 0 )) && [[ "$GLOBAL_IDX" -lt "$TOTAL_CYCLES" ]]; then
    verify_images_fsck "mid-${GLOBAL_IDX}" 1 1
  fi
done

SUITE_END_MS="$(now_ms)"
TOTAL_WALL_MS=$((SUITE_END_MS - SUITE_START_MS))

# Mandatory final macOS native fsck_apfs verification across tested images
CHECK_PLAIN=0
CHECK_FV=0
[[ "$PLAIN_CYCLES" -gt 0 ]] && CHECK_PLAIN=1
[[ "$FV_CYCLES" -gt 0 ]] && CHECK_FV=1
verify_images_fsck "final" "$CHECK_PLAIN" "$CHECK_FV"

AVG_MOUNT_MS=0
AVG_UNMOUNT_MS=0
if [[ "$PASS_CYCLES" -gt 0 ]]; then
  AVG_MOUNT_MS=$((TOTAL_MOUNT_MS / PASS_CYCLES))
  AVG_UNMOUNT_MS=$((TOTAL_UNMOUNT_MS / PASS_CYCLES))
fi

echo "========================================================================"
echo "100 轮一致性与优雅卸载压测汇总"
echo "  总轮次:          $TOTAL_CYCLES (plain=$PLAIN_CYCLES, fv=$FV_CYCLES)"
echo "  成功轮次:        $PASS_CYCLES"
echo "  失败轮次:        $FAIL_CYCLES"
echo "  信号分布:        SIGINT=$SIGINT_COUNT, SIGTERM=$SIGTERM_COUNT"
echo "  平均挂载耗时:    ${AVG_MOUNT_MS} ms"
echo "  平均卸载耗时:    ${AVG_UNMOUNT_MS} ms"
echo "  压测总耗时:      $((TOTAL_WALL_MS / 1000)) s"
echo "  fsck_apfs 校验:  0 errors"
echo "========================================================================"

if [[ "$FAIL_CYCLES" -ne 0 ]]; then
  fail "$FAIL_CYCLES out of $TOTAL_CYCLES cycles failed"
fi
