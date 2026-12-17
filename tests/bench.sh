#!/usr/bin/env bash
set -euo pipefail

# Full-pipeline performance benchmark & comparison suite for anymacfs:
#   1. Cold Boot vs FAST_BOOT=1 (snapshot save + warm restore + USB hotplug)
#   2. Unencrypted APFS vs FileVault APFS (AES-NI/AVX2):
#      - fio 1M sequential read/write (MB/s)
#      - fio 4K random read/write (IOPS, mean/p99 latency)
#      - 10,000 small-file creation + cold traversal (after FUSE remount) + hot dcache traversal
#   3. Standard /dev/fuse (default seccomp) vs FUSE over io_uring (--security-opt seccomp=unconfined)
#   4. Generates JSON report and Chinese Markdown comparison table against docs/plan.md Section 9.
#
# All temporary files and mount points reside under .tmp/ (never host /tmp).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

IMAGE="${ANYMACFS_IMAGE:-}"
CACHE_DIR="${CACHE_DIR:-}"
MACOS_VERSION="${MACOS_VERSION:-sequoia}"
OUTPUT_PATH="$REPO_ROOT/.tmp/bench-report.json"
MD_OUTPUT_PATH="$REPO_ROOT/.tmp/bench-report.md"
BENCH_DISKS_DIR="$REPO_ROOT/.tmp/bench-disks"
SEQ_MB=256
RAND_MB=64
RAND_RUNTIME=10
META_FILES=10000
DISK_GB=4
SKIP_IO_URING=0
BOOT_TIMEOUT_SECS="${BENCH_BOOT_TIMEOUT_SECS:-240}"
UNMOUNT_TIMEOUT_SECS="${BENCH_UNMOUNT_TIMEOUT_SECS:-45}"
PASS_SECRET="anymacfs-test-pass"

WORK_DIR="$REPO_ROOT/.tmp/bench-work-$$"
MNT_DIR="$REPO_ROOT/.tmp/bench-mnt-$$"

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Options:
  --image <DOCKER_IMAGE>   Docker image to benchmark (default: auto-detect anymacfs:latest/m4/m3/m2/m1)
  --cache-dir <DIR>        Cache directory with BaseSystem.dmg, boot.img, and snapshots
  --macos-version <VER>    macOS Recovery version (default: sequoia)
  --output <PATH>          Output path (.json or .md; default: .tmp/bench-report.json)
  --md-output <PATH>       Markdown report output path (default: .tmp/bench-report.md)
  --seq-mb <N>             Sequential 1M fio size in MiB (default: 256)
  --rand-mb <N>            Random 4K fio file size in MiB (default: 64)
  --rand-runtime <SECS>    Random 4K fio runtime in seconds (default: 10)
  --meta-files <N>         Small file metadata benchmark count (default: 10000)
  --disk-gb <N>            Sparse benchmark APFS disk size in GiB (default: 4)
  --skip-io-uring          Skip FUSE over io_uring seccomp=unconfined comparison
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
    --output)
      OUTPUT_PATH="$2"
      if [[ "$OUTPUT_PATH" == *.md ]]; then
        MD_OUTPUT_PATH="$OUTPUT_PATH"
        OUTPUT_PATH="${OUTPUT_PATH%.md}.json"
      fi
      shift 2
      ;;
    --md-output)
      MD_OUTPUT_PATH="$2"
      shift 2
      ;;
    --seq-mb)
      SEQ_MB="$2"
      shift 2
      ;;
    --rand-mb)
      RAND_MB="$2"
      shift 2
      ;;
    --rand-runtime)
      RAND_RUNTIME="$2"
      shift 2
      ;;
    --meta-files)
      META_FILES="$2"
      shift 2
      ;;
    --disk-gb)
      DISK_GB="$2"
      shift 2
      ;;
    --skip-io-uring)
      SKIP_IO_URING=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "[bench] ERROR: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

ACTIVE_CONTAINER=""
HOST_UID="$(id -u)"
HOST_GID="$(id -g)"

log() {
  printf '[bench] %s\n' "$*"
}

