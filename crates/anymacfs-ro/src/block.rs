// SPDX-License-Identifier: Apache-2.0

//! Host file / raw block device `BlockSource` and bounded LRU block cache.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use atlas_fs_core::error::{Error as AtlasError, IoContext, Result as AtlasResult};
use atlas_fs_core::io::block::{check_range, BlockSource};

/// Default cache block size (`64 KiB`).
pub const DEFAULT_CACHE_BLOCK_SIZE: usize = 64 * 1024;

/// Default maximum LRU cache footprint (`32 MiB`).
pub const DEFAULT_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Requests at least this many cache blocks bypass the LRU cache to prevent
/// large sequential reads from evicting hot metadata blocks.
const BYPASS_CACHE_BLOCKS: usize = 4;

/// Maximum scratch buffer retained per thread for misaligned block-device reads (`4 MiB`).
const MAX_RETAINED_SCRATCH_BYTES: usize = 4 * 1024 * 1024;

/// Number of independent LRU shards used for high-concurrency block caching.
const NUM_SHARDS: usize = 16;

/// Small caches (`<= 64` entries) use a single shard to preserve exact global LRU ordering.
const SINGLE_SHARD_THRESHOLD: usize = 64;

/// Sentinel index for empty intrusive doubly-linked list links.
const SENTINEL: usize = usize::MAX;

thread_local! {
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Thread-safe, strictly read-only positional reader over a host regular file
/// or raw block device.
pub struct HostBlockSource {
    file: File,
    path: PathBuf,
    len: u64,
    sector_size: u32,
    is_block_device: bool,
    #[cfg(target_os = "windows")]
    overlapped: bool,
}

impl HostBlockSource {
    /// Open `path` strictly read-only.
    ///
    /// On Linux block devices, queries `BLKGETSIZE64` for the true byte length
    /// (since `metadata().len()` returns `0`) and `BLKSSZGET` for the logical
    /// sector size.
    ///
    /// On Windows, probes device geometry on a synchronous handle first and then
    /// re-opens with `FILE_FLAG_OVERLAPPED | FILE_FLAG_RANDOM_ACCESS` so concurrent
    /// reads bypass Windows `FILE_OBJECT->Lock` serialization (falling back to the
    /// synchronous handle if overlapped open fails).
    pub fn open(path: &Path) -> io::Result<Self> {
        #[cfg(target_os = "windows")]
        if !is_windows_raw_device_path(path) && path.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("{} is a directory", path.display()),
            ));
        }

        let sync_file = File::open(path)?;

        #[cfg(target_os = "windows")]
        let (len, sector_size, is_block_device) = if is_windows_raw_device_path(path) {
            // `File::metadata()` invokes `GetFileInformationByHandle`, which returns
            // `ERROR_INVALID_FUNCTION` (os error 1) on Windows raw disk handles (`\\.\PhysicalDriveN`).
            probe_windows_raw_device_geometry(&sync_file)?
        } else {
            let meta = sync_file.metadata()?;
            if meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    format!("{} is a directory", path.display()),
                ));
            }
            probe_device_geometry(&sync_file, path, &meta)?
        };

        #[cfg(not(target_os = "windows"))]
        let (len, sector_size, is_block_device) = {
            let meta = sync_file.metadata()?;
            if meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    format!("{} is a directory", path.display()),
                ));
            }
            probe_device_geometry(&sync_file, path, &meta)?
        };

        #[cfg(target_os = "windows")]
        let (file, overlapped) = {
            use std::fs::OpenOptions;
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OVERLAPPED, FILE_FLAG_RANDOM_ACCESS,
            };

            match OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OVERLAPPED | FILE_FLAG_RANDOM_ACCESS)
                .open(path)
            {
                Ok(ov_file) => (ov_file, true),
                Err(_) => (sync_file, false),
            }
        };

        #[cfg(not(target_os = "windows"))]
        let file = sync_file;

        Ok(Self {
            file,
            path: path.to_path_buf(),
            len,
            sector_size,
            is_block_device,
            #[cfg(target_os = "windows")]
            overlapped,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_block_device(&self) -> bool {
        self.is_block_device
    }

    #[inline]
    fn read_exact_at_file(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(target_os = "windows")]
        {
            read_exact_at(&self.file, buf, offset, self.overlapped)
        }
        #[cfg(not(target_os = "windows"))]
        {
            read_exact_at(&self.file, buf, offset)
        }
    }

    fn read_raw(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        if self.is_block_device {
            let ssz = u64::from(self.sector_size.max(512));
            let misaligned = offset % ssz != 0 || (buf.len() as u64) % ssz != 0;
            if misaligned {
                let start_aligned = offset - (offset % ssz);
                let end = offset
                    .checked_add(buf.len() as u64)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read overflow"))?;
                let end_aligned = end.div_ceil(ssz).saturating_mul(ssz).min(self.len);
                if end_aligned >= end && end_aligned > start_aligned {
                    let span = usize::try_from(end_aligned - start_aligned).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "aligned read too large")
                    })?;
                    let head = usize::try_from(offset - start_aligned).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "offset delta overflow")
                    })?;

                    if span <= MAX_RETAINED_SCRATCH_BYTES {
                        return SCRATCH.with(|cell| {
                            if let Ok(mut scratch) = cell.try_borrow_mut() {
                                if scratch.len() < span {
                                    scratch.resize(span, 0);
                                }
                                self.read_exact_at_file(&mut scratch[..span], start_aligned)?;
                                buf.copy_from_slice(&scratch[head..head + buf.len()]);
                                Ok(())
                            } else {
                                let mut tmp = vec![0u8; span];
                                self.read_exact_at_file(&mut tmp, start_aligned)?;
                                buf.copy_from_slice(&tmp[head..head + buf.len()]);
                                Ok(())
                            }
                        });
                    }

                    let mut tmp = vec![0u8; span];
                    self.read_exact_at_file(&mut tmp, start_aligned)?;
                    buf.copy_from_slice(&tmp[head..head + buf.len()]);
                    return Ok(());
                }
            }
        }
        self.read_exact_at_file(buf, offset)
    }
}

