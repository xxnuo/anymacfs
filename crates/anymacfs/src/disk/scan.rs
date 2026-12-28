use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{debug, warn};

/// GPT Type GUID for an APFS Container (`Apple_APFS`).
pub const APFS_CONTAINER_TYPE_GUID: &str = "7C3457EF-0000-11AA-AA11-00306543ECAC";
/// GPT Type GUID for an HFS+ / HFSX volume (`Apple_HFS`).
pub const HFS_PLUS_TYPE_GUID: &str = "48465300-0000-11AA-AA11-00306543ECAC";
/// GPT Type GUID for a CoreStorage physical volume (`Apple_CoreStorage`).
pub const CORESTORAGE_TYPE_GUID: &str = "53746F72-6167-11AA-AA11-00306543ECAC";
/// GPT Type GUID for an EFI System Partition.
pub const EFI_SYSTEM_TYPE_GUID: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
/// All-zero unused GPT entry GUID.
const ZERO_GUID: &str = "00000000-0000-0000-0000-000000000000";

#[cfg(target_os = "linux")]
const BLKSSZGET: libc::Ioctl = 0x1268;
#[cfg(target_os = "linux")]
const BLKPBSZGET: libc::Ioctl = 0x127B;
const QCOW2_MAGIC: [u8; 4] = *b"QFI\xfb";
const QCOW2_OFLAG_COMPRESSED: u64 = 1 << 62;
const QCOW2_INCOMPAT_EXTL2: u64 = 1 << 4;
const QCOW2_MAX_BACKING_DEPTH: usize = 8;

const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const GPT_MAX_ENTRIES_READ: usize = 4096;

