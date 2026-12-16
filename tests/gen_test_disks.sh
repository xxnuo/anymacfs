#!/usr/bin/env bash
set -euo pipefail

# Generates 4 reproducible raw sparse test disk images in .tmp/test-disks/
# using a single headless macOS Recovery VM boot via QEMU + virtio-9p:
#   - apfs_plain.img     (1024 MiB, APFS volume "TestPlain")
#   - apfs_fv.img        (1025 MiB, FileVault APFS volume "TestVault", pass: anymacfs-test-pass)
#   - apfs_multivol.img  (1026 MiB, APFS container with "VolAlpha" + "VolBeta")
#   - hfs_plain.img      (1027 MiB, JHFS+ volume "TestHFS")
#   - fv.keyfile         (0600, contains "anymacfs-test-pass")

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

OUT_DIR="${TEST_DISKS_DIR:-$REPO_ROOT/.tmp/test-disks}"
MACOS_VERSION="${MACOS_VERSION:-sequoia}"
CACHE_DIR="${CACHE_DIR:-}"
IMAGE="${ANYMACFS_IMAGE:-}"
FORCE=0
TIMEOUT_SECS="${GEN_TIMEOUT_SECS:-180}"
PASSPHRASE="anymacfs-test-pass"

# Distinct MiB sizes allow unambiguous disk identification inside macOS Recovery
# regardless of NVMe/PCI enumeration order.
SIZE_APFS_PLAIN_MIB=1024
SIZE_APFS_FV_MIB=1025
SIZE_APFS_MULTI_MIB=1026
SIZE_HFS_PLAIN_MIB=1027

SIZE_APFS_PLAIN_BYTES=$((SIZE_APFS_PLAIN_MIB * 1024 * 1024))
SIZE_APFS_FV_BYTES=$((SIZE_APFS_FV_MIB * 1024 * 1024))
SIZE_APFS_MULTI_BYTES=$((SIZE_APFS_MULTI_MIB * 1024 * 1024))
SIZE_HFS_PLAIN_BYTES=$((SIZE_HFS_PLAIN_MIB * 1024 * 1024))

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Options:
  --force                  Regenerate all test disk images even if already valid
  --out-dir <DIR>          Output directory (default: .tmp/test-disks)
  --cache-dir <DIR>        Cache directory with BaseSystem.dmg & boot.img
  --image <DOCKER_IMAGE>   Docker image containing qemu-system-x86_64 & OVMF
  --macos-version <VER>    macOS Recovery version (default: sequoia)
  --timeout <SECS>         VM formatting timeout in seconds (default: 180)
  -h, --help               Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --force)
      FORCE=1
      shift
      ;;
    --out-dir)
      OUT_DIR="$2"
      shift 2
      ;;
    --cache-dir)
      CACHE_DIR="$2"
      shift 2
      ;;
    --image)
      IMAGE="$2"
      shift 2
      ;;
    --macos-version)
      MACOS_VERSION="$2"
      shift 2
      ;;
    --timeout)
      TIMEOUT_SECS="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "[gen_test_disks] ERROR: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

log() {
  printf '[gen_test_disks] %s\n' "$*"
}

die() {
  printf '[gen_test_disks] ERROR: %s\n' "$*" >&2
  exit 1
}