impl BlockSource for HostBlockSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> AtlasResult<()> {
        check_range(offset, buf.len(), self.len)?;
        if buf.is_empty() {
            return Ok(());
        }
        let len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        self.read_raw(offset, buf)
            .map_err(|e| AtlasError::io(IoContext::Read { offset, len }, e))
    }
}

#[cfg(target_os = "linux")]
fn probe_device_geometry(
    file: &File,
    _path: &Path,
    meta: &std::fs::Metadata,
) -> io::Result<(u64, u32, bool)> {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::io::AsRawFd;

    if !meta.file_type().is_block_device() {
        return Ok((meta.len(), 512, false));
    }

    // Linux ioctl numbers from <linux/fs.h>:
    //   BLKGETSIZE64 = _IOR(0x12, 114, size_t)
    //   BLKSSZGET    = _IO(0x12, 104)
    const BLKGETSIZE64: libc::c_ulong = 0x8008_1272;
    const BLKSSZGET: libc::c_ulong = 0x0000_1268;

    let fd = file.as_raw_fd();
    let mut size_bytes: u64 = 0;
    // SAFETY: `fd` is a valid open block device descriptor and `size_bytes` is a valid u64 out-pointer.
    let rc = unsafe { libc::ioctl(fd, BLKGETSIZE64 as libc::Ioctl, &mut size_bytes) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }

    let mut ssz: libc::c_int = 0;
    // SAFETY: `fd` is a valid open block device descriptor and `ssz` is a valid c_int out-pointer.
    let ssz_rc = unsafe { libc::ioctl(fd, BLKSSZGET as libc::Ioctl, &mut ssz) };
    let sector_size = if ssz_rc == 0 && (512..=65536).contains(&ssz) && (ssz as u32).is_power_of_two()
    {
        ssz as u32
    } else {
        512
    };

    Ok((size_bytes, sector_size, true))
}

