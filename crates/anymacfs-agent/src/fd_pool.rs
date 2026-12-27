use std::alloc::{alloc, dealloc, Layout};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::os::unix::io::RawFd;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use anymacfs_proto::fs::DirEntryPlus;
use anymacfs_proto::STATELESS_EOF_DH_FLAG;

pub const BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB
pub const BUFFER_ALIGN: usize = 4096; // 4 KiB page alignment
/// Minimum single read/write payload size counted as bulk streaming I/O (64 KiB).
pub const BULK_IO_MIN_OP_BYTES: usize = 64 * 1024;
/// Cumulative bulk read bytes on a pure-read handle before enabling macOS `F_NOCACHE` (16 MiB).
pub const STREAMING_NOCACHE_THRESHOLD: u64 = 16 * 1024 * 1024;
/// Cumulative bulk read bytes before toggling `F_NOCACHE=1` right before `close(fd)` (4 MiB).
pub const RELEASE_READ_NOCACHE_THRESHOLD: u64 = 4 * 1024 * 1024;
/// Cumulative write bytes before toggling `F_NOCACHE=1` right before `close(fd)` (16 MiB).
pub const RELEASE_NOCACHE_THRESHOLD: u64 = 16 * 1024 * 1024;
/// Default sliding write-behind flush window in MiB (`0` disables inline flush during `OP_WRITE`).
pub const DEFAULT_WRITE_FLUSH_MIB: u64 = 0;
/// Darwin `fcntl` command for barrier fsync (flushes dirty buffers with ordering barrier).
#[cfg(target_os = "macos")]
pub const DARWIN_F_BARRIERFSYNC: libc::c_int = 85;
/// Per-step wait budget for out-of-order pipelined sequential writes on one handle.
const WRITE_REORDER_STEP_WAIT: Duration = Duration::from_micros(350);
/// Maximum total wait budget across chained sequential writes on one handle.
const WRITE_REORDER_MAX_WAIT: Duration = Duration::from_micros(1200);
/// Maximum forward offset window (8 MiB) treated as part of the active sequential stream.
const WRITE_REORDER_WINDOW_BYTES: u64 = 8 * 1024 * 1024;
pub const SHARD_COUNT: usize = 64;
pub const LRU_SLOTS_PER_SHARD: usize = 16; // 64 * 16 = 1024 total slots
pub const DIR_CACHE_SHARD_COUNT: usize = 32;
pub const DIR_CACHE_SLOTS_PER_SHARD: usize = 8; // 32 * 8 = 256 total slots
/// High-bit tag applied to directory handles (`dh`) so file handles (`fh`) and
/// directory handles (`dh`) remain strictly disjoint at the protocol layer.
pub const DIR_HANDLE_FLAG: u64 = 0x8000_0000_0000_0000;

/// Converts a platform-native positive `errno` into the Linux x86_64 `errno` expected by the wire protocol.
#[cfg(target_os = "macos")]
#[inline]
pub const fn os_errno_to_linux(raw: i32) -> i32 {
    anymacfs_proto::fs::darwin_to_linux_errno(raw)
}

#[cfg(not(target_os = "macos"))]
#[inline]
pub const fn os_errno_to_linux(raw: i32) -> i32 {
    raw
}

#[inline]
pub fn last_os_errno_linux() -> i32 {
    let raw = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    os_errno_to_linux(raw)
}

#[inline]
fn shard_index_u64(key: u64) -> usize {
    // Fibonacci / splitmix hash step for uniform shard distribution
    let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((h >> 32) ^ h) as usize & (SHARD_COUNT - 1)
}

#[inline]
fn shard_index_path_mask(vol_id: u32, rel_path: &str, mask: usize) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (vol_id as u64);
    for &b in rel_path.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h as usize) & mask
}

#[inline]
fn shard_index_path(vol_id: u32, rel_path: &str) -> usize {
    shard_index_path_mask(vol_id, rel_path, SHARD_COUNT - 1)
}

#[inline]
pub fn guest_nocache_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("ANYMACFS_GUEST_NOCACHE")
            .map(|v| v.trim() != "0")
            .unwrap_or(true)
    })
}

#[inline]
pub fn guest_write_nocache_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("ANYMACFS_GUEST_WRITE_NOCACHE")
            .map(|v| v.trim() == "1")
            .unwrap_or(false)
    })
}

#[inline]
pub fn guest_write_flush_bytes() -> u64 {
    static BYTES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        let mib = std::env::var("ANYMACFS_GUEST_WRITE_FLUSH_MIB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_WRITE_FLUSH_MIB);
        mib.saturating_mul(1024 * 1024)
    })
}

#[inline]
pub fn guest_fullfsync_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("ANYMACFS_FULLFSYNC")
            .map(|v| v.trim() == "1")
            .unwrap_or(false)
    })
}

/// Durability tier for file synchronization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// Data-only sync (`fdatasync` on Linux, `fsync` on macOS).
    DataSync,
    /// Standard `fsync(2)` without macOS `F_BARRIERFSYNC` / `F_FULLFSYNC` vnode-lock stalls.
    Standard,
    /// Barrier fsync (`F_BARRIERFSYNC` with fallback to `F_FULLFSYNC` -> `fsync` on macOS).
    Barrier,
    /// Full drive-cache flush (`F_FULLFSYNC` with fallback to `fsync` on macOS).
    Full,
}

/// Flushes dirty file data on a raw file descriptor according to [`SyncMode`].
pub fn sync_raw_fd_mode(fd: RawFd, mode: SyncMode) -> Result<(), i32> {
    loop {
        #[cfg(target_os = "macos")]
        let rc = unsafe {
            match mode {
                SyncMode::Full => {
                    let r = libc::fcntl(fd, libc::F_FULLFSYNC);
                    if r != 0 {
                        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if err == libc::ENOTSUP || err == libc::EINVAL {
                            libc::fsync(fd)
                        } else {
                            r
                        }
                    } else {
                        0
                    }
                }
                SyncMode::Barrier => {
                    let r = libc::fcntl(fd, DARWIN_F_BARRIERFSYNC);
                    if r != 0 {
                        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if err == libc::ENOTSUP || err == libc::EINVAL {
                            let r2 = libc::fcntl(fd, libc::F_FULLFSYNC);
                            if r2 != 0 {
                                let err2 = std::io::Error::last_os_error()
                                    .raw_os_error()
                                    .unwrap_or(0);
                                if err2 == libc::ENOTSUP || err2 == libc::EINVAL {
                                    libc::fsync(fd)
                                } else {
                                    r2
                                }
                            } else {
                                0
                            }
                        } else {
                            r
                        }
                    } else {
                        0
                    }
                }
                SyncMode::Standard | SyncMode::DataSync => libc::fsync(fd),
            }
        };

        #[cfg(not(target_os = "macos"))]
        let rc = unsafe {
            match mode {
                SyncMode::Full | SyncMode::Barrier | SyncMode::Standard => libc::fsync(fd),
                SyncMode::DataSync => libc::fdatasync(fd),
            }
        };

        if rc == 0 {
            return Ok(());
        }
        let raw = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if raw == libc::EINTR {
            continue;
        }
        return Err(os_errno_to_linux(raw));
    }
}

/// Lightweight per-handle offset-ordering gate for concurrent pipelined bulk writes.
///
/// When the host pipelines `QD=3` sequential 1 MiB writes over `vsock`, worker threads may
/// dequeue offset `N+1` slightly ahead of offset `N`. Waiting up to 2 ms for `expected_write_off`
/// to advance avoids out-of-order APFS vnode write-lock contention while keeping random writes
/// and small writes completely unblocked.
pub struct WriteOrderGate {
    expected_write_off: Mutex<Option<u64>>,
    cv: Condvar,
}

