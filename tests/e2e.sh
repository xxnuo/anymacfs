#!/usr/bin/env bash
set -euo pipefail

# Comprehensive Docker + KVM end-to-end verification suite for anymacfs (M2 + gated M3/M4 hooks).
# All temporary files and mount points reside under .tmp/ (never host /tmp).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

IMAGE="${ANYMACFS_IMAGE:-}"
CACHE_DIR="${CACHE_DIR:-}"
MACOS_VERSION="${MACOS_VERSION:-sequoia}"
TEST_DISKS_DIR="${TEST_DISKS_DIR:-$REPO_ROOT/.tmp/test-disks}"
WORK_DIR="$REPO_ROOT/.tmp/e2e-work-$$"
MNT_DIR="$REPO_ROOT/.tmp/e2e-mnt"
REGEN_DISKS=0
RUN_M3_TESTS="${RUN_M3_TESTS:-0}"
BOOT_TIMEOUT_SECS="${E2E_BOOT_TIMEOUT_SECS:-150}"
PASS_SECRET="anymacfs-test-pass"

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Options:
  --image <DOCKER_IMAGE>   Docker image to test (default: auto-detect anymacfs:latest/m2/m1)
  --cache-dir <DIR>        Cache directory with BaseSystem.dmg & boot.img
  --macos-version <VER>    macOS Recovery version (default: sequoia)
  --regen-disks            Force regenerate test disks via tests/gen_test_disks.sh --force
  --with-m3                Also run M3 safety/WebUI/Terminal/LLM API checks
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
    --regen-disks)
      REGEN_DISKS=1
      shift
      ;;
    --with-m3)
      RUN_M3_TESTS=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "[e2e] ERROR: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

PASS_COUNT=0
FAIL_COUNT=0
ACTIVE_CONTAINER=""

log() {
  printf '[e2e] %s\n' "$*"
}

pass() {
  PASS_COUNT=$((PASS_COUNT + 1))
  printf '[e2e] PASS: %s\n' "$*"
}

fail() {
  FAIL_COUNT=$((FAIL_COUNT + 1))
  printf '[e2e] FAIL: %s\n' "$*" >&2
  exit 1
}

force_unmount_mnt() {
  if grep -Fqs " $MNT_DIR " /proc/self/mountinfo 2>/dev/null || mountpoint -q "$MNT_DIR" 2>/dev/null; then
    fusermount3 -uz "$MNT_DIR" 2>/dev/null || umount -l "$MNT_DIR" 2>/dev/null || true
    if grep -Fqs " $MNT_DIR " /proc/self/mountinfo 2>/dev/null && [[ -n "${IMAGE:-}" ]]; then
      docker run --rm --privileged --entrypoint /bin/sh \
        -v "$REPO_ROOT/.tmp:$REPO_ROOT/.tmp:rshared" \
        "$IMAGE" -c "fusermount3 -uz '$MNT_DIR' 2>/dev/null || umount -l '$MNT_DIR' 2>/dev/null || true" >/dev/null 2>&1 || true
    fi
  else
    fusermount3 -uz "$MNT_DIR" 2>/dev/null || true
  fi
}