#[cfg(target_os = "windows")]
fn is_windows_raw_device_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let lower = s.to_ascii_lowercase();
    lower.starts_with(r"\\.\physicaldrive")
        || lower.starts_with(r"\\?\physicaldrive")
        || lower.starts_with(r"\\.\harddisk")
        || lower.starts_with(r"\\.\cdrom")
        || (lower.starts_with(r"\\.\") && lower.ends_with(':') && lower.len() == 6)
        || lower.starts_with(r"\\?\volume{")
}

#[cfg(target_os = "windows")]
fn probe_windows_raw_device_geometry(file: &File) -> io::Result<(u64, u32, bool)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DISK_GEOMETRY_EX, GET_LENGTH_INFORMATION, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
        IOCTL_DISK_GET_LENGTH_INFO,
    };

    let handle = file.as_raw_handle() as _;
    let mut length_info: GET_LENGTH_INFORMATION = unsafe { std::mem::zeroed() };
    let mut bytes_returned: u32 = 0;
    let ok_len = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_LENGTH_INFO,
            std::ptr::null(),
            0,
            (&mut length_info as *mut GET_LENGTH_INFORMATION).cast(),
            std::mem::size_of::<GET_LENGTH_INFORMATION>() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok_len == 0 {
        return Err(io::Error::last_os_error());
    }

    let size_bytes = u64::try_from(length_info.Length).unwrap_or(0);
    let mut geom_ex: DISK_GEOMETRY_EX = unsafe { std::mem::zeroed() };
    let mut geom_bytes: u32 = 0;
    let ok_geom = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            std::ptr::null(),
            0,
            (&mut geom_ex as *mut DISK_GEOMETRY_EX).cast(),
            std::mem::size_of::<DISK_GEOMETRY_EX>() as u32,
            &mut geom_bytes,
            std::ptr::null_mut(),
        )
    };
    let ssz = if ok_geom != 0 {
        geom_ex.Geometry.BytesPerSector
    } else {
        512
    };
    let sector_size = if (512..=65536).contains(&ssz) && ssz.is_power_of_two() {
        ssz
    } else {
        512
    };

    Ok((size_bytes, sector_size, true))
}