impl WriteOrderGate {
    pub fn new() -> Self {
        Self {
            expected_write_off: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    #[inline]
    fn advance_expected(expected: &mut Option<u64>, offset: u64, len: usize) -> bool {
        let next = offset.saturating_add(len as u64);
        let should_update = match *expected {
            None => true,
            Some(exp) => {
                exp == offset
                    || next > exp
                    || exp.saturating_sub(offset) > WRITE_REORDER_WINDOW_BYTES
            }
        };
        if should_update {
            *expected = Some(next);
        }
        should_update
    }

    /// Waits briefly if `offset` lies just ahead of the currently expected sequential write offset.
    #[allow(dead_code)]
    pub fn begin(&self, offset: u64) {
        self.begin_with_len(offset, 0);
    }

    /// Waits briefly if `offset` lies just ahead of the currently expected sequential write
    /// offset, then immediately advances `expected_write_off` to `offset + len` and wakes
    /// waiting writers before entering `pwrite_loop` so sequential multi-lane writes overlap.
    pub fn begin_with_len(&self, offset: u64, len: usize) {
        let mut expected = self
            .expected_write_off
            .lock()
            .expect("write order gate lock poisoned");
        match *expected {
            None => {
                *expected = Some(offset.saturating_add(len as u64));
                drop(expected);
                self.cv.notify_all();
                return;
            }
            Some(exp) if offset <= exp || offset - exp > WRITE_REORDER_WINDOW_BYTES => {
                if Self::advance_expected(&mut expected, offset, len) {
                    drop(expected);
                    self.cv.notify_all();
                }
                return;
            }
            Some(_) => {}
        }

        let overall_deadline = Instant::now() + WRITE_REORDER_MAX_WAIT;
        let mut step_deadline = Instant::now() + WRITE_REORDER_STEP_WAIT;
        let mut last_exp = *expected;

        loop {
            let Some(exp) = *expected else {
                *expected = Some(offset.saturating_add(len as u64));
                drop(expected);
                self.cv.notify_all();
                return;
            };
            if offset <= exp || offset - exp > WRITE_REORDER_WINDOW_BYTES {
                if Self::advance_expected(&mut expected, offset, len) {
                    drop(expected);
                    self.cv.notify_all();
                }
                return;
            }
            if last_exp != Some(exp) {
                last_exp = Some(exp);
                step_deadline = (Instant::now() + WRITE_REORDER_STEP_WAIT).min(overall_deadline);
            }
            let now = Instant::now();
            let target_deadline = step_deadline.min(overall_deadline);
            if now >= target_deadline {
                if Self::advance_expected(&mut expected, offset, len) {
                    drop(expected);
                    self.cv.notify_all();
                }
                return;
            }
            let remaining = target_deadline.saturating_duration_since(now);
            let (guard, timeout) = self
                .cv
                .wait_timeout(expected, remaining)
                .expect("write order gate lock poisoned");
            expected = guard;
            if timeout.timed_out() && *expected == last_exp {
                if Self::advance_expected(&mut expected, offset, len) {
                    drop(expected);
                    self.cv.notify_all();
                }
                return;
            }
        }
    }

    /// Advances `expected_write_off` after `pwrite_loop` completes and wakes waiting writers.
    pub fn finish(&self, offset: u64, written: usize) {
        let mut expected = self
            .expected_write_off
            .lock()
            .expect("write order gate lock poisoned");
        let updated = Self::advance_expected(&mut expected, offset, written);
        drop(expected);
        if updated {
            self.cv.notify_all();
        }
    }

    /// Releases any waiting writers if a bulk write fails before completing.
    pub fn abort(&self, offset: u64) {
        let mut expected = self
            .expected_write_off
            .lock()
            .expect("write order gate lock poisoned");
        if *expected == Some(offset) {
            *expected = None;
        }
        drop(expected);
        self.cv.notify_all();
    }
}

impl Default for WriteOrderGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Pinned active open file descriptor. Never evicted by LRU while open, preserving
/// unlinked-while-open POSIX semantics until `OP_RELEASE` or `OP_UNMOUNT_ALL`.
pub struct OpenFile {
    #[allow(dead_code)]
    pub fh: u64,
    pub vol_id: u32,
    pub fd: RawFd,
    pub dirty: AtomicBool,
    pub writable: bool,
    pub read_only: bool,
    pub bulk_read_bytes: AtomicU64,
    pub unflushed_write_bytes: AtomicU64,
    pub total_write_bytes: AtomicU64,
    pub has_written: AtomicBool,
    pub nocache_set: AtomicBool,
    pub rdahead_set: AtomicBool,
    pub write_gate: WriteOrderGate,
}

impl OpenFile {
    pub fn new(fh: u64, vol_id: u32, fd: RawFd, writable: bool, read_only: bool) -> Self {
        Self {
            fh,
            vol_id,
            fd,
            dirty: AtomicBool::new(false),
            writable,
            read_only,
            bulk_read_bytes: AtomicU64::new(0),
            unflushed_write_bytes: AtomicU64::new(0),
            total_write_bytes: AtomicU64::new(0),
            has_written: AtomicBool::new(false),
            nocache_set: AtomicBool::new(false),
            rdahead_set: AtomicBool::new(false),
            write_gate: WriteOrderGate::new(),
        }
    }

    #[inline]
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// Tracks cumulative `>= 64 KiB` read bytes on a pure-read handle, enables macOS `F_RDAHEAD`
    /// on the first bulk read, and activates `F_NOCACHE` once streaming reads reach 16 MiB
    /// (unless `ANYMACFS_GUEST_NOCACHE=0` or the handle has been written to).
    #[inline]
    pub fn record_bulk_read(&self, bytes: usize) {
        if bytes < BULK_IO_MIN_OP_BYTES {
            return;
        }
        if self.has_written.load(Ordering::Acquire) {
            return;
        }
        if !self.rdahead_set.load(Ordering::Relaxed)
            && !self.rdahead_set.swap(true, Ordering::AcqRel)
        {
            #[cfg(target_os = "macos")]
            unsafe {
                let _ = libc::fcntl(self.fd, libc::F_RDAHEAD, 1);
            }
        }
        if self.nocache_set.load(Ordering::Relaxed) {
            return;
        }
        let prev = self
            .bulk_read_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
        let total = prev.saturating_add(bytes as u64);
        if total >= STREAMING_NOCACHE_THRESHOLD
            && !self.has_written.load(Ordering::Acquire)
            && guest_nocache_enabled()
            && !self.nocache_set.swap(true, Ordering::AcqRel)
        {
            #[cfg(target_os = "macos")]
            unsafe {
                let _ = libc::fcntl(self.fd, libc::F_NOCACHE, 1);
            }
        }
    }

    /// Marks the handle as written and clears any prior read-triggered `F_NOCACHE` before bulk
    /// writes so XNU `cluster_write` async write-behind remains active.
    #[inline]
    pub fn prepare_write(&self, is_bulk: bool) {
        self.prepare_write_with(is_bulk, guest_write_nocache_enabled());
    }

    #[inline]
    pub fn prepare_write_with(&self, is_bulk: bool, write_nocache: bool) {
        self.has_written.store(true, Ordering::Release);
        if is_bulk && !write_nocache && self.nocache_set.swap(false, Ordering::AcqRel) {
            #[cfg(target_os = "macos")]
            unsafe {
                let _ = libc::fcntl(self.fd, libc::F_NOCACHE, 0);
            }
        }
    }

    /// Records completed write bytes and, only when `ANYMACFS_GUEST_WRITE_FLUSH_MIB > 0` is
    /// explicitly configured (default `0`, disabled), triggers a standard `fsync(2)` once per
    /// window without issuing `F_BARRIERFSYNC` inline on the `OP_WRITE` hot path.
    #[inline]
    pub fn record_write(&self, bytes: usize, is_bulk: bool) {
        let _ = self.record_write_with(
            bytes,
            is_bulk,
            guest_write_nocache_enabled(),
            guest_write_flush_bytes(),
        );
    }

    pub fn record_write_with(
        &self,
        bytes: usize,
        is_bulk: bool,
        write_nocache: bool,
        flush_threshold_bytes: u64,
    ) -> bool {
        if bytes == 0 {
            return false;
        }
        let total = self
            .total_write_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed)
            .saturating_add(bytes as u64);

        if !is_bulk {
            return false;
        }

        if write_nocache {
            if total >= STREAMING_NOCACHE_THRESHOLD
                && guest_nocache_enabled()
                && !self.nocache_set.swap(true, Ordering::AcqRel)
            {
                #[cfg(target_os = "macos")]
                unsafe {
                    let _ = libc::fcntl(self.fd, libc::F_NOCACHE, 1);
                }
            }
            return false;
        }

        if flush_threshold_bytes == 0 {
            return false;
        }

        let unflushed = self
            .unflushed_write_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed)
            .saturating_add(bytes as u64);
        if unflushed >= flush_threshold_bytes {
            let mut cur = self.unflushed_write_bytes.load(Ordering::Acquire);
            let mut claimed = false;
            while cur >= flush_threshold_bytes {
                match self.unflushed_write_bytes.compare_exchange_weak(
                    cur,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        claimed = true;
                        break;
                    }
                    Err(actual) => cur = actual,
                }
            }
            if claimed {
                let _ = self.sync_fd_mode(SyncMode::Standard);
                return true;
            }
        }
        false
    }

    /// If the handle accumulated `>= 16 MiB` of writes or `>= 4 MiB` of bulk reads and
    /// `ANYMACFS_GUEST_NOCACHE` is enabled, toggles `F_NOCACHE=1` right before `close(fd)`
    /// without forcing a synchronous `fsync`.
    #[inline]
    pub fn prepare_close_nocache(&self) {
        let should_nocache = self.total_write_bytes.load(Ordering::Relaxed)
            >= RELEASE_NOCACHE_THRESHOLD
            || self.bulk_read_bytes.load(Ordering::Relaxed) >= RELEASE_READ_NOCACHE_THRESHOLD;
        if should_nocache
            && guest_nocache_enabled()
            && !self.nocache_set.swap(true, Ordering::AcqRel)
        {
            #[cfg(target_os = "macos")]
            unsafe {
                let _ = libc::fcntl(self.fd, libc::F_NOCACHE, 1);
            }
        }
    }

    /// Resets streaming cache heuristics after replacing the underlying FD via `dup2`.
    #[inline]
    pub fn reset_streaming_state(&self) {
        self.bulk_read_bytes.store(0, Ordering::Release);
        self.unflushed_write_bytes.store(0, Ordering::Release);
        self.total_write_bytes.store(0, Ordering::Release);
        self.has_written.store(false, Ordering::Release);
        self.nocache_set.store(false, Ordering::Release);
        self.rdahead_set.store(false, Ordering::Release);
    }

    /// Flushes dirty file data according to the requested [`SyncMode`].
    pub fn sync_fd_mode(&self, mode: SyncMode) -> Result<(), i32> {
        sync_raw_fd_mode(self.fd, mode)
    }

    /// Flushes dirty file data (and metadata if `full == true`) to disk.
    /// On macOS with `full == true`, issues `fcntl(F_FULLFSYNC)` with fallback to `fsync`.
    pub fn sync_fd(&self, full: bool) -> Result<(), i32> {
        self.sync_fd_mode(if full {
            SyncMode::Full
        } else {
            SyncMode::DataSync
        })
    }
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