#[cfg(target_os = "windows")]
use crate::disk::format::is_windows_raw_device_path;
use crate::disk::format::{
    is_block_device_meta, probe_image_format_from_file, read_exact_at_file, ImageFormat,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskKind {
    BlockDevice,
    RawImage,
    Qcow2Image,
    DmgImage,
    VmdkImage,
    VhdxImage,
    VhdImage,
    IsoImage,
    CdrImage,
    VdiImage,
    ImageFile,
}

impl DiskKind {
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::BlockDevice => "物理/块设备",
            Self::RawImage => "RAW 镜像",
            Self::Qcow2Image => "QCOW2 镜像",
            Self::DmgImage => "DMG 镜像",
            Self::VmdkImage => "VMDK 镜像",
            Self::VhdxImage => "VHDX 镜像",
            Self::VhdImage => "VHD 镜像",
            Self::IsoImage => "ISO 镜像",
            Self::CdrImage => "CDR 镜像",
            Self::VdiImage => "VDI 镜像",
            Self::ImageFile => "磁盘镜像",
        }
    }

    pub const fn kind_str(self) -> &'static str {
        match self {
            Self::BlockDevice => "block",
            Self::RawImage => "raw",
            Self::Qcow2Image => "qcow2",
            Self::DmgImage => "dmg",
            Self::VmdkImage => "vmdk",
            Self::VhdxImage => "vhdx",
            Self::VhdImage => "vhd",
            Self::IsoImage => "iso",
            Self::CdrImage => "cdr",
            Self::VdiImage => "vdi",
            Self::ImageFile => "image",
        }
    }

    pub const fn from_image_format(fmt: ImageFormat) -> Self {
        match fmt {
            ImageFormat::BlockDevice => Self::BlockDevice,
            ImageFormat::Raw => Self::RawImage,
            ImageFormat::Qcow2 | ImageFormat::Qcow1 => Self::Qcow2Image,
            ImageFormat::Dmg | ImageFormat::EncryptedDmg => Self::DmgImage,
            ImageFormat::Vmdk => Self::VmdkImage,
            ImageFormat::Vhdx => Self::VhdxImage,
            ImageFormat::Vpc => Self::VhdImage,
            ImageFormat::Iso => Self::IsoImage,
            ImageFormat::Cdr => Self::CdrImage,
            ImageFormat::Vdi => Self::VdiImage,
            ImageFormat::Parallels | ImageFormat::Qed | ImageFormat::Bochs | ImageFormat::Cloop => {
                Self::ImageFile
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartitionTableKind {
    Gpt,
    Mbr,
    None,
    Unknown,
}

impl PartitionTableKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Gpt => "GPT",
            Self::Mbr => "MBR",
            Self::None => "无分区表(裸卷)",
            Self::Unknown => "未知",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppleFsKind {
    Apfs,
    HfsPlus,
    CoreStorage,
    Efi,
    Unknown,
}

impl AppleFsKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Apfs => "APFS",
            Self::HfsPlus => "HFS+",
            Self::CoreStorage => "CoreStorage",
            Self::Efi => "EFI",
            Self::Unknown => "其他",
        }
    }

    pub const fn is_mountable_apple(self) -> bool {
        matches!(self, Self::Apfs | Self::HfsPlus | Self::CoreStorage)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApfsContainerProbe {
    pub block_size: u32,
    pub block_count: u64,
    pub uuid: Option<String>,
    pub nx_flags: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HfsProbe {
    pub signature: String,
    pub version: u16,
    pub block_size: u32,
    pub total_blocks: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredPartition {
    pub index: u32,
    pub node: Option<String>,
    pub name: Option<String>,
    pub type_guid: Option<String>,
    pub part_guid: Option<String>,
    pub mbr_type: Option<u8>,
    pub start_lba: u64,
    pub end_lba: u64,
    pub start_offset_bytes: u64,
    pub size_bytes: u64,
    pub fs_kind: AppleFsKind,
    pub fs_label: String,
    pub magic_detected: Option<String>,
    pub apfs_info: Option<ApfsContainerProbe>,
    pub hfs_info: Option<HfsProbe>,
    pub encrypted: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredDisk {
    pub path: String,
    pub name: String,
    pub kind: DiskKind,
    pub size_bytes: u64,
    pub sector_size: u32,
    #[serde(default)]
    pub physical_sector_size: u32,
    #[serde(default)]
    pub is_4kn: bool,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub removable: bool,
    #[serde(default)]
    pub usb_external: bool,
    #[serde(default)]
    pub access_denied: bool,
    pub read_only: bool,
    pub partition_table: PartitionTableKind,
    pub has_apple_fs: bool,
    pub partitions: Vec<DiscoveredPartition>,
    pub mount_command: Option<String>,
    pub note: Option<String>,
    #[serde(default)]
    pub format_label: Option<String>,
    #[serde(default)]
    pub format_detail: Option<String>,
    #[serde(default)]
    pub format_read_only: bool,
    #[serde(default)]
    pub unsupported_reason: Option<String>,
}

#[derive(Debug, Error)]
enum ReadBlockError {
    #[error("检测到 QCOW2 压缩簇，无法在免启动 VM 模式下直接读取扇区")]
    Qcow2CompressedCluster,
    #[error("读取偏移 {offset} 超出镜像范围 ({size})")]
    OutOfBounds { offset: u64, size: u64 },
    #[error("I/O 读取错误: {0}")]
    Io(#[from] io::Error),
    #[error("QCOW2 元数据无效: {0}")]
    InvalidQcow2(String),
}

trait BlockReader {
    fn size_bytes(&self) -> u64;
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), ReadBlockError>;
}

struct RawFileReader {
    file: File,
    size: u64,
    sector_size: u32,
    aligned_reads: bool,
}

impl RawFileReader {
    fn new(file: File, size: u64) -> Self {
        Self {
            file,
            size,
            sector_size: 512,
            aligned_reads: false,
        }
    }

    #[cfg(target_os = "windows")]
    fn new_raw_device(file: File, size: u64, sector_size: u32) -> Self {
        let align = if sector_size >= 512 && sector_size.is_power_of_two() {
            sector_size
        } else {
            512
        };
        Self {
            file,
            size,
            sector_size: align,
            aligned_reads: true,
        }
    }
}

thread_local! {
    static ALIGN_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl BlockReader for RawFileReader {
    fn size_bytes(&self) -> u64 {
        self.size
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), ReadBlockError> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(ReadBlockError::OutOfBounds {
                offset,
                size: self.size,
            })?;
        if end > self.size {
            return Err(ReadBlockError::OutOfBounds {
                offset,
                size: self.size,
            });
        }
        if buf.is_empty() {
            return Ok(());
        }
        if !self.aligned_reads {
            read_exact_at_file(&self.file, buf, offset)?;
            return Ok(());
        }

        let align = u64::from(self.sector_size.max(512));
        let aligned_start = (offset / align) * align;
        let aligned_end = end
            .checked_add(align - 1)
            .map(|v| (v / align) * align)
            .ok_or(ReadBlockError::OutOfBounds {
                offset,
                size: self.size,
            })?;
        let read_len = usize::try_from(aligned_end - aligned_start).map_err(|_| {
            ReadBlockError::OutOfBounds {
                offset,
                size: self.size,
            }
        })?;
        if aligned_start == offset && read_len == buf.len() {
            read_exact_at_file(&self.file, buf, offset)?;
            return Ok(());
        }
        let head_skip = (offset - aligned_start) as usize;
        ALIGN_BUF.with(|cell| {
            let mut scratch = cell.borrow_mut();
            if scratch.len() < read_len {
                scratch.resize(read_len, 0);
            }
            let res = read_exact_at_file(&self.file, &mut scratch[..read_len], aligned_start);
            if res.is_ok() {
                buf.copy_from_slice(&scratch[head_skip..head_skip + buf.len()]);
            }
            if scratch.capacity() > 256 * 1024 {
                scratch.clear();
                scratch.shrink_to(64 * 1024);
            }
            res
        })?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Qcow2Header {
    version: u32,
    backing_file: Option<String>,
    cluster_bits: u32,
    cluster_size: u64,
    virtual_size: u64,
    crypt_method: u32,
    l1_size: u32,
    l1_table_offset: u64,
    extended_l2: bool,
}

struct Qcow2Reader {
    file: File,
    file_len: u64,
    header: Qcow2Header,
    backing: Option<Box<dyn BlockReader>>,
}

impl Qcow2Reader {
    fn open(path: &Path, depth: usize) -> std::result::Result<Self, ReadBlockError> {
        if depth > QCOW2_MAX_BACKING_DEPTH {
            return Err(ReadBlockError::InvalidQcow2(
                "backing_file 嵌套层级过深".to_string(),
            ));
        }

        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 72 {
            return Err(ReadBlockError::InvalidQcow2(
                "文件长度小于 QCOW2 头最小长度".to_string(),
            ));
        }

        let mut hdr = [0u8; 104];
        let to_read = (file_len as usize).min(hdr.len());
        read_exact_at_file(&file, &mut hdr[..to_read], 0)?;

        if hdr[0..4] != QCOW2_MAGIC {
            return Err(ReadBlockError::InvalidQcow2("缺少 QFI\\xfb 魔数".to_string()));
        }

        let version = be_u32(&hdr, 4);
        if version != 2 && version != 3 {
            return Err(ReadBlockError::InvalidQcow2(format!(
                "不支持的 QCOW2 版本: {version}"
            )));
        }

        let backing_file_offset = be_u64(&hdr, 8);
        let backing_file_size = be_u32(&hdr, 16);
        let cluster_bits = be_u32(&hdr, 20);
        if !(9..=21).contains(&cluster_bits) {
            return Err(ReadBlockError::InvalidQcow2(format!(
                "无效的 cluster_bits: {cluster_bits}"
            )));
        }
        let cluster_size = 1u64 << cluster_bits;
        let virtual_size = be_u64(&hdr, 24);
        let crypt_method = be_u32(&hdr, 32);
        let l1_size = be_u32(&hdr, 36);
        let l1_table_offset = be_u64(&hdr, 40);

        let incompatible_features = if version >= 3 && to_read >= 80 {
            be_u64(&hdr, 72)
        } else {
            0
        };
        let extended_l2 = (incompatible_features & QCOW2_INCOMPAT_EXTL2) != 0;

        let backing_file = if backing_file_offset != 0 && backing_file_size > 0 {
            let max_len = (backing_file_size as usize).min(4096);
            if backing_file_offset
                .checked_add(max_len as u64)
                .is_some_and(|end| end <= file_len)
            {
                let mut bf_buf = vec![0u8; max_len];
                read_exact_at_file(&file, &mut bf_buf, backing_file_offset)?;
                Some(String::from_utf8_lossy(&bf_buf).to_string())
            } else {
                None
            }
        } else {
            None
        };

        let backing = match backing_file.as_deref() {
            Some(bf_raw) => {
                let bf_path = Path::new(bf_raw);
                let resolved = if bf_path.is_absolute() {
                    bf_path.to_path_buf()
                } else {
                    path.parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(bf_path)
                };
                if resolved.is_file() {
                    Some(open_image_reader_with_depth(&resolved, depth + 1)?)
                } else {
                    None
                }
            }
            None => None,
        };

        Ok(Self {
            file,
            file_len,
            header: Qcow2Header {
                version,
                backing_file,
                cluster_bits,
                cluster_size,
                virtual_size,
                crypt_method,
                l1_size,
                l1_table_offset,
                extended_l2,
            },
            backing,
        })
    }

    fn read_backing_or_zero(&self, offset: u64, out: &mut [u8]) -> std::result::Result<(), ReadBlockError> {
        if let Some(ref backing) = self.backing {
            let bsize = backing.size_bytes();
            if offset < bsize {
                let avail = ((bsize - offset) as usize).min(out.len());
                backing.read_exact_at(offset, &mut out[..avail])?;
                if avail < out.len() {
                    out[avail..].fill(0);
                }
                return Ok(());
            }
        }
        out.fill(0);
        Ok(())
    }

    fn read_cluster_slice(&self, guest_off: u64, out: &mut [u8]) -> std::result::Result<(), ReadBlockError> {
        let cluster_bits = self.header.cluster_bits;
        let cluster_size = self.header.cluster_size;
        let l2_entry_bytes_shift = if self.header.extended_l2 { 4 } else { 3 };
        let l2_bits = cluster_bits - l2_entry_bytes_shift;
        let l2_entries_mask = (1u64 << l2_bits) - 1;

        let l2_index = (guest_off >> cluster_bits) & l2_entries_mask;
        let l1_index = guest_off >> (cluster_bits + l2_bits);
        let offset_in_cluster = guest_off & (cluster_size - 1);

        if l1_index >= self.header.l1_size as u64 {
            return self.read_backing_or_zero(guest_off, out);
        }

        let l1_byte_off = l1_index
            .checked_mul(8)
            .ok_or_else(|| ReadBlockError::InvalidQcow2("L1 索引溢出".to_string()))?;
        let l1_entry_off = self
            .header
            .l1_table_offset
            .checked_add(l1_byte_off)
            .ok_or_else(|| ReadBlockError::InvalidQcow2("L1 偏移溢出".to_string()))?;
        if l1_entry_off
            .checked_add(8)
            .is_none_or(|end| end > self.file_len)
        {
            return self.read_backing_or_zero(guest_off, out);
        }

        let mut entry_buf = [0u8; 8];
        read_exact_at_file(&self.file, &mut entry_buf, l1_entry_off)?;
        let l1_entry = u64::from_be_bytes(entry_buf);
        let l2_table_offset = l1_entry & 0x00ff_ffff_ffff_fe00;
        if l2_table_offset == 0 {
            return self.read_backing_or_zero(guest_off, out);
        }

        let l2_entry_size = if self.header.extended_l2 { 16u64 } else { 8u64 };
        let l2_byte_off = l2_index
            .checked_mul(l2_entry_size)
            .ok_or_else(|| ReadBlockError::InvalidQcow2("L2 索引溢出".to_string()))?;
        let l2_entry_off = l2_table_offset
            .checked_add(l2_byte_off)
            .ok_or_else(|| ReadBlockError::InvalidQcow2("L2 偏移溢出".to_string()))?;
        if l2_entry_off
            .checked_add(8)
            .is_none_or(|end| end > self.file_len)
        {
            return self.read_backing_or_zero(guest_off, out);
        }

        read_exact_at_file(&self.file, &mut entry_buf, l2_entry_off)?;
        let l2_entry = u64::from_be_bytes(entry_buf);

        if (l2_entry & QCOW2_OFLAG_COMPRESSED) != 0 {
            return Err(ReadBlockError::Qcow2CompressedCluster);
        }

        let host_cluster_offset = l2_entry & 0x00ff_ffff_ffff_fe00;
        // Standard L2 bit 0: reads as all zeroes (v3).
        if (l2_entry & 1) != 0 {
            out.fill(0);
            return Ok(());
        }
        if host_cluster_offset == 0 {
            return self.read_backing_or_zero(guest_off, out);
        }

        let phys_off = host_cluster_offset
            .checked_add(offset_in_cluster)
            .ok_or_else(|| ReadBlockError::InvalidQcow2("物理簇偏移溢出".to_string()))?;
        if phys_off
            .checked_add(out.len() as u64)
            .is_none_or(|end| end > self.file_len)
        {
            // QCOW2 sparse files may omit trailing zero tail of a cluster on host.
            if phys_off >= self.file_len {
                out.fill(0);
                return Ok(());
            }
            let avail = (self.file_len - phys_off) as usize;
            read_exact_at_file(&self.file, &mut out[..avail], phys_off)?;
            out[avail..].fill(0);
            return Ok(());
        }

        read_exact_at_file(&self.file, out, phys_off)?;
        Ok(())
    }
}

impl BlockReader for Qcow2Reader {
    fn size_bytes(&self) -> u64 {
        self.header.virtual_size
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), ReadBlockError> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(ReadBlockError::OutOfBounds {
                offset,
                size: self.header.virtual_size,
            })?;
        if end > self.header.virtual_size {
            return Err(ReadBlockError::OutOfBounds {
                offset,
                size: self.header.virtual_size,
            });
        }

        let mut pos = 0usize;
        while pos < buf.len() {
            let cur_off = offset + pos as u64;
            let in_cluster = cur_off & (self.header.cluster_size - 1);
            let chunk = ((self.header.cluster_size - in_cluster) as usize).min(buf.len() - pos);
            self.read_cluster_slice(cur_off, &mut buf[pos..pos + chunk])?;
            pos += chunk;
        }
        Ok(())
    }
}

fn open_image_reader_with_depth(
    path: &Path,
    depth: usize,
) -> std::result::Result<Box<dyn BlockReader>, ReadBlockError> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut magic = [0u8; 4];
    if size >= 4 && read_exact_at_file(&file, &mut magic, 0).is_ok() && magic == QCOW2_MAGIC {
        let reader = Qcow2Reader::open(path, depth)?;
        return Ok(Box::new(reader));
    }
    Ok(Box::new(RawFileReader::new(file, size)))
}

#[derive(Debug, Clone)]
struct SysfsPartitionInfo {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    name: String,
    node: String,
    index: u32,
    start_offset_bytes: u64,
    size_bytes: u64,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
struct SysfsDiskInfo {
    name: String,
    dev_path: String,
    size_bytes: u64,
    sector_size: u32,
    physical_sector_size: u32,
    model: Option<String>,
    vendor: Option<String>,
    removable: bool,
    usb_external: bool,
    read_only: bool,
    partitions: Vec<SysfsPartitionInfo>,
}

/// Scans host block devices and optional `extra_paths` disk images
/// without booting a QEMU VM.
pub fn list_disks(extra_paths: &[PathBuf]) -> Result<Vec<DiscoveredDisk>> {
    #[cfg(target_os = "linux")]
    let mut disks = scan_sysfs_disks(Path::new("/sys/block"), Path::new("/dev"))?;
    #[cfg(target_os = "windows")]
    let mut disks = scan_windows_physical_disks()?;
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let mut disks = Vec::new();
    let mut seen_canonical: HashSet<PathBuf> = disks
        .iter()
        .filter_map(|d| fs::canonicalize(&d.path).ok())
        .collect();
    let mut seen_raw: HashSet<String> = disks.iter().map(|d| d.path.clone()).collect();

    for path in extra_paths {
        let raw_str = path.to_string_lossy().to_string();
        if let Ok(canon) = fs::canonicalize(path) {
            if seen_canonical.contains(&canon) {
                continue;
            }
            seen_canonical.insert(canon);
        } else if seen_raw.contains(&raw_str) {
            continue;
        }
        seen_raw.insert(raw_str);

        match inspect_disk_path(path) {
            Ok(inspected) => disks.push(inspected),
            Err(err) => {
                // Only fail when an explicitly requested path does not exist at all;
                // an existing but malformed/corrupted image degrades to a warning entry
                // so a single bad file never breaks `list_disks` or `/api/v1/disks`.
                if let Ok(meta) = fs::symlink_metadata(path) {
                    warn!(path = %path.display(), error = %err, "探测磁盘镜像失败，降级返回告警条目");
                    let name = path
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.to_string_lossy().to_string());
                    let ext_lower = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|s| s.to_ascii_lowercase())
                        .unwrap_or_default();
                    let kind = if is_block_device_meta(&meta) {
                        DiskKind::BlockDevice
                    } else if ext_lower == "qcow2" {
                        DiskKind::Qcow2Image
                    } else if ext_lower == "dmg" {
                        DiskKind::DmgImage
                    } else if ext_lower == "vmdk" {
                        DiskKind::VmdkImage
                    } else if ext_lower == "vhdx" {
                        DiskKind::VhdxImage
                    } else if ext_lower == "vhd" {
                        DiskKind::VhdImage
                    } else if ext_lower == "iso" {
                        DiskKind::IsoImage
                    } else if ext_lower == "cdr" {
                        DiskKind::CdrImage
                    } else if ext_lower == "vdi" {
                        DiskKind::VdiImage
                    } else if matches!(ext_lower.as_str(), "img" | "raw" | "bin" | "dd") {
                        DiskKind::RawImage
                    } else {
                        DiskKind::ImageFile
                    };
                    disks.push(DiscoveredDisk {
                        path: path.to_string_lossy().to_string(),
                        name,
                        kind,
                        size_bytes: if meta.is_file() { meta.len() } else { 0 },
                        sector_size: 512,
                        physical_sector_size: 512,
                        is_4kn: false,
                        model: None,
                        vendor: None,
                        removable: false,
                        usb_external: false,
                        access_denied: false,
                        read_only: meta.permissions().readonly(),
                        partition_table: PartitionTableKind::Unknown,
                        has_apple_fs: false,
                        partitions: Vec::new(),
                        mount_command: None,
                        note: Some(format!("镜像解析失败（已跳过探测）: {err}")),
                        format_label: None,
                        format_detail: None,
                        format_read_only: false,
                        unsupported_reason: None,
                    });
                } else {
                    return Err(err);
                }
            }
        }
    }

    Ok(disks)
}

/// Inspects a single block device or disk image file without starting a VM.
pub fn inspect_disk_path(path: &Path) -> Result<DiscoveredDisk> {
    #[cfg(target_os = "windows")]
    if is_windows_raw_device_path(path) {
        return inspect_windows_physical_disk(path);
    }

    let meta = fs::metadata(path)
        .with_context(|| format!("无法访问目标磁盘或镜像: {}", path.display()))?;
    let display_path = path.to_string_lossy().to_string();
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| display_path.clone());

    #[cfg(target_os = "linux")]
    if is_block_device_meta(&meta) {
        let sys_name = fs::canonicalize(path)
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_else(|| name.clone());

        let sysfs_dir = Path::new("/sys/block").join(&sys_name);
        if sysfs_dir.is_dir() {
            if let Some(info) = read_sysfs_disk_entry(&sysfs_dir, &sys_name, Path::new("/dev"))? {
                return Ok(probe_sysfs_disk_with_udev(
                    info,
                    Some(display_path),
                    Path::new("/sys/block"),
                    Path::new("/run/udev/data"),
                ));
            }
        }

        let file = File::open(path)
            .with_context(|| format!("无法打开块设备 {}: 权限不足或设备忙", path.display()))?;
        let sector_size = query_block_sector_size(&file).unwrap_or(512);
        let physical_sector_size = query_block_physical_sector_size(&file)
            .unwrap_or(sector_size)
            .max(sector_size);
        let usb_external =
            path_indicates_usb(&Path::new("/sys/class/block").join(&sys_name));
        let size_bytes = query_block_size_bytes(&file).unwrap_or(0);
        let reader = RawFileReader::new(file, size_bytes);
        let mut disk = DiscoveredDisk {
            path: display_path.clone(),
            name,
            kind: DiskKind::BlockDevice,
            size_bytes,
            sector_size,
            physical_sector_size,
            is_4kn: sector_size == 4096,
            model: None,
            vendor: None,
            removable: false,
            usb_external,
            access_denied: false,
            read_only: false,
            partition_table: PartitionTableKind::Unknown,
            has_apple_fs: false,
            partitions: Vec::new(),
            mount_command: None,
            note: None,
            format_label: None,
            format_detail: None,
            format_read_only: false,
            unsupported_reason: None,
        };
        probe_reader_into_disk(&reader, &[], &mut disk);
        finalize_disk_summary(&mut disk);
        return Ok(disk);
    }

    if !meta.is_file() {
        bail!("目标既不是块设备也不是常规镜像文件: {}", path.display());
    }

    let file_len = meta.len();
    let file = File::open(path)
        .with_context(|| format!("无法打开镜像文件: {}", path.display()))?;
    let detected = probe_image_format_from_file(&file, file_len, path);
    let format_label = detected.format_label().map(str::to_string);
    let format_detail = detected.detail.clone();
    let format_read_only = detected.force_read_only;
    let unsupported_reason = detected.unsupported_reason.clone();
    let file_ro = meta.permissions().readonly();
    let effective_ro = file_ro || format_read_only;

    if detected.format == ImageFormat::Qcow2 && detected.supported {
        let qcow2 = Qcow2Reader::open(path, 0)
            .with_context(|| format!("解析 QCOW2 镜像头失败: {}", path.display()))?;
        let mut notes = Vec::new();
        if qcow2.header.crypt_method != 0 {
            notes.push("QCOW2 容器层已加密".to_string());
        }
        if let Some(ref bf) = qcow2.header.backing_file {
            if qcow2.backing.is_none() {
                notes.push(format!("依赖外部 backing_file ({bf})，当前路径未找到"));
            }
        }
        let mut disk = DiscoveredDisk {
            path: display_path,
            name,
            kind: DiskKind::Qcow2Image,
            size_bytes: qcow2.header.virtual_size,
            sector_size: 512,
            physical_sector_size: 512,
            is_4kn: false,
            model: Some(format!("QCOW2 v{}", qcow2.header.version)),
            vendor: None,
            removable: false,
            usb_external: false,
            access_denied: false,
            read_only: effective_ro,
            partition_table: PartitionTableKind::Unknown,
            has_apple_fs: false,
            partitions: Vec::new(),
            mount_command: None,
            note: if notes.is_empty() {
                None
            } else {
                Some(notes.join("; "))
            },
            format_label,
            format_detail,
            format_read_only,
            unsupported_reason,
        };
        probe_reader_into_disk(&qcow2, &[], &mut disk);
        finalize_disk_summary(&mut disk);
        return Ok(disk);
    }

    let kind = DiskKind::from_image_format(detected.format);
    let size_bytes = detected.virtual_size_hint.unwrap_or(file_len);
    let note = if let Some(ref reason) = unsupported_reason {
        Some(reason.clone())
    } else {
        match detected.format {
            ImageFormat::Dmg => Some(format!(
                "检测到 {}，将通过 QEMU dmg 驱动只读挂载",
                format_detail.as_deref().unwrap_or("UDIF DMG")
            )),
            ImageFormat::Vmdk | ImageFormat::Vhdx | ImageFormat::Vpc => format_detail.clone(),
            ImageFormat::Iso | ImageFormat::Cdr => format_detail.clone(),
            ImageFormat::Raw => format_detail.clone(),
            _ => None,
        }
    };

    let mut disk = DiscoveredDisk {
        path: display_path,
        name,
        kind,
        size_bytes,
        sector_size: 512,
        physical_sector_size: 512,
        is_4kn: false,
        model: format_detail.clone(),
        vendor: None,
        removable: false,
        usb_external: false,
        access_denied: false,
        read_only: effective_ro,
        partition_table: PartitionTableKind::Unknown,
        has_apple_fs: false,
        partitions: Vec::new(),
        mount_command: None,
        note,
        format_label,
        format_detail,
        format_read_only,
        unsupported_reason,
    };

    // Only probe raw sector layout for actual raw/optical images; container formats
    // (UDIF DMG, VMDK, VHDX, VHD, encrypted/unsupported containers) are decoded by QEMU.
    if detected.supported
        && matches!(
            detected.format,
            ImageFormat::Raw | ImageFormat::Iso | ImageFormat::Cdr
        )
    {
        let reader = RawFileReader::new(file, file_len);
        probe_reader_into_disk(&reader, &[], &mut disk);
    }

    finalize_disk_summary(&mut disk);
    Ok(disk)
}

#[cfg(target_os = "linux")]
fn should_include_sysfs_block_device(sys_block_root: &Path, name: &str) -> bool {
    if name.starts_with("loop") {
        // SPEC §2.5: include loopN only when `/sys/block/loopN/loop/backing_file` exists and is non-empty.
        return read_trimmed_file(&sys_block_root.join(name).join("loop/backing_file")).is_some();
    }
    let excluded_prefixes = [
        "ram", "zram", "dm-", "sr", "md", "nbd", "fd", "brd", "pktcdvd",
    ];
    if excluded_prefixes.iter().any(|p| name.starts_with(p)) {
        return false;
    }
    let allowed_prefixes = ["sd", "nvme", "vd", "hd", "mmcblk", "xvd"];
    allowed_prefixes.iter().any(|p| name.starts_with(p))
}

#[cfg(target_os = "linux")]
fn scan_sysfs_disks(sys_block_root: &Path, dev_root: &Path) -> Result<Vec<DiscoveredDisk>> {
    scan_sysfs_disks_with_udev(sys_block_root, dev_root, Path::new("/run/udev/data"))
}

#[cfg(target_os = "linux")]
fn scan_sysfs_disks_with_udev(
    sys_block_root: &Path,
    dev_root: &Path,
    udev_data_root: &Path,
) -> Result<Vec<DiscoveredDisk>> {
    if !sys_block_root.is_dir() {
        return Ok(Vec::new());
    }

    let mut entries: Vec<String> = fs::read_dir(sys_block_root)
        .with_context(|| format!("读取 {} 失败", sys_block_root.display()))?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| should_include_sysfs_block_device(sys_block_root, name))
        .collect();
    entries.sort();

    let mut out = Vec::new();
    for dev_name in entries {
        let dir = sys_block_root.join(&dev_name);
        match read_sysfs_disk_entry(&dir, &dev_name, dev_root) {
            Ok(Some(info)) => out.push(probe_sysfs_disk_with_udev(
                info,
                None,
                sys_block_root,
                udev_data_root,
            )),
            Ok(None) => {}
            Err(err) => {
                debug!(device = %dev_name, error = %err, "跳过不可读取的 sysfs 块设备");
            }
        }
    }
    Ok(out)
}

#[cfg(target_os = "linux")]
fn read_sysfs_disk_entry(
    sys_dir: &Path,
    dev_name: &str,
    dev_root: &Path,
) -> Result<Option<SysfsDiskInfo>> {
    let size_sectors = read_trimmed_file(&sys_dir.join("size"))
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    if size_sectors == 0 {
        return Ok(None);
    }

    let size_bytes = size_sectors.saturating_mul(512);
    let removable = read_trimmed_file(&sys_dir.join("removable"))
        .is_some_and(|s| s == "1");
    let usb_external = detect_usb_external(sys_dir, dev_name, removable);
    let read_only = read_trimmed_file(&sys_dir.join("ro"))
        .is_some_and(|s| s == "1");
    let model = read_trimmed_file(&sys_dir.join("device/model")).or_else(|| {
        if dev_name.starts_with("loop") {
            read_trimmed_file(&sys_dir.join("loop/backing_file"))
                .map(|bf| format!("loop ({bf})"))
        } else {
            None
        }
    });
    let vendor = read_trimmed_file(&sys_dir.join("device/vendor"));
    let sector_size = read_trimmed_file(&sys_dir.join("queue/logical_block_size"))
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&sz| sz == 512 || sz == 4096)
        .unwrap_or(512);
    let physical_sector_size = read_trimmed_file(&sys_dir.join("queue/physical_block_size"))
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&sz| sz >= 512 && sz.is_power_of_two())
        .unwrap_or(sector_size)
        .max(sector_size);

    let mut partitions = Vec::new();
    if let Ok(read_dir) = fs::read_dir(sys_dir) {
        let mut part_entries: Vec<(u32, SysfsPartitionInfo)> = Vec::new();
        for entry in read_dir.filter_map(|e| e.ok()) {
            let Some(part_name) = entry.file_name().into_string().ok() else {
                continue;
            };
            if !part_name.starts_with(dev_name) || part_name == dev_name {
                continue;
            }
            let part_dir = entry.path();
            let part_idx = match read_trimmed_file(&part_dir.join("partition"))
                .and_then(|s| s.parse::<u32>().ok())
            {
                Some(idx) => idx,
                None => continue,
            };
            let start_sectors = read_trimmed_file(&part_dir.join("start"))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let psize_sectors = read_trimmed_file(&part_dir.join("size"))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            part_entries.push((
                part_idx,
                SysfsPartitionInfo {
                    node: dev_root.join(&part_name).to_string_lossy().to_string(),
                    name: part_name,
                    index: part_idx,
                    start_offset_bytes: start_sectors.saturating_mul(512),
                    size_bytes: psize_sectors.saturating_mul(512),
                },
            ));
        }
        part_entries.sort_by_key(|(idx, _)| *idx);
        partitions = part_entries.into_iter().map(|(_, p)| p).collect();
    }

    Ok(Some(SysfsDiskInfo {
        dev_path: dev_root.join(dev_name).to_string_lossy().to_string(),
        name: dev_name.to_string(),
        size_bytes,
        sector_size,
        physical_sector_size,
        model,
        vendor,
        removable,
        usb_external,
        read_only,
        partitions,
    }))
}