#[cfg(target_os = "windows")]
fn probe_device_geometry(
    file: &File,
    path: &Path,
    meta: &std::fs::Metadata,
) -> io::Result<(u64, u32, bool)> {
    if !is_windows_raw_device_path(path) && meta.len() > 0 {
        return Ok((meta.len(), 512, false));
    }

    match probe_windows_raw_device_geometry(file) {
        Ok(res) => Ok(res),
        Err(err) => {
            if !is_windows_raw_device_path(path) {
                Ok((meta.len(), 512, false))
            } else {
                Err(err)
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn probe_device_geometry(
    _file: &File,
    _path: &Path,
    meta: &std::fs::Metadata,
) -> io::Result<(u64, u32, bool)> {
    Ok((meta.len(), 512, false))
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
struct ThreadEvent(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl ThreadEvent {
    fn new() -> io::Result<Self> {
        use windows_sys::Win32::System::Threading::CreateEventW;
        // SAFETY: Passing null security attributes and name with manual-reset = 1 and
        // initial-state = 0 creates an unnamed event handle owned exclusively by this thread.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }
}

#[cfg(windows)]
impl Drop for ThreadEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid event handle created by `CreateEventW` and owned by
            // this `ThreadEvent` instance; no other references outlive this thread-local drop.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
thread_local! {
    static OVERLAPPED_EVENT: RefCell<Option<ThreadEvent>> = const { RefCell::new(None) };
}

#[cfg(windows)]
fn read_exact_at_overlapped(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_HANDLE_EOF, ERROR_IO_PENDING};
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};

    // Keep per-call chunk below 2 GiB and 4 KiB-aligned.
    const MAX_CHUNK: usize = 0x7FFF_F000;

    let file_handle = file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    let event = OVERLAPPED_EVENT.with(|cell| -> io::Result<windows_sys::Win32::Foundation::HANDLE> {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(ThreadEvent::new()?);
        }
        Ok(slot.as_ref().unwrap().0)
    })?;

    while !buf.is_empty() {
        let chunk_len = buf.len().min(MAX_CHUNK) as u32;
        // SAFETY: `OVERLAPPED` is a plain C struct where all-zero is a valid initial state.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.Anonymous.Anonymous.Offset = offset as u32;
        ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        ov.hEvent = event;

        let mut bytes_read: u32 = 0;
        // SAFETY: `file_handle` is a valid overlapped file handle, `buf` has at least `chunk_len`
        // writable bytes, and `ov` lives until `GetOverlappedResult` completes (or `ReadFile`
        // finishes synchronously).
        let ok = unsafe {
            ReadFile(
                file_handle,
                buf.as_mut_ptr(),
                chunk_len,
                &mut bytes_read,
                &mut ov,
            )
        };
        if ok == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error value.
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                // SAFETY: `file_handle` and `ov` remain valid while blocking (`bWait = 1`) for the
                // pending asynchronous read started on this thread to complete.
                let wait_ok = unsafe { GetOverlappedResult(file_handle, &ov, &mut bytes_read, 1) };
                if wait_ok == 0 {
                    let wait_err = unsafe { GetLastError() };
                    if wait_err == ERROR_HANDLE_EOF {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "unexpected EOF during overlapped positional read",
                        ));
                    }
                    return Err(io::Error::from_raw_os_error(wait_err as i32));
                }
            } else if err == ERROR_HANDLE_EOF {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during overlapped positional read",
                ));
            } else {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }

        if bytes_read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF during overlapped positional read",
            ));
        }
        let n = bytes_read as usize;
        buf = &mut buf[n..];
        offset = offset
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64, overlapped: bool) -> io::Result<()> {
    if overlapped {
        return read_exact_at_overlapped(file, buf, offset);
    }

    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during positional read",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset = offset
                    .checked_add(n as u64)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(_file: &File, _buf: &mut [u8], _offset: u64) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

struct LruNode {
    key: u64,
    data: Arc<[u8]>,
    prev: usize,
    next: usize,
}

/// O(1) compact-array intrusive doubly-linked-list LRU shard.
///
/// Once warmed up to `max_entries`, both `get` and `insert` perform zero heap allocations
/// on the node list by reusing evicted slots in place.
struct ShardLru {
    max_entries: usize,
    map: HashMap<u64, usize>,
    nodes: Vec<LruNode>,
    head: usize,
    tail: usize,
}

impl ShardLru {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            map: HashMap::new(),
            nodes: Vec::new(),
            head: SENTINEL,
            tail: SENTINEL,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.map.len()
    }

    #[inline]
    fn detach(&mut self, idx: usize) {
        let prev = self.nodes[idx].prev;
        let next = self.nodes[idx].next;
        if prev != SENTINEL {
            self.nodes[prev].next = next;
        } else {
            self.head = next;
        }
        if next != SENTINEL {
            self.nodes[next].prev = prev;
        } else {
            self.tail = prev;
        }
        self.nodes[idx].prev = SENTINEL;
        self.nodes[idx].next = SENTINEL;
    }

    #[inline]
    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        self.nodes[idx].prev = SENTINEL;
        self.nodes[idx].next = old_head;
        if old_head != SENTINEL {
            self.nodes[old_head].prev = idx;
        } else {
            self.tail = idx;
        }
        self.head = idx;
    }

    #[inline]
    fn get(&mut self, block_idx: u64) -> Option<Arc<[u8]>> {
        let &idx = self.map.get(&block_idx)?;
        if idx != self.head {
            self.detach(idx);
            self.push_front(idx);
        }
        Some(Arc::clone(&self.nodes[idx].data))
    }

    fn insert(&mut self, block_idx: u64, data: Arc<[u8]>) {
        if self.max_entries == 0 {
            return;
        }
        if let Some(&idx) = self.map.get(&block_idx) {
            self.nodes[idx].data = data;
            if idx != self.head {
                self.detach(idx);
                self.push_front(idx);
            }
            return;
        }
        if self.map.len() >= self.max_entries {
            let evict_idx = self.tail;
            self.detach(evict_idx);
            let old_key = self.nodes[evict_idx].key;
            self.map.remove(&old_key);
            self.nodes[evict_idx] = LruNode {
                key: block_idx,
                data,
                prev: SENTINEL,
                next: SENTINEL,
            };
            self.push_front(evict_idx);
            self.map.insert(block_idx, evict_idx);
            return;
        }
        let idx = self.nodes.len();
        self.nodes.push(LruNode {
            key: block_idx,
            data,
            prev: SENTINEL,
            next: SENTINEL,
        });
        self.push_front(idx);
        self.map.insert(block_idx, idx);
    }
}