/// Sharded table of pinned active open file handles (`fh -> Arc<OpenFile>`).
pub struct ActiveFdTable {
    next_fh: AtomicU64,
    shards: Vec<RwLock<HashMap<u64, Arc<OpenFile>>>>,
}

impl ActiveFdTable {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(SHARD_COUNT);
        for _ in 0..SHARD_COUNT {
            shards.push(RwLock::new(HashMap::new()));
        }
        Self {
            next_fh: AtomicU64::new(1),
            shards,
        }
    }

    pub fn insert(&self, vol_id: u32, fd: RawFd, writable: bool, read_only: bool) -> u64 {
        let seq = self.next_fh.fetch_add(1, Ordering::Relaxed);
        let fh = seq & !DIR_HANDLE_FLAG;
        let file = Arc::new(OpenFile::new(fh, vol_id, fd, writable, read_only));
        let idx = shard_index_u64(fh);
        let mut guard = self.shards[idx].write().expect("active_fds lock poisoned");
        guard.insert(fh, file);
        fh
    }

    pub fn get(&self, vol_id: u32, fh: u64) -> Result<Arc<OpenFile>, i32> {
        let idx = shard_index_u64(fh);
        let guard = self.shards[idx].read().expect("active_fds lock poisoned");
        match guard.get(&fh) {
            Some(f) if f.vol_id == vol_id => Ok(Arc::clone(f)),
            _ => Err(os_errno_to_linux(libc::EBADF)),
        }
    }

    pub fn remove(&self, vol_id: u32, fh: u64) -> Result<Arc<OpenFile>, i32> {
        let idx = shard_index_u64(fh);
        let mut guard = self.shards[idx].write().expect("active_fds lock poisoned");
        match guard.get(&fh) {
            Some(f) if f.vol_id == vol_id => {}
            _ => return Err(os_errno_to_linux(libc::EBADF)),
        }
        guard
            .remove(&fh)
            .ok_or_else(|| os_errno_to_linux(libc::EBADF))
    }

    pub fn snapshot_all(&self) -> Vec<Arc<OpenFile>> {
        let mut out = Vec::new();
        for shard in &self.shards {
            let guard = shard.read().expect("active_fds lock poisoned");
            out.extend(guard.values().cloned());
        }
        out
    }

    pub fn snapshot_volumes(&self, vol_ids: &[u32]) -> Vec<Arc<OpenFile>> {
        if vol_ids.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for shard in &self.shards {
            let guard = shard.read().expect("active_fds lock poisoned");
            for file in guard.values() {
                if vol_ids.contains(&file.vol_id) {
                    out.push(Arc::clone(file));
                }
            }
        }
        out
    }

    pub fn drain_volumes(&self, vol_ids: &[u32]) -> Vec<Arc<OpenFile>> {
        if vol_ids.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for shard in &self.shards {
            let mut guard = shard.write().expect("active_fds lock poisoned");
            let remove_keys: Vec<u64> = guard
                .iter()
                .filter(|(_, f)| vol_ids.contains(&f.vol_id))
                .map(|(&fh, _)| fh)
                .collect();
            for fh in remove_keys {
                if let Some(f) = guard.remove(&fh) {
                    out.push(f);
                }
            }
        }
        out
    }

    pub fn drain_all(&self) -> Vec<Arc<OpenFile>> {
        let mut out = Vec::new();
        for shard in &self.shards {
            let mut guard = shard.write().expect("active_fds lock poisoned");
            out.extend(guard.drain().map(|(_, v)| v));
        }
        out
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.read().expect("active_fds lock poisoned").len())
            .sum()
    }
}

impl Default for ActiveFdTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Owned cached read-only path file descriptor stored in the bounded LRU pool.
pub struct CachedPathFd {
    pub fd: RawFd,
}

impl CachedPathFd {
    pub fn new(fd: RawFd) -> Self {
        Self { fd }
    }
}

impl Drop for CachedPathFd {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

struct LruSlot {
    vol_id: u32,
    rel_path: String,
    handle: Arc<CachedPathFd>,
    last_used: u64,
}

struct LruShard {
    tick: u64,
    slots: Vec<LruSlot>,
}

impl LruShard {
    fn new() -> Self {
        Self {
            tick: 0,
            slots: Vec::with_capacity(LRU_SLOTS_PER_SHARD),
        }
    }
}

/// Bounded sharded LRU path-FD cache (64 shards * 16 slots = 1024 total slots) for fast
/// `fstat` / `fgetxattr` metadata lookups without re-walking path components.
pub struct ShardedLruPool {
    shards: Vec<Mutex<LruShard>>,
}

impl ShardedLruPool {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(SHARD_COUNT);
        for _ in 0..SHARD_COUNT {
            shards.push(Mutex::new(LruShard::new()));
        }
        Self { shards }
    }

    pub fn get(&self, vol_id: u32, rel_path: &str) -> Option<Arc<CachedPathFd>> {
        let idx = shard_index_path(vol_id, rel_path);
        let mut shard = self.shards[idx].lock().expect("lru_pool lock poisoned");
        shard.tick = shard.tick.wrapping_add(1);
        let now = shard.tick;
        for slot in &mut shard.slots {
            if slot.vol_id == vol_id && slot.rel_path == rel_path {
                slot.last_used = now;
                return Some(Arc::clone(&slot.handle));
            }
        }
        None
    }

    pub fn insert(&self, vol_id: u32, rel_path: String, fd: RawFd) -> Arc<CachedPathFd> {
        let handle = Arc::new(CachedPathFd::new(fd));
        let idx = shard_index_path(vol_id, &rel_path);
        let mut shard = self.shards[idx].lock().expect("lru_pool lock poisoned");
        shard.tick = shard.tick.wrapping_add(1);
        let now = shard.tick;

        if let Some(existing) = shard
            .slots
            .iter_mut()
            .find(|s| s.vol_id == vol_id && s.rel_path == rel_path)
        {
            existing.handle = Arc::clone(&handle);
            existing.last_used = now;
            return handle;
        }

        if shard.slots.len() >= LRU_SLOTS_PER_SHARD {
            if let Some((evict_idx, _)) = shard
                .slots
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.last_used)
            {
                shard.slots.swap_remove(evict_idx);
            }
        }

        shard.slots.push(LruSlot {
            vol_id,
            rel_path,
            handle: Arc::clone(&handle),
            last_used: now,
        });
        handle
    }

    pub fn invalidate_path(&self, vol_id: u32, rel_path: &str) {
        let idx = shard_index_path(vol_id, rel_path);
        let mut shard = self.shards[idx].lock().expect("lru_pool lock poisoned");
        shard
            .slots
            .retain(|s| !(s.vol_id == vol_id && s.rel_path == rel_path));
    }

    /// Invalidates `prefix` and any descendant paths (`prefix/...`) across all shards.
    pub fn invalidate_prefix(&self, vol_id: u32, prefix: &str) {
        if prefix.is_empty() {
            self.invalidate_vol(vol_id);
            return;
        }
        for shard_lock in &self.shards {
            let mut shard = shard_lock.lock().expect("lru_pool lock poisoned");
            shard.slots.retain(|s| {
                if s.vol_id != vol_id {
                    return true;
                }
                if s.rel_path == prefix {
                    return false;
                }
                if let Some(rest) = s.rel_path.strip_prefix(prefix) {
                    if rest.starts_with('/') {
                        return false;
                    }
                }
                true
            });
        }
    }

    pub fn snapshot_volumes(&self, vol_ids: &[u32]) -> Vec<Arc<CachedPathFd>> {
        if vol_ids.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for shard_lock in &self.shards {
            let shard = shard_lock.lock().expect("lru_pool lock poisoned");
            for slot in &shard.slots {
                if vol_ids.contains(&slot.vol_id) {
                    out.push(Arc::clone(&slot.handle));
                }
            }
        }
        out
    }

    pub fn invalidate_vol(&self, vol_id: u32) {
        for shard_lock in &self.shards {
            let mut shard = shard_lock.lock().expect("lru_pool lock poisoned");
            shard.slots.retain(|s| s.vol_id != vol_id);
        }
    }

    pub fn invalidate_volumes(&self, vol_ids: &[u32]) {
        if vol_ids.is_empty() {
            return;
        }
        for shard_lock in &self.shards {
            let mut shard = shard_lock.lock().expect("lru_pool lock poisoned");
            shard.slots.retain(|s| !vol_ids.contains(&s.vol_id));
        }
    }

    pub fn clear(&self) {
        for shard_lock in &self.shards {
            let mut shard = shard_lock.lock().expect("lru_pool lock poisoned");
            shard.slots.clear();
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.lock().expect("lru_pool lock poisoned").slots.len())
            .sum()
    }
}