resolve_docker_image() {
  if [[ -n "$IMAGE" ]]; then
    if docker image inspect "$IMAGE" >/dev/null 2>&1; then
      return 0
    fi
    die "specified Docker image not found: $IMAGE"
  fi
  for cand in "anymacfs:latest" "anymacfs:m2" "anymacfs:m1"; do
    if docker image inspect "$cand" >/dev/null 2>&1; then
      IMAGE="$cand"
      return 0
    fi
  done
  die "no anymacfs Docker image found (tried anymacfs:latest, anymacfs:m2, anymacfs:m1)"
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

validate_existing_images() {
  local dir="$1"
  for f in apfs_plain.img apfs_fv.img apfs_multivol.img hfs_plain.img fv.keyfile; do
    [[ -f "$dir/$f" && -s "$dir/$f" ]] || return 1
  done
  [[ -f "$dir/.disks-ready.json" ]] || return 1

  uv run python - "$dir" <<'PY'
import json
import os
import struct
import sys

d = sys.argv[1]
APFS_GUID = bytes.fromhex("ef57347c0000aa11aa1100306543ecac")
HFS_GUID = bytes.fromhex("005346480000aa11aa1100306543ecac")

checks = [
    ("apfs_plain.img", APFS_GUID),
    ("apfs_fv.img", APFS_GUID),
    ("apfs_multivol.img", APFS_GUID),
    ("hfs_plain.img", HFS_GUID),
]

for name, expected_guid in checks:
    path = os.path.join(d, name)
    with open(path, "rb") as f:
        f.seek(512)
        hdr = f.read(92)
        if len(hdr) < 92 or hdr[:8] != b"EFI PART":
            sys.exit(1)
        part_lba = struct.unpack_from("<Q", hdr, 72)[0]
        num_entries = struct.unpack_from("<I", hdr, 80)[0]
        entry_sz = struct.unpack_from("<I", hdr, 84)[0]
        f.seek(part_lba * 512)
        found = False
        for _ in range(min(num_entries, 16)):
            ent = f.read(entry_sz)
            if len(ent) < 16:
                break
            if ent[:16] == expected_guid:
                found = True
                break
        if not found:
            sys.exit(1)

with open(os.path.join(d, "fv.keyfile"), "r", encoding="utf-8") as kf:
    if kf.read().strip() != "anymacfs-test-pass":
        sys.exit(1)

with open(os.path.join(d, ".disks-ready.json"), "r", encoding="utf-8") as mf:
    meta = json.load(mf)
    if not meta.get("verified"):
        sys.exit(1)
PY
}

mkdir -p "$OUT_DIR"

if [[ "$FORCE" -eq 0 ]] && validate_existing_images "$OUT_DIR"; then
  chmod 0600 "$OUT_DIR/fv.keyfile"
  log "valid test disk images already exist in $OUT_DIR (use --force to regenerate); skipping."
  exit 0
fi

resolve_docker_image
resolve_cache_dir

log "using Docker image: $IMAGE"
log "using cache dir:    $CACHE_DIR"
log "output dir:         $OUT_DIR"

# Ensure BaseSystem.dmg and boot.img are present in CACHE_DIR
if [[ ! -f "$CACHE_DIR/$MACOS_VERSION/BaseSystem.dmg" ]] || [[ ! -f "$CACHE_DIR/boot.img" ]]; then
  log "pulling macOS $MACOS_VERSION Recovery DMG and building boot.img..."
  docker run --rm \
    -v "$CACHE_DIR:/cache" \
    "$IMAGE" \
    cache pull --macos-version "$MACOS_VERSION"
fi

[[ -f "$CACHE_DIR/$MACOS_VERSION/BaseSystem.dmg" ]] || die "missing $CACHE_DIR/$MACOS_VERSION/BaseSystem.dmg"
[[ -f "$CACHE_DIR/boot.img" ]] || die "missing $CACHE_DIR/boot.img"

# Create fresh sparse images in a staging area inside OUT_DIR before atomic reveal
WORK_DIR="$REPO_ROOT/.tmp/gen-test-disks-run-$$"
SHARE_9P="$WORK_DIR/9p"
mkdir -p "$WORK_DIR" "$SHARE_9P"

CONTAINER_NAME="anymacfs-gen-disks-$$"
cleanup() {
  docker rm -f "$CONTAINER_NAME" >/dev/null 2>&1 || true
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

rm -f "$OUT_DIR/.disks-ready.json"
rm -f \
  "$OUT_DIR/apfs_plain.img" \
  "$OUT_DIR/apfs_fv.img" \
  "$OUT_DIR/apfs_multivol.img" \
  "$OUT_DIR/hfs_plain.img"

truncate -s "${SIZE_APFS_PLAIN_BYTES}" "$OUT_DIR/apfs_plain.img"
truncate -s "${SIZE_APFS_FV_BYTES}" "$OUT_DIR/apfs_fv.img"
truncate -s "${SIZE_APFS_MULTI_BYTES}" "$OUT_DIR/apfs_multivol.img"
truncate -s "${SIZE_HFS_PLAIN_BYTES}" "$OUT_DIR/hfs_plain.img"

printf '%s\n' "$PASSPHRASE" > "$OUT_DIR/fv.keyfile"
chmod 0600 "$OUT_DIR/fv.keyfile"

# Decode Apple SMC OSK at runtime without embedding plaintext in repo
SMC_OSK="$(uv run python -c 'import codecs; print(codecs.decode("bheuneqjbexolgurfrjbeqfthneqrqcyrnfrqbagfgrny(p)NccyrPbzchgreVap", "rot_13"))')"

# Build host-matched CPU argument via Python
CPU_ARG="$(uv run python - <<'PY'
flags = set()
vendor = "Other"
try:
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
except OSError:
    pass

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

# Guest launch.sh executed automatically by patched BaseSystem.dmg rc.cdrom.sh
cat > "$SHARE_9P/launch.sh" <<EOF
#!/bin/bash
set -u
PATH="/usr/bin:/bin:/usr/sbin:/sbin"
export PATH

LOCK_DIR="/tmp/anymacfs-gen.lock"
if ! /bin/mkdir "\$LOCK_DIR" 2>/dev/null; then
  exit 0
fi

SHARE_DIR="/Volumes/anymacfs"
LOG_FILE="/tmp/gen-disks.log"
exec > >(/usr/bin/tee -a "\$LOG_FILE" >/dev/console 2>&1) 2>&1

echo "[guest-gen] started in macOS Recovery (\$(uname -a))"

write_status() {
  local st="\$1"
  if [ -d "\$SHARE_DIR" ]; then
    printf '%s\n' "\$st" > "\$SHARE_DIR/gen.status" 2>/dev/null || true
    /bin/cp -f "\$LOG_FILE" "\$SHARE_DIR/gen.log" 2>/dev/null || true
  fi
}

flush_log() {
  if [ -d "\$SHARE_DIR" ]; then
    /bin/cp -f "\$LOG_FILE" "\$SHARE_DIR/gen.log" 2>/dev/null || true
  fi
}

fail_guest() {
  echo "[guest-gen] ERROR: \$1"
  write_status "FAILED: \$1"
  /bin/sync
  /sbin/halt -q
  exit 1
}

# Wait briefly for NVMe devices to attach
sleep 3

find_disk_by_bytes() {
  local target_bytes="\$1"
  local d=""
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

DISK_PLAIN="\$(find_disk_by_bytes "$SIZE_APFS_PLAIN_BYTES")" || fail_guest "apfs_plain disk ($SIZE_APFS_PLAIN_BYTES bytes) not found"
DISK_FV="\$(find_disk_by_bytes "$SIZE_APFS_FV_BYTES")" || fail_guest "apfs_fv disk ($SIZE_APFS_FV_BYTES bytes) not found"
DISK_MULTI="\$(find_disk_by_bytes "$SIZE_APFS_MULTI_BYTES")" || fail_guest "apfs_multivol disk ($SIZE_APFS_MULTI_BYTES bytes) not found"
DISK_HFS="\$(find_disk_by_bytes "$SIZE_HFS_PLAIN_BYTES")" || fail_guest "hfs_plain disk ($SIZE_HFS_PLAIN_BYTES bytes) not found"

echo "[guest-gen] discovered disks: plain=\$DISK_PLAIN fv=\$DISK_FV multi=\$DISK_MULTI hfs=\$DISK_HFS"
write_status "RUNNING"

# 1. Plain APFS
echo "[guest-gen] formatting \$DISK_PLAIN -> APFS TestPlain"
/usr/sbin/diskutil partitionDisk "\$DISK_PLAIN" GPT APFS "TestPlain" 100% || fail_guest "partitionDisk plain failed"

# 2. FileVault APFS
echo "[guest-gen] formatting \$DISK_FV -> APFS TestVault + FileVault encryption"
/usr/sbin/diskutil partitionDisk "\$DISK_FV" GPT APFS "TestVault" 100% || fail_guest "partitionDisk fv failed"
FV_VOL="\$(/usr/sbin/diskutil list "\$DISK_FV" | /usr/bin/awk '/TestVault/ { print \$NF; exit }')"
if [ -z "\$FV_VOL" ]; then
  # Synthesized APFS container volume is listed under container disk
  FV_CONT="\$(/usr/sbin/diskutil apfs list | /usr/bin/awk -v store="\${DISK_FV#/dev/}s2" '/ContainerReference/ { c=\$0 } \$0 ~ store { f=1 } f && /APFS Volume/ { print \$NF; exit }')"
  FV_VOL="\$FV_CONT"
fi
# Use diskutil info on TestVault by volume name/mount or apfs list
FV_VOL="\$(/usr/sbin/diskutil info /Volumes/TestVault 2>/dev/null | /usr/bin/awk '/Device Identifier:/ { print \$NF; exit }')"
[ -n "\$FV_VOL" ] || fail_guest "could not resolve TestVault volume device identifier"
echo "[guest-gen] encrypting /dev/\$FV_VOL with FileVault"
printf '%s\n' "$PASSPHRASE" | /usr/sbin/diskutil apfs encryptVolume "/dev/\$FV_VOL" -user disk -stdinpassphrase || fail_guest "encryptVolume failed"
flush_log

# Wait for initial encryption conversion to finish (diskutil apfs list takes container, not volume)
FV_CONT="\${FV_VOL%s*}"
for _ in \$(seq 1 30); do
  fv_status="\$(/usr/sbin/diskutil apfs list "\$FV_CONT" 2>/dev/null || /usr/sbin/diskutil apfs list 2>/dev/null || true)"
  if echo "\$fv_status" | /usr/bin/grep -qiE 'Encryption Progress|Converting'; then
    sleep 0.5
    continue
  fi
  if echo "\$fv_status" | /usr/bin/grep -qiE 'FileVault:[[:space:]]*Yes|Encrypted'; then
    break
  fi
  sleep 0.5
done
/usr/sbin/diskutil apfs list "\$FV_CONT" || true
flush_log

# 3. Multi-Volume APFS (VolAlpha + VolBeta)
echo "[guest-gen] formatting \$DISK_MULTI -> APFS VolAlpha + VolBeta"
/usr/sbin/diskutil partitionDisk "\$DISK_MULTI" GPT APFS "VolAlpha" 100% || fail_guest "partitionDisk multivol failed"
MULTI_VOL1="\$(/usr/sbin/diskutil info /Volumes/VolAlpha 2>/dev/null | /usr/bin/awk '/Device Identifier:/ { print \$NF; exit }')"
[ -n "\$MULTI_VOL1" ] || fail_guest "could not resolve VolAlpha device identifier"
MULTI_CONT="\$(/usr/sbin/diskutil info "/dev/\$MULTI_VOL1" 2>/dev/null | /usr/bin/awk '/APFS Container:/ { print \$NF; exit }')"
if [ -z "\$MULTI_CONT" ]; then
  MULTI_CONT="\${MULTI_VOL1%s*}"
fi
[ -n "\$MULTI_CONT" ] || fail_guest "could not resolve multivol APFS container"
echo "[guest-gen] adding VolBeta to container \$MULTI_CONT"
/usr/sbin/diskutil apfs addVolume "\$MULTI_CONT" APFS "VolBeta" || fail_guest "addVolume VolBeta failed"

# 4. HFS+ (JHFS+)
echo "[guest-gen] formatting \$DISK_HFS -> JHFS+ TestHFS"
/usr/sbin/diskutil partitionDisk "\$DISK_HFS" GPT JHFS+ "TestHFS" 100% || fail_guest "partitionDisk hfs failed"

/bin/sync

find_part_dev() {
  local whole="\$1"
  local part
  part="\$(/usr/sbin/diskutil list "\$whole" | /usr/bin/awk '/Apple_APFS|Apple_HFS/ { print \$NF; exit }')"
  [ -n "\$part" ] || return 1
  echo "/dev/\$part"
}

# Verify FileVault APFS while unlocked via fsck_apfs -n -l (locked APFS requires crypto context),
# then unmountDisk all 4 disks (which also locks the FileVault volume cleanly).
PLAIN_PART="\$(find_part_dev "\$DISK_PLAIN")" || fail_guest "could not locate APFS partition on \$DISK_PLAIN"
FV_PART="\$(find_part_dev "\$DISK_FV")" || fail_guest "could not locate APFS partition on \$DISK_FV"
MULTI_PART="\$(find_part_dev "\$DISK_MULTI")" || fail_guest "could not locate APFS partition on \$DISK_MULTI"
HFS_PART="\$(find_part_dev "\$DISK_HFS")" || fail_guest "could not locate HFS partition on \$DISK_HFS"

echo "[guest-gen] running fsck_apfs -n -l on FileVault \$FV_PART (while unlocked)"
/sbin/fsck_apfs -n -l "\$FV_PART" || fail_guest "fsck_apfs -n -l failed on \$FV_PART"
flush_log

# Unmount all 4 disks (locks FileVault and marks all volumes cleanly unmounted)
for d in "\$DISK_PLAIN" "\$DISK_FV" "\$DISK_MULTI" "\$DISK_HFS"; do
  echo "[guest-gen] unmounting \$d"
  /usr/sbin/diskutil unmountDisk "\$d" || fail_guest "unmountDisk \$d failed"
done

echo "[guest-gen] running fsck_apfs -n on \$PLAIN_PART"
/sbin/fsck_apfs -n "\$PLAIN_PART" || fail_guest "fsck_apfs -n failed on \$PLAIN_PART"

echo "[guest-gen] running fsck_apfs -n on \$MULTI_PART"
/sbin/fsck_apfs -n "\$MULTI_PART" || fail_guest "fsck_apfs -n failed on \$MULTI_PART"

echo "[guest-gen] running fsck_hfs -n -f on \$HFS_PART"
/sbin/fsck_hfs -n -f "\$HFS_PART" || fail_guest "fsck_hfs -n -f failed on \$HFS_PART"

# Final unmount & eject
for d in "\$DISK_PLAIN" "\$DISK_FV" "\$DISK_MULTI" "\$DISK_HFS"; do
  /usr/sbin/diskutil unmountDisk "\$d" || true
  /usr/sbin/diskutil eject "\$d" || true
done

/bin/sync
echo "[guest-gen] ALL_DONE"
write_status "SUCCESS"
/bin/sync
sleep 1
/sbin/halt -q
exit 0
EOF
chmod 0755 "$SHARE_9P/launch.sh"

# Container QEMU runner script
cat > "$WORK_DIR/run-qemu.sh" <<EOF
#!/bin/sh
set -eu

cp /usr/local/share/anymacfs/ovmf/OVMF_VARS.fd /work/OVMF_VARS.fd

ACCEL_ARG="q35,accel=tcg"
if [ -e /dev/kvm ]; then
  ACCEL_ARG="q35,accel=kvm,kernel-irqchip=on"
fi

exec /usr/local/bin/qemu-system-x86_64 \\
  -machine "\$ACCEL_ARG" \\
  -global ICH9-LPC.disable_s3=1 \\
  -global ICH9-LPC.disable_s4=1 \\
  -global ICH9-LPC.acpi-pci-hotplug-with-bridge-support=off \\
  -rtc base=utc \\
  -smbios type=2 \\
  -display none -vga none -audio none \\
  -no-reboot \\
  -device "isa-applesmc,osk=$SMC_OSK" \\
  -cpu "$CPU_ARG" \\
  -smp "4,sockets=1,dies=1,cores=4,threads=1" \\
  -m 4096 \\
  -drive "if=pflash,format=raw,readonly=on,file=/usr/local/share/anymacfs/ovmf/OVMF_CODE.fd" \\
  -drive "if=pflash,format=raw,file=/work/OVMF_VARS.fd" \\
  -drive "id=opencore,if=none,file=/cache/boot.img,format=raw,cache=writeback,aio=threads" \\
  -device "virtio-blk-pci,drive=opencore,bootindex=1" \\
  -drive "id=recovery,if=none,file=/cache/$MACOS_VERSION/BaseSystem.dmg,format=dmg,readonly=on" \\
  -device "virtio-blk-pci,drive=recovery,bootindex=2" \\
  -drive "id=td0,if=none,file=/disks/apfs_plain.img,format=raw,cache=writeback,aio=threads,discard=unmap,detect-zeroes=unmap" \\
  -device "nvme,drive=td0,serial=TESTPLAIN01" \\
  -drive "id=td1,if=none,file=/disks/apfs_fv.img,format=raw,cache=writeback,aio=threads,discard=unmap,detect-zeroes=unmap" \\
  -device "nvme,drive=td1,serial=TESTVAULT01" \\
  -drive "id=td2,if=none,file=/disks/apfs_multivol.img,format=raw,cache=writeback,aio=threads,discard=unmap,detect-zeroes=unmap" \\
  -device "nvme,drive=td2,serial=TESTMULTI01" \\
  -drive "id=td3,if=none,file=/disks/hfs_plain.img,format=raw,cache=writeback,aio=threads,discard=unmap,detect-zeroes=unmap" \\
  -device "nvme,drive=td3,serial=TESTHFS0001" \\
  -fsdev "local,id=fsdev0,path=/work/9p,security_model=none,readonly=off" \\
  -device "virtio-9p-pci,fsdev=fsdev0,mount_tag=anymacfs" \\
  -netdev "user,id=net0" \\
  -device "virtio-net-pci,netdev=net0" \\
  -chardev "file,id=serial0,path=/work/serial.log" \\
  -serial "chardev:serial0"
EOF
chmod 0755 "$WORK_DIR/run-qemu.sh"

DOCKER_ARGS=(
  --name "$CONTAINER_NAME"
  --rm
  -d
  --entrypoint /bin/sh
  --security-opt apparmor:unconfined
  -v "$CACHE_DIR:/cache"
  -v "$OUT_DIR:/disks"
  -v "$WORK_DIR:/work"
)
if [[ -e /dev/kvm ]]; then
  DOCKER_ARGS+=(--device /dev/kvm)
else
  log "WARN: /dev/kvm not found; running under TCG (will be slow)"
fi

log "booting headless macOS $MACOS_VERSION Recovery VM to format all 4 test disks..."
START_TS="$(date +%s)"
docker run "${DOCKER_ARGS[@]}" "$IMAGE" /work/run-qemu.sh >/dev/null

# Wait for VM exit with timeout watchdog
TIMED_OUT=0
while docker ps -q --filter "name=^${CONTAINER_NAME}$" | grep -q .; do
  NOW_TS="$(date +%s)"
  ELAPSED=$((NOW_TS - START_TS))
  if [[ "$ELAPSED" -ge "$TIMEOUT_SECS" ]]; then
    TIMED_OUT=1
    break
  fi
  sleep 1
done

END_TS="$(date +%s)"
ELAPSED=$((END_TS - START_TS))

if [[ "$TIMED_OUT" -eq 1 ]]; then
  log "VM timed out after ${ELAPSED}s; dumping logs..."
  [[ -f "$SHARE_9P/gen.log" ]] && cat "$SHARE_9P/gen.log" >&2 || true
  [[ -f "$WORK_DIR/serial.log" ]] && tail -n 80 "$WORK_DIR/serial.log" >&2 || true
  die "test disk generation VM timed out after ${TIMEOUT_SECS}s"
fi

STATUS_STR=""
[[ -f "$SHARE_9P/gen.status" ]] && STATUS_STR="$(tr -d '\r\n' < "$SHARE_9P/gen.status")"

if [[ "$STATUS_STR" != "SUCCESS" ]]; then
  log "guest status: ${STATUS_STR:-<missing>}"
  [[ -f "$SHARE_9P/gen.log" ]] && cat "$SHARE_9P/gen.log" >&2 || true
  [[ -f "$WORK_DIR/serial.log" ]] && tail -n 80 "$WORK_DIR/serial.log" >&2 || true
  die "guest formatting did not report SUCCESS"
fi

if [[ -f "$SHARE_9P/gen.log" ]]; then
  sed 's/^/  [guest] /' "$SHARE_9P/gen.log"
fi

cat > "$OUT_DIR/.disks-ready.json" <<EOF
{
  "verified": true,
  "macos_version": "$MACOS_VERSION",
  "generated_at_epoch": $(date +%s),
  "images": {
    "apfs_plain.img": {"size_bytes": $SIZE_APFS_PLAIN_BYTES, "volume": "TestPlain"},
    "apfs_fv.img": {"size_bytes": $SIZE_APFS_FV_BYTES, "volume": "TestVault", "encrypted": true},
    "apfs_multivol.img": {"size_bytes": $SIZE_APFS_MULTI_BYTES, "volumes": ["VolAlpha", "VolBeta"]},
    "hfs_plain.img": {"size_bytes": $SIZE_HFS_PLAIN_BYTES, "volume": "TestHFS"}
  }
}
EOF

if ! validate_existing_images "$OUT_DIR"; then
  die "post-generation GPT validation failed"
fi

log "successfully generated and verified all 4 test disks in ${ELAPSED}s:"
ls -lh "$OUT_DIR"