/// Bounded 16-shard LRU block cache wrapping any `BlockSource`.
///
/// Disk reads execute outside the shard mutex so concurrent readers do not block
/// each other on cache misses, and independent blocks hash across 16 shards to
/// eliminate lock contention under heavy multi-threaded workloads.
pub struct CachedBlockSource {
    inner: Arc<dyn BlockSource>,
    block_size: usize,
    shards: [Mutex<ShardLru>; NUM_SHARDS],
    shard_mask: usize,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl CachedBlockSource {
    pub fn new(inner: Arc<dyn BlockSource>, block_size: usize, max_bytes: usize) -> Self {
        let block_size = block_size.max(4096);
        let max_entries = max_bytes / block_size;
        let (shard_mask, shards) = if max_entries <= SINGLE_SHARD_THRESHOLD {
            let shards = std::array::from_fn(|i| {
                let cap = if i == 0 { max_entries } else { 0 };
                Mutex::new(ShardLru::new(cap))
            });
            (0usize, shards)
        } else {
            let base = max_entries / NUM_SHARDS;
            let rem = max_entries % NUM_SHARDS;
            let shards = std::array::from_fn(|i| {
                let cap = base + usize::from(i < rem);
                Mutex::new(ShardLru::new(cap))
            });
            (NUM_SHARDS - 1, shards)
        };

        Self {
            inner,
            block_size,
            shards,
            shard_mask,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub fn with_defaults(inner: Arc<dyn BlockSource>) -> Self {
        Self::new(inner, DEFAULT_CACHE_BLOCK_SIZE, DEFAULT_CACHE_MAX_BYTES)
    }

    /// Return `(hits, misses)` accumulated since creation.
    pub fn cache_stats(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    pub fn cached_blocks(&self) -> usize {
        let count = self.shard_mask + 1;
        let mut total = 0usize;
        for shard in &self.shards[..count] {
            total += shard.lock().unwrap_or_else(|e| e.into_inner()).len();
        }
        total
    }

    #[inline]
    fn shard_for(&self, block_idx: u64) -> &Mutex<ShardLru> {
        &self.shards[(block_idx as usize) & self.shard_mask]
    }

    fn fetch_block(&self, block_idx: u64) -> AtlasResult<Arc<[u8]>> {
        let shard = self.shard_for(block_idx);
        {
            let mut guard = shard.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = guard.get(block_idx) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(hit);
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let bs = self.block_size as u64;
        let start = block_idx
            .checked_mul(bs)
            .ok_or(AtlasError::OutOfBounds {
                offset: u64::MAX,
                len: bs,
                size: self.inner.len(),
            })?;
        let avail = self.inner.len().saturating_sub(start).min(bs);
        let mut buf = vec![0u8; avail as usize];
        self.inner.read_at(start, &mut buf)?;
        let data: Arc<[u8]> = Arc::from(buf);
        {
            let mut guard = shard.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(block_idx, Arc::clone(&data));
        }
        Ok(data)
    }
}

impl BlockSource for CachedBlockSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> AtlasResult<()> {
        check_range(offset, buf.len(), self.inner.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        let bypass_threshold = self.block_size.saturating_mul(BYPASS_CACHE_BLOCKS);
        if buf.len() >= bypass_threshold {
            return self.inner.read_bulk(offset, buf);
        }

        let bs = self.block_size as u64;
        let mut cur = offset;
        let mut dst = 0usize;
        while dst < buf.len() {
            let block_idx = cur / bs;
            let in_block = (cur % bs) as usize;
            let remain = buf.len() - dst;
            let block = self.fetch_block(block_idx)?;
            let take = remain.min(block.len().saturating_sub(in_block));
            if take == 0 {
                return Err(AtlasError::OutOfBounds {
                    offset: cur,
                    len: remain as u64,
                    size: self.inner.len(),
                });
            }
            buf[dst..dst + take].copy_from_slice(&block[in_block..in_block + take]);
            cur += take as u64;
            dst += take;
        }
        Ok(())
    }

    fn read_bulk(&self, offset: u64, buf: &mut [u8]) -> AtlasResult<()> {
        check_range(offset, buf.len(), self.inner.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        self.inner.read_bulk(offset, buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_fs_core::io::block::MemSource;

    #[test]
    fn lru_cache_evicts_oldest_and_respects_bound() {
        let data: Vec<u8> = (0..(4096 * 10)).map(|i| (i % 251) as u8).collect();
        let mem: Arc<dyn BlockSource> = Arc::new(MemSource::new(data.clone()));
        let cache = CachedBlockSource::new(mem, 4096, 4096 * 3);

        let mut buf = [0u8; 64];
        // Load blocks 0, 1, 2
        for blk in 0..3u64 {
            cache.read_at(blk * 4096 + 10, &mut buf).unwrap();
        }
        assert_eq!(cache.cached_blocks(), 3);
        assert_eq!(cache.cache_stats(), (0, 3));

        // Touch block 0 so block 1 becomes LRU
        cache.read_at(10, &mut buf).unwrap();
        assert_eq!(cache.cache_stats(), (1, 3));

        // Load block 3 -> evicts block 1, keeps 0, 2, 3
        cache.read_at(3 * 4096 + 10, &mut buf).unwrap();
        assert_eq!(cache.cached_blocks(), 3);
        assert_eq!(cache.cache_stats(), (1, 4));

        // Block 0 still hits
        cache.read_at(10, &mut buf).unwrap();
        assert_eq!(cache.cache_stats(), (2, 4));
        assert_eq!(&buf[..], &data[10..74]);

        // Block 1 misses (was evicted)
        cache.read_at(4096 + 10, &mut buf).unwrap();
        assert_eq!(cache.cache_stats(), (2, 5));
        assert_eq!(&buf[..], &data[4096 + 10..4096 + 74]);
    }

    #[test]
    fn lru_cache_cross_block_and_tail_read() {
        let data: Vec<u8> = (0..10_000).map(|i| (i * 13 % 256) as u8).collect();
        let mem: Arc<dyn BlockSource> = Arc::new(MemSource::new(data.clone()));
        let cache = CachedBlockSource::new(mem, 4096, 4096 * 2);

        let mut buf = vec![0u8; 3000];
        cache.read_at(3000, &mut buf).unwrap();
        assert_eq!(buf, data[3000..6000]);

        let mut tail = vec![0u8; 1000];
        cache.read_at(9000, &mut tail).unwrap();
        assert_eq!(tail, data[9000..10_000]);

        assert!(cache.read_at(9500, &mut tail).is_err());
    }

    #[test]
    fn large_read_bypasses_cache() {
        let data = vec![0x5Au8; 64 * 1024];
        let mem: Arc<dyn BlockSource> = Arc::new(MemSource::new(data));
        let cache = CachedBlockSource::new(mem, 4096, 4096 * 4);

        let mut big = vec![0u8; 16 * 1024];
        cache.read_at(0, &mut big).unwrap();
        assert_eq!(cache.cached_blocks(), 0);
        assert_eq!(cache.cache_stats(), (0, 0));
    }

    #[test]
    fn sharded_lru_respects_capacity_and_concurrent_reads() {
        let total_blocks = 200usize;
        let max_blocks = 80usize; // > SINGLE_SHARD_THRESHOLD => 16 shards
        let data: Vec<u8> = (0..(4096 * total_blocks))
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 8)) % 251) as u8)
            .collect();
        let mem: Arc<dyn BlockSource> = Arc::new(MemSource::new(data.clone()));
        let cache = Arc::new(CachedBlockSource::new(mem, 4096, 4096 * max_blocks));

        let mut handles = Vec::new();
        for tid in 0..8usize {
            let c = Arc::clone(&cache);
            let expected = data.clone();
            handles.push(std::thread::spawn(move || {
                let mut buf = [0u8; 128];
                for round in 0..4usize {
                    for blk in (tid..total_blocks).step_by(8) {
                        let off = (blk * 4096 + (round * 17)) as u64;
                        c.read_at(off, &mut buf).unwrap();
                        assert_eq!(&buf[..], &expected[off as usize..off as usize + 128]);
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(cache.cached_blocks() <= max_blocks);
        assert_eq!(cache.cached_blocks(), max_blocks);
    }

    #[test]
    fn host_block_source_temp_file_reads_oob_and_directory_rejection() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-host-block")
            .join(format!("{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Reject directory
        let dir_err = HostBlockSource::open(&dir).err().expect("dir open must fail");
        assert_eq!(dir_err.kind(), io::ErrorKind::IsADirectory);

        // Reject nonexistent file
        let missing_err = HostBlockSource::open(&dir.join("missing.img"))
            .err()
            .expect("missing open must fail");
        assert_eq!(missing_err.kind(), io::ErrorKind::NotFound);

        // Create regular file with deterministic pattern
        let file_path = dir.join("disk.img");
        let payload: Vec<u8> = (0..10_000usize).map(|i| ((i * 17 + 5) % 251) as u8).collect();
        std::fs::write(&file_path, &payload).unwrap();

        let src = HostBlockSource::open(&file_path).unwrap();
        assert_eq!(src.path(), file_path.as_path());
        assert_eq!(src.len(), 10_000);
        assert_eq!(src.sector_size(), 512);
        assert!(!src.is_block_device());

        // Empty read succeeds
        src.read_at(0, &mut []).unwrap();
        src.read_at(10_000, &mut []).unwrap();

        // Unaligned read
        let mut buf = vec![0u8; 777];
        src.read_at(13, &mut buf).unwrap();
        assert_eq!(buf, payload[13..13 + 777]);

        // Tail read
        let mut tail = vec![0u8; 500];
        src.read_at(9_500, &mut tail).unwrap();
        assert_eq!(tail, payload[9_500..10_000]);

        // Out-of-bounds read returns OutOfBounds
        let mut oob = [0u8; 20];
        assert!(matches!(
            src.read_at(9_990, &mut oob),
            Err(AtlasError::OutOfBounds {
                offset: 9_990,
                len: 20,
                size: 10_000
            })
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_block_source_zero_capacity_and_read_bulk() {
        let data: Vec<u8> = (0..20_000usize).map(|i| ((i * 29 + 3) % 251) as u8).collect();
        let mem: Arc<dyn BlockSource> = Arc::new(MemSource::new(data.clone()));

        // Zero capacity: every read_at misses and nothing is retained in cache
        let zero_cache = CachedBlockSource::new(Arc::clone(&mem), 4096, 0);
        assert_eq!(zero_cache.block_size(), 4096);
        assert_eq!(zero_cache.cached_blocks(), 0);
        let mut buf = vec![0u8; 256];
        zero_cache.read_at(100, &mut buf).unwrap();
        assert_eq!(buf, data[100..356]);
        zero_cache.read_at(100, &mut buf).unwrap();
        assert_eq!(buf, data[100..356]);
        assert_eq!(zero_cache.cached_blocks(), 0);
        assert_eq!(zero_cache.cache_stats(), (0, 2));

        // read_bulk bypasses cache completely (exact bytes, empty slice, OOB check)
        let cache = CachedBlockSource::new(mem, 4096, 4096 * 4);
        cache.read_bulk(0, &mut []).unwrap();
        let mut bulk_buf = vec![0u8; 10_000];
        cache.read_bulk(1234, &mut bulk_buf).unwrap();
        assert_eq!(bulk_buf, data[1234..11_234]);
        assert_eq!(cache.cached_blocks(), 0);
        assert_eq!(cache.cache_stats(), (0, 0));

        assert!(matches!(
            cache.read_bulk(19_990, &mut [0u8; 32]),
            Err(AtlasError::OutOfBounds { .. })
        ));
    }
}