impl Default for ShardedLruPool {
    fn default() -> Self {
        Self::new()
    }
}

/// Bounded sharded LRU parent-directory FD cache (32 shards * 8 slots = 256 total slots)
/// holding `O_RDONLY | O_DIRECTORY | O_CLOEXEC` descriptors for fast `*at()` operations.
pub struct DirFdCache {
    shards: Vec<Mutex<LruShard>>,
}

impl DirFdCache {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(DIR_CACHE_SHARD_COUNT);
        for _ in 0..DIR_CACHE_SHARD_COUNT {
            shards.push(Mutex::new(LruShard {
                tick: 0,
                slots: Vec::with_capacity(DIR_CACHE_SLOTS_PER_SHARD),
            }));
        }
        Self { shards }
    }

    #[inline]
    fn shard_idx(vol_id: u32, parent_rel_path: &str) -> usize {
        shard_index_path_mask(vol_id, parent_rel_path, DIR_CACHE_SHARD_COUNT - 1)
    }

    pub fn get(&self, vol_id: u32, parent_rel_path: &str) -> Option<Arc<CachedPathFd>> {
        let idx = Self::shard_idx(vol_id, parent_rel_path);
        let mut shard = self.shards[idx].lock().expect("dir_fd_cache lock poisoned");
        shard.tick = shard.tick.wrapping_add(1);
        let now = shard.tick;
        for slot in &mut shard.slots {
            if slot.vol_id == vol_id && slot.rel_path == parent_rel_path {
                slot.last_used = now;
                return Some(Arc::clone(&slot.handle));
            }
        }
        None
    }

    pub fn insert(&self, vol_id: u32, parent_rel_path: String, fd: RawFd) -> Arc<CachedPathFd> {
        let handle = Arc::new(CachedPathFd::new(fd));
        let idx = Self::shard_idx(vol_id, &parent_rel_path);
        let mut shard = self.shards[idx].lock().expect("dir_fd_cache lock poisoned");
        shard.tick = shard.tick.wrapping_add(1);
        let now = shard.tick;

        if let Some(existing) = shard
            .slots
            .iter_mut()
            .find(|s| s.vol_id == vol_id && s.rel_path == parent_rel_path)
        {
            existing.handle = Arc::clone(&handle);
            existing.last_used = now;
            return handle;
        }

        if shard.slots.len() >= DIR_CACHE_SLOTS_PER_SHARD {
            if let Some((evict_idx, _)) = shard
                .slots
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.last_used)
            {
                shard.slots.swap_remove(evict_idx);
            }
        }

        shard.slots.push(LruSlot {
            vol_id,
            rel_path: parent_rel_path,
            handle: Arc::clone(&handle),
            last_used: now,
        });
        handle
    }

    pub fn invalidate_path(&self, vol_id: u32, rel_path: &str) {
        let idx = Self::shard_idx(vol_id, rel_path);
        let mut shard = self.shards[idx].lock().expect("dir_fd_cache lock poisoned");
        shard
            .slots
            .retain(|s| !(s.vol_id == vol_id && s.rel_path == rel_path));
    }

    /// Invalidates `prefix` and any descendant paths (`prefix/...`) across all shards.
    pub fn invalidate_prefix(&self, vol_id: u32, prefix: &str) {
        if prefix.is_empty() {
            self.invalidate_vol(vol_id);
            return;
        }
        for shard_lock in &self.shards {
            let mut shard = shard_lock.lock().expect("dir_fd_cache lock poisoned");
            shard.slots.retain(|s| {
                if s.vol_id != vol_id {
                    return true;
                }
                if s.rel_path == prefix {
                    return false;
                }
                if let Some(rest) = s.rel_path.strip_prefix(prefix) {
                    if rest.starts_with('/') {
                        return false;
                    }
                }
                true
            });
        }
    }

    pub fn invalidate_vol(&self, vol_id: u32) {
        for shard_lock in &self.shards {
            let mut shard = shard_lock.lock().expect("dir_fd_cache lock poisoned");
            shard.slots.retain(|s| s.vol_id != vol_id);
        }
    }

    pub fn invalidate_volumes(&self, vol_ids: &[u32]) {
        if vol_ids.is_empty() {
            return;
        }
        for shard_lock in &self.shards {
            let mut shard = shard_lock.lock().expect("dir_fd_cache lock poisoned");
            shard.slots.retain(|s| !vol_ids.contains(&s.vol_id));
        }
    }

    pub fn clear(&self) {
        for shard_lock in &self.shards {
            let mut shard = shard_lock.lock().expect("dir_fd_cache lock poisoned");
            shard.slots.clear();
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.lock().expect("dir_fd_cache lock poisoned").slots.len())
            .sum()
    }
}

impl Default for DirFdCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Immutable directory snapshot created at `OP_OPENDIR` for deterministic `OP_READDIRPLUS` pagination.
pub struct DirSnapshot {
    pub vol_id: u32,
    pub entries: Vec<DirEntryPlus>,
}

/// Sharded table of active directory snapshot handles (`dh -> Arc<DirSnapshot>`).
pub struct OpenDirTable {
    next_dh: AtomicU64,
    shards: Vec<RwLock<HashMap<u64, Arc<DirSnapshot>>>>,
}

impl OpenDirTable {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(SHARD_COUNT);
        for _ in 0..SHARD_COUNT {
            shards.push(RwLock::new(HashMap::new()));
        }
        Self {
            next_dh: AtomicU64::new(1),
            shards,
        }
    }

    pub fn insert(&self, vol_id: u32, entries: Vec<DirEntryPlus>) -> u64 {
        let seq = self.next_dh.fetch_add(1, Ordering::Relaxed);
        let dh = DIR_HANDLE_FLAG | (seq & !(DIR_HANDLE_FLAG | STATELESS_EOF_DH_FLAG));
        let snap = Arc::new(DirSnapshot { vol_id, entries });
        let idx = shard_index_u64(dh);
        let mut guard = self.shards[idx].write().expect("open_dirs lock poisoned");
        guard.insert(dh, snap);
        dh
    }

    /// Allocates a stateless directory handle for `eof == true` `OP_OPENDIR` responses
    /// without inserting anything into the open-directory table.
    pub fn alloc_stateless_dh(&self) -> u64 {
        let seq = self.next_dh.fetch_add(1, Ordering::Relaxed);
        DIR_HANDLE_FLAG
            | STATELESS_EOF_DH_FLAG
            | (seq & !(DIR_HANDLE_FLAG | STATELESS_EOF_DH_FLAG))
    }

    pub fn get(&self, vol_id: u32, dh: u64) -> Result<Arc<DirSnapshot>, i32> {
        let idx = shard_index_u64(dh);
        let guard = self.shards[idx].read().expect("open_dirs lock poisoned");
        match guard.get(&dh) {
            Some(d) if d.vol_id == vol_id => Ok(Arc::clone(d)),
            _ => Err(os_errno_to_linux(libc::EBADF)),
        }
    }

    pub fn remove(&self, vol_id: u32, dh: u64) -> Result<Arc<DirSnapshot>, i32> {
        let idx = shard_index_u64(dh);
        let mut guard = self.shards[idx].write().expect("open_dirs lock poisoned");
        match guard.get(&dh) {
            Some(d) if d.vol_id == vol_id => {}
            _ => return Err(os_errno_to_linux(libc::EBADF)),
        }
        guard
            .remove(&dh)
            .ok_or_else(|| os_errno_to_linux(libc::EBADF))
    }

    pub fn invalidate_volumes(&self, vol_ids: &[u32]) {
        if vol_ids.is_empty() {
            return;
        }
        for shard in &self.shards {
            let mut guard = shard.write().expect("open_dirs lock poisoned");
            guard.retain(|_, snap| !vol_ids.contains(&snap.vol_id));
        }
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            let mut guard = shard.write().expect("open_dirs lock poisoned");
            guard.clear();
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.read().expect("open_dirs lock poisoned").len())
            .sum()
    }
}