#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct UdevBlockProps {
    part_table_type: Option<String>,
    part_entry_type: Option<String>,
    part_entry_uuid: Option<String>,
    part_entry_name: Option<String>,
    fs_type: Option<String>,
    fs_version: Option<String>,
    fs_label: Option<String>,
}

#[cfg(target_os = "linux")]
fn decode_udev_escaped(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1] == b'x' {
            if let Ok(val) = u8::from_str_radix(&raw[i + 2..i + 4], 16) {
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

#[cfg(target_os = "linux")]
fn read_udev_block_props(sys_dir: &Path, udev_data_root: &Path) -> Option<UdevBlockProps> {
    let dev_num = read_trimmed_file(&sys_dir.join("dev"))?;
    let data_path = udev_data_root.join(format!("b{dev_num}"));
    let content = fs::read_to_string(data_path).ok()?;
    let mut props = UdevBlockProps::default();
    for line in content.lines() {
        let Some(kv) = line.strip_prefix("E:") else {
            continue;
        };
        let Some((k, v)) = kv.split_once('=') else {
            continue;
        };
        let val = decode_udev_escaped(v);
        if val.is_empty() {
            continue;
        }
        match k {
            "ID_PART_TABLE_TYPE" => props.part_table_type = Some(val),
            "ID_PART_ENTRY_TYPE" => props.part_entry_type = Some(val.to_ascii_uppercase()),
            "ID_PART_ENTRY_UUID" => props.part_entry_uuid = Some(val.to_ascii_uppercase()),
            "ID_PART_ENTRY_NAME" => props.part_entry_name = Some(val),
            "ID_FS_TYPE" => props.fs_type = Some(val.to_ascii_lowercase()),
            "ID_FS_VERSION" => props.fs_version = Some(val),
            "ID_FS_LABEL_ENC" => props.fs_label = Some(val),
            "ID_FS_LABEL" if props.fs_label.is_none() => props.fs_label = Some(val),
            _ => {}
        }
    }
    Some(props)
}

#[cfg(target_os = "linux")]
fn udev_fs_label_and_kind(
    props: &UdevBlockProps,
    part_type_kind: AppleFsKind,
) -> (AppleFsKind, Option<String>) {
    if let Some(ref fs_type) = props.fs_type {
        match fs_type.as_str() {
            "apfs" => return (AppleFsKind::Apfs, Some("APFS".to_string())),
            "hfsplus" | "hfs" | "hfsx" => return (AppleFsKind::HfsPlus, Some("HFS+".to_string())),
            "vfat" => {
                if part_type_kind == AppleFsKind::Efi {
                    return (AppleFsKind::Efi, Some("EFI".to_string()));
                }
                let ver_label = props
                    .fs_version
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| v.to_ascii_uppercase().starts_with("FAT"))
                    .map(|v| v.to_ascii_uppercase());
                return (
                    AppleFsKind::Unknown,
                    Some(ver_label.unwrap_or_else(|| "FAT32".to_string())),
                );
            }
            "exfat" => return (AppleFsKind::Unknown, Some("exFAT".to_string())),
            "ntfs" => return (AppleFsKind::Unknown, Some("NTFS".to_string())),
            "ext4" => return (AppleFsKind::Unknown, Some("ext4".to_string())),
            "ext3" => return (AppleFsKind::Unknown, Some("ext3".to_string())),
            "ext2" => return (AppleFsKind::Unknown, Some("ext2".to_string())),
            "btrfs" => return (AppleFsKind::Unknown, Some("Btrfs".to_string())),
            "xfs" => return (AppleFsKind::Unknown, Some("XFS".to_string())),
            "swap" => return (AppleFsKind::Unknown, Some("Swap".to_string())),
            other => return (part_type_kind, Some(other.to_ascii_uppercase())),
        }
    }
    match part_type_kind {
        AppleFsKind::Apfs => (AppleFsKind::Apfs, Some("APFS".to_string())),
        AppleFsKind::HfsPlus => (AppleFsKind::HfsPlus, Some("HFS+".to_string())),
        AppleFsKind::CoreStorage => (AppleFsKind::CoreStorage, Some("CoreStorage".to_string())),
        AppleFsKind::Efi => (AppleFsKind::Efi, Some("EFI".to_string())),
        AppleFsKind::Unknown => (AppleFsKind::Unknown, None),
    }
}

#[cfg(target_os = "linux")]
fn enrich_partitions_from_udev(
    disk: &mut DiscoveredDisk,
    disk_sys_dir: &Path,
    sysfs_parts: &[SysfsPartitionInfo],
    udev_data_root: &Path,
    fallback_mode: bool,
) {
    let disk_props = read_udev_block_props(disk_sys_dir, udev_data_root);
    if disk.partition_table == PartitionTableKind::Unknown {
        if let Some(ref dp) = disk_props {
            if let Some(ref pt) = dp.part_table_type {
                disk.partition_table = match pt.to_ascii_lowercase().as_str() {
                    "gpt" => PartitionTableKind::Gpt,
                    "dos" | "mbr" => PartitionTableKind::Mbr,
                    _ => PartitionTableKind::Unknown,
                };
            }
        }
    }

    if disk.partitions.is_empty() {
        if let Some(ref dp) = disk_props {
            if dp.fs_type.is_some() {
                let (fs_kind, label_opt) = udev_fs_label_and_kind(dp, AppleFsKind::Unknown);
                if let Some(fs_label) = label_opt {
                    let sector_sz = u64::from(disk.sector_size.max(512));
                    let total_sectors = disk.size_bytes / sector_sz;
                    disk.partitions.push(DiscoveredPartition {
                        index: 1,
                        node: Some(disk.path.clone()),
                        name: dp.fs_label.clone().or_else(|| dp.part_entry_name.clone()),
                        type_guid: None,
                        part_guid: None,
                        mbr_type: None,
                        start_lba: 0,
                        end_lba: total_sectors.saturating_sub(1),
                        start_offset_bytes: 0,
                        size_bytes: disk.size_bytes,
                        fs_kind,
                        fs_label,
                        magic_detected: None,
                        apfs_info: None,
                        hfs_info: None,
                        encrypted: None,
                    });
                    if matches!(
                        fs_kind,
                        AppleFsKind::Apfs | AppleFsKind::HfsPlus | AppleFsKind::CoreStorage
                    ) {
                        disk.has_apple_fs = true;
                    }
                }
            }
        }
        return;
    }

    for part in &mut disk.partitions {
        let Some(sp) = sysfs_parts
            .iter()
            .find(|sp| sp.index == part.index || sp.start_offset_bytes == part.start_offset_bytes)
        else {
            continue;
        };
        let part_sys_dir = disk_sys_dir.join(&sp.name);
        let Some(props) = read_udev_block_props(&part_sys_dir, udev_data_root) else {
            continue;
        };

        if fallback_mode {
            if part.type_guid.is_none() {
                part.type_guid = props.part_entry_type.clone();
            }
            if part.part_guid.is_none() {
                part.part_guid = props.part_entry_uuid.clone();
            }
            let type_kind = props
                .part_entry_type
                .as_deref()
                .map(classify_gpt_type_guid)
                .unwrap_or(AppleFsKind::Unknown);
            let (kind, label_opt) = udev_fs_label_and_kind(&props, type_kind);
            if kind != AppleFsKind::Unknown {
                part.fs_kind = kind;
            }
            if let Some(label) = label_opt {
                part.fs_label = label;
            }
            if let Some(pretty) = props.fs_label.clone().or(props.part_entry_name.clone()) {
                part.name = Some(pretty);
            }
        } else {
            if part.fs_kind == AppleFsKind::Unknown
                && (part.fs_label == "其他" || part.fs_label == "未知")
            {
                let (_kind, label_opt) = udev_fs_label_and_kind(&props, AppleFsKind::Unknown);
                if let Some(label) = label_opt {
                    part.fs_label = label;
                }
            }
            if part.name.as_deref().map(str::trim).unwrap_or("").is_empty() {
                if let Some(pretty) = props.fs_label.clone().or(props.part_entry_name.clone()) {
                    part.name = Some(pretty);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_sysfs_disk_with_udev(
    info: SysfsDiskInfo,
    override_path: Option<String>,
    sys_block_root: &Path,
    udev_data_root: &Path,
) -> DiscoveredDisk {
    let path = override_path.unwrap_or_else(|| info.dev_path.clone());
    let disk_sys_dir = sys_block_root.join(&info.name);
    let mut disk = DiscoveredDisk {
        path: path.clone(),
        name: info.name.clone(),
        kind: DiskKind::BlockDevice,
        size_bytes: info.size_bytes,
        sector_size: info.sector_size,
        physical_sector_size: info.physical_sector_size.max(info.sector_size),
        is_4kn: info.sector_size == 4096,
        model: info.model.clone(),
        vendor: info.vendor.clone(),
        removable: info.removable,
        usb_external: info.usb_external,
        access_denied: false,
        read_only: info.read_only,
        partition_table: PartitionTableKind::Unknown,
        has_apple_fs: false,
        partitions: Vec::new(),
        mount_command: None,
        note: None,
        format_label: None,
        format_detail: None,
        format_read_only: false,
        unsupported_reason: None,
    };

    match File::open(&path) {
        Ok(file) => {
            if let Some(ssz) = query_block_sector_size(&file) {
                disk.sector_size = ssz;
            }
            if let Some(pbsz) = query_block_physical_sector_size(&file) {
                disk.physical_sector_size = pbsz.max(disk.sector_size);
            } else {
                disk.physical_sector_size = disk.physical_sector_size.max(disk.sector_size);
            }
            disk.is_4kn = disk.sector_size == 4096;
            let reader = RawFileReader::new(file, disk.size_bytes);
            probe_reader_into_disk(&reader, &info.partitions, &mut disk);
            enrich_partitions_from_udev(
                &mut disk,
                &disk_sys_dir,
                &info.partitions,
                udev_data_root,
                false,
            );
        }
        Err(err) => {
            if err.kind() == io::ErrorKind::PermissionDenied {
                disk.access_denied = true;
            }
            disk.note = Some(format!(
                "无法直接读取设备扇区 ({err})；如需挂载物理块设备请使用管理员权限运行"
            ));
            disk.partitions = info
                .partitions
                .iter()
                .map(|sp| DiscoveredPartition {
                    index: sp.index,
                    node: Some(sp.node.clone()),
                    name: Some(sp.name.clone()),
                    type_guid: None,
                    part_guid: None,
                    mbr_type: None,
                    start_lba: sp.start_offset_bytes / (disk.sector_size.max(512) as u64),
                    end_lba: sp
                        .start_offset_bytes
                        .saturating_add(sp.size_bytes)
                        .saturating_sub(1)
                        / (disk.sector_size.max(512) as u64),
                    start_offset_bytes: sp.start_offset_bytes,
                    size_bytes: sp.size_bytes,
                    fs_kind: AppleFsKind::Unknown,
                    fs_label: "未探测".to_string(),
                    magic_detected: None,
                    apfs_info: None,
                    hfs_info: None,
                    encrypted: None,
                })
                .collect();
            enrich_partitions_from_udev(
                &mut disk,
                &disk_sys_dir,
                &info.partitions,
                udev_data_root,
                true,
            );
        }
    }

    finalize_disk_summary(&mut disk);
    disk
}

fn probe_reader_into_disk(
    reader: &dyn BlockReader,
    sysfs_parts: &[SysfsPartitionInfo],
    disk: &mut DiscoveredDisk,
) {
    let preferred_sectors: [u32; 2] = if disk.sector_size == 4096 {
        [4096, 512]
    } else {
        [512, 4096]
    };

    for sector_sz in preferred_sectors {
        match try_parse_gpt(reader, sector_sz) {
            Ok(Some(mut parts)) => {
                disk.sector_size = sector_sz;
                disk.partition_table = PartitionTableKind::Gpt;
                attach_sysfs_nodes(&mut parts, sysfs_parts);
                for part in &mut parts {
                    probe_partition_filesystem(reader, part, &mut disk.note);
                }
                disk.partitions = parts;
                return;
            }
            Ok(None) => {}
            Err(ReadBlockError::Qcow2CompressedCluster) => {
                append_note(
                    &mut disk.note,
                    "检测到 QCOW2 压缩簇，部分扇区需在 VM 内探测".to_string(),
                );
                return;
            }
            Err(err) => {
                debug!(path = %disk.path, sector_sz, error = %err, "GPT 解析尝试失败");
            }
        }
    }

    // Fallback to MBR if no GPT header was found.
    match try_parse_mbr(reader) {
        Ok(Some(mut parts)) => {
            disk.partition_table = PartitionTableKind::Mbr;
            attach_sysfs_nodes(&mut parts, sysfs_parts);
            for part in &mut parts {
                probe_partition_filesystem(reader, part, &mut disk.note);
            }
            disk.partitions = parts;
            return;
        }
        Ok(None) => {}
        Err(ReadBlockError::Qcow2CompressedCluster) => {
            append_note(
                &mut disk.note,
                "检测到 QCOW2 压缩簇，部分扇区需在 VM 内探测".to_string(),
            );
            return;
        }
        Err(err) => {
            debug!(path = %disk.path, error = %err, "MBR 解析尝试失败");
        }
    }

    // No GPT and no MBR: probe offset 0 as a bare volume/partition image.
    let mut bare = DiscoveredPartition {
        index: 0,
        node: None,
        name: Some("bare".to_string()),
        type_guid: None,
        part_guid: None,
        mbr_type: None,
        start_lba: 0,
        end_lba: reader.size_bytes().saturating_sub(1) / (disk.sector_size.max(512) as u64),
        start_offset_bytes: 0,
        size_bytes: reader.size_bytes(),
        fs_kind: AppleFsKind::Unknown,
        fs_label: "未知".to_string(),
        magic_detected: None,
        apfs_info: None,
        hfs_info: None,
        encrypted: None,
    };
    probe_partition_filesystem(reader, &mut bare, &mut disk.note);
    if bare.fs_kind != AppleFsKind::Unknown {
        disk.partition_table = PartitionTableKind::None;
        disk.partitions.push(bare);
    } else if !sysfs_parts.is_empty() {
        disk.partitions = sysfs_parts
            .iter()
            .map(|sp| {
                let mut p = DiscoveredPartition {
                    index: sp.index,
                    node: Some(sp.node.clone()),
                    name: Some(sp.name.clone()),
                    type_guid: None,
                    part_guid: None,
                    mbr_type: None,
                    start_lba: sp.start_offset_bytes / (disk.sector_size.max(512) as u64),
                    end_lba: sp
                        .start_offset_bytes
                        .saturating_add(sp.size_bytes)
                        .saturating_sub(1)
                        / (disk.sector_size.max(512) as u64),
                    start_offset_bytes: sp.start_offset_bytes,
                    size_bytes: sp.size_bytes,
                    fs_kind: AppleFsKind::Unknown,
                    fs_label: "未知".to_string(),
                    magic_detected: None,
                    apfs_info: None,
                    hfs_info: None,
                    encrypted: None,
                };
                probe_partition_filesystem(reader, &mut p, &mut disk.note);
                p
            })
            .collect();
    }
}

fn attach_sysfs_nodes(parts: &mut [DiscoveredPartition], sysfs_parts: &[SysfsPartitionInfo]) {
    if sysfs_parts.is_empty() {
        return;
    }
    for part in parts {
        if let Some(sp) = sysfs_parts
            .iter()
            .find(|sp| sp.start_offset_bytes == part.start_offset_bytes || sp.index == part.index)
        {
            part.node = Some(sp.node.clone());
        }
    }
}

fn try_parse_gpt(
    reader: &dyn BlockReader,
    sector_size: u32,
) -> std::result::Result<Option<Vec<DiscoveredPartition>>, ReadBlockError> {
    let hdr_offset = sector_size as u64;
    if reader.size_bytes() < hdr_offset + 92 {
        return Ok(None);
    }

    let mut hdr = [0u8; 92];
    reader.read_exact_at(hdr_offset, &mut hdr)?;
    if &hdr[0..8] != GPT_SIGNATURE {
        return Ok(None);
    }

    let header_size = le_u32(&hdr, 12);
    let my_lba = le_u64(&hdr, 24);
    let part_entry_lba = le_u64(&hdr, 72);
    let num_entries = le_u32(&hdr, 80);
    let entry_size = le_u32(&hdr, 84);

    if header_size < 92 || my_lba != 1 || entry_size < 128 || entry_size > 4096 {
        return Ok(None);
    }

    let count = (num_entries as usize).min(GPT_MAX_ENTRIES_READ);
    let entry_sz = entry_size as usize;
    let table_offset = part_entry_lba
        .checked_mul(sector_size as u64)
        .ok_or_else(|| ReadBlockError::OutOfBounds {
            offset: u64::MAX,
            size: reader.size_bytes(),
        })?;

    let avail_bytes = reader.size_bytes().saturating_sub(table_offset);
    let readable_count = (avail_bytes / (entry_sz as u64)).min(count as u64) as usize;
    if readable_count == 0 {
        return Ok(Some(Vec::new()));
    }

    // Batch-read GPT entries (up to 32 KiB per read: 256 standard 128B entries in a single I/O).
    let batch_cap = ((256 * 128) / entry_sz).clamp(1, 256);
    let mut table_buf = vec![0u8; readable_count.min(batch_cap) * entry_sz];
    let mut out = Vec::new();

    let mut base_idx = 0usize;
    while base_idx < readable_count {
        let batch_n = (readable_count - base_idx).min(batch_cap);
        let batch_bytes = batch_n * entry_sz;
        let Some(rel_off) = (base_idx as u64).checked_mul(entry_sz as u64) else {
            break;
        };
        let Some(batch_off) = table_offset.checked_add(rel_off) else {
            break;
        };
        let batch_slice = &mut table_buf[..batch_bytes];
        reader.read_exact_at(batch_off, batch_slice)?;

        for (j, entry_buf) in batch_slice.chunks_exact(entry_sz).enumerate() {
            let i = base_idx + j;
            let type_guid = parse_mixed_endian_guid(&entry_buf[0..16]);
            if type_guid == ZERO_GUID {
                continue;
            }
            let part_guid = parse_mixed_endian_guid(&entry_buf[16..32]);
            let start_lba = le_u64(entry_buf, 32);
            let end_lba = le_u64(entry_buf, 40);
            if end_lba < start_lba {
                continue;
            }

            let Some(sector_count) = (end_lba - start_lba).checked_add(1) else {
                continue;
            };
            let Some(start_offset_bytes) = start_lba.checked_mul(sector_size as u64) else {
                continue;
            };
            let Some(size_bytes) = sector_count.checked_mul(sector_size as u64) else {
                continue;
            };
            let part_name = decode_utf16le_name(&entry_buf[56..128]);
            let fs_kind = classify_gpt_type_guid(&type_guid);

            out.push(DiscoveredPartition {
                index: (i as u32) + 1,
                node: None,
                name: part_name,
                type_guid: Some(type_guid),
                part_guid: Some(part_guid),
                mbr_type: None,
                start_lba,
                end_lba,
                start_offset_bytes,
                size_bytes,
                fs_kind,
                fs_label: fs_kind.label().to_string(),
                magic_detected: None,
                apfs_info: None,
                hfs_info: None,
                encrypted: None,
            });
        }
        base_idx += batch_n;
    }

    Ok(Some(out))
}

fn try_parse_mbr(
    reader: &dyn BlockReader,
) -> std::result::Result<Option<Vec<DiscoveredPartition>>, ReadBlockError> {
    if reader.size_bytes() < 512 {
        return Ok(None);
    }
    let mut mbr = [0u8; 512];
    reader.read_exact_at(0, &mut mbr)?;
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Ok(None);
    }

    let mut out = Vec::new();
    let mut has_protective = false;
    for i in 0..4 {
        let base = 446 + i * 16;
        let part_type = mbr[base + 4];
        let start_lba = le_u32(&mbr, base + 8) as u64;
        let sectors = le_u32(&mbr, base + 12) as u64;
        if part_type == 0 || sectors == 0 {
            continue;
        }
        if part_type == 0xEE {
            has_protective = true;
            continue;
        }
        let fs_kind = match part_type {
            0xAF => AppleFsKind::HfsPlus,
            0xAC => AppleFsKind::CoreStorage,
            0xEF => AppleFsKind::Efi,
            _ => AppleFsKind::Unknown,
        };
        let end_lba = start_lba.saturating_add(sectors).saturating_sub(1);
        out.push(DiscoveredPartition {
            index: (i as u32) + 1,
            node: None,
            name: None,
            type_guid: None,
            part_guid: None,
            mbr_type: Some(part_type),
            start_lba,
            end_lba,
            start_offset_bytes: start_lba.saturating_mul(512),
            size_bytes: sectors.saturating_mul(512),
            fs_kind,
            fs_label: fs_kind.label().to_string(),
            magic_detected: None,
            apfs_info: None,
            hfs_info: None,
            encrypted: None,
        });
    }

    if out.is_empty() && !has_protective {
        return Ok(None);
    }
    if out.is_empty() {
        return Ok(None);
    }
    Ok(Some(out))
}

fn probe_partition_filesystem(
    reader: &dyn BlockReader,
    part: &mut DiscoveredPartition,
    disk_note: &mut Option<String>,
) {
    let base = part.start_offset_bytes;

    // 1. Probe APFS container superblock (`NXSB` at offset 32).
    if base
        .checked_add(144)
        .is_some_and(|end| end <= reader.size_bytes())
    {
        let mut nx_buf = [0u8; 144];
        match reader.read_exact_at(base, &mut nx_buf) {
            Ok(()) => {
                if &nx_buf[32..36] == b"NXSB" {
                    let block_size = le_u32(&nx_buf, 36);
                    let block_count = le_u64(&nx_buf, 40);
                    let nx_flags = le_u64(&nx_buf, 136);
                    let uuid = format_be_uuid(&nx_buf[72..88]);
                    part.fs_kind = AppleFsKind::Apfs;
                    part.fs_label = "APFS".to_string();
                    part.magic_detected = Some("NXSB".to_string());
                    part.apfs_info = Some(ApfsContainerProbe {
                        block_size,
                        block_count,
                        uuid: Some(uuid),
                        nx_flags,
                    });
                    return;
                }
            }
            Err(ReadBlockError::Qcow2CompressedCluster) => {
                append_note(
                    disk_note,
                    "检测到 QCOW2 压缩簇，部分扇区需在 VM 内探测".to_string(),
                );
                return;
            }
            Err(err) => {
                warn!(offset = base, error = %err, "读取分区前部扇区探测 APFS 失败");
            }
        }
    }

    // 2. Probe HFS+ / HFSX volume header (`H+` / `HX` at offset 1024).
    if let Some(hfs_off) = base.checked_add(1024) {
        if hfs_off
            .checked_add(52)
            .is_some_and(|end| end <= reader.size_bytes())
        {
            let mut hfs_buf = [0u8; 52];
            match reader.read_exact_at(hfs_off, &mut hfs_buf) {
                Ok(()) => {
                    let sig = &hfs_buf[0..2];
                    if sig == b"H+" || sig == b"HX" {
                        let sig_str = if sig == b"H+" { "H+" } else { "HX" }.to_string();
                        let version = be_u16(&hfs_buf, 2);
                        let block_size = be_u32(&hfs_buf, 40);
                        let total_blocks = be_u32(&hfs_buf, 44);
                        part.fs_kind = AppleFsKind::HfsPlus;
                        part.fs_label = if sig == b"HX" {
                            "HFSX".to_string()
                        } else {
                            "HFS+".to_string()
                        };
                        part.magic_detected = Some(sig_str.clone());
                        part.hfs_info = Some(HfsProbe {
                            signature: sig_str,
                            version,
                            block_size,
                            total_blocks,
                        });
                        return;
                    }
                }
                Err(ReadBlockError::Qcow2CompressedCluster) => {
                    append_note(
                        disk_note,
                        "检测到 QCOW2 压缩簇，部分扇区需在 VM 内探测".to_string(),
                    );
                    return;
                }
                Err(err) => {
                    warn!(offset = hfs_off, error = %err, "读取分区 +1024 字节探测 HFS+ 失败");
                }
            }
        }
    }

    if part.fs_kind == AppleFsKind::CoreStorage {
        part.fs_label = "CoreStorage".to_string();
    }
}

fn finalize_disk_summary(disk: &mut DiscoveredDisk) {
    if disk.physical_sector_size < disk.sector_size {
        disk.physical_sector_size = disk.sector_size;
    }
    disk.is_4kn = disk.sector_size == 4096;
    if disk.format_read_only {
        disk.read_only = true;
    }

    disk.has_apple_fs = disk
        .partitions
        .iter()
        .any(|p| p.fs_kind.is_mountable_apple());

    if disk.unsupported_reason.is_some() {
        disk.mount_command = None;
    } else if disk.has_apple_fs || disk.kind == DiskKind::DmgImage {
        #[cfg(target_os = "windows")]
        {
            let quoted = format!("\"{}\"", disk.path);
            if disk.format_read_only || disk.read_only {
                disk.mount_command = Some(format!("anymacfs-cli mount --read-only {quoted} M:"));
            } else {
                disk.mount_command = Some(format!("anymacfs-cli mount {quoted} M:"));
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let quoted = shell_quote(&disk.path);
            if disk.format_read_only || disk.read_only {
                disk.mount_command = Some(format!("anymacfs mount --read-only {quoted} /mnt/apfs"));
            } else {
                disk.mount_command = Some(format!("anymacfs mount {quoted} /mnt/apfs"));
            }
        }
    }
}

/// Parses a 16-byte UEFI/GPT mixed-endian GUID into canonical uppercase string form
/// (`XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX`).
pub fn parse_mixed_endian_guid(bytes: &[u8]) -> String {
    if bytes.len() < 16 {
        return ZERO_GUID.to_string();
    }
    let d1 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let d2 = u16::from_le_bytes([bytes[4], bytes[5]]);
    let d3 = u16::from_le_bytes([bytes[6], bytes[7]]);
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        d1,
        d2,
        d3,
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

fn format_be_uuid(bytes: &[u8]) -> String {
    if bytes.len() < 16 {
        return ZERO_GUID.to_string();
    }
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

fn classify_gpt_type_guid(guid: &str) -> AppleFsKind {
    if guid.eq_ignore_ascii_case(APFS_CONTAINER_TYPE_GUID) {
        AppleFsKind::Apfs
    } else if guid.eq_ignore_ascii_case(HFS_PLUS_TYPE_GUID) {
        AppleFsKind::HfsPlus
    } else if guid.eq_ignore_ascii_case(CORESTORAGE_TYPE_GUID) {
        AppleFsKind::CoreStorage
    } else if guid.eq_ignore_ascii_case(EFI_SYSTEM_TYPE_GUID) {
        AppleFsKind::Efi
    } else {
        AppleFsKind::Unknown
    }
}

fn decode_utf16le_name(bytes: &[u8]) -> Option<String> {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        let val = u16::from_le_bytes([chunk[0], chunk[1]]);
        if val == 0 {
            break;
        }
        units.push(val);
    }
    if units.is_empty() {
        None
    } else {
        Some(String::from_utf16_lossy(&units))
    }
}

/// Formats discovered disks into a human-readable Chinese summary table without emojis.
pub fn format_disk_table(disks: &[DiscoveredDisk]) -> String {
    if disks.is_empty() {
        return "未发现可用的物理磁盘或指定的磁盘镜像。".to_string();
    }

    let mut out = String::new();
    out.push_str(&format!(
        "共发现 {} 个磁盘/镜像（免启动 VM 扫描）:\n",
        disks.len()
    ));
    out.push_str("--------------------------------------------------------------------------------\n");
    out.push_str(&format!(
        "{:<24} {:<12} {:>10} {:<6} {:<6} {:<10} {}\n",
        "路径", "类型", "容量", "可移动", "只读", "分区表", "型号 / Apple 文件系统"
    ));
    out.push_str("--------------------------------------------------------------------------------\n");

    for d in disks {
        let apple_summary = summarize_apple_fs(d);
        let model_info = match (&d.vendor, &d.model) {
            (Some(v), Some(m)) => format!("{v} {m}"),
            (None, Some(m)) => m.clone(),
            (Some(v), None) => v.clone(),
            (None, None) => "-".to_string(),
        };
        let desc = if apple_summary.is_empty() {
            model_info
        } else if model_info == "-" {
            apple_summary
        } else {
            format!("{model_info} | {apple_summary}")
        };

        out.push_str(&format!(
            "{:<24} {:<12} {:>10} {:<6} {:<6} {:<10} {}\n",
            truncate_display(&d.path, 24),
            d.kind.label_zh(),
            format_size_human(d.size_bytes),
            if d.removable { "是" } else { "否" },
            if d.read_only { "是" } else { "否" },
            d.partition_table.label(),
            desc
        ));

        for p in &d.partitions {
            let node_str = p
                .node
                .as_deref()
                .map(|n| format!("{n} "))
                .unwrap_or_default();
            let pname = p
                .name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("-");
            let mut extra = Vec::new();
            if let Some(ref magic) = p.magic_detected {
                extra.push(format!("magic={magic}"));
            }
            if let Some(ref apfs) = p.apfs_info {
                extra.push(format!("bs={}", apfs.block_size));
                if let Some(ref u) = apfs.uuid {
                    extra.push(format!("uuid={u}"));
                }
            }
            if let Some(ref hfs) = p.hfs_info {
                extra.push(format!("ver={}, bs={}", hfs.version, hfs.block_size));
            }
            let detail = if extra.is_empty() {
                String::new()
            } else {
                format!(" [{}]", extra.join(", "))
            };
            out.push_str(&format!(
                "  └─ 分区 #{:<2} {}({}): {} ({}){}\n",
                p.index,
                node_str,
                pname,
                p.fs_label,
                format_size_human(p.size_bytes),
                detail
            ));
        }

        if let Some(ref note) = d.note {
            out.push_str(&format!("  备注: {note}\n"));
        }
        if let Some(ref cmd) = d.mount_command {
            out.push_str(&format!("  推荐挂载命令: {cmd}\n"));
        }
    }
    out.push_str("--------------------------------------------------------------------------------");
    out
}

fn summarize_apple_fs(d: &DiscoveredDisk) -> String {
    let labels: Vec<&str> = d
        .partitions
        .iter()
        .filter(|p| p.fs_kind.is_mountable_apple())
        .map(|p| p.fs_label.as_str())
        .collect();
    if labels.is_empty() {
        String::new()
    } else {
        format!("检测到 {}", labels.join(", "))
    }
}

fn format_size_human(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    const TIB: u64 = 1024 * GIB;
    if bytes >= TIB {
        format!("{:.2} TiB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn truncate_display(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let prefix: String = s.chars().take(keep).collect();
    format!("{prefix}...")
}

fn shell_quote(s: &str) -> String {
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b':'))
    {
        s.to_string()
    } else {
        let escaped = s.replace('\'', "'\\''");
        format!("'{escaped}'")
    }
}

fn append_note(note: &mut Option<String>, msg: String) {
    match note {
        Some(existing) => {
            if !existing.contains(&msg) {
                existing.push_str("; ");
                existing.push_str(&msg);
            }
        }
        None => *note = Some(msg),
    }
}

#[cfg(target_os = "linux")]
fn read_trimmed_file(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(target_os = "linux")]
fn path_indicates_usb(path: &Path) -> bool {
    fs::canonicalize(path)
        .ok()
        .is_some_and(|p| p.to_string_lossy().contains("/usb"))
}

#[cfg(target_os = "linux")]
fn detect_usb_external(sys_dir: &Path, dev_name: &str, removable: bool) -> bool {
    if removable {
        return true;
    }
    if path_indicates_usb(sys_dir) {
        return true;
    }
    if sys_dir.starts_with("/sys/block") {
        let class_path = Path::new("/sys/class/block").join(dev_name);
        if path_indicates_usb(&class_path) {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn query_block_sector_size(file: &File) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let mut ssz: libc::c_int = 0;
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKSSZGET, &mut ssz) };
    if rc == 0 && (ssz == 512 || ssz == 4096) {
        Some(ssz as u32)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn query_block_physical_sector_size(file: &File) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let mut pbsz: libc::c_uint = 0;
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKPBSZGET, &mut pbsz) };
    if rc == 0 && pbsz >= 512 && pbsz.is_power_of_two() {
        Some(pbsz)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn query_block_size_bytes(file: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    // BLKGETSIZE64 = _IOR(0x12, 114, size_t)
    const BLKGETSIZE64: libc::Ioctl = libc::_IOR::<u64>(0x12, 114) as libc::Ioctl;
    let mut bytes: u64 = 0;
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64, &mut bytes) };
    if rc == 0 && bytes > 0 {
        Some(bytes)
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn query_windows_physical_drive_model(target: &str) -> Option<String> {
    win_disk::query_windows_physical_drive_model(target)
}

#[cfg(target_os = "windows")]
mod win_disk {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_WRITE_PROTECT, GENERIC_READ, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BusType1394, BusTypeAta, BusTypeAtapi, BusTypeFileBackedVirtual, BusTypeMmc, BusTypeNvme,
        BusTypeSas, BusTypeSata, BusTypeScsi, BusTypeSd, BusTypeSpaces, BusTypeUsb, BusTypeVirtual,
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        STORAGE_BUS_TYPE,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DISK_GEOMETRY_EX, GET_LENGTH_INFORMATION, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
        IOCTL_DISK_GET_LENGTH_INFO, IOCTL_DISK_IS_WRITABLE, IOCTL_STORAGE_QUERY_PROPERTY,
        PropertyStandardQuery, STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR, STORAGE_DEVICE_DESCRIPTOR,
        STORAGE_PROPERTY_QUERY, StorageAccessAlignmentProperty, StorageDeviceProperty,
    };

    const MAX_PHYSICAL_DRIVES: u32 = 32;

    #[derive(Debug, Default)]
    struct WinDeviceProps {
        vendor: Option<String>,
        model: Option<String>,
        bus_label: Option<&'static str>,
        removable: bool,
        usb_external: bool,
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn open_device_handle(path: &str, desired_access: u32) -> io::Result<File> {
        let wide = to_wide_null(path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                desired_access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(handle as std::os::windows::io::RawHandle) })
    }

    fn query_disk_length(handle: HANDLE) -> Option<u64> {
        let mut info = GET_LENGTH_INFORMATION { Length: 0 };
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_DISK_GET_LENGTH_INFO,
                std::ptr::null(),
                0,
                (&mut info as *mut GET_LENGTH_INFORMATION).cast(),
                std::mem::size_of::<GET_LENGTH_INFORMATION>() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 && info.Length > 0 {
            Some(info.Length as u64)
        } else {
            None
        }
    }

    fn query_disk_geometry_ex(handle: HANDLE) -> Option<(u64, u32)> {
        let mut buf = [0u8; 256];
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
                std::ptr::null(),
                0,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || (returned as usize) < std::mem::size_of::<DISK_GEOMETRY_EX>() {
            return None;
        }
        let geom = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<DISK_GEOMETRY_EX>()) };
        let size = if geom.DiskSize > 0 {
            geom.DiskSize as u64
        } else {
            0
        };
        let ssz = geom.Geometry.BytesPerSector;
        let sector_size = if ssz == 512 || ssz == 4096 { ssz } else { 512 };
        Some((size, sector_size))
    }

    fn query_access_alignment(handle: HANDLE) -> Option<(u32, u32)> {
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageAccessAlignmentProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut desc: STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&query as *const STORAGE_PROPERTY_QUERY).cast(),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                (&mut desc as *mut STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR).cast(),
                std::mem::size_of::<STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR>() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0
            || (returned as usize) < std::mem::size_of::<STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR>()
        {
            return None;
        }
        let logical = if desc.BytesPerLogicalSector == 512 || desc.BytesPerLogicalSector == 4096 {
            desc.BytesPerLogicalSector
        } else {
            512
        };
        let physical = if desc.BytesPerPhysicalSector >= 512
            && desc.BytesPerPhysicalSector.is_power_of_two()
        {
            desc.BytesPerPhysicalSector.max(logical)
        } else {
            logical
        };
        Some((logical, physical))
    }

    fn extract_cstr_at(buf: &[u8], offset: u32) -> Option<String> {
        let off = offset as usize;
        if off == 0 || off >= buf.len() {
            return None;
        }
        let tail = &buf[off..];
        let nul_pos = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        let s = String::from_utf8_lossy(&tail[..nul_pos]).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }

    #[allow(non_upper_case_globals)]
    fn bus_type_info(bus: STORAGE_BUS_TYPE) -> (Option<&'static str>, bool) {
        match bus {
            BusTypeUsb => (Some("USB"), true),
            BusType1394 => (Some("IEEE 1394"), true),
            BusTypeSd => (Some("SD"), true),
            BusTypeMmc => (Some("MMC"), true),
            BusTypeNvme => (Some("NVMe"), false),
            BusTypeSata => (Some("SATA"), false),
            BusTypeSas => (Some("SAS"), false),
            BusTypeScsi => (Some("SCSI"), false),
            BusTypeAta | BusTypeAtapi => (Some("ATA"), false),
            BusTypeVirtual | BusTypeFileBackedVirtual => (Some("Virtual"), false),
            BusTypeSpaces => (Some("Storage Spaces"), false),
            _ => (None, false),
        }
    }

    fn query_storage_device_property(handle: HANDLE) -> Option<WinDeviceProps> {
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut buf = vec![0u8; 4096];
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&query as *const STORAGE_PROPERTY_QUERY).cast(),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        let valid_len = (returned as usize).min(buf.len());
        if ok == 0 || valid_len < std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
            return None;
        }
        let desc =
            unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>()) };
        let valid_slice = &buf[..valid_len];
        let vendor = extract_cstr_at(valid_slice, desc.VendorIdOffset);
        let model = extract_cstr_at(valid_slice, desc.ProductIdOffset);
        let removable = desc.RemovableMedia != 0;
        let (bus_label, bus_external) = bus_type_info(desc.BusType);
        Some(WinDeviceProps {
            vendor,
            model,
            bus_label,
            removable,
            usb_external: removable || bus_external,
        })
    }

    pub(super) fn query_windows_physical_drive_model(target: &str) -> Option<String> {
        let trimmed = target.trim();
        if !is_windows_raw_device_path(Path::new(trimmed)) {
            return None;
        }
        let file = open_device_handle(trimmed, GENERIC_READ).ok()?;
        let props = query_storage_device_property(file.as_raw_handle() as HANDLE)?;
        let model = match (props.vendor.as_deref(), props.model.as_deref()) {
            (Some(v), Some(m)) if !m.to_ascii_lowercase().starts_with(&v.to_ascii_lowercase()) => {
                format!("{v} {m}")
            }
            (_, Some(m)) => m.to_string(),
            (Some(v), None) => v.to_string(),
            (None, None) => return None,
        };
        let cleaned = model.trim().to_string();
        (!cleaned.is_empty()).then_some(cleaned)
    }

    fn query_is_read_only(handle: HANDLE) -> bool {
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_DISK_IS_WRITABLE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let code = io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
            return code == ERROR_WRITE_PROTECT;
        }
        false
    }

    fn probe_open_device(dev_path: String, name: String, file: File) -> Option<DiscoveredDisk> {
        let handle = file.as_raw_handle() as HANDLE;
        let geom = query_disk_geometry_ex(handle);
        let length = query_disk_length(handle)
            .or_else(|| geom.map(|(sz, _)| sz).filter(|&sz| sz > 0))
            .unwrap_or(0);
        if length == 0 {
            return None;
        }

        let alignment = query_access_alignment(handle);
        let sector_size = alignment
            .map(|(l, _)| l)
            .or_else(|| geom.map(|(_, s)| s))
            .unwrap_or(512);
        let physical_sector_size = alignment
            .map(|(_, p)| p)
            .unwrap_or(sector_size)
            .max(sector_size);

        let props = query_storage_device_property(handle).unwrap_or_default();
        let read_only = query_is_read_only(handle);
        let model = match (props.model, props.bus_label) {
            (Some(m), Some(bus)) if !m.to_ascii_uppercase().contains(&bus.to_ascii_uppercase()) => {
                Some(format!("{m} [{bus}]"))
            }
            (Some(m), _) => Some(m),
            (None, Some(bus)) => Some(bus.to_string()),
            (None, None) => None,
        };

        let mut disk = DiscoveredDisk {
            path: dev_path,
            name,
            kind: DiskKind::BlockDevice,
            size_bytes: length,
            sector_size,
            physical_sector_size,
            is_4kn: sector_size == 4096,
            model,
            vendor: props.vendor,
            removable: props.removable,
            usb_external: props.usb_external,
            access_denied: false,
            read_only,
            partition_table: PartitionTableKind::Unknown,
            has_apple_fs: false,
            partitions: Vec::new(),
            mount_command: None,
            note: None,
            format_label: None,
            format_detail: None,
            format_read_only: false,
            unsupported_reason: None,
        };

        let reader = RawFileReader::new_raw_device(file, length, sector_size);
        probe_reader_into_disk(&reader, &[], &mut disk);
        finalize_disk_summary(&mut disk);
        Some(disk)
    }

    fn build_access_denied_entry(dev_path: String, name: String) -> DiscoveredDisk {
        let mut size_bytes = 0u64;
        let mut sector_size = 512u32;
        let mut physical_sector_size = 512u32;
        let mut props = WinDeviceProps::default();

        if let Ok(meta_handle) = open_device_handle(&dev_path, 0) {
            let h = meta_handle.as_raw_handle() as HANDLE;
            if let Some(p) = query_storage_device_property(h) {
                props = p;
            }
            if let Some((sz, ssz)) = query_disk_geometry_ex(h) {
                size_bytes = sz;
                sector_size = ssz;
            }
            if let Some(len) = query_disk_length(h) {
                size_bytes = len;
            }
            if let Some((l, p)) = query_access_alignment(h) {
                sector_size = l;
                physical_sector_size = p.max(l);
            } else {
                physical_sector_size = sector_size;
            }
        }

        let model = match (props.model, props.bus_label) {
            (Some(m), Some(bus)) if !m.to_ascii_uppercase().contains(&bus.to_ascii_uppercase()) => {
                Some(format!("{m} [{bus}]"))
            }
            (Some(m), _) => Some(m),
            (None, Some(bus)) => Some(bus.to_string()),
            (None, None) => None,
        };

        DiscoveredDisk {
            path: dev_path,
            name,
            kind: DiskKind::BlockDevice,
            size_bytes,
            sector_size,
            physical_sector_size,
            is_4kn: sector_size == 4096,
            model,
            vendor: props.vendor,
            removable: props.removable,
            usb_external: props.usb_external,
            access_denied: true,
            read_only: false,
            partition_table: PartitionTableKind::Unknown,
            has_apple_fs: false,
            partitions: Vec::new(),
            mount_command: None,
            note: Some(
                "访问被拒绝：读取物理磁盘扇区及 APFS/HFS+ 分区信息需要以管理员身份运行"
                    .to_string(),
            ),
            format_label: None,
            format_detail: None,
            format_read_only: false,
            unsupported_reason: None,
        }
    }

    fn probe_physical_drive_index(idx: u32) -> Option<DiscoveredDisk> {
        let name = format!("PhysicalDrive{idx}");
        let dev_path = format!(r"\\.\{name}");
        match open_device_handle(&dev_path, GENERIC_READ) {
            Ok(file) => probe_open_device(dev_path, name, file),
            Err(err) => {
                let code = err.raw_os_error().unwrap_or(0) as u32;
                if code == ERROR_FILE_NOT_FOUND {
                    return None;
                }
                if code == ERROR_ACCESS_DENIED {
                    debug!(
                        device = %dev_path,
                        "打开物理磁盘返回 ERROR_ACCESS_DENIED，需管理员权限"
                    );
                    Some(build_access_denied_entry(dev_path, name))
                } else {
                    debug!(device = %dev_path, error = %err, "跳过无法打开的 Windows 物理磁盘");
                    None
                }
            }
        }
    }

    pub(super) fn scan_windows_physical_disks() -> Result<Vec<DiscoveredDisk>> {
        use std::sync::atomic::{AtomicU32, Ordering};

        let next_idx = AtomicU32::new(0);
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 8)
            .min(MAX_PHYSICAL_DRIVES as usize);

        let mut indexed: Vec<(u32, DiscoveredDisk)> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers.saturating_sub(1));
            for _ in 1..workers {
                let next_ref = &next_idx;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= MAX_PHYSICAL_DRIVES {
                            break;
                        }
                        if let Some(disk) = probe_physical_drive_index(idx) {
                            local.push((idx, disk));
                        }
                    }
                    local
                }));
            }

            let mut results = Vec::new();
            loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= MAX_PHYSICAL_DRIVES {
                    break;
                }
                if let Some(disk) = probe_physical_drive_index(idx) {
                    results.push((idx, disk));
                }
            }

            for handle in handles {
                if let Ok(part) = handle.join() {
                    results.extend(part);
                }
            }
            results
        });

        indexed.sort_unstable_by_key(|(idx, _)| *idx);
        Ok(indexed.into_iter().map(|(_, disk)| disk).collect())
    }

    pub(super) fn inspect_windows_physical_disk(path: &Path) -> Result<DiscoveredDisk> {
        let dev_path = path.to_string_lossy().to_string();
        let name = dev_path
            .rsplit('\\')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&dev_path)
            .to_string();
        match open_device_handle(&dev_path, GENERIC_READ) {
            Ok(file) => probe_open_device(dev_path.clone(), name, file)
                .ok_or_else(|| anyhow::anyhow!("物理磁盘 {dev_path} 容量为 0 或未就绪")),
            Err(err) => {
                let code = err.raw_os_error().unwrap_or(0) as u32;
                if code == ERROR_ACCESS_DENIED {
                    Ok(build_access_denied_entry(dev_path, name))
                } else {
                    Err(err).with_context(|| format!("无法打开 Windows 物理磁盘 {dev_path}"))
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
use win_disk::{inspect_windows_physical_disk, scan_windows_physical_disks};

fn be_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([buf[off], buf[off + 1]])
}

fn be_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn be_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_be_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

fn le_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn le_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}



#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(".tmp").join(format!("anymacfs-test-scan-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn encode_mixed_endian_guid(guid: &str) -> [u8; 16] {
        let clean: String = guid.chars().filter(|c| *c != '-').collect();
        assert_eq!(clean.len(), 32);
        let raw = hex::decode(clean).unwrap();
        let mut out = [0u8; 16];
        // d1 (LE u32)
        out[0..4].copy_from_slice(&[raw[3], raw[2], raw[1], raw[0]]);
        // d2 (LE u16)
        out[4..6].copy_from_slice(&[raw[5], raw[4]]);
        // d3 (LE u16)
        out[6..8].copy_from_slice(&[raw[7], raw[6]]);
        // d4 (BE 8 bytes)
        out[8..16].copy_from_slice(&raw[8..16]);
        out
    }

    fn encode_utf16le_name(name: &str) -> [u8; 72] {
        let mut buf = [0u8; 72];
        for (i, unit) in name.encode_utf16().take(35).enumerate() {
            let b = unit.to_le_bytes();
            buf[i * 2] = b[0];
            buf[i * 2 + 1] = b[1];
        }
        buf
    }

    fn build_gpt_image(
        sector_size: u32,
        total_sectors: u64,
        entries: &[(u64, u64, &str, &str)],
    ) -> Vec<u8> {
        let ssz = sector_size as usize;
        let mut img = vec![0u8; (total_sectors as usize) * ssz];

        // Protective MBR at LBA 0
        img[510] = 0x55;
        img[511] = 0xAA;
        img[446 + 4] = 0xEE;
        img[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        img[446 + 12..446 + 16].copy_from_slice(&(total_sectors.min(0xFFFF_FFFF) as u32).to_le_bytes());

        // GPT Header at LBA 1
        let hdr = &mut img[ssz..ssz * 2];
        hdr[0..8].copy_from_slice(GPT_SIGNATURE);
        hdr[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&92u32.to_le_bytes());
        hdr[24..32].copy_from_slice(&1u64.to_le_bytes()); // my_lba
        hdr[72..80].copy_from_slice(&2u64.to_le_bytes()); // partition_entry_lba
        hdr[80..84].copy_from_slice(&128u32.to_le_bytes());
        hdr[84..88].copy_from_slice(&128u32.to_le_bytes());

        // Partition entries at LBA 2
        let entries_base = ssz * 2;
        for (idx, (start_lba, end_lba, type_guid, name)) in entries.iter().enumerate() {
            let off = entries_base + idx * 128;
            let e = &mut img[off..off + 128];
            e[0..16].copy_from_slice(&encode_mixed_endian_guid(type_guid));
            e[16..32].copy_from_slice(&encode_mixed_endian_guid(
                "11223344-5566-7788-99AA-BBCCDDEEFF00",
            ));
            e[32..40].copy_from_slice(&start_lba.to_le_bytes());
            e[40..48].copy_from_slice(&end_lba.to_le_bytes());
            e[56..128].copy_from_slice(&encode_utf16le_name(name));
        }

        img
    }

    fn write_nxsb(buf: &mut [u8], block_size: u32, block_count: u64, uuid: [u8; 16]) {
        buf[32..36].copy_from_slice(b"NXSB");
        buf[36..40].copy_from_slice(&block_size.to_le_bytes());
        buf[40..48].copy_from_slice(&block_count.to_le_bytes());
        buf[72..88].copy_from_slice(&uuid);
    }

    fn write_hfs_header(buf: &mut [u8], sig: &[u8; 2], version: u16, block_size: u32, total_blocks: u32) {
        let h = &mut buf[1024..];
        h[0..2].copy_from_slice(sig);
        h[2..4].copy_from_slice(&version.to_be_bytes());
        h[40..44].copy_from_slice(&block_size.to_be_bytes());
        h[44..48].copy_from_slice(&total_blocks.to_be_bytes());
    }

    #[test]
    fn mixed_endian_guid_matches_apple_constants() {
        let raw_apfs = [
            0xEF, 0x57, 0x34, 0x7C, 0x00, 0x00, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43,
            0xEC, 0xAC,
        ];
        assert_eq!(parse_mixed_endian_guid(&raw_apfs), APFS_CONTAINER_TYPE_GUID);

        let raw_hfs = encode_mixed_endian_guid(HFS_PLUS_TYPE_GUID);
        assert_eq!(parse_mixed_endian_guid(&raw_hfs), HFS_PLUS_TYPE_GUID);

        let raw_cs = encode_mixed_endian_guid(CORESTORAGE_TYPE_GUID);
        assert_eq!(parse_mixed_endian_guid(&raw_cs), CORESTORAGE_TYPE_GUID);
    }

    #[test]
    fn parses_512b_gpt_with_apfs_nxsb_and_hfs_plus() {
        let dir = make_temp_dir("gpt512");
        let img_path = dir.join("disk512.img");
        let mut img = build_gpt_image(
            512,
            256,
            &[
                (34, 63, EFI_SYSTEM_TYPE_GUID, "EFI System Partition"),
                (64, 159, APFS_CONTAINER_TYPE_GUID, "Apple_APFS"),
                (160, 240, HFS_PLUS_TYPE_GUID, "TestHFS"),
            ],
        );

        let uuid = [
            0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0x00,
            0x12, 0x34,
        ];
        write_nxsb(&mut img[64 * 512..], 4096, 12345, uuid);
        write_hfs_header(&mut img[160 * 512..], b"H+", 4, 4096, 2000);
        fs::write(&img_path, &img).unwrap();

        let disks = list_disks(&[img_path.clone()]).unwrap();
        let disk = disks.iter().find(|d| d.path == img_path.to_string_lossy()).unwrap();
        assert_eq!(disk.sector_size, 512);
        assert_eq!(disk.partition_table, PartitionTableKind::Gpt);
        assert!(disk.has_apple_fs);
        assert_eq!(disk.partitions.len(), 3);

        assert_eq!(disk.partitions[0].fs_kind, AppleFsKind::Efi);

        let apfs = &disk.partitions[1];
        assert_eq!(apfs.fs_kind, AppleFsKind::Apfs);
        assert_eq!(apfs.magic_detected.as_deref(), Some("NXSB"));
        let apfs_info = apfs.apfs_info.as_ref().unwrap();
        assert_eq!(apfs_info.block_size, 4096);
        assert_eq!(apfs_info.block_count, 12345);
        assert_eq!(
            apfs_info.uuid.as_deref(),
            Some("AABBCCDD-1122-3344-5566-778899001234")
        );

        let hfs = &disk.partitions[2];
        assert_eq!(hfs.fs_kind, AppleFsKind::HfsPlus);
        assert_eq!(hfs.magic_detected.as_deref(), Some("H+"));
        let hfs_info = hfs.hfs_info.as_ref().unwrap();
        assert_eq!(hfs_info.version, 4);
        assert_eq!(hfs_info.block_size, 4096);
        assert_eq!(hfs_info.total_blocks, 2000);

        // Verify JSON array compatibility with e2e.sh contract
        let json = serde_json::to_string(&disks).unwrap();
        let parsed: Vec<DiscoveredDisk> = serde_json::from_str(&json).unwrap();
        assert!(!parsed.is_empty());

        let table = format_disk_table(&disks);
        assert!(table.contains("APFS"));
        assert!(table.contains("NXSB"));
        #[cfg(target_os = "windows")]
        assert!(table.contains("anymacfs-cli mount"));
        #[cfg(not(target_os = "windows"))]
        assert!(table.contains("anymacfs mount"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_4096b_gpt_with_hfsx_and_corestorage() {
        let dir = make_temp_dir("gpt4k");
        let img_path = dir.join("disk4k.raw");
        let mut img = build_gpt_image(
            4096,
            64,
            &[
                (6, 29, HFS_PLUS_TYPE_GUID, "CaseSensitiveHFS"),
                (30, 58, CORESTORAGE_TYPE_GUID, "CoreStoragePV"),
            ],
        );
        write_hfs_header(&mut img[6 * 4096..], b"HX", 5, 4096, 8192);
        fs::write(&img_path, &img).unwrap();

        let disk = inspect_disk_path(&img_path).unwrap();
        assert_eq!(disk.sector_size, 4096);
        assert_eq!(disk.partition_table, PartitionTableKind::Gpt);
        assert!(disk.has_apple_fs);
        assert_eq!(disk.partitions.len(), 2);

        let hfsx = &disk.partitions[0];
        assert_eq!(hfsx.fs_kind, AppleFsKind::HfsPlus);
        assert_eq!(hfsx.fs_label, "HFSX");
        assert_eq!(hfsx.magic_detected.as_deref(), Some("HX"));
        assert_eq!(hfsx.start_offset_bytes, 6 * 4096);
        assert_eq!(hfsx.hfs_info.as_ref().unwrap().version, 5);

        let cs = &disk.partitions[1];
        assert_eq!(cs.fs_kind, AppleFsKind::CoreStorage);
        assert_eq!(cs.fs_label, "CoreStorage");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_mbr_0xaf_with_nxsb_and_bare_image() {
        let dir = make_temp_dir("mbr_bare");

        // MBR 0xAF containing APFS NXSB
        let mbr_path = dir.join("mbr_apfs.img");
        let mut mbr_img = vec![0u8; 128 * 512];
        mbr_img[510] = 0x55;
        mbr_img[511] = 0xAA;
        mbr_img[446 + 4] = 0xAF;
        mbr_img[446 + 8..446 + 12].copy_from_slice(&16u32.to_le_bytes());
        mbr_img[446 + 12..446 + 16].copy_from_slice(&100u32.to_le_bytes());
        write_nxsb(&mut mbr_img[16 * 512..], 4096, 50, [0x11; 16]);
        fs::write(&mbr_path, &mbr_img).unwrap();

        let mbr_disk = inspect_disk_path(&mbr_path).unwrap();
        assert_eq!(mbr_disk.partition_table, PartitionTableKind::Mbr);
        assert!(mbr_disk.has_apple_fs);
        assert_eq!(mbr_disk.partitions[0].fs_kind, AppleFsKind::Apfs);
        assert_eq!(mbr_disk.partitions[0].magic_detected.as_deref(), Some("NXSB"));

        // Bare HFS+ partition image without MBR or GPT
        let bare_path = dir.join("bare_hfs.img");
        let mut bare_img = vec![0u8; 16 * 512];
        write_hfs_header(&mut bare_img, b"H+", 4, 4096, 100);
        fs::write(&bare_path, &bare_img).unwrap();

        let bare_disk = inspect_disk_path(&bare_path).unwrap();
        assert_eq!(bare_disk.partition_table, PartitionTableKind::None);
        assert!(bare_disk.has_apple_fs);
        assert_eq!(bare_disk.partitions.len(), 1);
        assert_eq!(bare_disk.partitions[0].magic_detected.as_deref(), Some("H+"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_qcow2_l1_l2_gpt_and_detects_compressed_cluster() {
        let dir = make_temp_dir("qcow2");
        let qcow_path = dir.join("test.qcow2");

        // Build a raw 512B GPT + APFS payload first
        let mut guest_img = build_gpt_image(
            512,
            256, // 128 KiB virtual disk = 2 clusters of 64 KiB
            &[(64, 200, APFS_CONTAINER_TYPE_GUID, "QcowAPFS")],
        );
        write_nxsb(&mut guest_img[64 * 512..], 4096, 999, [0x22; 16]);

        // Construct minimal QCOW2 v3 with cluster_bits=16 (64 KiB clusters):
        // Cluster 0 (0..65536): Header at 0, L1 table at 65536? Let's lay out clusters cleanly:
        // Cluster 0 (0x00000): Header
        // Cluster 1 (0x10000): L1 table (1 entry -> Cluster 2)
        // Cluster 2 (0x20000): L2 table (entry 0 -> Cluster 3, entry 1 -> unallocated/zeroes)
        // Cluster 3 (0x30000): Guest Cluster 0 (0..65536, contains MBR + GPT + LBA 64 NXSB!)
        let cluster_size = 65536usize;
        let mut qcow = vec![0u8; cluster_size * 4];
        qcow[0..4].copy_from_slice(&QCOW2_MAGIC);
        qcow[4..8].copy_from_slice(&3u32.to_be_bytes()); // v3
        qcow[20..24].copy_from_slice(&16u32.to_be_bytes()); // cluster_bits = 16
        qcow[24..32].copy_from_slice(&(guest_img.len() as u64).to_be_bytes()); // virtual_size
        qcow[36..40].copy_from_slice(&1u32.to_be_bytes()); // l1_size = 1
        qcow[40..48].copy_from_slice(&(cluster_size as u64).to_be_bytes()); // l1_table_offset = 0x10000
        qcow[96..100].copy_from_slice(&104u32.to_be_bytes()); // header_length

        // L1[0] -> L2 table at 0x20000 (with OFLAG_COPIED bit 63 optional)
        let l1_off = cluster_size;
        qcow[l1_off..l1_off + 8].copy_from_slice(&((2 * cluster_size) as u64).to_be_bytes());

        // L2[0] -> Guest Cluster 0 at 0x30000
        let l2_off = cluster_size * 2;
        qcow[l2_off..l2_off + 8].copy_from_slice(&((3 * cluster_size) as u64).to_be_bytes());

        // Copy Guest Cluster 0 into Cluster 3
        qcow[cluster_size * 3..cluster_size * 4].copy_from_slice(&guest_img[0..cluster_size]);

        fs::write(&qcow_path, &qcow).unwrap();
        let disk = inspect_disk_path(&qcow_path).unwrap();
        assert_eq!(disk.kind, DiskKind::Qcow2Image);
        assert_eq!(disk.partition_table, PartitionTableKind::Gpt);
        assert!(disk.has_apple_fs);
        assert_eq!(disk.partitions[0].fs_kind, AppleFsKind::Apfs);
        assert_eq!(disk.partitions[0].magic_detected.as_deref(), Some("NXSB"));
        assert_eq!(disk.partitions[0].apfs_info.as_ref().unwrap().block_count, 999);

        // Now mark L2[0] as compressed and ensure graceful error note without panic
        let comp_val = QCOW2_OFLAG_COMPRESSED | ((3 * cluster_size) as u64);
        let mut f = fs::OpenOptions::new().write(true).open(&qcow_path).unwrap();
        use std::io::{Seek, SeekFrom};
        f.seek(SeekFrom::Start(l2_off as u64)).unwrap();
        f.write_all(&comp_val.to_be_bytes()).unwrap();
        f.flush().unwrap();

        let comp_disk = inspect_disk_path(&qcow_path).unwrap();
        assert_eq!(comp_disk.kind, DiskKind::Qcow2Image);
        assert!(comp_disk
            .note
            .as_deref()
            .is_some_and(|n| n.contains("压缩簇")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scans_mock_sysfs_filters_virtual_devices_and_maps_partitions() {
        let dir = make_temp_dir("sysfs");
        let sys_block = dir.join("sys_block");
        let dev_dir = dir.join("dev");
        fs::create_dir_all(&sys_block).unwrap();
        fs::create_dir_all(&dev_dir).unwrap();

        // Virtual devices that MUST be filtered out
        for virt in ["loop0", "ram0", "zram0", "dm-0", "sr0"] {
            let d = sys_block.join(virt);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("size"), "2048\n").unwrap();
        }

        // Zero-size device must be skipped
        let empty = sys_block.join("sdb");
        fs::create_dir_all(&empty).unwrap();
        fs::write(empty.join("size"), "0\n").unwrap();

        // Real NVMe device with partition nvme0n1p1
        let nvme = sys_block.join("nvme0n1");
        fs::create_dir_all(nvme.join("device")).unwrap();
        fs::create_dir_all(nvme.join("queue")).unwrap();
        fs::create_dir_all(nvme.join("nvme0n1p1")).unwrap();
        fs::write(nvme.join("size"), "204800\n").unwrap();
        fs::write(nvme.join("removable"), "0\n").unwrap();
        fs::write(nvme.join("ro"), "0\n").unwrap();
        fs::write(nvme.join("device/model"), "Samsung SSD 980\n").unwrap();
        fs::write(nvme.join("queue/logical_block_size"), "512\n").unwrap();
        fs::write(nvme.join("nvme0n1p1/partition"), "1\n").unwrap();
        fs::write(nvme.join("nvme0n1p1/start"), "64\n").unwrap();
        fs::write(nvme.join("nvme0n1p1/size"), "102400\n").unwrap();

        // Create backing file at dev/nvme0n1 with GPT + APFS
        let mut nvme_img = build_gpt_image(
            512,
            512,
            &[(64, 256, APFS_CONTAINER_TYPE_GUID, "SysfsAPFS")],
        );
        write_nxsb(&mut nvme_img[64 * 512..], 4096, 4096, [0x33; 16]);
        fs::write(dev_dir.join("nvme0n1"), &nvme_img).unwrap();

        // Active bound loop device (`loop1` with non-empty `loop/backing_file`) MUST be included
        let loop1 = sys_block.join("loop1");
        fs::create_dir_all(loop1.join("loop")).unwrap();
        fs::create_dir_all(loop1.join("loop1p1")).unwrap();
        fs::write(loop1.join("size"), "4096\n").unwrap();
        fs::write(loop1.join("ro"), "1\n").unwrap();
        fs::write(loop1.join("loop/backing_file"), "/disks/test_loop.img\n").unwrap();
        fs::write(loop1.join("loop1p1/partition"), "1\n").unwrap();
        fs::write(loop1.join("loop1p1/start"), "64\n").unwrap();
        fs::write(loop1.join("loop1p1/size"), "2048\n").unwrap();
        fs::write(dev_dir.join("loop1"), &nvme_img).unwrap();

        let disks = scan_sysfs_disks(&sys_block, &dev_dir).unwrap();
        assert_eq!(disks.len(), 2);
        let loop_disk = disks.iter().find(|d| d.name == "loop1").unwrap();
        assert_eq!(loop_disk.size_bytes, 4096 * 512);
        assert!(loop_disk.read_only);
        assert!(loop_disk.has_apple_fs);
        assert_eq!(
            loop_disk.partitions[0].node.as_deref(),
            Some(dev_dir.join("loop1p1").to_string_lossy().as_ref())
        );

        let d = disks.iter().find(|d| d.name == "nvme0n1").unwrap();
        assert_eq!(d.name, "nvme0n1");
        assert_eq!(d.size_bytes, 204800 * 512);
        assert_eq!(d.model.as_deref(), Some("Samsung SSD 980"));
        assert!(!d.removable);
        assert!(!d.read_only);
        assert!(d.has_apple_fs);
        assert_eq!(d.partitions.len(), 1);
        assert_eq!(
            d.partitions[0].node.as_deref(),
            Some(dev_dir.join("nvme0n1p1").to_string_lossy().as_ref())
        );
        assert_eq!(d.partitions[0].magic_detected.as_deref(), Some("NXSB"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn adversarial_gpt_malformed_guid_oob_entries_and_cyclic_qcow2() {
        let dir = make_temp_dir("adv_scan");

        // 1. Short/malformed GUID slice falls back to ZERO_GUID without panic
        assert_eq!(parse_mixed_endian_guid(&[0xAA, 0xBB]), ZERO_GUID);

        // 2. GPT header with huge num_entries (u32::MAX) and bogus entry_size=99999 -> rejected cleanly
        let oob_path = dir.join("gpt_oob.img");
        let mut oob_img = build_gpt_image(512, 16, &[]);
        let hdr = &mut oob_img[512..1024];
        hdr[80..84].copy_from_slice(&u32::MAX.to_le_bytes()); // num_entries
        hdr[84..88].copy_from_slice(&128u32.to_le_bytes());
        fs::write(&oob_path, &oob_img).unwrap();
        let disk = inspect_disk_path(&oob_path).unwrap();
        assert_eq!(disk.partition_table, PartitionTableKind::Gpt);
        assert!(disk.partitions.is_empty());

        // 3. GPT entry with end_lba < start_lba -> skipped cleanly without panic
        let bad_lba_path = dir.join("gpt_bad_lba.img");
        let bad_lba_img = build_gpt_image(
            512,
            16,
            &[(100, 10, APFS_CONTAINER_TYPE_GUID, "BadRange")],
        );
        fs::write(&bad_lba_path, &bad_lba_img).unwrap();
        let disk2 = inspect_disk_path(&bad_lba_path).unwrap();
        assert!(disk2.partitions.is_empty());

        // 4. Cyclic QCOW2 L1->L1 / L2->L1 self-referential table + self-referential backing file
        let qcow_loop = dir.join("cyclic.qcow2");
        let cluster_size = 65536usize;
        let mut qcow = vec![0u8; cluster_size * 2];
        qcow[0..4].copy_from_slice(&QCOW2_MAGIC);
        qcow[4..8].copy_from_slice(&3u32.to_be_bytes());
        qcow[20..24].copy_from_slice(&16u32.to_be_bytes());
        qcow[24..32].copy_from_slice(&(1024 * 1024u64).to_be_bytes());
        qcow[36..40].copy_from_slice(&1u32.to_be_bytes());
        qcow[40..48].copy_from_slice(&(cluster_size as u64).to_be_bytes());
        // L1[0] points back to L1 table itself, L2[0] points back to L1 table
        qcow[cluster_size..cluster_size + 8]
            .copy_from_slice(&(cluster_size as u64).to_be_bytes());
        fs::write(&qcow_loop, &qcow).unwrap();
        let qdisk = inspect_disk_path(&qcow_loop).unwrap();
        assert_eq!(qdisk.kind, DiskKind::Qcow2Image);

        // 5. Self-referential backing_file loop in QCOW2 -> returns Err without infinite recursion
        let qcow_bf_loop = dir.join("bf_loop.qcow2");
        let mut qbf = vec![0u8; 4096];
        qbf[0..4].copy_from_slice(&QCOW2_MAGIC);
        qbf[4..8].copy_from_slice(&3u32.to_be_bytes());
        let bf_name = b"bf_loop.qcow2";
        qbf[8..16].copy_from_slice(&512u64.to_be_bytes());
        qbf[16..20].copy_from_slice(&(bf_name.len() as u32).to_be_bytes());
        qbf[20..24].copy_from_slice(&16u32.to_be_bytes());
        qbf[24..32].copy_from_slice(&(1024 * 1024u64).to_be_bytes());
        qbf[512..512 + bf_name.len()].copy_from_slice(bf_name);
        fs::write(&qcow_bf_loop, &qbf).unwrap();
        assert!(inspect_disk_path(&qcow_bf_loop).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bug_repro_gpt_u64_overflow_panics() {
        let dir = make_temp_dir("bug_gpt_ovf");
        let img_path = dir.join("gpt_ovf.img");
        let mut img = build_gpt_image(
            512,
            16,
            &[(0, u64::MAX, APFS_CONTAINER_TYPE_GUID, "OverflowEnd")],
        );
        // part_entry_lba = u64::MAX / 512 also triggers overflow in `off + entry_sz`
        fs::write(&img_path, &img).unwrap();
        let res = inspect_disk_path(&img_path);
        assert!(res.is_ok());

        // Also test part_entry_lba = u64::MAX / 512
        let hdr = &mut img[512..1024];
        hdr[72..80].copy_from_slice(&(u64::MAX / 512).to_le_bytes());
        fs::write(&img_path, &img).unwrap();
        let res2 = inspect_disk_path(&img_path);
        let _ = fs::remove_dir_all(&dir);
        assert!(res2.is_ok());
    }

    #[test]
    fn bug_repro_qcow2_l1_table_offset_overflow_panics() {
        let dir = make_temp_dir("bug_qcow_ovf");
        let qcow_path = dir.join("l1_ovf.qcow2");
        let mut qcow = vec![0u8; 4096];
        qcow[0..4].copy_from_slice(&QCOW2_MAGIC);
        qcow[4..8].copy_from_slice(&3u32.to_be_bytes());
        qcow[20..24].copy_from_slice(&16u32.to_be_bytes());
        qcow[24..32].copy_from_slice(&(1024 * 1024u64).to_be_bytes());
        qcow[36..40].copy_from_slice(&1u32.to_be_bytes());
        qcow[40..48].copy_from_slice(&(u64::MAX - 4).to_be_bytes());
        fs::write(&qcow_path, &qcow).unwrap();

        let res = inspect_disk_path(&qcow_path);
        let _ = fs::remove_dir_all(&dir);
        assert!(res.is_ok());
    }

    #[test]
    fn list_disks_degrades_corrupted_qcow2_without_aborting_batch() {
        let dir = make_temp_dir("bad_batch");

        let bad_qcow = dir.join("corrupted.qcow2");
        let mut bad_bytes = vec![0u8; 256];
        bad_bytes[0..4].copy_from_slice(&QCOW2_MAGIC);
        bad_bytes[4..8].copy_from_slice(&99u32.to_be_bytes()); // invalid version
        fs::write(&bad_qcow, &bad_bytes).unwrap();

        let good_img = dir.join("good.img");
        let mut raw = build_gpt_image(
            512,
            128,
            &[(64, 120, APFS_CONTAINER_TYPE_GUID, "HealthyAPFS")],
        );
        write_nxsb(&mut raw[64 * 512..], 4096, 100, [0x44; 16]);
        fs::write(&good_img, &raw).unwrap();

        let disks = list_disks(&[bad_qcow.clone(), good_img.clone()]).unwrap();
        let bad_entry = disks
            .iter()
            .find(|d| d.path == bad_qcow.to_string_lossy())
            .expect("corrupted image should still produce degraded entry");
        assert_eq!(bad_entry.kind, DiskKind::Qcow2Image);
        assert_eq!(bad_entry.partition_table, PartitionTableKind::Unknown);
        assert!(!bad_entry.has_apple_fs);
        assert!(bad_entry
            .unsupported_reason
            .as_deref()
            .is_some_and(|r| r.contains("v99")));
        assert!(bad_entry
            .note
            .as_deref()
            .is_some_and(|n| n.contains("v99") || n.contains("解析失败")));

        let good_entry = disks
            .iter()
            .find(|d| d.path == good_img.to_string_lossy())
            .expect("healthy image must still be discovered");
        assert!(good_entry.has_apple_fs);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_synthetic_4kn_gpt_with_apfs_container_header() {
        let dir = make_temp_dir("gpt4kn_apfs");
        let img_path = dir.join("disk4kn_apfs.raw");

        // 4Kn GPT: LBA 1 at byte 4096, partition entries at LBA 2 (byte 8192),
        // EFI at LBA 6..=9, APFS container at LBA 10..=60.
        let mut img = build_gpt_image(
            4096,
            64,
            &[
                (6, 9, EFI_SYSTEM_TYPE_GUID, "EFI System Partition"),
                (10, 60, APFS_CONTAINER_TYPE_GUID, "Apple_APFS_4Kn"),
            ],
        );
        // Confirm LBA 1 signature is at byte 4096 and NOT at byte 512.
        assert_ne!(&img[512..520], GPT_SIGNATURE);
        assert_eq!(&img[4096..4104], GPT_SIGNATURE);

        let uuid = [
            0x10, 0x20, 0x30, 0x40, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
            0xFF, 0x01,
        ];
        write_nxsb(&mut img[10 * 4096..], 4096, 51, uuid);
        fs::write(&img_path, &img).unwrap();

        let disk = inspect_disk_path(&img_path).unwrap();
        assert_eq!(disk.sector_size, 4096);
        assert_eq!(disk.physical_sector_size, 4096);
        assert!(disk.is_4kn);
        assert!(!disk.usb_external);
        assert_eq!(disk.partition_table, PartitionTableKind::Gpt);
        assert!(disk.has_apple_fs);
        assert_eq!(disk.partitions.len(), 2);

        let apfs = &disk.partitions[1];
        assert_eq!(apfs.fs_kind, AppleFsKind::Apfs);
        assert_eq!(apfs.name.as_deref(), Some("Apple_APFS_4Kn"));
        assert_eq!(apfs.start_lba, 10);
        assert_eq!(apfs.end_lba, 60);
        assert_eq!(apfs.start_offset_bytes, 10 * 4096);
        assert_eq!(apfs.size_bytes, 51 * 4096);
        assert_eq!(apfs.magic_detected.as_deref(), Some("NXSB"));
        let info = apfs.apfs_info.as_ref().unwrap();
        assert_eq!(info.block_size, 4096);
        assert_eq!(info.block_count, 51);
        assert_eq!(
            info.uuid.as_deref(),
            Some("10203040-5566-7788-99AA-BBCCDDEEFF01")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detects_usb_external_enclosure_and_512e_vs_4kn_sysfs_geometry() {
        let dir = make_temp_dir("sysfs_usb_4kn");
        let sys_block = dir.join("sys_block");
        let dev_dir = dir.join("dev");
        fs::create_dir_all(&sys_block).unwrap();
        fs::create_dir_all(&dev_dir).unwrap();

        // Simulate ASM246X USB4 NVMe enclosure where kernel sets removable=0,
        // canonical sysfs target lives under .../usb2/2-3/.../block/sdb, and drive is 512e (512/4096).
        let usb_real_target = dir.join("devices/pci0000:00/usb2/2-3/block/sdb");
        fs::create_dir_all(usb_real_target.join("device")).unwrap();
        fs::create_dir_all(usb_real_target.join("queue")).unwrap();
        fs::write(usb_real_target.join("size"), "204800\n").unwrap();
        fs::write(usb_real_target.join("removable"), "0\n").unwrap();
        fs::write(usb_real_target.join("ro"), "0\n").unwrap();
        fs::write(usb_real_target.join("device/model"), "ASM246X\n").unwrap();
        fs::write(usb_real_target.join("queue/logical_block_size"), "512\n").unwrap();
        fs::write(usb_real_target.join("queue/physical_block_size"), "4096\n").unwrap();
        let usb_canonical = fs::canonicalize(&usb_real_target).unwrap();
        std::os::unix::fs::symlink(&usb_canonical, sys_block.join("sdb")).unwrap();
        let img512 = build_gpt_image(512, 128, &[(64, 120, APFS_CONTAINER_TYPE_GUID, "UsbAPFS")]);
        fs::write(dev_dir.join("sdb"), &img512).unwrap();

        // Simulate native 4Kn internal NVMe (4096/4096, removable=0, non-USB path).
        let nvme4k = sys_block.join("nvme1n1");
        fs::create_dir_all(nvme4k.join("queue")).unwrap();
        fs::write(nvme4k.join("size"), "512\n").unwrap();
        fs::write(nvme4k.join("removable"), "0\n").unwrap();
        fs::write(nvme4k.join("ro"), "0\n").unwrap();
        fs::write(nvme4k.join("queue/logical_block_size"), "4096\n").unwrap();
        fs::write(nvme4k.join("queue/physical_block_size"), "4096\n").unwrap();
        let mut img4k =
            build_gpt_image(4096, 64, &[(10, 60, APFS_CONTAINER_TYPE_GUID, "Nvme4KnAPFS")]);
        write_nxsb(&mut img4k[10 * 4096..], 4096, 51, [0x77; 16]);
        fs::write(dev_dir.join("nvme1n1"), &img4k).unwrap();

        let disks = scan_sysfs_disks(&sys_block, &dev_dir).unwrap();
        let usb = disks.iter().find(|d| d.name == "sdb").unwrap();
        assert!(!usb.removable);
        assert!(usb.usb_external, "USB enclosure must set usb_external=true even when removable=0");
        assert_eq!(usb.sector_size, 512);
        assert_eq!(usb.physical_sector_size, 4096);
        assert!(!usb.is_4kn);

        let d4k = disks.iter().find(|d| d.name == "nvme1n1").unwrap();
        assert!(!d4k.removable);
        assert!(!d4k.usb_external);
        assert_eq!(d4k.sector_size, 4096);
        assert_eq!(d4k.physical_sector_size, 4096);
        assert!(d4k.is_4kn);
        assert!(d4k.has_apple_fs);
        assert_eq!(d4k.partitions[0].magic_detected.as_deref(), Some("NXSB"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn udev_fallback_detects_apfs_exfat_efi_and_access_denied() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = make_temp_dir("sysfs_udev_fallback");
        let sys_block = dir.join("sys_block");
        let dev_dir = dir.join("dev");
        let udev_dir = dir.join("udev");
        fs::create_dir_all(&sys_block).unwrap();
        fs::create_dir_all(&dev_dir).unwrap();
        fs::create_dir_all(&udev_dir).unwrap();

        let disk_sys = sys_block.join("sdb");
        fs::create_dir_all(disk_sys.join("device")).unwrap();
        fs::create_dir_all(disk_sys.join("queue")).unwrap();
        fs::write(disk_sys.join("size"), "1000000\n").unwrap();
        fs::write(disk_sys.join("removable"), "1\n").unwrap();
        fs::write(disk_sys.join("ro"), "0\n").unwrap();
        fs::write(disk_sys.join("dev"), "8:16\n").unwrap();
        fs::write(disk_sys.join("device/model"), "NVME USB 3.2\n").unwrap();
        fs::write(disk_sys.join("queue/logical_block_size"), "512\n").unwrap();
        fs::write(disk_sys.join("queue/physical_block_size"), "4096\n").unwrap();

        let parts = [
            ("sdb1", 1, 2048, 409600, "8:17", "E:ID_PART_ENTRY_TYPE=c12a7328-f81f-11d2-ba4b-00a0c93ec93b\nE:ID_FS_TYPE=vfat\nE:ID_PART_ENTRY_NAME=EFI\\x20System\\x20Partition\n"),
            ("sdb2", 2, 411648, 819200, "8:18", "E:ID_FS_TYPE=exfat\nE:ID_FS_LABEL_ENC=UNIXNU_XFER\n"),
            ("sdb3", 3, 1230848, 100000, "8:19", "E:ID_PART_ENTRY_TYPE=7c3457ef-0000-11aa-aa11-00306543ecac\nE:ID_FS_TYPE=apfs\nE:ID_PART_ENTRY_NAME=Mac\\x20Data\n"),
            ("sdb4", 4, 1330848, 100000, "8:20", "E:ID_PART_ENTRY_TYPE=7c3457ef-0000-11aa-aa11-00306543ecac\n"),
        ];
        fs::write(udev_dir.join("b8:16"), "E:ID_PART_TABLE_TYPE=gpt\n").unwrap();
        for (name, idx, start, size, devnum, data) in parts {
            let pd = disk_sys.join(name);
            fs::create_dir_all(&pd).unwrap();
            fs::write(pd.join("partition"), format!("{idx}\n")).unwrap();
            fs::write(pd.join("start"), format!("{start}\n")).unwrap();
            fs::write(pd.join("size"), format!("{size}\n")).unwrap();
            fs::write(pd.join("dev"), format!("{devnum}\n")).unwrap();
            fs::write(udev_dir.join(format!("b{devnum}")), data).unwrap();
        }

        let dev_file = dev_dir.join("sdb");
        fs::write(&dev_file, b"fake").unwrap();
        fs::set_permissions(&dev_file, fs::Permissions::from_mode(0o000)).unwrap();

        let disks = scan_sysfs_disks_with_udev(&sys_block, &dev_dir, &udev_dir).unwrap();
        let _ = fs::set_permissions(&dev_file, fs::Permissions::from_mode(0o644));

        // Also verify root-mode enrichment (fallback_mode = false) populates empty partition names.
        let mut root_disk = DiscoveredDisk {
            path: "/dev/sdb".to_string(),
            name: "sdb".to_string(),
            kind: DiskKind::BlockDevice,
            size_bytes: 512_000_000_000,
            sector_size: 512,
            physical_sector_size: 4096,
            is_4kn: false,
            model: Some("3.2".to_string()),
            vendor: Some("NVME USB".to_string()),
            removable: false,
            usb_external: true,
            access_denied: false,
            read_only: false,
            partition_table: PartitionTableKind::Gpt,
            has_apple_fs: true,
            partitions: vec![DiscoveredPartition {
                index: 2,
                node: Some("/dev/sdb2".to_string()),
                name: None,
                type_guid: Some("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7".to_string()),
                part_guid: None,
                mbr_type: None,
                start_lba: 411648,
                end_lba: 1230847,
                start_offset_bytes: 411648 * 512,
                size_bytes: 819200 * 512,
                fs_kind: AppleFsKind::Unknown,
                fs_label: "其他".to_string(),
                magic_detected: None,
                apfs_info: None,
                hfs_info: None,
                encrypted: None,
            }],
            mount_command: None,
            note: None,
            format_label: None,
            format_detail: None,
            format_read_only: false,
            unsupported_reason: None,
        };
        let sysfs_parts = vec![SysfsPartitionInfo {
            name: "sdb2".to_string(),
            node: "/dev/sdb2".to_string(),
            index: 2,
            start_offset_bytes: 411648 * 512,
            size_bytes: 819200 * 512,
        }];
        enrich_partitions_from_udev(&mut root_disk, &disk_sys, &sysfs_parts, &udev_dir, false);
        assert_eq!(root_disk.partitions[0].fs_label, "exFAT");
        assert_eq!(root_disk.partitions[0].name.as_deref(), Some("UNIXNU_XFER"));

        let _ = fs::remove_dir_all(&dir);

        let sdb = disks.iter().find(|d| d.name == "sdb").unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(sdb.access_denied);
            assert_eq!(sdb.partition_table, PartitionTableKind::Gpt);
            assert!(sdb.has_apple_fs);
            assert_eq!(sdb.partitions.len(), 4);
            assert_eq!(sdb.partitions[0].fs_label, "EFI");
            assert_eq!(sdb.partitions[0].name.as_deref(), Some("EFI System Partition"));
            assert_eq!(sdb.partitions[1].fs_label, "exFAT");
            assert_eq!(sdb.partitions[1].name.as_deref(), Some("UNIXNU_XFER"));
            assert_eq!(sdb.partitions[2].fs_label, "APFS");
            assert_eq!(sdb.partitions[2].name.as_deref(), Some("Mac Data"));
            assert_eq!(sdb.partitions[3].fs_label, "APFS");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn udev_whole_disk_vfat_gadget_is_detected_as_non_apple_fat16() {
        let dir = make_temp_dir("sysfs_udev_whole_disk_gadget");
        let disk_sys = dir.join("sdb");
        let udev_dir = dir.join("udev");
        fs::create_dir_all(&disk_sys).unwrap();
        fs::create_dir_all(&udev_dir).unwrap();
        fs::write(disk_sys.join("dev"), "8:16\n").unwrap();
        fs::write(
            udev_dir.join("b8:16"),
            "E:ID_FS_TYPE=vfat\nE:ID_FS_VERSION=FAT16\nE:ID_FS_LABEL_ENC=L4T-README\n",
        )
        .unwrap();

        let mut gadget = DiscoveredDisk {
            path: "/dev/sdb".to_string(),
            name: "sdb".to_string(),
            kind: DiskKind::BlockDevice,
            size_bytes: 16 * 1024 * 1024,
            sector_size: 512,
            physical_sector_size: 512,
            is_4kn: false,
            model: Some("File-Stor Gadget".to_string()),
            vendor: Some("Linux".to_string()),
            removable: true,
            usb_external: true,
            access_denied: true,
            read_only: true,
            partition_table: PartitionTableKind::Unknown,
            has_apple_fs: false,
            partitions: Vec::new(),
            mount_command: None,
            note: None,
            format_label: None,
            format_detail: None,
            format_read_only: false,
            unsupported_reason: None,
        };
        enrich_partitions_from_udev(&mut gadget, &disk_sys, &[], &udev_dir, true);
        let _ = fs::remove_dir_all(&dir);

        assert!(!gadget.has_apple_fs);
        assert_eq!(gadget.partitions.len(), 1);
        assert_eq!(gadget.partitions[0].name.as_deref(), Some("L4T-README"));
        assert_eq!(gadget.partitions[0].fs_label, "FAT16");
        assert_eq!(gadget.partitions[0].fs_kind, AppleFsKind::Unknown);
    }

    #[test]
    fn inspect_disk_path_handles_dmg_streamopt_vmdk_iso_and_vdi_safely() {
        let dir = make_temp_dir("formats_scan");

        // Valid UDZO DMG (not parsed by RawFileReader, forced RO, --read-only mount command)
        let dmg_path = dir.join("backup.dmg");
        let mut mish = vec![0u8; 204 + 2 * 40];
        mish[0..4].copy_from_slice(b"mish");
        mish[200..204].copy_from_slice(&2u32.to_be_bytes());
        mish[204..208].copy_from_slice(&0x8000_0005u32.to_be_bytes());
        mish[244..248].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        let b64 = {
            const T: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut s = String::new();
            for c in mish.chunks(3) {
                let b0 = c[0];
                let b1 = *c.get(1).unwrap_or(&0);
                let b2 = *c.get(2).unwrap_or(&0);
                s.push(T[(b0 >> 2) as usize] as char);
                s.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
                s.push(if c.len() > 1 { T[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char } else { '=' });
                s.push(if c.len() > 2 { T[(b2 & 0x3f) as usize] as char } else { '=' });
            }
            s
        };
        let xml = format!(
            "<plist><dict><key>resource-fork</key><dict><key>blkx</key><array><dict><key>Data</key><data>{b64}</data></dict></array></dict></dict></plist>"
        );
        let mut dmg = xml.into_bytes();
        let xml_len = dmg.len() as u64;
        let mut koly = [0u8; 512];
        koly[0..4].copy_from_slice(b"koly");
        koly[4..8].copy_from_slice(&4u32.to_be_bytes());
        koly[8..12].copy_from_slice(&512u32.to_be_bytes());
        koly[224..232].copy_from_slice(&xml_len.to_be_bytes());
        koly[492..500].copy_from_slice(&8192u64.to_be_bytes());
        dmg.extend_from_slice(&koly);
        fs::write(&dmg_path, &dmg).unwrap();

        let dmg_disk = inspect_disk_path(&dmg_path).unwrap();
        assert_eq!(dmg_disk.kind, DiskKind::DmgImage);
        assert_eq!(dmg_disk.size_bytes, 8192 * 512);
        assert!(dmg_disk.read_only);
        assert!(dmg_disk.format_read_only);
        assert_eq!(dmg_disk.format_label.as_deref(), Some("DMG"));
        assert!(dmg_disk.unsupported_reason.is_none());
        assert!(dmg_disk
            .mount_command
            .as_deref()
            .is_some_and(|c| c.contains("--read-only")));

        // streamOptimized VMDK forced RO
        let vmdk_path = dir.join("stream.vmdk");
        let mut vmdk = vec![0u8; 64];
        vmdk[0..4].copy_from_slice(b"KDMV");
        vmdk[4..8].copy_from_slice(&3u32.to_le_bytes());
        vmdk[12..20].copy_from_slice(&4096u64.to_le_bytes());
        fs::write(&vmdk_path, &vmdk).unwrap();
        let vmdk_disk = inspect_disk_path(&vmdk_path).unwrap();
        assert_eq!(vmdk_disk.kind, DiskKind::VmdkImage);
        assert!(vmdk_disk.read_only);
        assert!(vmdk_disk.format_read_only);
        assert_eq!(vmdk_disk.size_bytes, 4096 * 512);

        // VDI rejected cleanly
        let vdi_path = dir.join("vm.vdi");
        let mut vdi = vec![0u8; 128];
        vdi[0x40..0x44].copy_from_slice(&0xbeda_107fu32.to_le_bytes());
        fs::write(&vdi_path, &vdi).unwrap();
        let vdi_disk = inspect_disk_path(&vdi_path).unwrap();
        assert_eq!(vdi_disk.kind, DiskKind::VdiImage);
        assert_eq!(vdi_disk.format_label.as_deref(), Some("VDI"));
        assert!(vdi_disk.unsupported_reason.is_some());
        assert!(vdi_disk.mount_command.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpt_batch_reads_partition_table_in_single_io_and_aligned_reader_reuses_tls_buf() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingReader<'a> {
            inner: &'a dyn BlockReader,
            reads: AtomicUsize,
        }

        impl BlockReader for CountingReader<'_> {
            fn size_bytes(&self) -> u64 {
                self.inner.size_bytes()
            }

            fn read_exact_at(
                &self,
                offset: u64,
                buf: &mut [u8],
            ) -> std::result::Result<(), ReadBlockError> {
                self.reads.fetch_add(1, Ordering::Relaxed);
                self.inner.read_exact_at(offset, buf)
            }
        }

        let dir = make_temp_dir("gpt_batch_aligned");
        let img_path = dir.join("disk4k_aligned.img");
        let mut img = build_gpt_image(
            4096,
            64,
            &[
                (6, 9, EFI_SYSTEM_TYPE_GUID, "EFI"),
                (10, 60, APFS_CONTAINER_TYPE_GUID, "MacOS_APFS"),
            ],
        );
        write_nxsb(&mut img[10 * 4096..], 4096, 51, [0xAB; 16]);
        fs::write(&img_path, &img).unwrap();

        let file = File::open(&img_path).unwrap();
        let raw_aligned = RawFileReader {
            file,
            size: img.len() as u64,
            sector_size: 4096,
            aligned_reads: true,
        };

        // Exercise unaligned small read + sector-aligned read + cross-sector unaligned read.
        let mut unaligned = [0u8; 92];
        raw_aligned.read_exact_at(4096, &mut unaligned).unwrap();
        assert_eq!(&unaligned[0..8], GPT_SIGNATURE);

        let mut cross_sector = [0u8; 100];
        raw_aligned
            .read_exact_at(4096 - 50, &mut cross_sector)
            .unwrap();
        assert_eq!(&cross_sector[50..58], GPT_SIGNATURE);

        let mut exact_sector = vec![0u8; 4096];
        raw_aligned.read_exact_at(4096, &mut exact_sector).unwrap();
        assert_eq!(&exact_sector[0..8], GPT_SIGNATURE);

        // Verify try_parse_gpt performs only 2 reads total (header + 1 batched table read).
        let counting = CountingReader {
            inner: &raw_aligned,
            reads: AtomicUsize::new(0),
        };
        let parts = try_parse_gpt(&counting, 4096).unwrap().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].name.as_deref(), Some("EFI"));
        assert_eq!(parts[1].name.as_deref(), Some("MacOS_APFS"));
        assert_eq!(
            counting.reads.load(Ordering::Relaxed),
            2,
            "expected 1 header read + 1 batched GPT table read"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