fail() {
  printf '[bench] FAIL: %s\n' "$*" >&2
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

ensure_cache_ready() {
  if [[ ! -f "$CACHE_DIR/$MACOS_VERSION/BaseSystem.dmg" ]] || [[ ! -f "$CACHE_DIR/boot.img" ]]; then
    log "pulling macOS $MACOS_VERSION Recovery DMG and building boot.img into $CACHE_DIR..."
    docker run --rm -v "$CACHE_DIR:/cache" "$IMAGE" cache pull --macos-version "$MACOS_VERSION"
  fi
  [[ -f "$CACHE_DIR/$MACOS_VERSION/BaseSystem.dmg" ]] || fail "missing $CACHE_DIR/$MACOS_VERSION/BaseSystem.dmg"
  [[ -f "$CACHE_DIR/boot.img" ]] || fail "missing $CACHE_DIR/boot.img"
}

ensure_bench_disks() {
  mkdir -p "$BENCH_DISKS_DIR"
  local plain_bytes=$(( DISK_GB * 1024 * 1024 * 1024 ))
  local fv_bytes=$(( plain_bytes + 1048576 ))

  if [[ -f "$BENCH_DISKS_DIR/.bench-disks-ready.json" ]] \
    && [[ -f "$BENCH_DISKS_DIR/bench_plain.img" ]] \
    && [[ -f "$BENCH_DISKS_DIR/bench_fv.img" ]] \
    && [[ -f "$BENCH_DISKS_DIR/fv.keyfile" ]]; then
    local cur_plain cur_fv
    cur_plain="$(stat -c '%s' "$BENCH_DISKS_DIR/bench_plain.img")"
    cur_fv="$(stat -c '%s' "$BENCH_DISKS_DIR/bench_fv.img")"
    if [[ "$cur_plain" == "$plain_bytes" && "$cur_fv" == "$fv_bytes" ]]; then
      chmod 0600 "$BENCH_DISKS_DIR/fv.keyfile"
      log "reusing existing ${DISK_GB} GiB sparse benchmark disks in $BENCH_DISKS_DIR"
      return 0
    fi
  fi

  log "generating ${DISK_GB} GiB sparse APFS & FileVault benchmark disks in $BENCH_DISKS_DIR..."
  local gen_work="$WORK_DIR/gen-bench-disks"
  local share_9p="$gen_work/9p"
  mkdir -p "$gen_work" "$share_9p"

  rm -f "$BENCH_DISKS_DIR/.bench-disks-ready.json" \
    "$BENCH_DISKS_DIR/bench_plain.img" \
    "$BENCH_DISKS_DIR/bench_fv.img"

  truncate -s "$plain_bytes" "$BENCH_DISKS_DIR/bench_plain.img"
  truncate -s "$fv_bytes" "$BENCH_DISKS_DIR/bench_fv.img"
  printf '%s\n' "$PASS_SECRET" > "$BENCH_DISKS_DIR/fv.keyfile"
  chmod 0600 "$BENCH_DISKS_DIR/fv.keyfile"

  local smc_osk cpu_arg
  smc_osk="$(uv run python -c 'import codecs; print(codecs.decode("bheuneqjbexolgurfrjbeqfthneqrqcyrnfrqbagfgrny(p)NccyrPbzchgreVap", "rot_13"))')"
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

  cat > "$share_9p/launch.sh" <<EOF
#!/bin/bash
set -u
PATH="/usr/bin:/bin:/usr/sbin:/sbin"
export PATH

LOCK_DIR="/tmp/anymacfs-bench-gen.lock"
if ! /bin/mkdir "\$LOCK_DIR" 2>/dev/null; then
  exit 0
fi

SHARE_DIR="/Volumes/anymacfs"
LOG_FILE="/tmp/bench-gen.log"
exec > >(/usr/bin/tee -a "\$LOG_FILE" >/dev/console 2>&1) 2>&1

write_status() {
  if [ -d "\$SHARE_DIR" ]; then
    printf '%s\n' "\$1" > "\$SHARE_DIR/gen.status" 2>/dev/null || true
    /bin/cp -f "\$LOG_FILE" "\$SHARE_DIR/gen.log" 2>/dev/null || true
  fi
}

fail_guest() {
  echo "[bench-gen] ERROR: \$1"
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

DISK_PLAIN="\$(find_disk_by_bytes "$plain_bytes")" || fail_guest "bench_plain not found"
DISK_FV="\$(find_disk_by_bytes "$fv_bytes")" || fail_guest "bench_fv not found"

/usr/sbin/diskutil partitionDisk "\$DISK_PLAIN" GPT APFS "BenchPlain" 100% || fail_guest "partitionDisk BenchPlain failed"
/usr/sbin/diskutil partitionDisk "\$DISK_FV" GPT APFS "BenchVault" 100% || fail_guest "partitionDisk BenchVault failed"

FV_VOL="\$(/usr/sbin/diskutil info /Volumes/BenchVault 2>/dev/null | /usr/bin/awk '/Device Identifier:/ { print \$NF; exit }')"
[ -n "\$FV_VOL" ] || fail_guest "could not locate BenchVault volume"
printf '%s\n' "$PASS_SECRET" | /usr/sbin/diskutil apfs encryptVolume "/dev/\$FV_VOL" -user disk -stdinpassphrase || fail_guest "encryptVolume failed"

FV_CONT="\${FV_VOL%s*}"
for _ in \$(seq 1 30); do
  fv_status="\$(/usr/sbin/diskutil apfs list "\$FV_CONT" 2>/dev/null || true)"
  if echo "\$fv_status" | /usr/bin/grep -qiE 'Encryption Progress|Converting'; then
    sleep 0.5
    continue
  fi
  if echo "\$fv_status" | /usr/bin/grep -qiE 'FileVault:[[:space:]]*Yes|Encrypted'; then
    break
  fi
  sleep 0.5
done

for d in "\$DISK_PLAIN" "\$DISK_FV"; do
  /usr/sbin/diskutil unmountDisk "\$d" || fail_guest "unmountDisk \$d failed"
  /usr/sbin/diskutil eject "\$d" || true
done

/bin/sync
write_status "SUCCESS"
sleep 1
/sbin/halt -q
exit 0
EOF
  chmod 0755 "$share_9p/launch.sh"

  cat > "$gen_work/run-gen.sh" <<EOF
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
  -drive "id=d0,if=none,file=/bdisks/bench_plain.img,format=raw,cache=writeback,aio=threads,discard=unmap,detect-zeroes=unmap" \\
  -device "nvme,drive=d0,serial=BENCHPLAIN1" \\
  -drive "id=d1,if=none,file=/bdisks/bench_fv.img,format=raw,cache=writeback,aio=threads,discard=unmap,detect-zeroes=unmap" \\
  -device "nvme,drive=d1,serial=BENCHVAULT1" \\
  -fsdev "local,id=fsdev0,path=/work/9p,security_model=none,readonly=off" \\
  -device "virtio-9p-pci,fsdev=fsdev0,mount_tag=anymacfs" \\
  -netdev "user,id=net0" -device "virtio-net-pci,netdev=net0" \\
  -chardev "file,id=serial0,path=/work/serial.log" -serial "chardev:serial0"
EOF
  chmod 0755 "$gen_work/run-gen.sh"

  local ctr="anymacfs-bench-gendisks-$$"
  ACTIVE_CONTAINER="$ctr"
  docker run --name "$ctr" --rm -d --entrypoint /bin/sh \
    --device /dev/kvm --security-opt apparmor:unconfined \
    -v "$CACHE_DIR:/cache" \
    -v "$BENCH_DISKS_DIR:/bdisks" \
    -v "$gen_work:/work" \
    "$IMAGE" /work/run-gen.sh >/dev/null

  local start_ts now_ts
  start_ts="$(date +%s)"
  while docker ps -q --filter "name=^${ctr}$" | grep -q .; do
    now_ts="$(date +%s)"
    if [[ $((now_ts - start_ts)) -ge 180 ]]; then
      cat "$share_9p/gen.log" 2>/dev/null || true
      fail "benchmark disk generation VM timed out"
    fi
    sleep 1
  done
  ACTIVE_CONTAINER=""

  local st=""
  [[ -f "$share_9p/gen.status" ]] && st="$(tr -d '\r\n' < "$share_9p/gen.status")"
  if [[ "$st" != "SUCCESS" ]]; then
    cat "$share_9p/gen.log" 2>/dev/null || true
    fail "benchmark disk generation failed: ${st:-<missing>}"
  fi

  cat > "$BENCH_DISKS_DIR/.bench-disks-ready.json" <<EOF
{
  "verified": true,
  "disk_gb": $DISK_GB,
  "plain_bytes": $plain_bytes,
  "fv_bytes": $fv_bytes
}
EOF
  rm -rf "$gen_work"
}

# Global variable set by start_mount_and_measure_ms
LAST_MOUNT_MS=0
LAST_CONTAINER_LOGS=""

start_mount_and_measure() {
  local ctr_name="$1"
  local target_img="$2"
  local fast_boot="$3"
  local seccomp_unconfined="$4"
  local key_file_in_ctr="$5"

  force_unmount_mnt "$MNT_DIR"
  mkdir -p "$MNT_DIR"

  local docker_args=(
    run -d
    --name "$ctr_name"
    --device /dev/kvm
    --device /dev/fuse
    --device /dev/net/tun
    --cap-add SYS_ADMIN
    --cap-add NET_ADMIN
    --security-opt apparmor:unconfined
    -v "$CACHE_DIR:/cache"
    -v "$DISK_WORK_DIR:/disks"
    -v "$MNT_DIR:$MNT_DIR:rshared"
    -e "TARGET=$target_img"
    -e "MOUNT_POINT=$MNT_DIR"
    -e "MACOS_VERSION=$MACOS_VERSION"
    -e "PUID=$HOST_UID"
    -e "PGID=$HOST_GID"
    -e "IGNORE_PERMISSIONS=true"
    -e "FAST_BOOT=$fast_boot"
    -e "WEB_ENABLE=false"
  )
  if [[ -e /dev/vhost-net ]]; then
    docker_args+=(--device /dev/vhost-net)
  fi
  if [[ -e /dev/vhost-vsock ]]; then
    docker_args+=(--device /dev/vhost-vsock)
  fi
  if [[ "$seccomp_unconfined" == "1" ]]; then
    docker_args+=(--security-opt seccomp=unconfined)
  fi
  if [[ -n "$key_file_in_ctr" ]]; then
    docker_args+=(-e "KEY_FILE=$key_file_in_ctr")
  fi
  docker_args+=("$IMAGE" mount)

  local t0 t1 start_s now_s
  t0="$(now_ms)"
  ACTIVE_CONTAINER="$ctr_name"
  docker "${docker_args[@]}" >/dev/null

  start_s="$(date +%s)"
  while true; do
    if ! docker ps -q --filter "name=^${ctr_name}$" | grep -q .; then
      docker logs "$ctr_name" >&2 || true
      fail "container $ctr_name exited prematurely before mount became ready"
    fi
    if mountpoint -q "$MNT_DIR" 2>/dev/null && ls "$MNT_DIR" >/dev/null 2>&1; then
      t1="$(now_ms)"
      LAST_MOUNT_MS=$((t1 - t0))
      LAST_CONTAINER_LOGS="$(docker logs "$ctr_name" 2>&1 || true)"
      return 0
    fi
    now_s="$(date +%s)"
    if [[ $((now_s - start_s)) -ge "$BOOT_TIMEOUT_SECS" ]]; then
      docker logs "$ctr_name" >&2 || true
      fail "timed out waiting for mount $ctr_name"
    fi
    sleep 0.1
  done
}

stop_mount_cleanly() {
  local ctr_name="$1"
  docker kill --signal=SIGTERM "$ctr_name" >/dev/null 2>&1 || true
  local rc
  rc="$(timeout "$UNMOUNT_TIMEOUT_SECS" docker wait "$ctr_name" 2>/dev/null || echo 124)"
  if [[ "$rc" != "0" ]]; then
    docker logs "$ctr_name" >&2 || true
    fail "clean SIGTERM unmount failed for $ctr_name (rc=$rc)"
  fi
  LAST_CONTAINER_LOGS="$(docker logs "$ctr_name" 2>&1 || true)"
  docker rm -f "$ctr_name" >/dev/null 2>&1 || true
  ACTIVE_CONTAINER=""
  force_unmount_mnt "$MNT_DIR"
}

parse_fio_json() {
  local json_file="$1"
  local mode="$2" # read | write
  uv run python - "$json_file" "$mode" <<'PY'
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as f:
    data = json.load(f)
mode = sys.argv[2]
j = data["jobs"][0][mode]
bw_mb_s = j.get("bw_bytes", 0) / (1024.0 * 1024.0)
iops = j.get("iops", 0.0)
mean_us = j.get("lat_ns", {}).get("mean", 0.0) / 1000.0
pcts = j.get("clat_ns", {}).get("percentile", {})
p99_us = pcts.get("99.000000", 0.0) / 1000.0
print(json.dumps({
    "bw_mb_s": round(bw_mb_s, 2),
    "iops": round(iops, 1),
    "mean_us": round(mean_us, 1),
    "p99_us": round(p99_us, 1),
}))
PY
}

run_io_suite_on_disk() {
  local label="$1"
  local img_in_ctr="$2"
  local key_in_ctr="$3"
  local seccomp_unconfined="$4"
  local result_json="$5"

  local bdir="$MNT_DIR/bench_${label}"

  # Phase A: Mount -> 1M Seq Write + 4K Rand Write -> Clean Unmount (flushes & clears host page cache on next mount)
  local ctr_w="anymacfs-bench-${label}-w-$$"
  start_mount_and_measure "$ctr_w" "$img_in_ctr" "true" "$seccomp_unconfined" "$key_in_ctr"
  local mount_logs="$LAST_CONTAINER_LOGS"
  local io_uring_fuse=0
  if printf '%s\n' "$mount_logs" \
    | grep -vE "falling back|registration failed|panicked|not active|unavailable|io_uring_active=false" \
    | grep -qE "io_uring_active=true|mounted via FUSE over io_uring|FUSE over io_uring.*(active|enabled|initialized)"; then
    io_uring_fuse=1
  fi

  rm -rf "$bdir"
  mkdir -p "$bdir"

  log "[$label] running fio 1M sequential write (${SEQ_MB} MiB)..."
  fio --name=seq_write \
    --filename="$bdir/seq_test.bin" \
    --rw=write \
    --bs=1M \
    --iodepth=8 \
    --numjobs=1 \
    --size="${SEQ_MB}M" \
    --ioengine=libaio \
    --direct=0 \
    --end_fsync=1 \
    --output-format=json \
    --output="$WORK_DIR/${label}_seq_write.json" >/dev/null

  log "[$label] running fio 4K random write (${RAND_MB} MiB, ${RAND_RUNTIME}s, QD32)..."
  fio --name=rand_write \
    --filename="$bdir/rand_test.bin" \
    --rw=randwrite \
    --bs=4k \
    --iodepth=32 \
    --numjobs=1 \
    --size="${RAND_MB}M" \
    --time_based \
    --runtime="$RAND_RUNTIME" \
    --ioengine=libaio \
    --direct=0 \
    --end_fsync=1 \
    --output-format=json \
    --output="$WORK_DIR/${label}_rand_write.json" >/dev/null

  stop_mount_cleanly "$ctr_w"

  # Phase B: Fresh remount -> 1M Seq Read + 4K Rand Read (zero host page cache!) + 10k Meta Create
  local ctr_r="anymacfs-bench-${label}-r-$$"
  start_mount_and_measure "$ctr_r" "$img_in_ctr" "true" "$seccomp_unconfined" "$key_in_ctr"

  log "[$label] running fio 1M sequential read (${SEQ_MB} MiB, cold host cache)..."
  fio --name=seq_read \
    --filename="$bdir/seq_test.bin" \
    --rw=read \
    --bs=1M \
    --iodepth=8 \
    --numjobs=1 \
    --size="${SEQ_MB}M" \
    --ioengine=libaio \
    --direct=0 \
    --output-format=json \
    --output="$WORK_DIR/${label}_seq_read.json" >/dev/null

  log "[$label] running fio 4K random read (${RAND_MB} MiB, ${RAND_RUNTIME}s, QD32, cold host cache)..."
  fio --name=rand_read \
    --filename="$bdir/rand_test.bin" \
    --rw=randread \
    --bs=4k \
    --iodepth=32 \
    --numjobs=1 \
    --size="${RAND_MB}M" \
    --time_based \
    --runtime="$RAND_RUNTIME" \
    --ioengine=libaio \
    --direct=0 \
    --output-format=json \
    --output="$WORK_DIR/${label}_rand_read.json" >/dev/null

  log "[$label] creating $META_FILES small files..."
  local meta_create_ms
  meta_create_ms="$(uv run python - "$bdir/meta_tree" "$META_FILES" <<'PY'
import os, sys, time
root = sys.argv[1]
count = int(sys.argv[2])
os.makedirs(root, exist_ok=True)
per_dir = 100
num_dirs = (count + per_dir - 1) // per_dir
for d in range(num_dirs):
    os.makedirs(os.path.join(root, f"d_{d:04d}"), exist_ok=True)
t0 = time.monotonic()
for i in range(count):
    d = i // per_dir
    with open(os.path.join(root, f"d_{d:04d}", f"f_{i:06d}.txt"), "wb") as f:
        f.write(b"m")
t1 = time.monotonic()
print(round((t1 - t0) * 1000.0, 2))
PY
)"
  stop_mount_cleanly "$ctr_r"

  # Phase C: Fresh remount -> True Cold Traversal (empty FUSE & kernel dcache) -> Hot Traversal
  local ctr_m="anymacfs-bench-${label}-m-$$"
  start_mount_and_measure "$ctr_m" "$img_in_ctr" "true" "$seccomp_unconfined" "$key_in_ctr"

  log "[$label] running $META_FILES small-file cold traversal vs hot dcache traversal..."
  local meta_trav_json="$WORK_DIR/${label}_meta_trav.json"
  uv run python - "$bdir/meta_tree" "$META_FILES" "$meta_trav_json" <<'PY'
import json, os, sys, time

root = sys.argv[1]
expected = int(sys.argv[2])
out_path = sys.argv[3]

def traverse(path):
    t0 = time.monotonic()
    cnt = 0
    stack = [path]
    while stack:
        cur = stack.pop()
        with os.scandir(cur) as it:
            for ent in it:
                st = ent.stat(follow_symlinks=False)
                if ent.is_dir(follow_symlinks=False):
                    stack.append(ent.path)
                else:
                    _ = st.st_size
                    cnt += 1
    dt_ms = (time.monotonic() - t0) * 1000.0
    return cnt, dt_ms

cold_cnt, cold_ms = traverse(root)
if cold_cnt != expected:
    raise AssertionError(f"cold traversal count mismatch: {cold_cnt} != {expected}")
hot_cnt, hot_ms = traverse(root)
if hot_cnt != expected:
    raise AssertionError(f"hot traversal count mismatch: {hot_cnt} != {expected}")

with open(out_path, "w", encoding="utf-8") as f:
    json.dump({
        "file_count": expected,
        "cold_ms": round(cold_ms, 2),
        "cold_files_per_sec": round(expected / (cold_ms / 1000.0), 1) if cold_ms > 0 else 0.0,
        "hot_ms": round(hot_ms, 2),
        "hot_files_per_sec": round(expected / (hot_ms / 1000.0), 1) if hot_ms > 0 else 0.0,
    }, f)
PY

  rm -rf "$bdir"
  stop_mount_cleanly "$ctr_m"

  local sw sr rw rr
  sw="$(parse_fio_json "$WORK_DIR/${label}_seq_write.json" "write")"
  sr="$(parse_fio_json "$WORK_DIR/${label}_seq_read.json" "read")"
  rw="$(parse_fio_json "$WORK_DIR/${label}_rand_write.json" "write")"
  rr="$(parse_fio_json "$WORK_DIR/${label}_rand_read.json" "read")"

  uv run python - "$result_json" "$label" "$io_uring_fuse" "$sw" "$sr" "$rw" "$rr" "$meta_create_ms" "$meta_trav_json" "$META_FILES" <<'PY'
import json, sys
out_path, label, uring_flag, sw, sr, rw, rr, create_ms_s, trav_path, meta_cnt = sys.argv[1:]
with open(trav_path, "r", encoding="utf-8") as f:
    trav = json.load(f)
create_ms = float(create_ms_s)
cnt = int(meta_cnt)
res = {
    "label": label,
    "fuse_io_uring_active": bool(int(uring_flag)),
    "seq_write": json.loads(sw),
    "seq_read": json.loads(sr),
    "rand_write": json.loads(rw),
    "rand_read": json.loads(rr),
    "meta": {
        "file_count": cnt,
        "create_ms": round(create_ms, 2),
        "create_files_per_sec": round(cnt / (create_ms / 1000.0), 1) if create_ms > 0 else 0.0,
        "cold_traverse_ms": trav["cold_ms"],
        "cold_files_per_sec": trav["cold_files_per_sec"],
        "hot_traverse_ms": trav["hot_ms"],
        "hot_files_per_sec": trav["hot_files_per_sec"],
    },
}
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(res, f, indent=2, ensure_ascii=False)
PY
}

# ---------------------------------------------------------------------------
# Main Execution
# ---------------------------------------------------------------------------
mkdir -p "$WORK_DIR" "$MNT_DIR"
mkdir -p "$(dirname "$OUTPUT_PATH")" "$(dirname "$MD_OUTPUT_PATH")"
resolve_docker_image
resolve_cache_dir
ensure_cache_ready
ensure_bench_disks

DISK_WORK_DIR="$WORK_DIR/disks"
mkdir -p "$DISK_WORK_DIR"
cp --sparse=always "$BENCH_DISKS_DIR/bench_plain.img" "$DISK_WORK_DIR/bench_plain.img"
cp --sparse=always "$BENCH_DISKS_DIR/bench_fv.img" "$DISK_WORK_DIR/bench_fv.img"
cp "$BENCH_DISKS_DIR/fv.keyfile" "$DISK_WORK_DIR/fv.keyfile"
chmod 0600 "$DISK_WORK_DIR/fv.keyfile"

IMAGE_SIZE_BYTES="$(docker image inspect --format='{{.Size}}' "$IMAGE")"
log "Docker image: $IMAGE ($IMAGE_SIZE_BYTES bytes)"
log "Cache dir:    $CACHE_DIR"

# 1. Boot Latency: Cold Boot vs FAST_BOOT=1 Snapshot Save + Warm Restore
log "=== Phase 1: Boot Latency (Cold Boot vs FAST_BOOT=1) ==="
start_mount_and_measure "anymacfs-bench-cold-$$" "/disks/bench_plain.img" "false" "0" ""
COLD_BOOT_MS="$LAST_MOUNT_MS"
log "Cold Boot readiness: ${COLD_BOOT_MS} ms"
stop_mount_cleanly "anymacfs-bench-cold-$$"

# Remove existing snapshot so we measure genuine snapshot creation + subsequent warm restore
rm -rf "$CACHE_DIR/$MACOS_VERSION/vmstate.bin.zst" "$CACHE_DIR/$MACOS_VERSION/snapshot.meta.json" "$CACHE_DIR/$MACOS_VERSION/snapshot.token" 2>/dev/null || true

start_mount_and_measure "anymacfs-bench-fbsave-$$" "/disks/bench_plain.img" "true" "0" ""
FAST_BOOT_SAVE_MS="$LAST_MOUNT_MS"
log "FAST_BOOT=1 first run (snapshot save + mount): ${FAST_BOOT_SAVE_MS} ms"
stop_mount_cleanly "anymacfs-bench-fbsave-$$"

start_mount_and_measure "anymacfs-bench-fbwarm-$$" "/disks/bench_plain.img" "true" "0" ""
FAST_BOOT_WARM_MS="$LAST_MOUNT_MS"
log "FAST_BOOT=1 warm restore readiness: ${FAST_BOOT_WARM_MS} ms"
stop_mount_cleanly "anymacfs-bench-fbwarm-$$"

# 2. Standard /dev/fuse: Unencrypted APFS & FileVault APFS
log "=== Phase 2: Unencrypted APFS (standard /dev/fuse) ==="
run_io_suite_on_disk "plain_fuse" "/disks/bench_plain.img" "" "0" "$WORK_DIR/plain_fuse.json"

log "=== Phase 3: FileVault APFS AES-NI/AVX2 (standard /dev/fuse) ==="
run_io_suite_on_disk "fv_fuse" "/disks/bench_fv.img" "/disks/fv.keyfile" "0" "$WORK_DIR/fv_fuse.json"

# 3. FUSE over io_uring (--security-opt seccomp=unconfined) comparison
URING_JSON="$WORK_DIR/plain_uring.json"
if [[ "$SKIP_IO_URING" -eq 0 ]]; then
  log "=== Phase 4: Unencrypted APFS (seccomp=unconfined / FUSE over io_uring) ==="
  run_io_suite_on_disk "plain_uring" "/disks/bench_plain.img" "" "1" "$URING_JSON"
else
  printf '{"skipped": true}\n' > "$URING_JSON"
fi

# 4. Assemble final JSON + Chinese Markdown comparison table
uv run python - "$OUTPUT_PATH" "$MD_OUTPUT_PATH" \
  "$IMAGE" "$IMAGE_SIZE_BYTES" \
  "$COLD_BOOT_MS" "$FAST_BOOT_SAVE_MS" "$FAST_BOOT_WARM_MS" \
  "$WORK_DIR/plain_fuse.json" "$WORK_DIR/fv_fuse.json" "$URING_JSON" \
  "$SEQ_MB" "$RAND_MB" "$META_FILES" <<'PY'
import json
import os
import sys

(
    json_out,
    md_out,
    image_name,
    image_bytes_s,
    cold_ms_s,
    fb_save_ms_s,
    fb_warm_ms_s,
    plain_p,
    fv_p,
    uring_p,
    seq_mb_s,
    rand_mb_s,
    meta_files_s,
) = sys.argv[1:]

with open(plain_p, "r", encoding="utf-8") as f:
    plain = json.load(f)
with open(fv_p, "r", encoding="utf-8") as f:
    fv = json.load(f)
with open(uring_p, "r", encoding="utf-8") as f:
    uring = json.load(f)

image_bytes = int(image_bytes_s)
cold_ms = int(cold_ms_s)
fb_save_ms = int(fb_save_ms_s)
fb_warm_ms = int(fb_warm_ms_s)

report = {
    "image": image_name,
    "image_size_bytes": image_bytes,
    "params": {
        "seq_mb": int(seq_mb_s),
        "rand_mb": int(rand_mb_s),
        "meta_files": int(meta_files_s),
    },
    "boot": {
        "cold_boot_ms": cold_ms,
        "fast_boot_snapshot_save_ms": fb_save_ms,
        "fast_boot_warm_restore_ms": fb_warm_ms,
    },
    "apfs_plain_fuse": plain,
    "apfs_filevault_fuse": fv,
    "apfs_plain_io_uring": uring,
}

with open(json_out, "w", encoding="utf-8") as f:
    json.dump(report, f, indent=2, ensure_ascii=False)

def fmt_uring_cell(metric_fn):
    if uring.get("skipped"):
        return "已跳过"
    suffix = "" if uring.get("fuse_io_uring_active") else " (回退 /dev/fuse)"
    return metric_fn(uring) + suffix

def fmt_mb_s(d, key):
    val = d[key]["bw_mb_s"]
    return f"{val:.1f} MB/s"

def fmt_rand(d, key):
    iops = d[key]["iops"]
    p99 = d[key]["p99_us"]
    return f"{iops:.0f} IOPS (p99 {p99:.0f}us)"

def fmt_meta(d, ms_key, fps_key):
    ms_v = d["meta"][ms_key]
    fps_v = d["meta"][fps_key]
    return f"{ms_v:.1f} ms ({fps_v:.0f} f/s)"

lines = [
    "# anymacfs 全链路性能压测对比报告",
    "",
    f"- 镜像: `{image_name}` ({image_bytes / (1024 * 1024):.1f} MB / 上限 200 MB)",
    f"- 压测参数: 顺序块 1 MiB ({seq_mb_s} MiB), 随机 4 KiB ({rand_mb_s} MiB, QD32), 元数据小文件 {meta_files_s} 个",
    "",
    "## 1. 核心指标对比（对照 docs/plan.md 第 9 节量化基准目标）",
    "",
    "| 测试维度 | 未加密 APFS (`/dev/fuse`) | FileVault APFS (`AES-NI/AVX2`) | `FUSE over io_uring` 对比 | `docs/plan.md` 第 9 节参考目标 |",
    "|---|---|---|---|---|",
    f"| 冷启动挂载就绪 | {cold_ms / 1000.0:.2f} s | - | - | <= 25 s |",
    f"| `FAST_BOOT=1` 快照生成 / 热恢复 | 建快照 {fb_save_ms / 1000.0:.2f} s / 热恢复 {fb_warm_ms / 1000.0:.2f} s | - | - | 热恢复 <= 4 s |",
    f"| 1 MiB 顺序写 (QD8, end_fsync) | {fmt_mb_s(plain, 'seq_write')} | {fmt_mb_s(fv, 'seq_write')} | {fmt_uring_cell(lambda d: fmt_mb_s(d, 'seq_write'))} | 逼近后端 85%-95% (>= 800 MB/s)；加密盘无塌方 |",
    f"| 1 MiB 顺序读 (QD8, 冷缓存) | {fmt_mb_s(plain, 'seq_read')} | {fmt_mb_s(fv, 'seq_read')} | {fmt_uring_cell(lambda d: fmt_mb_s(d, 'seq_read'))} | 逼近后端 85%-95% (>= 800 MB/s)；加密盘无塌方 |",
    f"| 4 KiB 随机写 (QD32, WritebackCache) | {plain['rand_write']['iops']:.0f} IOPS (avg {plain['rand_write']['mean_us']:.0f}us, p99 {plain['rand_write']['p99_us']:.0f}us) | {fv['rand_write']['iops']:.0f} IOPS (avg {fv['rand_write']['mean_us']:.0f}us, p99 {fv['rand_write']['p99_us']:.0f}us) | {fmt_uring_cell(lambda d: fmt_rand(d, 'rand_write'))} | 较同步直写提升 >= 10x |",
    f"| 4 KiB 随机读 (QD32, 冷缓存) | {plain['rand_read']['iops']:.0f} IOPS (avg {plain['rand_read']['mean_us']:.0f}us, p99 {plain['rand_read']['p99_us']:.0f}us) | {fv['rand_read']['iops']:.0f} IOPS (avg {fv['rand_read']['mean_us']:.0f}us, p99 {fv['rand_read']['p99_us']:.0f}us) | {fmt_uring_cell(lambda d: fmt_rand(d, 'rand_read'))} | 高并发低延迟 |",
    f"| {meta_files_s} 小文件创建 | {fmt_meta(plain, 'create_ms', 'create_files_per_sec')} | {fmt_meta(fv, 'create_ms', 'create_files_per_sec')} | {fmt_uring_cell(lambda d: fmt_meta(d, 'create_ms', 'create_files_per_sec'))} | 高并发元数据创建 |",
    f"| {meta_files_s} 小文件冷遍历 (重挂载后) | {fmt_meta(plain, 'cold_traverse_ms', 'cold_files_per_sec')} | {fmt_meta(fv, 'cold_traverse_ms', 'cold_files_per_sec')} | {fmt_uring_cell(lambda d: fmt_meta(d, 'cold_traverse_ms', 'cold_files_per_sec'))} | 首次建缓存快速返回 |",
    f"| {meta_files_s} 小文件热遍历 (dcache 命中) | {fmt_meta(plain, 'hot_traverse_ms', 'hot_files_per_sec')} | {fmt_meta(fv, 'hot_traverse_ms', 'hot_files_per_sec')} | {fmt_uring_cell(lambda d: fmt_meta(d, 'hot_traverse_ms', 'hot_files_per_sec'))} | 毫秒级返回 (0 次跨 VM 请求) |",
    "",
]

md_text = "\n".join(lines)
with open(md_out, "w", encoding="utf-8") as f:
    f.write(md_text)
print(md_text)
PY

log "JSON report saved to:     $OUTPUT_PATH"
log "Markdown report saved to: $MD_OUTPUT_PATH"