impl Default for OpenDirTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Page-aligned 1 MiB buffer backed by uninitialized `std::alloc::alloc` to avoid
/// 1 MiB zero-fill overhead on fresh allocations. Callers only expose byte ranges
/// explicitly populated by I/O syscalls (e.g. `&buf[..n]` from `pread_loop`).
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    layout: Layout,
}

unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub fn new() -> Self {
        let layout = Layout::from_size_align(BUFFER_SIZE, BUFFER_ALIGN)
            .expect("invalid aligned buffer layout");
        let raw = unsafe { alloc(layout) };
        let ptr = NonNull::new(raw).expect("failed to allocate 1 MiB aligned buffer");
        Self { ptr, layout }
    }
}

impl Deref for AlignedBuf {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), BUFFER_SIZE) }
    }
}

impl DerefMut for AlignedBuf {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), BUFFER_SIZE) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe {
            dealloc(self.ptr.as_ptr(), self.layout);
        }
    }
}

/// Pre-allocated pool of 1 MiB page-aligned buffers to eliminate hot-path heap allocations.
pub struct BufferPool {
    stack: Mutex<Vec<AlignedBuf>>,
    max_cached: usize,
}

impl BufferPool {
    pub fn new(initial: usize, max_cached: usize) -> Arc<Self> {
        let mut stack = Vec::with_capacity(max_cached.max(initial));
        for _ in 0..initial {
            stack.push(AlignedBuf::new());
        }
        Arc::new(Self {
            stack: Mutex::new(stack),
            max_cached,
        })
    }

    pub fn acquire(self: &Arc<Self>) -> PooledBuf {
        let buf = {
            let mut guard = self.stack.lock().expect("buffer pool lock poisoned");
            guard.pop()
        }
        .unwrap_or_else(AlignedBuf::new);

        PooledBuf {
            buf: Some(buf),
            pool: Arc::clone(self),
        }
    }

    #[cfg(test)]
    pub fn cached_count(&self) -> usize {
        self.stack.lock().expect("buffer pool lock poisoned").len()
    }
}

/// RAII handle returning its `AlignedBuf` to `BufferPool` when dropped.
pub struct PooledBuf {
    buf: Option<AlignedBuf>,
    pool: Arc<BufferPool>,
}

impl Deref for PooledBuf {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.buf.as_ref().expect("buffer already returned")
    }
}

impl DerefMut for PooledBuf {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        self.buf.as_mut().expect("buffer already returned")
    }
}

impl Drop for PooledBuf {
    fn drop(&mut self) {
        if let Some(buf) = self.buf.take() {
            let mut guard = self.pool.stack.lock().expect("buffer pool lock poisoned");
            if guard.len() < self.pool.max_cached {
                guard.push(buf);
            }
        }
    }
}

// ============================================================================
// Warm blocking worker pool + reusable request buffers (pipelined data plane)
// ============================================================================

type Job = Box<dyn FnOnce() + Send + 'static>;

/// Fixed pool of warm OS threads executing blocking data-plane syscalls (`pread`, `pwrite`,
/// `getattr`, `readdir` ...). Unlike `spawn_blocking` the threads never spin up or retire on the
/// hot path and one shared FIFO queue feeds every connection.
pub struct WorkerPool {
    queue: Mutex<std::collections::VecDeque<Job>>,
    cv: std::sync::Condvar,
}

impl WorkerPool {
    /// Process-wide pool, started on first use.
    pub fn global() -> &'static WorkerPool {
        static POOL: std::sync::OnceLock<&'static WorkerPool> = std::sync::OnceLock::new();
        POOL.get_or_init(|| {
            let pool: &'static WorkerPool = Box::leak(Box::new(WorkerPool {
                queue: Mutex::new(std::collections::VecDeque::new()),
                cv: std::sync::Condvar::new(),
            }));
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4);
            let n = std::env::var("ANYMACFS_AGENT_WORKERS")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .filter(|n| (1..=512).contains(n))
                .unwrap_or((cpus * 8).clamp(48, 128));
            for i in 0..n {
                let spawned = std::thread::Builder::new()
                    .name(format!("amfs-io-{i}"))
                    .stack_size(512 * 1024)
                    .spawn(move || pool.run());
                if spawned.is_err() {
                    break;
                }
            }
            pool
        })
    }

    fn run(&self) {
        loop {
            let job = {
                let mut q = self.queue.lock().expect("worker queue poisoned");
                loop {
                    if let Some(j) = q.pop_front() {
                        break j;
                    }
                    q = self.cv.wait(q).expect("worker queue poisoned");
                }
            };
            job();
        }
    }

    pub fn submit(&self, job: impl FnOnce() + Send + 'static) {
        self.queue
            .lock()
            .expect("worker queue poisoned")
            .push_back(Box::new(job));
        self.cv.notify_one();
    }
}

const REQ_BUF_CACHE_MAX: usize = 64;
const REQ_BUF_KEEP_CAP: usize = 2 * 1024 * 1024;

fn req_buf_stack() -> &'static Mutex<Vec<Vec<u8>>> {
    static STACK: std::sync::OnceLock<Mutex<Vec<Vec<u8>>>> = std::sync::OnceLock::new();
    STACK.get_or_init(|| Mutex::new(Vec::new()))
}

/// Takes an empty reusable request/response scratch `Vec<u8>` (capacity retained, never re-zeroed).
pub fn take_req_buf() -> Vec<u8> {
    req_buf_stack()
        .lock()
        .expect("req buf pool poisoned")
        .pop()
        .unwrap_or_default()
}

/// Returns a scratch buffer obtained from [`take_req_buf`].
pub fn put_req_buf(mut v: Vec<u8>) {
    if v.capacity() == 0 || v.capacity() > REQ_BUF_KEEP_CAP {
        return;
    }
    v.clear();
    let mut stack = req_buf_stack().lock().expect("req buf pool poisoned");
    if stack.len() < REQ_BUF_CACHE_MAX {
        stack.push(v);
    }
}

/// Combined guest data-plane FD & buffer pool manager.
pub struct FdPool {
    pub active_fds: ActiveFdTable,
    pub lru_pool: ShardedLruPool,
    pub dir_fd_cache: DirFdCache,
    pub open_dirs: OpenDirTable,
    pub buf_pool: Arc<BufferPool>,
}

impl FdPool {
    pub fn new() -> Self {
        Self::with_buffer_pool(16, 128)
    }

    pub fn with_buffer_pool(initial_bufs: usize, max_bufs: usize) -> Self {
        Self {
            active_fds: ActiveFdTable::new(),
            lru_pool: ShardedLruPool::new(),
            dir_fd_cache: DirFdCache::new(),
            open_dirs: OpenDirTable::new(),
            buf_pool: BufferPool::new(initial_bufs, max_bufs),
        }
    }