cleanup() {
  set +e
  if [[ -n "$ACTIVE_CONTAINER" ]]; then
    docker rm -f "$ACTIVE_CONTAINER" >/dev/null 2>&1 || true
  fi
  force_unmount_mnt
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

resolve_docker_image() {
  if [[ -n "$IMAGE" ]]; then
    docker image inspect "$IMAGE" >/dev/null 2>&1 || fail "Docker image not found: $IMAGE"
    return 0
  fi
  for cand in "anymacfs:latest" "anymacfs:m2" "anymacfs:m1"; do
    if docker image inspect "$cand" >/dev/null 2>&1; then
      IMAGE="$cand"
      return 0
    fi
  done
  fail "no anymacfs Docker image found (tried anymacfs:latest, anymacfs:m2, anymacfs:m1)"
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

# ---------------------------------------------------------------------------
# 1. Image Size Budget (< 200 MB) & Zero Apple Proprietary Files Check
# ---------------------------------------------------------------------------
check_docker_image_compliance() {
  log "=== Check 1: Docker image size budget & zero Apple proprietary files ==="
  local size_bytes
  size_bytes="$(docker image inspect --format='{{.Size}}' "$IMAGE")"
  log "image $IMAGE size = $size_bytes bytes (limit: 209715200)"
  if [[ "$size_bytes" -ge 209715200 ]]; then
    fail "Docker image size $size_bytes >= 209715200 bytes (200 MB)"
  fi
  pass "image size $size_bytes < 209715200 bytes"

  # Inspect image filesystem & layer blobs (supports both OCI blobs/sha256/* and legacy layer.tar).
  local save_tar="$WORK_DIR/image.tar"
  docker save "$IMAGE" -o "$save_tar"
  uv run python - "$save_tar" <<'PY'
import io
import json
import sys
import tarfile

save_tar = sys.argv[1]
forbidden_substrings = [
    "basesystem.dmg",
    "installesd",
    "recoveryhd",
    "applehda",
    "io80211",
    "system/library/",
    "private/etc/rc.cdrom",
    "/apple/",
]

hits = []
scanned_layers = 0
with tarfile.open(save_tar, "r") as outer:
    manifest_member = outer.getmember("manifest.json")
    manifest = json.load(outer.extractfile(manifest_member))
    layer_paths = []
    for entry in manifest:
        layer_paths.extend(entry.get("Layers", []))
    assert layer_paths, "no layers found in docker save manifest.json"

    for lp in layer_paths:
        fobj = outer.extractfile(lp)
        if fobj is None:
            continue
        scanned_layers += 1
        with tarfile.open(fileobj=io.BytesIO(fobj.read()), mode="r:*") as layer:
            for lm in layer.getmembers():
                p = lm.name.lower()
                if "applemcerporterdisabler" in p:
                    continue
                for bad in forbidden_substrings:
                    if bad in p:
                        hits.append(lm.name)
                if p.endswith(".dmg") or p.endswith(".pkg") or p.endswith(".ipsw"):
                    hits.append(lm.name)

assert scanned_layers > 0, "failed to scan any image layers"
if hits:
    print("Forbidden Apple-like files found in image:", hits, file=sys.stderr)
    sys.exit(1)
print(f"Scanned {scanned_layers} image layers cleanly.")
PY
  rm -f "$save_tar"

  docker run --rm --entrypoint /bin/sh "$IMAGE" -c '
    if find / -iname "*BaseSystem*" -o -iname "*.dmg" -o -iname "*.ipsw" 2>/dev/null | grep -q .; then
      exit 1
    fi
  ' || fail "found BaseSystem/DMG/IPSW artifact inside runtime container"

  pass "zero Apple proprietary files found in $IMAGE layers"
}

# ---------------------------------------------------------------------------
# Helper: Start & Stop Mounted anymacfs Container
# ---------------------------------------------------------------------------
start_mount_container() {
  local ctr_name="$1"
  local img_path_in_ctr="$2"
  shift 2
  # Remaining args are extra `docker run` flags (e.g. -e KEY=VAL)

  # Unconditionally clear any active or stale ENOTCONN FUSE mountpoint before mounting
  force_unmount_mnt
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
    -e "TARGET=$img_path_in_ctr"
    -e "MOUNT_POINT=$MNT_DIR"
    -e "MACOS_VERSION=$MACOS_VERSION"
    -e "WEB_ENABLE=false"
  )
  if [[ -e /dev/vhost-net ]]; then
    docker_args+=(--device /dev/vhost-net)
  fi
  docker_args+=("$@" "$IMAGE" mount)

  ACTIVE_CONTAINER="$ctr_name"
  docker "${docker_args[@]}" >/dev/null

  local start_ts now_ts elapsed
  start_ts="$(date +%s)"
  while true; do
    if ! docker ps -q --filter "name=^${ctr_name}$" | grep -q .; then
      log "container $ctr_name exited prematurely; logs:"
      docker logs "$ctr_name" >&2 || true
      fail "container $ctr_name failed before mount became ready"
    fi

    if mountpoint -q "$MNT_DIR" 2>/dev/null; then
      if ls -la "$MNT_DIR" >/dev/null 2>&1; then
        now_ts="$(date +%s)"
        log "mounted $img_path_in_ctr at $MNT_DIR in $((now_ts - start_ts))s"
        return 0
      fi
    fi

    now_ts="$(date +%s)"
    elapsed=$((now_ts - start_ts))
    if [[ "$elapsed" -ge "$BOOT_TIMEOUT_SECS" ]]; then
      log "timed out waiting for $MNT_DIR after ${elapsed}s; container logs:"
      docker logs "$ctr_name" >&2 || true
      fail "timed out waiting for mount $ctr_name"
    fi
    sleep 1
  done
}

stop_mount_container() {
  local ctr_name="$1"
  local sig="${2:-SIGTERM}"
  local check_secret="${3:-0}"

  log "sending $sig to $ctr_name for clean unmount..."
  docker kill --signal="$sig" "$ctr_name" >/dev/null

  local rc
  rc="$(timeout 45 docker wait "$ctr_name" || echo 124)"
  if [[ "$rc" != "0" ]]; then
    log "container $ctr_name exited with status $rc; logs:"
    docker logs "$ctr_name" >&2 || true
    fail "clean $sig shutdown expected exit 0, got $rc"
  fi

  if mountpoint -q "$MNT_DIR" 2>/dev/null || grep -Fqs " $MNT_DIR " /proc/self/mountinfo 2>/dev/null; then
    fail "mountpoint $MNT_DIR is still mounted after container exit"
  fi

  if [[ "$check_secret" -eq 1 ]]; then
    if docker logs "$ctr_name" 2>&1 | grep -Fq "$PASS_SECRET"; then
      fail "SECURITY VIOLATION: passphrase appeared in container logs of $ctr_name"
    fi
    pass "verified passphrase did not appear in $ctr_name logs"
  fi

  docker rm -f "$ctr_name" >/dev/null 2>&1 || true
  ACTIVE_CONTAINER=""
  pass "clean $sig unmount succeeded for $ctr_name (exit 0)"
}

# ---------------------------------------------------------------------------
# POSIX / Filesystem Test Helpers (Python via uv run python)
# ---------------------------------------------------------------------------
run_posix_rw_suite() {
  local root_dir="$1"
  local label="$2"
  local test_xattr="${3:-1}"
  local test_hardlink="${4:-1}"

  uv run python - "$root_dir" "$label" "$test_xattr" "$test_hardlink" <<'PY'
import errno
import os
import stat
import sys

root = sys.argv[1]
label = sys.argv[2]
do_xattr = sys.argv[3] == "1"
do_hardlink = sys.argv[4] == "1"

base = os.path.join(root, f"e2e_{label}")
if os.path.exists(base):
    import shutil
    shutil.rmtree(base)
os.makedirs(base, exist_ok=True)

# 1. Write / Read / Overwrite / Truncate
fpath = os.path.join(base, "data.bin")
payload1 = b"0123456789ABCDEF" * 4096  # 64 KiB
with open(fpath, "wb") as f:
    f.write(payload1)
    f.flush()
    os.fsync(f.fileno())

with open(fpath, "rb") as f:
    assert f.read() == payload1, "initial readback mismatch"

# Partial overwrite in middle
with open(fpath, "r+b") as f:
    f.seek(1024)
    f.write(b"PATCHED_DATA")
    f.flush()

with open(fpath, "rb") as f:
    got = f.read()
    assert len(got) == len(payload1)
    assert got[1024:1036] == b"PATCHED_DATA", "partial overwrite mismatch"

# Truncate shrink and grow
os.truncate(fpath, 1036)
assert os.stat(fpath).st_size == 1036
os.truncate(fpath, 2048)
with open(fpath, "rb") as f:
    g2 = f.read()
    assert len(g2) == 2048
    assert g2[1024:1036] == b"PATCHED_DATA"
    assert g2[1036:] == b"\x00" * (2048 - 1036)

# 2. Symlink
sym_path = os.path.join(base, "data.link")
os.symlink("data.bin", sym_path)
assert os.path.islink(sym_path), "expected symlink"
assert os.readlink(sym_path) == "data.bin", "readlink mismatch"
with open(sym_path, "rb") as f:
    assert len(f.read()) == 2048, "read through symlink failed"
os.unlink(sym_path)
assert not os.path.lexists(sym_path)

# 3. Hardlink
if do_hardlink:
    hl_src = os.path.join(base, "hard_a.txt")
    hl_dst = os.path.join(base, "hard_b.txt")
    with open(hl_src, "wb") as f:
        f.write(b"hardlink-content-123\n")
    os.link(hl_src, hl_dst)
    st_a = os.stat(hl_src)
    st_b = os.stat(hl_dst)
    assert st_a.st_ino == st_b.st_ino, f"hardlink inode mismatch: {st_a.st_ino} != {st_b.st_ino}"
    assert st_a.st_nlink == 2 and st_b.st_nlink == 2, f"expected nlink=2, got {st_a.st_nlink}"
    os.unlink(hl_src)
    st_b2 = os.stat(hl_dst)
    assert st_b2.st_nlink == 1, f"expected nlink=1 after unlink, got {st_b2.st_nlink}"
    with open(hl_dst, "rb") as f:
        assert f.read() == b"hardlink-content-123\n"
    os.unlink(hl_dst)

# 4. Extended attributes (xattr)
if do_xattr:
    xfile = os.path.join(base, "xattr.txt")
    with open(xfile, "wb") as f:
        f.write(b"xattr-payload")
    attr_name = "user.anymacfs_e2e"
    attr_val = b"xattr-val-\x00\x01-ok"
    os.setxattr(xfile, attr_name, attr_val)
    got_x = os.getxattr(xfile, attr_name)
    assert got_x == attr_val, f"xattr mismatch: {got_x!r} != {attr_val!r}"
    assert attr_name in os.listxattr(xfile), "xattr missing from listxattr"
    os.removexattr(xfile, attr_name)
    assert attr_name not in os.listxattr(xfile), "xattr still present after removexattr"
    os.unlink(xfile)

# 5. Rename + Delete
renamed = os.path.join(base, "data_renamed.bin")
os.rename(fpath, renamed)
assert not os.path.exists(fpath)
assert os.path.exists(renamed)

# Leave one persistent sentinel file for cross-remount & fsck verification
sentinel = os.path.join(root, f"persist_{label}.txt")
with open(sentinel, "wb") as f:
    f.write(f"persisted:{label}\n".encode())

os.unlink(renamed)
os.rmdir(base)
print(f"POSIX RW suite OK for {label}")
PY
  pass "POSIX RW/truncate/symlink/hardlink/xattr suite on $label"
}

assert_readonly_erofs() {
  local root_dir="$1"
  local label="$2"
  local probe_file="$3"

  uv run python - "$root_dir" "$probe_file" <<'PY'
import errno
import os
import sys

root = sys.argv[1]
probe = sys.argv[2]

assert os.path.isfile(probe), f"expected readable file {probe}"
with open(probe, "rb") as f:
    data = f.read()
assert len(data) > 0, "expected non-empty file on RO mount"

def expect_erofs(fn, desc):
    try:
        fn()
    except OSError as e:
        if e.errno in (errno.EROFS, errno.EACCES, errno.EPERM):
            # Prefer EROFS strictly for 3-layer READ_ONLY=true
            if e.errno != errno.EROFS:
                raise AssertionError(f"{desc}: expected EROFS (30), got errno {e.errno} ({e.strerror})")
            return
        raise AssertionError(f"{desc}: unexpected errno {e.errno} ({e.strerror})")
    raise AssertionError(f"{desc}: succeeded on READ_ONLY mount!")

expect_erofs(lambda: open(os.path.join(root, "ro_should_fail.txt"), "wb").close(), "create file")
expect_erofs(lambda: open(probe, "ab").close(), "append existing file")
expect_erofs(lambda: os.mkdir(os.path.join(root, "ro_dir")), "mkdir")
expect_erofs(lambda: os.unlink(probe), "unlink")
expect_erofs(lambda: os.symlink("x", os.path.join(root, "ro_sym")), "symlink")
print("EROFS verification OK")
PY
  pass "3-layer READ_ONLY=true rejects mutations with EROFS on $label"
}

# ---------------------------------------------------------------------------
# Post-Test Guest fsck_apfs -n / fsck_hfs -n Verification
# ---------------------------------------------------------------------------
verify_all_images_fsck() {
  log "=== Final Integrity Check: fsck_apfs -n & fsck_hfs -n in Recovery VM ==="
  local fsck_work="$WORK_DIR/fsck-vm"
  local share_9p="$fsck_work/9p"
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

  local sz_plain sz_fv sz_multi sz_hfs
  sz_plain="$(stat -c '%s' "$DISK_WORK_DIR/apfs_plain.img")"
  sz_fv="$(stat -c '%s' "$DISK_WORK_DIR/apfs_fv.img")"
  sz_multi="$(stat -c '%s' "$DISK_WORK_DIR/apfs_multivol.img")"
  sz_hfs="$(stat -c '%s' "$DISK_WORK_DIR/hfs_plain.img")"

  cat > "$share_9p/launch.sh" <<EOF
#!/bin/bash
set -u
PATH="/usr/bin:/bin:/usr/sbin:/sbin"
export PATH

LOCK_DIR="/tmp/anymacfs-fsck.lock"
if ! /bin/mkdir "\$LOCK_DIR" 2>/dev/null; then
  exit 0
fi

SHARE_DIR="/Volumes/anymacfs"
LOG_FILE="/tmp/fsck-e2e.log"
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

DISK_PLAIN="\$(find_disk_by_bytes "$sz_plain")" || fail_fsck "apfs_plain not found"
DISK_FV="\$(find_disk_by_bytes "$sz_fv")" || fail_fsck "apfs_fv not found"
DISK_MULTI="\$(find_disk_by_bytes "$sz_multi")" || fail_fsck "apfs_multivol not found"
DISK_HFS="\$(find_disk_by_bytes "$sz_hfs")" || fail_fsck "hfs_plain not found"

find_part_dev() {
  local whole="\$1"
  local part
  part="\$(/usr/sbin/diskutil list "\$whole" | /usr/bin/awk '/Apple_APFS|Apple_HFS/ { print \$NF; exit }')"
  [ -n "\$part" ] || return 1
  echo "/dev/\$part"
}

PLAIN_PART="\$(find_part_dev "\$DISK_PLAIN")" || fail_fsck "apfs_plain partition not found"
FV_PART="\$(find_part_dev "\$DISK_FV")" || fail_fsck "apfs_fv partition not found"
MULTI_PART="\$(find_part_dev "\$DISK_MULTI")" || fail_fsck "apfs_multivol partition not found"
HFS_PART="\$(find_part_dev "\$DISK_HFS")" || fail_fsck "hfs_plain partition not found"

# Unlock FileVault volume so fsck_apfs verifies encrypted volume + container metadata
FV_STORE="\${FV_PART#/dev/}"
FV_VOL="\$(/usr/sbin/diskutil apfs list | /usr/bin/awk -v s="\$FV_STORE" '(\$0 ~ ("(^|[[:space:]])" s "([[:space:]]|\$)")) { f=1 } f && /\+-> Volume / { for (i=1; i<=NF; i++) if (\$i ~ /^disk[0-9]+s[0-9]+\$/) { print \$i; exit } }')"
[ -n "\$FV_VOL" ] || fail_fsck "could not locate FileVault APFS volume for \$FV_STORE"
printf '%s\n' "$PASS_SECRET" | /usr/sbin/diskutil apfs unlockVolume "/dev/\$FV_VOL" -nomount -stdinpassphrase || fail_fsck "unlockVolume \$FV_VOL failed"

echo "[guest-fsck] fsck_apfs -n -l \$FV_PART"
/sbin/fsck_apfs -n -l "\$FV_PART" || fail_fsck "fsck_apfs -n -l failed on apfs_fv"

unmount_disk_retry() {
  local disk="\$1"
  if /usr/sbin/diskutil unmountDisk "\$disk"; then
    return 0
  fi
  local attempt slice
  for attempt in 1 2 3 4 5; do
    sleep 1
    if /usr/sbin/diskutil unmountDisk force "\$disk"; then
      return 0
    fi
    for slice in "/dev/\${disk#/dev/}s"*; do
      [ -e "\$slice" ] || continue
      /sbin/umount -f "\$slice" 2>/dev/null || true
    done
    if /usr/sbin/diskutil unmountDisk "\$disk" 2>/dev/null; then
      return 0
    fi
  done
  if ! /sbin/mount | /usr/bin/grep -qE "^/dev/\${disk#/dev/}(s[0-9]+)?[[:space:]]"; then
    return 0
  fi
  return 1
}

for d in "\$DISK_PLAIN" "\$DISK_FV" "\$DISK_MULTI" "\$DISK_HFS"; do
  unmount_disk_retry "\$d" || fail_fsck "unmountDisk \$d failed"
done

echo "[guest-fsck] fsck_apfs -n \$PLAIN_PART"
/sbin/fsck_apfs -n "\$PLAIN_PART" || fail_fsck "fsck_apfs failed on apfs_plain"

echo "[guest-fsck] fsck_apfs -n \$MULTI_PART"
/sbin/fsck_apfs -n "\$MULTI_PART" || fail_fsck "fsck_apfs failed on apfs_multivol"

echo "[guest-fsck] fsck_hfs -n -f \$HFS_PART"
/sbin/fsck_hfs -n -f "\$HFS_PART" || fail_fsck "fsck_hfs -n -f failed on hfs_plain"

for d in "\$DISK_PLAIN" "\$DISK_FV" "\$DISK_MULTI" "\$DISK_HFS"; do
  /usr/sbin/diskutil unmountDisk "\$d" || true
  /usr/sbin/diskutil eject "\$d" || true
done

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
  -drive "id=d2,if=none,file=/disks/apfs_multivol.img,format=raw,readonly=on,cache=writeback,aio=threads" \\
  -device "nvme,drive=d2,serial=FSCKMULTI01" \\
  -drive "id=d3,if=none,file=/disks/hfs_plain.img,format=raw,readonly=on,cache=writeback,aio=threads" \\
  -device "nvme,drive=d3,serial=FSCKHFS0001" \\
  -fsdev "local,id=fsdev0,path=/work/9p,security_model=none,readonly=off" \\
  -device "virtio-9p-pci,fsdev=fsdev0,mount_tag=anymacfs" \\
  -netdev "user,id=net0" -device "virtio-net-pci,netdev=net0" \\
  -chardev "file,id=serial0,path=/work/serial.log" -serial "chardev:serial0"
EOF
  chmod 0755 "$fsck_work/run-fsck.sh"

  local ctr="anymacfs-e2e-fsck-$$"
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
      fail "fsck Recovery VM timed out"
    fi
    sleep 1
  done
  ACTIVE_CONTAINER=""

  local st=""
  [[ -f "$share_9p/fsck.status" ]] && st="$(tr -d '\r\n' < "$share_9p/fsck.status")"
  if [[ "$st" != "SUCCESS" ]]; then
    cat "$share_9p/fsck.log" 2>/dev/null || true
    fail "fsck_apfs/fsck_hfs failed: ${st:-<missing>}"
  fi
  sed 's/^/  [fsck] /' "$share_9p/fsck.log"
  pass "fsck_apfs -n & fsck_hfs -n reported 0 errors across all 4 images"
}

# ---------------------------------------------------------------------------
# Main Execution
# ---------------------------------------------------------------------------
mkdir -p "$WORK_DIR" "$MNT_DIR"
resolve_docker_image
resolve_cache_dir

log "Docker image:    $IMAGE"
log "Cache dir:       $CACHE_DIR"
log "Mount point:     $MNT_DIR"
log "Work dir:        $WORK_DIR"

check_docker_image_compliance

# Generate (or reuse) golden test disk images
GEN_ARGS=(--image "$IMAGE" --cache-dir "$CACHE_DIR" --macos-version "$MACOS_VERSION")
if [[ "$REGEN_DISKS" -eq 1 ]]; then
  GEN_ARGS+=(--force)
fi
"$SCRIPT_DIR/gen_test_disks.sh" "${GEN_ARGS[@]}"

# Copy sparse test disks into per-run scratch dir so golden .tmp/test-disks stays pristine
DISK_WORK_DIR="$WORK_DIR/disks"
mkdir -p "$DISK_WORK_DIR"
cp --sparse=always "$TEST_DISKS_DIR/apfs_plain.img" "$DISK_WORK_DIR/"
cp --sparse=always "$TEST_DISKS_DIR/apfs_fv.img" "$DISK_WORK_DIR/"
cp --sparse=always "$TEST_DISKS_DIR/apfs_multivol.img" "$DISK_WORK_DIR/"
cp --sparse=always "$TEST_DISKS_DIR/hfs_plain.img" "$DISK_WORK_DIR/"
cp "$TEST_DISKS_DIR/fv.keyfile" "$DISK_WORK_DIR/"
chmod 0600 "$DISK_WORK_DIR/fv.keyfile"

HOST_UID="$(id -u)"
HOST_GID="$(id -g)"

# ---------------------------------------------------------------------------
# 2. Unencrypted APFS: RW, POSIX, symlinks, hardlinks, xattr, SIGTERM
# ---------------------------------------------------------------------------
log "=== Check 2: apfs_plain.img RW + POSIX + symlinks + hardlinks + xattr ==="
start_mount_container "anymacfs-e2e-apfs-rw-$$" "/disks/apfs_plain.img" \
  -e "PUID=$HOST_UID" -e "PGID=$HOST_GID" -e "IGNORE_PERMISSIONS=true"
run_posix_rw_suite "$MNT_DIR" "apfs_plain" 1 1
stop_mount_container "anymacfs-e2e-apfs-rw-$$" "SIGTERM" 0

# ---------------------------------------------------------------------------
# 3. PUID/PGID mapping: IGNORE_PERMISSIONS=true vs IGNORE_PERMISSIONS=false
# ---------------------------------------------------------------------------
log "=== Check 3: PUID/PGID mapping (IGNORE_PERMISSIONS=true vs false) ==="
start_mount_container "anymacfs-e2e-perm-true-$$" "/disks/apfs_plain.img" \
  -e "PUID=1234" -e "PGID=5678" -e "IGNORE_PERMISSIONS=true" -e "READ_ONLY=true"
UID_GID_TRUE="$(stat -c '%u:%g' "$MNT_DIR/persist_apfs_plain.txt")"
[[ "$UID_GID_TRUE" == "1234:5678" ]] || fail "expected 1234:5678 with IGNORE_PERMISSIONS=true, got $UID_GID_TRUE"
pass "IGNORE_PERMISSIONS=true mapped owner to 1234:5678"
stop_mount_container "anymacfs-e2e-perm-true-$$" "SIGINT" 0

start_mount_container "anymacfs-e2e-perm-false-$$" "/disks/apfs_plain.img" \
  -e "PUID=1234" -e "PGID=5678" -e "IGNORE_PERMISSIONS=false" -e "READ_ONLY=true"
UID_GID_FALSE="$(stat -c '%u:%g' "$MNT_DIR/persist_apfs_plain.txt")"
[[ "$UID_GID_FALSE" != "1234:5678" ]] || fail "expected guest uid:gid (!= 1234:5678) with IGNORE_PERMISSIONS=false, got $UID_GID_FALSE"
pass "IGNORE_PERMISSIONS=false preserved guest uid:gid ($UID_GID_FALSE)"
stop_mount_container "anymacfs-e2e-perm-false-$$" "SIGTERM" 0

# ---------------------------------------------------------------------------
# 4. 3-Layer READ_ONLY=true on APFS
# ---------------------------------------------------------------------------
log "=== Check 4: 3-layer READ_ONLY=true on APFS ==="
start_mount_container "anymacfs-e2e-apfs-ro-$$" "/disks/apfs_plain.img" \
  -e "PUID=$HOST_UID" -e "PGID=$HOST_GID" -e "READ_ONLY=true"
assert_readonly_erofs "$MNT_DIR" "apfs_plain" "$MNT_DIR/persist_apfs_plain.txt"
stop_mount_container "anymacfs-e2e-apfs-ro-$$" "SIGTERM" 0

# ---------------------------------------------------------------------------
# 5. HFS+ (JHFS+): RW + READ_ONLY=true
# ---------------------------------------------------------------------------
log "=== Check 5: hfs_plain.img RW + READ_ONLY=true ==="
start_mount_container "anymacfs-e2e-hfs-rw-$$" "/disks/hfs_plain.img" \
  -e "PUID=$HOST_UID" -e "PGID=$HOST_GID" -e "IGNORE_PERMISSIONS=true"
run_posix_rw_suite "$MNT_DIR" "hfs_plain" 1 1
stop_mount_container "anymacfs-e2e-hfs-rw-$$" "SIGINT" 0

start_mount_container "anymacfs-e2e-hfs-ro-$$" "/disks/hfs_plain.img" \
  -e "PUID=$HOST_UID" -e "PGID=$HOST_GID" -e "READ_ONLY=true"
assert_readonly_erofs "$MNT_DIR" "hfs_plain" "$MNT_DIR/persist_hfs_plain.txt"
stop_mount_container "anymacfs-e2e-hfs-ro-$$" "SIGTERM" 0

# ---------------------------------------------------------------------------
# 6. FileVault APFS: KEY_FILE + PASSPHRASE + Zero-Leak Log Audit
# ---------------------------------------------------------------------------
log "=== Check 6: apfs_fv.img unlock via KEY_FILE & PASSPHRASE ==="
start_mount_container "anymacfs-e2e-fv-keyfile-$$" "/disks/apfs_fv.img" \
  -e "PUID=$HOST_UID" -e "PGID=$HOST_GID" -e "KEY_FILE=/disks/fv.keyfile"
run_posix_rw_suite "$MNT_DIR" "apfs_fv_kf" 1 1
stop_mount_container "anymacfs-e2e-fv-keyfile-$$" "SIGTERM" 1

start_mount_container "anymacfs-e2e-fv-env-$$" "/disks/apfs_fv.img" \
  -e "PUID=$HOST_UID" -e "PGID=$HOST_GID" -e "PASSPHRASE=$PASS_SECRET"
[[ -f "$MNT_DIR/persist_apfs_fv_kf.txt" ]] || fail "FileVault persistence check failed across remount"
run_posix_rw_suite "$MNT_DIR" "apfs_fv_env" 1 1
stop_mount_container "anymacfs-e2e-fv-env-$$" "SIGINT" 1

# ---------------------------------------------------------------------------
# 7. Multi-Volume APFS: /VolAlpha & /VolBeta Routing + VOLUME=VolBeta Override
# ---------------------------------------------------------------------------
log "=== Check 7: apfs_multivol.img multi-volume routing & VOLUME=VolBeta ==="
start_mount_container "anymacfs-e2e-multi-$$" "/disks/apfs_multivol.img" \
  -e "PUID=$HOST_UID" -e "PGID=$HOST_GID"
[[ -d "$MNT_DIR/VolAlpha" && -d "$MNT_DIR/VolBeta" ]] || fail "expected /VolAlpha and /VolBeta directories in $MNT_DIR"
run_posix_rw_suite "$MNT_DIR/VolAlpha" "vol_alpha" 1 1
run_posix_rw_suite "$MNT_DIR/VolBeta" "vol_beta" 1 1
if mkdir "$MNT_DIR/should_not_create_in_virtual_root" 2>/dev/null; then
  fail "mutating synthetic multi-volume root should have failed"
fi
pass "multi-volume synthetic root /VolAlpha & /VolBeta routing verified"
stop_mount_container "anymacfs-e2e-multi-$$" "SIGTERM" 0

start_mount_container "anymacfs-e2e-vol-override-$$" "/disks/apfs_multivol.img" \
  -e "PUID=$HOST_UID" -e "PGID=$HOST_GID" -e "VOLUME=VolBeta"
[[ -f "$MNT_DIR/persist_vol_beta.txt" ]] || fail "VOLUME=VolBeta root override did not expose persist_vol_beta.txt at root"
pass "VOLUME=VolBeta root override exposed VolBeta at mount root"
stop_mount_container "anymacfs-e2e-vol-override-$$" "SIGINT" 0

# ---------------------------------------------------------------------------
# 8. Post-Test Guest fsck_apfs -n & fsck_hfs -n Verification (0 errors)
# ---------------------------------------------------------------------------
verify_all_images_fsck

# ---------------------------------------------------------------------------
# 9. Gated M3 Sections (enabled via --with-m3 or RUN_M3_TESTS=1 for M3-Integrator)
# ---------------------------------------------------------------------------
if [[ "$RUN_M3_TESTS" -eq 1 ]]; then
  log "=== M3 Gated Checks: list, flock, /proc/mounts, stale FUSE, WebUI/Terminal/LLM API ==="
  docker run --rm -v "$DISK_WORK_DIR:/disks" "$IMAGE" list --json /disks/apfs_plain.img /disks/apfs_fv.img /disks/hfs_plain.img \
    | uv run python -c "import json,sys; d=json.load(sys.stdin); assert len(d)>=3"
  pass "M3 anymacfs list --json recognized test images without VM boot"
  # Additional M3 assertions (flock negative test, WebUI/Terminal/LLM API) to be wired by M3-Integrator.
else
  log "NOTE: M3 checks (anymacfs list, flock, stale FUSE, WebUI/Terminal/LLM API) skipped (pass --with-m3 to enable)."
fi

log "ALL E2E CHECKS PASSED ($PASS_COUNT assertions passed, $FAIL_COUNT failed)"
