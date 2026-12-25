// SPDX-License-Identifier: Apache-2.0

//! Host file / raw block device `BlockSource` and bounded LRU block cache.

use std::collections::{BTreeMap, HashMap};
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

/// Thread-safe, strictly read-only positional reader over a host regular file
/// or Linux raw block device.
pub struct HostBlockSource {
    file: File,
    path: PathBuf,
    len: u64,
    sector_size: u32,
    is_block_device: bool,
}

impl HostBlockSource {
    /// Open `path` strictly read-only.
    ///
    /// On Linux block devices, queries `BLKGETSIZE64` for the true byte length
    /// (since `metadata().len()` returns `0`) and `BLKSSZGET` for the logical
    /// sector size.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        if meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("{} is a directory", path.display()),
            ));
        }

        let (len, sector_size, is_block_device) = probe_device_geometry(&file, path, &meta)?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
            len,
            sector_size,
            is_block_device,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_block_device(&self) -> bool {
        self.is_block_device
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
                    let mut tmp = vec![0u8; span];
                    read_exact_at(&self.file, &mut tmp, start_aligned)?;
                    let head = usize::try_from(offset - start_aligned).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "offset delta overflow")
                    })?;
                    buf.copy_from_slice(&tmp[head..head + buf.len()]);
                    return Ok(());
                }
            }
        }
        read_exact_at(&self.file, buf, offset)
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
    let rc = unsafe { libc::ioctl(fd, BLKGETSIZE64, &mut size_bytes) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }

    let mut ssz: libc::c_int = 0;
    // SAFETY: `fd` is a valid open block device descriptor and `ssz` is a valid c_int out-pointer.
    let ssz_rc = unsafe { libc::ioctl(fd, BLKSSZGET, &mut ssz) };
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
fn probe_device_geometry(
    file: &File,
    path: &Path,
    meta: &std::fs::Metadata,
) -> io::Result<(u64, u32, bool)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DISK_GEOMETRY_EX, GET_LENGTH_INFORMATION, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
        IOCTL_DISK_GET_LENGTH_INFO,
    };

    if !is_windows_raw_device_path(path) && meta.len() > 0 {
        return Ok((meta.len(), 512, false));
    }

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
        if !is_windows_raw_device_path(path) {
            return Ok((meta.len(), 512, false));
        }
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
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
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

struct LruEntry {
    tick: u64,
    data: Arc<[u8]>,
}

struct LruState {
    next_tick: u64,
    entries: HashMap<u64, LruEntry>,
    order: BTreeMap<u64, u64>,
    max_entries: usize,
}

impl LruState {
    fn new(max_entries: usize) -> Self {
        Self {
            next_tick: 1,
            entries: HashMap::new(),
            order: BTreeMap::new(),
            max_entries,
        }
    }

    fn get(&mut self, block_idx: u64) -> Option<Arc<[u8]>> {
        let entry = self.entries.get_mut(&block_idx)?;
        let old_tick = entry.tick;
        let new_tick = self.next_tick;
        self.next_tick = self.next_tick.wrapping_add(1).max(1);
        entry.tick = new_tick;
        self.order.remove(&old_tick);
        self.order.insert(new_tick, block_idx);
        Some(Arc::clone(&entry.data))
    }

    fn insert(&mut self, block_idx: u64, data: Arc<[u8]>) {
        if self.max_entries == 0 {
            return;
        }
        if let Some(old) = self.entries.remove(&block_idx) {
            self.order.remove(&old.tick);
        }
        while self.entries.len() >= self.max_entries {
            if let Some((&oldest_tick, &evict_idx)) = self.order.first_key_value() {
                self.order.remove(&oldest_tick);
                self.entries.remove(&evict_idx);
            } else {
                break;
            }
        }
        let tick = self.next_tick;
        self.next_tick = self.next_tick.wrapping_add(1).max(1);
        self.order.insert(tick, block_idx);
        self.entries.insert(block_idx, LruEntry { tick, data });
    }
}

/// Bounded LRU block cache wrapping any `BlockSource`.
///
/// Disk reads execute outside the cache mutex so concurrent readers do not block
/// each other on cache misses.
pub struct CachedBlockSource {
    inner: Arc<dyn BlockSource>,
    block_size: usize,
    lru: Mutex<LruState>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl CachedBlockSource {
    pub fn new(inner: Arc<dyn BlockSource>, block_size: usize, max_bytes: usize) -> Self {
        let block_size = block_size.max(4096);
        let max_entries = max_bytes / block_size;
        Self {
            inner,
            block_size,
            lru: Mutex::new(LruState::new(max_entries)),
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
        self.lru
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    fn fetch_block(&self, block_idx: u64) -> AtlasResult<Arc<[u8]>> {
        {
            let mut guard = self.lru.lock().unwrap_or_else(|e| e.into_inner());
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
            let mut guard = self.lru.lock().unwrap_or_else(|e| e.into_inner());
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
}