    /// Flushes all dirty active open FDs via `fsync` / `F_FULLFSYNC` + `libc::sync()`
    /// WITHOUT closing open handles (used by `OP_SYNC_ALL`).
    pub fn sync_all_dirty(&self) -> Result<(), i32> {
        let mut first_err: Option<i32> = None;
        for file in self.active_fds.snapshot_all() {
            if file.dirty.swap(false, Ordering::AcqRel) {
                if let Err(e) = file.sync_fd(true) {
                    file.dirty.store(true, Ordering::Release);
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        unsafe {
            libc::sync();
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Flushes dirty active file handles and cached LRU path FDs belonging to `vol_ids`
    /// plus `libc::sync()`, without closing or touching any other `vol_id`.
    pub fn sync_volume_ids(&self, vol_ids: &[u32]) -> Result<(), i32> {
        let mut first_err: Option<i32> = None;
        for file in self.active_fds.snapshot_volumes(vol_ids) {
            if file.dirty.swap(false, Ordering::AcqRel) {
                if let Err(e) = file.sync_fd(true) {
                    file.dirty.store(true, Ordering::Release);
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        for cached in self.lru_pool.snapshot_volumes(vol_ids) {
            if let Err(e) = sync_raw_fd_mode(cached.fd, SyncMode::Full) {
                let is_benign = e == os_errno_to_linux(libc::EINVAL)
                    || e == os_errno_to_linux(libc::EROFS)
                    || e == os_errno_to_linux(libc::ENOTSUP);
                if !is_benign && first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        unsafe {
            libc::sync();
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Flushes dirty active FDs, closes active FDs, and evicts directory snapshots, LRU path FDs,
    /// and cached dir FDs ONLY for `vol_ids`, leaving all other mounted volumes untouched.
    pub fn close_volume_ids(&self, vol_ids: &[u32]) -> Result<(), i32> {
        if vol_ids.is_empty() {
            return Ok(());
        }
        let mut first_err: Option<i32> = None;
        for file in self.active_fds.drain_volumes(vol_ids) {
            if file.dirty.swap(false, Ordering::AcqRel) {
                if let Err(e) = file.sync_fd(true) {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        self.open_dirs.invalidate_volumes(vol_ids);
        self.lru_pool.invalidate_volumes(vol_ids);
        self.dir_fd_cache.invalidate_volumes(vol_ids);
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Flushes dirty active FDs (`fsync`/`F_FULLFSYNC`), closes ALL active open FDs,
    /// clears directory snapshots & the LRU path-FD cache, and calls `libc::sync()`
    /// (called before `diskutil unmountDisk` in `OP_UNMOUNT_ALL`).
    pub fn drain_and_sync_all(&self) -> Result<(), i32> {
        let mut first_err: Option<i32> = None;
        let files = self.active_fds.drain_all();
        for file in files {
            if file.dirty.swap(false, Ordering::AcqRel) {
                if let Err(e) = file.sync_fd(true) {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
            // Dropping `file` closes its RawFd once no concurrent op holds an Arc.
        }
        self.open_dirs.clear();
        self.lru_pool.clear();
        self.dir_fd_cache.clear();
        unsafe {
            libc::sync();
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl Default for FdPool {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anymacfs_proto::fs::{FileKind, StatAttr};
    use std::fs::File;
    use std::os::unix::io::IntoRawFd;

    #[test]
    fn active_fd_pinned_until_release_and_drain() {
        let dir = crate_test_dir("fd_pool_active");
        let path = dir.join("pinned.bin");
        std::fs::write(&path, b"hello").unwrap();
        let raw_fd = File::options().read(true).write(true).open(&path).unwrap().into_raw_fd();

        let pool = FdPool::with_buffer_pool(2, 4);
        let fh = pool.active_fds.insert(1, raw_fd, true, false);
        let handle = pool.active_fds.get(1, fh).unwrap();
        handle.mark_dirty();
        assert!(handle.is_dirty());

        // Wrong vol_id is rejected with EBADF
        assert_eq!(
            pool.active_fds.get(2, fh).err(),
            Some(os_errno_to_linux(libc::EBADF))
        );

        // sync_all_dirty clears dirty flag while keeping handle active
        drop(handle);
        pool.sync_all_dirty().unwrap();
        let handle2 = pool.active_fds.get(1, fh).unwrap();
        assert!(!handle2.is_dirty());
        handle2.mark_dirty();
        drop(handle2);

        // drain_and_sync_all flushes and closes all handles
        pool.drain_and_sync_all().unwrap();
        assert_eq!(pool.active_fds.len(), 0);
        assert_eq!(
            pool.active_fds.get(1, fh).err(),
            Some(os_errno_to_linux(libc::EBADF))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lru_pool_bounds_and_prefix_invalidation() {
        let dir = crate_test_dir("fd_pool_lru");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let f1 = dir.join("sub/a.txt");
        let f2 = dir.join("sub/b.txt");
        let f3 = dir.join("other.txt");
        std::fs::write(&f1, b"1").unwrap();
        std::fs::write(&f2, b"2").unwrap();
        std::fs::write(&f3, b"3").unwrap();

        let lru = ShardedLruPool::new();
        lru.insert(
            1,
            "sub/a.txt".into(),
            File::open(&f1).unwrap().into_raw_fd(),
        );
        lru.insert(
            1,
            "sub/b.txt".into(),
            File::open(&f2).unwrap().into_raw_fd(),
        );
        lru.insert(
            1,
            "other.txt".into(),
            File::open(&f3).unwrap().into_raw_fd(),
        );
        assert_eq!(lru.len(), 3);
        assert!(lru.get(1, "sub/a.txt").is_some());

        lru.invalidate_prefix(1, "sub");
        assert!(lru.get(1, "sub/a.txt").is_none());
        assert!(lru.get(1, "sub/b.txt").is_none());
        assert!(lru.get(1, "other.txt").is_some());

        // Verify per-shard cap: inserting 2000 distinct paths bounds total slots <= 1024
        for i in 0..2000 {
            let fd = File::open(&f3).unwrap().into_raw_fd();
            lru.insert(1, format!("key_{i}"), fd);
        }
        assert!(lru.len() <= SHARD_COUNT * LRU_SLOTS_PER_SHARD);
        lru.clear();
        assert_eq!(lru.len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn buffer_pool_alignment_and_reuse() {
        let pool = BufferPool::new(2, 4);
        assert_eq!(pool.cached_count(), 2);

        let mut b1 = pool.acquire();
        assert_eq!(b1.len(), BUFFER_SIZE);
        assert_eq!((b1.as_ptr() as usize) % BUFFER_ALIGN, 0);
        b1[0] = 0xAA;
        b1[BUFFER_SIZE - 1] = 0x55;
        let ptr1 = b1.as_ptr();
        drop(b1);

        assert_eq!(pool.cached_count(), 2);
        let b2 = pool.acquire();
        assert_eq!(b2.as_ptr(), ptr1);
        drop(b2);

        // Acquiring more than initial prealloc works seamlessly and caps at max_cached=4
        let g1 = pool.acquire();
        let g2 = pool.acquire();
        let g3 = pool.acquire();
        let g4 = pool.acquire();
        let g5 = pool.acquire();
        drop((g1, g2, g3, g4, g5));
        assert_eq!(pool.cached_count(), 4);
    }

    #[test]
    fn open_dir_table_lifecycle() {
        let table = OpenDirTable::new();
        let dh = table.insert(
            1,
            vec![DirEntryPlus {
                ino: 42,
                off: 1,
                kind: FileKind::Regular,
                name: "x".into(),
                attr: StatAttr::default(),
            }],
        );
        assert_eq!(table.len(), 1);
        assert_eq!(table.get(1, dh).unwrap().entries.len(), 1);
        assert_eq!(
            table.get(2, dh).err(),
            Some(os_errno_to_linux(libc::EBADF))
        );
        assert_ne!(dh & DIR_HANDLE_FLAG, 0);
        table.remove(1, dh).unwrap();
        assert_eq!(table.len(), 0);
    }

    #[test]
    fn file_and_dir_handles_are_disjoint() {
        let dir = crate_test_dir("fd_pool_disjoint");
        let path = dir.join("f.bin");
        std::fs::write(&path, b"x").unwrap();

        let pool = FdPool::with_buffer_pool(1, 2);
        let mut fhs = Vec::new();
        let mut dhs = Vec::new();
        for _ in 0..8 {
            let raw_fd = File::open(&path).unwrap().into_raw_fd();
            let fh = pool.active_fds.insert(1, raw_fd, false, true);
            let dh = pool.open_dirs.insert(1, Vec::new());
            assert_eq!(fh & DIR_HANDLE_FLAG, 0, "file handle must not set DIR_HANDLE_FLAG");
            assert_ne!(dh & DIR_HANDLE_FLAG, 0, "dir handle must set DIR_HANDLE_FLAG");
            assert_ne!(fh, dh);
            fhs.push(fh);
            dhs.push(dh);
        }
        for fh in fhs {
            pool.active_fds.remove(1, fh).unwrap();
        }
        for dh in dhs {
            pool.open_dirs.remove(1, dh).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_order_gate_orders_pipelined_sequential_writes() {
        let gate = Arc::new(WriteOrderGate::new());
        let order = Arc::new(Mutex::new(Vec::<u64>::new()));

        // Start write at offset 0 so expected_write_off = Some(0).
        gate.begin(0);

        let g1 = Arc::clone(&gate);
        let o1 = Arc::clone(&order);
        let t1 = std::thread::spawn(move || {
            g1.begin(1024 * 1024);
            o1.lock().unwrap().push(1024 * 1024);
            g1.finish(1024 * 1024, 1024 * 1024);
        });

        // Give t1 a brief moment to park on the condvar, then finish offset 0.
        std::thread::sleep(Duration::from_micros(100));
        order.lock().unwrap().push(0);
        gate.finish(0, 1024 * 1024);

        t1.join().unwrap();
        assert_eq!(*order.lock().unwrap(), vec![0, 1024 * 1024]);
    }

    #[test]
    fn write_order_gate_begin_with_len_allows_concurrent_pwrite_handoff() {
        let gate = Arc::new(WriteOrderGate::new());
        let entered = Arc::new(Mutex::new(Vec::<u64>::new()));

        // Chunk 0 claims its turn and advances expected_write_off to 1 MiB BEFORE pwrite finishes.
        gate.begin_with_len(0, 1024 * 1024);
        entered.lock().unwrap().push(0);

        // Chunks 2 and 1 arrive while chunk 0 has NOT called finish() yet.
        let g2 = Arc::clone(&gate);
        let e2 = Arc::clone(&entered);
        let t2 = std::thread::spawn(move || {
            g2.begin_with_len(2 * 1024 * 1024, 1024 * 1024);
            e2.lock().unwrap().push(2 * 1024 * 1024);
        });

        std::thread::sleep(Duration::from_micros(80));

        // Chunk 1 matches expected_write_off = 1 MiB immediately without waiting for chunk 0's
        // finish(), advances expected_write_off to 2 MiB, and wakes chunk 2 immediately.
        let started = Instant::now();
        gate.begin_with_len(1024 * 1024, 1024 * 1024);
        entered.lock().unwrap().push(1024 * 1024);
        t2.join().unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            *entered.lock().unwrap(),
            vec![0, 1024 * 1024, 2 * 1024 * 1024],
            "chunks must hand off in sequential order before chunk 0 finishes"
        );
        assert!(
            elapsed < Duration::from_millis(50),
            "concurrent handoff must not stall on reorder timeout (took {:?})",
            elapsed
        );

        gate.finish(0, 1024 * 1024);
        gate.finish(1024 * 1024, 1024 * 1024);
        gate.finish(2 * 1024 * 1024, 1024 * 1024);
    }

    #[test]
    fn open_file_split_read_write_nocache_and_sliding_flush() {
        let dir = crate_test_dir("fd_pool_nocache");
        let path = dir.join("stream.bin");
        std::fs::write(&path, b"x").unwrap();
        let raw_fd = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap()
            .into_raw_fd();
        let file = OpenFile::new(1, 1, raw_fd, true, false);

        // Small ops (< 64 KiB) never contribute to bulk read counter or F_RDAHEAD
        for _ in 0..100 {
            file.record_bulk_read(4096);
        }
        assert_eq!(file.bulk_read_bytes.load(Ordering::Relaxed), 0);
        assert!(!file.rdahead_set.load(Ordering::Relaxed));
        assert!(!file.nocache_set.load(Ordering::Relaxed));

        // 15 MiB (< 16 MiB) activates F_RDAHEAD on first bulk read while keeping handle cached
        for _ in 0..15 {
            file.record_bulk_read(1024 * 1024);
        }
        assert_eq!(file.bulk_read_bytes.load(Ordering::Relaxed), 15 * 1024 * 1024);
        assert!(file.rdahead_set.load(Ordering::Relaxed));
        assert!(!file.nocache_set.load(Ordering::Relaxed));

        // Reaching 16 MiB on pure-read handle sets nocache_set once
        file.record_bulk_read(1024 * 1024);
        assert!(file.nocache_set.load(Ordering::Relaxed));

        // Bulk write on O_RDWR handle marks has_written and clears read-triggered nocache_set
        file.prepare_write_with(true, false);
        assert!(file.has_written.load(Ordering::Acquire));
        assert!(!file.nocache_set.load(Ordering::Relaxed));

        // Subsequent bulk reads must NOT re-enable nocache_set once written
        file.record_bulk_read(16 * 1024 * 1024);
        assert!(!file.nocache_set.load(Ordering::Relaxed));

        // Sliding write-behind flush triggers once per threshold window and resets unflushed counter
        let flush_win = 2 * 1024 * 1024;
        assert!(!file.record_write_with(1024 * 1024, true, false, flush_win));
        assert_eq!(file.unflushed_write_bytes.load(Ordering::Relaxed), 1024 * 1024);
        assert!(!file.nocache_set.load(Ordering::Relaxed));

        assert!(file.record_write_with(1024 * 1024, true, false, flush_win));
        assert_eq!(file.unflushed_write_bytes.load(Ordering::Relaxed), 0);
        assert!(!file.nocache_set.load(Ordering::Relaxed));

        // Accumulating >= 16 MiB total writes enables nocache_set on prepare_close_nocache
        assert!(!file.record_write_with(14 * 1024 * 1024, true, false, 0));
        assert_eq!(file.total_write_bytes.load(Ordering::Relaxed), 16 * 1024 * 1024);
        assert!(!file.nocache_set.load(Ordering::Relaxed));
        file.prepare_close_nocache();
        assert!(file.nocache_set.load(Ordering::Relaxed));

        file.reset_streaming_state();
        assert_eq!(file.bulk_read_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(file.unflushed_write_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(file.total_write_bytes.load(Ordering::Relaxed), 0);
        assert!(!file.has_written.load(Ordering::Relaxed));
        assert!(!file.nocache_set.load(Ordering::Relaxed));
        assert!(!file.rdahead_set.load(Ordering::Relaxed));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_file_read_rdahead_and_4mib_close_nocache() {
        let dir = crate_test_dir("fd_pool_read_close_nocache");
        let path = dir.join("read4m.bin");
        std::fs::write(&path, b"x").unwrap();

        // Below 4 MiB: rdahead activates, but neither streaming nor close nocache flips.
        let fd_small = File::open(&path).unwrap().into_raw_fd();
        let small = OpenFile::new(1, 1, fd_small, false, true);
        small.record_bulk_read(3 * 1024 * 1024);
        assert!(small.rdahead_set.load(Ordering::Relaxed));
        assert!(!small.nocache_set.load(Ordering::Relaxed));
        small.prepare_close_nocache();
        assert!(!small.nocache_set.load(Ordering::Relaxed));

        // At 4 MiB (< 16 MiB): rdahead activates, streaming stays cached, close flips nocache.
        let fd_mid = File::open(&path).unwrap().into_raw_fd();
        let mid = OpenFile::new(2, 1, fd_mid, false, true);
        for _ in 0..4 {
            mid.record_bulk_read(1024 * 1024);
        }
        assert!(mid.rdahead_set.load(Ordering::Relaxed));
        assert_eq!(mid.bulk_read_bytes.load(Ordering::Relaxed), RELEASE_READ_NOCACHE_THRESHOLD);
        assert!(!mid.nocache_set.load(Ordering::Relaxed));
        mid.prepare_close_nocache();
        assert!(mid.nocache_set.load(Ordering::Relaxed));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dir_fd_cache_bounds_prefix_invalidation_and_drain() {
        let dir = crate_test_dir("fd_pool_dir_cache");
        let sub = dir.join("sub");
        let nested = sub.join("nested");
        let other = dir.join("other");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let open_dir_fd = |p: &std::path::Path| -> RawFd {
            let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
            let fd = unsafe {
                libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
            };
            assert!(fd >= 0);
            fd
        };

        let pool = FdPool::with_buffer_pool(1, 2);
        pool.dir_fd_cache.insert(1, "sub".into(), open_dir_fd(&sub));
        pool.dir_fd_cache
            .insert(1, "sub/nested".into(), open_dir_fd(&nested));
        pool.dir_fd_cache
            .insert(1, "other".into(), open_dir_fd(&other));
        assert_eq!(pool.dir_fd_cache.len(), 3);

        pool.dir_fd_cache.invalidate_prefix(1, "sub");
        assert!(pool.dir_fd_cache.get(1, "sub").is_none());
        assert!(pool.dir_fd_cache.get(1, "sub/nested").is_none());
        assert!(pool.dir_fd_cache.get(1, "other").is_some());

        // Inserting 600 distinct keys stays bounded at <= 32 * 8 = 256 slots
        for i in 0..600 {
            pool.dir_fd_cache
                .insert(1, format!("dir_{i}"), open_dir_fd(&other));
        }
        assert!(pool.dir_fd_cache.len() <= DIR_CACHE_SHARD_COUNT * DIR_CACHE_SLOTS_PER_SHARD);
        assert!(pool.dir_fd_cache.len() > 0);

        // drain_and_sync_all must clear all cached dirfds so unmount never hits EBUSY
        pool.drain_and_sync_all().unwrap();
        assert_eq!(pool.dir_fd_cache.len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_record_write_does_not_flush_inline_and_preserves_close_nocache() {
        assert_eq!(DEFAULT_WRITE_FLUSH_MIB, 0);

        let dir = crate_test_dir("fd_pool_default_write_flush");
        let path = dir.join("bulk.bin");
        std::fs::write(&path, b"x").unwrap();
        let raw_fd = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap()
            .into_raw_fd();
        let file = OpenFile::new(1, 1, raw_fd, true, false);

        // Simulate 256 MiB of 1 MiB bulk writes under default flush threshold (0 MiB = disabled).
        let default_threshold = DEFAULT_WRITE_FLUSH_MIB * 1024 * 1024;
        for _ in 0..256 {
            assert!(!file.record_write_with(1024 * 1024, true, false, default_threshold));
        }
        assert_eq!(file.unflushed_write_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(
            file.total_write_bytes.load(Ordering::Relaxed),
            256 * 1024 * 1024
        );
        assert!(
            !file.nocache_set.load(Ordering::Relaxed),
            "F_NOCACHE must remain OFF during active writes"
        );

        // At close, prepare_close_nocache still activates for >= 16 MiB written handles.
        file.prepare_close_nocache();
        assert!(file.nocache_set.load(Ordering::Relaxed));

        // Explicit SyncMode::Standard succeeds cleanly on an open file descriptor.
        file.sync_fd_mode(SyncMode::Standard).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn volume_scoped_sync_and_close_preserve_other_volumes() {
        let dir = crate_test_dir("fd_pool_vol_scoped");
        let f1 = dir.join("v1.bin");
        let f2 = dir.join("v2.bin");
        let d1 = dir.join("d1");
        let d2 = dir.join("d2");
        std::fs::write(&f1, b"vol1").unwrap();
        std::fs::write(&f2, b"vol2").unwrap();
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();

        let open_rw = |p: &std::path::Path| -> RawFd {
            File::options()
                .read(true)
                .write(true)
                .open(p)
                .unwrap()
                .into_raw_fd()
        };
        let open_dir_fd = |p: &std::path::Path| -> RawFd {
            let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
            let fd = unsafe {
                libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
            };
            assert!(fd >= 0);
            fd
        };

        let pool = FdPool::with_buffer_pool(1, 2);
        let fh1 = pool.active_fds.insert(1, open_rw(&f1), true, false);
        let fh2 = pool.active_fds.insert(2, open_rw(&f2), true, false);
        pool.active_fds.get(1, fh1).unwrap().mark_dirty();
        pool.active_fds.get(2, fh2).unwrap().mark_dirty();

        pool.lru_pool
            .insert(1, "v1.bin".into(), File::open(&f1).unwrap().into_raw_fd());
        pool.lru_pool
            .insert(2, "v2.bin".into(), File::open(&f2).unwrap().into_raw_fd());
        pool.dir_fd_cache.insert(1, "d1".into(), open_dir_fd(&d1));
        pool.dir_fd_cache.insert(2, "d2".into(), open_dir_fd(&d2));
        let dh1 = pool.open_dirs.insert(1, Vec::new());
        let dh2 = pool.open_dirs.insert(2, Vec::new());

        // sync_volume_ids(&[1]) clears dirty on vol 1 only and closes nothing.
        pool.sync_volume_ids(&[1]).unwrap();
        assert!(!pool.active_fds.get(1, fh1).unwrap().is_dirty());
        assert!(pool.active_fds.get(2, fh2).unwrap().is_dirty());
        assert!(pool.lru_pool.get(1, "v1.bin").is_some());
        assert!(pool.lru_pool.get(2, "v2.bin").is_some());

        // close_volume_ids(&[1]) tears down vol 1 only; vol 2 remains completely intact.
        pool.close_volume_ids(&[1]).unwrap();
        assert!(pool.active_fds.get(1, fh1).is_err());
        assert!(pool.active_fds.get(2, fh2).unwrap().is_dirty());
        assert!(pool.lru_pool.get(1, "v1.bin").is_none());
        assert!(pool.lru_pool.get(2, "v2.bin").is_some());
        assert!(pool.dir_fd_cache.get(1, "d1").is_none());
        assert!(pool.dir_fd_cache.get(2, "d2").is_some());
        assert!(pool.open_dirs.get(1, dh1).is_err());
        assert!(pool.open_dirs.get(2, dh2).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_all_dirty_clears_dirty_across_volumes_and_preserves_dirty_on_error() {
        let dir = crate_test_dir("fd_pool_sync_all_dirty");
        let f1 = dir.join("v1_dirty.bin");
        let f2 = dir.join("v2_dirty.bin");
        let f3 = dir.join("v1_clean.bin");
        std::fs::write(&f1, b"dirty1").unwrap();
        std::fs::write(&f2, b"dirty2").unwrap();
        std::fs::write(&f3, b"clean").unwrap();

        let open_rw = |p: &std::path::Path| -> RawFd {
            File::options()
                .read(true)
                .write(true)
                .open(p)
                .unwrap()
                .into_raw_fd()
        };

        let pool = FdPool::with_buffer_pool(1, 2);
        let fh1 = pool.active_fds.insert(1, open_rw(&f1), true, false);
        let fh2 = pool.active_fds.insert(2, open_rw(&f2), true, false);
        let fh3 = pool.active_fds.insert(1, open_rw(&f3), true, false);
        pool.active_fds.get(1, fh1).unwrap().mark_dirty();
        pool.active_fds.get(2, fh2).unwrap().mark_dirty();

        pool.sync_all_dirty().unwrap();
        assert_eq!(pool.active_fds.len(), 3, "sync_all_dirty must keep all handles open");
        assert!(!pool.active_fds.get(1, fh1).unwrap().is_dirty());
        assert!(!pool.active_fds.get(2, fh2).unwrap().is_dirty());
        assert!(!pool.active_fds.get(1, fh3).unwrap().is_dirty());

        // Add a dirty pipe FD (fsync on pipe deterministically returns EINVAL on Unix)
        // alongside a dirty regular FD: valid handle gets synced, failed handle stays dirty,
        // error is returned, and no handle is closed.
        let mut pipe_fds = [-1i32; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        unsafe { libc::close(pipe_fds[0]) };
        let fh_pipe = pool.active_fds.insert(3, pipe_fds[1], true, false);
        pool.active_fds.get(1, fh1).unwrap().mark_dirty();
        pool.active_fds.get(3, fh_pipe).unwrap().mark_dirty();

        let err = pool.sync_all_dirty().unwrap_err();
        assert_eq!(err, os_errno_to_linux(libc::EINVAL));
        assert_eq!(pool.active_fds.len(), 4);
        assert!(!pool.active_fds.get(1, fh1).unwrap().is_dirty());
        assert!(
            pool.active_fds.get(3, fh_pipe).unwrap().is_dirty(),
            "failed fsync must restore dirty flag"
        );

        let _ = pool.active_fds.remove(3, fh_pipe);
        pool.drain_and_sync_all().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drain_and_sync_all_empties_all_tables_even_when_sync_fails() {
        let dir = crate_test_dir("fd_pool_drain_sync_err");
        let f1 = dir.join("a.bin");
        let sub = dir.join("sub");
        std::fs::write(&f1, b"abc").unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        let pool = FdPool::with_buffer_pool(1, 2);
        let fh_ok = pool.active_fds.insert(
            1,
            File::options()
                .read(true)
                .write(true)
                .open(&f1)
                .unwrap()
                .into_raw_fd(),
            true,
            false,
        );
        pool.active_fds.get(1, fh_ok).unwrap().mark_dirty();

        let mut pipe_fds = [-1i32; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        unsafe { libc::close(pipe_fds[0]) };
        let fh_pipe = pool.active_fds.insert(2, pipe_fds[1], true, false);
        pool.active_fds.get(2, fh_pipe).unwrap().mark_dirty();

        let dh = pool.open_dirs.insert(1, Vec::new());
        pool.lru_pool
            .insert(1, "a.bin".into(), File::open(&f1).unwrap().into_raw_fd());
        let c_sub = std::ffi::CString::new(sub.as_os_str().as_encoded_bytes()).unwrap();
        let dir_fd = unsafe {
            libc::open(
                c_sub.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(dir_fd >= 0);
        pool.dir_fd_cache.insert(1, "sub".into(), dir_fd);

        let err = pool.drain_and_sync_all().unwrap_err();
        assert_eq!(err, os_errno_to_linux(libc::EINVAL));
        assert_eq!(pool.active_fds.len(), 0);
        assert_eq!(pool.open_dirs.len(), 0);
        assert_eq!(pool.lru_pool.len(), 0);
        assert_eq!(pool.dir_fd_cache.len(), 0);
        assert!(pool.active_fds.get(1, fh_ok).is_err());
        assert!(pool.open_dirs.get(1, dh).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_order_gate_abort_wakes_waiters_cleanly_without_deadlock() {
        let gate = Arc::new(WriteOrderGate::new());

        // Start offset 0 -> expected_write_off = Some(0).
        gate.begin(0);
        assert_eq!(*gate.expected_write_off.lock().unwrap(), Some(0));

        // Non-matching abort must not clobber expected_write_off.
        gate.abort(4096);
        assert_eq!(*gate.expected_write_off.lock().unwrap(), Some(0));

        // Spawn two waiters ahead of offset 0; barrier ensures both are racing into the gate.
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::new();
        for chunk in 1u64..=2 {
            let g = Arc::clone(&gate);
            let b = Arc::clone(&barrier);
            let d = Arc::clone(&done);
            handles.push(std::thread::spawn(move || {
                b.wait();
                g.begin_with_len(chunk * 1024 * 1024, 1024 * 1024);
                d.fetch_add(1, Ordering::AcqRel);
                g.finish(chunk * 1024 * 1024, 1024 * 1024);
            }));
        }

        barrier.wait();
        // Matching abort clears expected_write_off to None and wakes all waiters cleanly.
        gate.abort(0);

        for h in handles {
            h.join().expect("waiter thread must not panic or deadlock");
        }
        assert_eq!(done.load(Ordering::Acquire), 2);
        assert_eq!(
            *gate.expected_write_off.lock().unwrap(),
            Some(3 * 1024 * 1024)
        );
    }

    fn crate_test_dir(tag: &str) -> std::path::PathBuf {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("{tag}_{}_{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }
}
