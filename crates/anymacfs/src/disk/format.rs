use std::fs::{self, File};
use std::io;
use std::path::Path;

use anymacfs_dmg::udif::{
    KOLY_MAGIC, KOLY_SIZE, MAX_DMG_XML_BYTES, MISH_HEADER_SIZE, MISH_MAGIC, MISH_RUN_SIZE,
    UDIF_ADC, UDIF_BZ2, UDIF_COMMENT, UDIF_IGNORE, UDIF_LAST, UDIF_LZFSE, UDIF_LZMA, UDIF_ZERO,
    UDRW, UDZO,
};
use serde::{Deserialize, Serialize};

const QCOW_MAGIC: [u8; 4] = *b"QFI\xfb";
const ENCRCDSA_MAGIC: [u8; 8] = *b"encrcdsa";
const VMDK_SPARSE_MAGIC: [u8; 4] = *b"KDMV";
const VMDK_DESCRIPTOR_PREFIX: &[u8] = b"# Disk DescriptorFile";
const VMDK_SP_FLAG_COMPRESSED: u32 = 1 << 16;
const VHDX_MAGIC: [u8; 8] = *b"vhdxfile";
const VPC_MAGIC: [u8; 8] = *b"conectix";
const VDI_MAGIC_LE: u32 = 0xbeda_107f;
const PARALLELS_MAGIC_1: [u8; 16] = *b"WithoutFreeSpace";
const PARALLELS_MAGIC_2: [u8; 16] = *b"WithouFreSpacExt";
const QED_MAGIC: [u8; 4] = *b"QED\x00";
const BOCHS_MAGIC: &[u8] = b"Bochs Virtual HD Image";
const ISO9660_MAGIC: [u8; 5] = *b"CD001";
const UDF_BEA01_MAGIC: [u8; 5] = *b"BEA01";
const UDF_NSR02_MAGIC: [u8; 5] = *b"NSR02";
const UDF_NSR03_MAGIC: [u8; 5] = *b"NSR03";
const MAX_PLIST_DEPTH: usize = 64;
#[cfg(target_os = "linux")]
const BLKGETSIZE64: libc::Ioctl = libc::_IOR::<u64>(0x12, 114) as libc::Ioctl;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    BlockDevice,
    Raw,
    Qcow2,
    Qcow1,
    Dmg,
    EncryptedDmg,
    Vmdk,
    Vhdx,
    Vpc,
    Iso,
    Cdr,
    Vdi,
    Parallels,
    Qed,
    Bochs,
    Cloop,
}

impl ImageFormat {
    pub const fn kind_str(self) -> &'static str {
        match self {
            Self::BlockDevice => "block",
            Self::Raw => "raw",
            Self::Qcow2 | Self::Qcow1 => "qcow2",
            Self::Dmg | Self::EncryptedDmg => "dmg",
            Self::Vmdk => "vmdk",
            Self::Vhdx => "vhdx",
            Self::Vpc => "vhd",
            Self::Iso => "iso",
            Self::Cdr => "cdr",
            Self::Vdi => "vdi",
            Self::Parallels | Self::Qed | Self::Bochs | Self::Cloop => "image",
        }
    }

    pub const fn format_label(self) -> Option<&'static str> {
        match self {
            Self::BlockDevice => None,
            Self::Raw => Some("RAW"),
            Self::Qcow2 => Some("QCOW2"),
            Self::Qcow1 => Some("QCOW1"),
            Self::Dmg | Self::EncryptedDmg => Some("DMG"),
            Self::Vmdk => Some("VMDK"),
            Self::Vhdx => Some("VHDX"),
            Self::Vpc => Some("VHD"),
            Self::Iso => Some("ISO"),
            Self::Cdr => Some("CDR"),
            Self::Vdi => Some("VDI"),
            Self::Parallels => Some("PARALLELS"),
            Self::Qed => Some("QED"),
            Self::Bochs => Some("BOCHS"),
            Self::Cloop => Some("CLOOP"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedImageFormat {
    pub format: ImageFormat,
    /// QEMU block driver (`raw`, `qcow2`, `dmg`, `vmdk`, `vhdx`, `vpc`), or `None` if unsupported.
    pub driver: Option<&'static str>,
    pub force_read_only: bool,
    pub supported: bool,
    pub unsupported_reason: Option<String>,
    pub virtual_size_hint: Option<u64>,
    pub detail: Option<String>,
}

impl DetectedImageFormat {
    pub const fn format_label(&self) -> Option<&'static str> {
        self.format.format_label()
    }

    pub const fn kind_str(&self) -> &'static str {
        self.format.kind_str()
    }
}

/// Probes disk/image container format strictly by magic bytes (extension only disambiguates `.cdr` vs `.iso`
/// and fallback notes for trailer-less `.dmg`).
pub fn probe_image_format(path: &Path) -> io::Result<DetectedImageFormat> {
    #[cfg(target_os = "windows")]
    if is_windows_raw_device_path(path) {
        let size = File::open(path)
            .ok()
            .and_then(|f| probe_file_or_device_size(&f));
        return Ok(DetectedImageFormat {
            format: ImageFormat::BlockDevice,
            driver: Some("raw"),
            force_read_only: false,
            supported: true,
            unsupported_reason: None,
            virtual_size_hint: size,
            detail: None,
        });
    }

    let meta = fs::metadata(path)?;
    if is_block_device_meta(&meta) {
        let size = File::open(path)
            .ok()
            .and_then(|f| probe_file_or_device_size(&f));
        return Ok(DetectedImageFormat {
            format: ImageFormat::BlockDevice,
            driver: Some("raw"),
            force_read_only: false,
            supported: true,
            unsupported_reason: None,
            virtual_size_hint: size,
            detail: None,
        });
    }
    if !meta.is_file() {
        return Ok(DetectedImageFormat {
            format: ImageFormat::Raw,
            driver: Some("raw"),
            force_read_only: false,
            supported: true,
            unsupported_reason: None,
            virtual_size_hint: None,
            detail: None,
        });
    }
    let file = File::open(path)?;
    Ok(probe_image_format_from_file(&file, meta.len(), path))
}

/// Probes a regular image file's format using an already-opened read handle.
pub fn probe_image_format_from_file(file: &File, file_len: u64, path: &Path) -> DetectedImageFormat {
    let mut head = [0u8; 512];
    let head_len = (file_len as usize).min(head.len());
    let has_head = head_len == 0 || read_exact_at_file(file, &mut head[..head_len], 0).is_ok();
    let head_slice = if has_head { &head[..head_len] } else { &[] };

    // 1. QCOW2 / QCOW1 (`QFI\xfb` @ 0)
    if head_slice.len() >= 4 && head_slice[0..4] == QCOW_MAGIC {
        return classify_qcow(head_slice);
    }

    // 2. Encrypted UDIF DMG (`encrcdsa` @ 0)
    if head_slice.len() >= 8 && head_slice[0..8] == ENCRCDSA_MAGIC {
        return DetectedImageFormat {
            format: ImageFormat::EncryptedDmg,
            driver: None,
            force_read_only: true,
            supported: false,
            unsupported_reason: Some(
                "检测到加密 DMG 镜像 (encrcdsa)；当前内置静态 QEMU 10.2.4 不支持挂载加密 DMG，请在 macOS 上解密并转换为 UDZO/UDBZ/UDRW 格式后再挂载".to_string(),
            ),
            virtual_size_hint: None,
            detail: Some("加密 UDIF DMG (encrcdsa)".to_string()),
        };
    }

    // 3. UDIF DMG (`koly` trailer at `file_len - 512`)
    if let Some(dmg) = try_classify_udif_dmg(file, file_len) {
        return dmg;
    }

    // 4. VMDK sparse (`KDMV` @ 0) or descriptor text
    if head_slice.len() >= 4 && head_slice[0..4] == VMDK_SPARSE_MAGIC {
        return classify_vmdk_sparse(head_slice);
    }
    if is_vmdk_descriptor(head_slice) {
        return DetectedImageFormat {
            format: ImageFormat::Vmdk,
            driver: Some("vmdk"),
            force_read_only: false,
            supported: true,
            unsupported_reason: None,
            virtual_size_hint: None,
            detail: Some("VMDK 描述符镜像".to_string()),
        };
    }

    // 5. VHDX (`vhdxfile` @ 0)
    if head_slice.len() >= 8 && head_slice[0..8] == VHDX_MAGIC {
        return DetectedImageFormat {
            format: ImageFormat::Vhdx,
            driver: Some("vhdx"),
            force_read_only: false,
            supported: true,
            unsupported_reason: None,
            virtual_size_hint: None,
            detail: Some("VHDX".to_string()),
        };
    }

    // 6. Known unsupported container formats (rejected before launching QEMU)
    if head_slice.len() >= 0x44 && le_u32(head_slice, 0x40) == VDI_MAGIC_LE {
        return DetectedImageFormat {
            format: ImageFormat::Vdi,
            driver: None,
            force_read_only: false,
            supported: false,
            unsupported_reason: Some(
                "检测到 VirtualBox VDI 镜像；当前内置静态 QEMU 10.2.4 未编入 vdi 驱动，请先使用 qemu-img convert -f vdi -O qcow2/raw 转换后再挂载".to_string(),
            ),
            virtual_size_hint: None,
            detail: Some("VirtualBox VDI".to_string()),
        };
    }
    if head_slice.len() >= 16
        && (head_slice[0..16] == PARALLELS_MAGIC_1 || head_slice[0..16] == PARALLELS_MAGIC_2)
    {
        return DetectedImageFormat {
            format: ImageFormat::Parallels,
            driver: None,
            force_read_only: false,
            supported: false,
            unsupported_reason: Some(
                "检测到 Parallels 虚拟磁盘镜像；当前内置静态 QEMU 10.2.4 未编入 parallels 驱动，请先转换为 qcow2 或 raw 后再挂载".to_string(),
            ),
            virtual_size_hint: None,
            detail: Some("Parallels HDD".to_string()),
        };
    }
    if head_slice.len() >= 4 && head_slice[0..4] == QED_MAGIC {
        return DetectedImageFormat {
            format: ImageFormat::Qed,
            driver: None,
            force_read_only: false,
            unsupported_reason: Some(
                "检测到 QED 镜像；当前内置静态 QEMU 10.2.4 未编入 qed 驱动，请先使用 qemu-img 转换为 qcow2 或 raw 后再挂载".to_string(),
            ),
            supported: false,
            virtual_size_hint: None,
            detail: Some("QED".to_string()),
        };
    }
    if head_slice.len() >= BOCHS_MAGIC.len() && &head_slice[..BOCHS_MAGIC.len()] == BOCHS_MAGIC {
        return DetectedImageFormat {
            format: ImageFormat::Bochs,
            driver: None,
            force_read_only: false,
            supported: false,
            unsupported_reason: Some(
                "检测到 Bochs 虚拟磁盘镜像；当前内置静态 QEMU 10.2.4 未编入 bochs 驱动，请先转换为 qcow2 或 raw 后再挂载".to_string(),
            ),
            virtual_size_hint: None,
            detail: Some("Bochs Virtual HD".to_string()),
        };
    }
    if is_cloop(head_slice) {
        return DetectedImageFormat {
            format: ImageFormat::Cloop,
            driver: None,
            force_read_only: true,
            supported: false,
            unsupported_reason: Some(
                "检测到 cloop 压缩只读镜像；当前内置静态 QEMU 10.2.4 未编入 cloop 驱动，请先解压为 raw 镜像后再挂载".to_string(),
            ),
            virtual_size_hint: None,
            detail: Some("cloop".to_string()),
        };
    }

    // 7. VPC / VHD (`conectix` footer at `file_len - 512` or `file_len - 511`)
    if let Some(vpc) = try_classify_vpc(file, file_len) {
        return vpc;
    }

    // 8. Optical / raw Apple partition map images (ISO9660, UDF, APM) -> driver=raw, forced RO
    let ext_lower = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let is_cdr_ext = ext_lower == "cdr";

    if let Some(optical_detail) = detect_iso_udf_or_apm(file, file_len, head_slice) {
        let format = if is_cdr_ext {
            ImageFormat::Cdr
        } else {
            ImageFormat::Iso
        };
        return DetectedImageFormat {
            format,
            driver: Some("raw"),
            force_read_only: true,
            supported: true,
            unsupported_reason: None,
            virtual_size_hint: (file_len > 0).then_some(file_len),
            detail: Some(optical_detail.to_string()),
        };
    }

    // 9. Fallback raw (including trailer-less UDRW `.dmg` files)
    let detail = if ext_lower == "dmg" {
        Some("无 koly 尾部 DMG (按 raw 处理)".to_string())
    } else {
        None
    };
    DetectedImageFormat {
        format: ImageFormat::Raw,
        driver: Some("raw"),
        force_read_only: false,
        supported: true,
        unsupported_reason: None,
        virtual_size_hint: (file_len > 0).then_some(file_len),
        detail,
    }
}

fn classify_qcow(head: &[u8]) -> DetectedImageFormat {
    if head.len() < 8 {
        return DetectedImageFormat {
            format: ImageFormat::Qcow2,
            driver: None,
            force_read_only: false,
            supported: false,
            unsupported_reason: Some("QCOW 镜像头部过短，无法解析版本信息".to_string()),
            virtual_size_hint: None,
            detail: Some("QCOW (损坏)".to_string()),
        };
    }
    let version = be_u32(head, 4);
    match version {
        2 | 3 => {
            let virtual_size_hint = (head.len() >= 32)
                .then(|| be_u64(head, 24))
                .filter(|&v| v > 0);
            let crypt_method = if head.len() >= 36 {
                be_u32(head, 32)
            } else {
                0
            };
            match crypt_method {
                0 => DetectedImageFormat {
                    format: ImageFormat::Qcow2,
                    driver: Some("qcow2"),
                    force_read_only: false,
                    supported: true,
                    unsupported_reason: None,
                    virtual_size_hint,
                    detail: Some(format!("QCOW2 v{version}")),
                },
                1 => DetectedImageFormat {
                    format: ImageFormat::Qcow2,
                    driver: Some("qcow2"),
                    force_read_only: false,
                    supported: false,
                    unsupported_reason: Some(
                        "检测到 AES-CBC 加密的 QCOW2 镜像；当前内置静态 QEMU 10.2.4 已移除 AES-CBC 支持，请先使用 qemu-img 解密转换后再挂载".to_string(),
                    ),
                    virtual_size_hint,
                    detail: Some(format!("QCOW2 v{version} (AES 加密)")),
                },
                2 => DetectedImageFormat {
                    format: ImageFormat::Qcow2,
                    driver: Some("qcow2"),
                    force_read_only: false,
                    supported: false,
                    unsupported_reason: Some(
                        "检测到 LUKS 加密的 QCOW2 镜像；当前内置静态 QEMU 10.2.4 未编入 PBKDF 加密库，无法直接打开，请先在宿主机解密转换后再挂载".to_string(),
                    ),
                    virtual_size_hint,
                    detail: Some(format!("QCOW2 v{version} (LUKS 加密)")),
                },
                other => DetectedImageFormat {
                    format: ImageFormat::Qcow2,
                    driver: Some("qcow2"),
                    force_read_only: false,
                    supported: false,
                    unsupported_reason: Some(format!(
                        "检测到加密 QCOW2 镜像 (crypt_method={other})；当前内置静态 QEMU 10.2.4 不支持容器层加密"
                    )),
                    virtual_size_hint,
                    detail: Some(format!("QCOW2 v{version} (加密)")),
                },
            }
        }
        1 => DetectedImageFormat {
            format: ImageFormat::Qcow1,
            driver: None,
            force_read_only: false,
            supported: false,
            unsupported_reason: Some(
                "检测到 QCOW1 (v1) 旧版镜像；当前内置静态 QEMU 10.2.4 未编入 qcow1 驱动，请先使用 qemu-img 转换为 qcow2 或 raw 后再挂载".to_string(),
            ),
            virtual_size_hint: None,
            detail: Some("QCOW1 (v1)".to_string()),
        },
        other => DetectedImageFormat {
            format: ImageFormat::Qcow2,
            driver: None,
            force_read_only: false,
            supported: false,
            unsupported_reason: Some(format!("检测到不支持的 QCOW 镜像版本: v{other}")),
            virtual_size_hint: None,
            detail: Some(format!("QCOW v{other}")),
        },
    }
}

fn classify_vmdk_sparse(head: &[u8]) -> DetectedImageFormat {
    let version = if head.len() >= 8 {
        le_u32(head, 4)
    } else {
        0
    };
    let flags = if head.len() >= 12 {
        le_u32(head, 8)
    } else {
        0
    };
    let virtual_size_hint = (head.len() >= 20)
        .then(|| le_u64(head, 12).checked_mul(512))
        .flatten()
        .filter(|&v| v > 0);
    let stream_optimized = version == 3 || (flags & VMDK_SP_FLAG_COMPRESSED) != 0;
    if stream_optimized {
        DetectedImageFormat {
            format: ImageFormat::Vmdk,
            driver: Some("vmdk"),
            force_read_only: true,
            supported: true,
            unsupported_reason: None,
            virtual_size_hint,
            detail: Some("VMDK streamOptimized (强制只读)".to_string()),
        }
    } else {
        DetectedImageFormat {
            format: ImageFormat::Vmdk,
            driver: Some("vmdk"),
            force_read_only: false,
            supported: true,
            unsupported_reason: None,
            virtual_size_hint,
            detail: Some(format!("VMDK sparse v{version}")),
        }
    }
}

fn is_vmdk_descriptor(head: &[u8]) -> bool {
    let mut slice = head;
    if slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
        slice = &slice[3..];
    }
    while let Some((&b, rest)) = slice.split_first() {
        if b.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    slice.starts_with(VMDK_DESCRIPTOR_PREFIX)
}

fn is_cloop(head: &[u8]) -> bool {
    if head.len() < 16 || !head.starts_with(b"#!") {
        return false;
    }
    let inspect_len = head.len().min(128);
    let prefix = &head[..inspect_len];
    contains_bytes(prefix, b"V2.0 Format") || contains_bytes(prefix, b"V3.0")
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn try_classify_vpc(file: &File, file_len: u64) -> Option<DetectedImageFormat> {
    let footer_offsets: &[u64] = if file_len >= 512 {
        &[file_len - 512, file_len - 511]
    } else if file_len >= 511 {
        &[file_len - 511]
    } else {
        return None;
    };

    for &off in footer_offsets {
        let avail = (file_len - off) as usize;
        if avail < 64 {
            continue;
        }
        let mut footer = [0u8; 64];
        if read_exact_at_file(file, &mut footer, off).is_err() {
            continue;
        }
        if footer[0..8] != VPC_MAGIC {
            continue;
        }
        let current_size = be_u64(&footer, 48);
        let disk_type = be_u32(&footer, 60);
        let detail = match disk_type {
            2 => "VHD (VPC fixed)".to_string(),
            3 => "VHD (VPC dynamic)".to_string(),
            4 => "VHD (VPC differencing)".to_string(),
            _ => "VHD (VPC)".to_string(),
        };
        return Some(DetectedImageFormat {
            format: ImageFormat::Vpc,
            driver: Some("vpc"),
            force_read_only: false,
            supported: true,
            unsupported_reason: None,
            virtual_size_hint: (current_size > 0).then_some(current_size),
            detail: Some(detail),
        });
    }
    None
}

fn detect_iso_udf_or_apm(file: &File, file_len: u64, head: &[u8]) -> Option<&'static str> {
    // ISO9660 primary/supplementary/boot volume descriptor signature `CD001`.
    for off in [0x8001u64, 0x8801u64, 0x9001u64] {
        if off.checked_add(5).is_some_and(|end| end <= file_len) {
            let mut sig = [0u8; 5];
            if read_exact_at_file(file, &mut sig, off).is_ok() && sig == ISO9660_MAGIC {
                return Some("ISO 9660 光盘镜像");
            }
        }
    }

    // UDF volume recognition sequence: `BEA01` @ 0x8001 and `NSR02`/`NSR03` in adjacent 2048B descriptor.
    if 0x8001u64.checked_add(5).is_some_and(|end| end <= file_len) {
        let mut bea = [0u8; 5];
        if read_exact_at_file(file, &mut bea, 0x8001).is_ok() && bea == UDF_BEA01_MAGIC {
            for k in 1u64..=4 {
                let off = 0x8001u64 + k * 2048;
                if off.checked_add(5).is_none_or(|end| end > file_len) {
                    break;
                }
                let mut nsr = [0u8; 5];
                if read_exact_at_file(file, &mut nsr, off).is_ok()
                    && (nsr == UDF_NSR02_MAGIC || nsr == UDF_NSR03_MAGIC)
                {
                    return Some("UDF 光盘镜像");
                }
            }
        }
    }

    // Apple Partition Map (APM): `ER` @ 0, block_size BE u16 @ 2 in {512, 2048}, `PM` @ block_size.
    if head.len() >= 4 && head[0..2] == *b"ER" {
        let block_size = be_u16(head, 2);
        if matches!(block_size, 512 | 2048) {
            let pm_off = u64::from(block_size);
            if pm_off.checked_add(2).is_some_and(|end| end <= file_len) {
                let mut pm = [0u8; 2];
                if read_exact_at_file(file, &mut pm, pm_off).is_ok() && pm == *b"PM" {
                    return Some("Apple 分区表镜像 (APM)");
                }
            }
        }
    }

    None
}

fn try_classify_udif_dmg(file: &File, file_len: u64) -> Option<DetectedImageFormat> {
    if file_len < KOLY_SIZE {
        return None;
    }
    let mut koly = [0u8; 512];
    if read_exact_at_file(file, &mut koly, file_len - KOLY_SIZE).is_err() {
        return None;
    }
    if &koly[0..4] != KOLY_MAGIC {
        return None;
    }
    let version = be_u32(&koly, 4);
    let header_size = be_u32(&koly, 8);
    if version != 4 || header_size != 512 {
        return None;
    }

    let xml_offset = be_u64(&koly, 216);
    let xml_length = be_u64(&koly, 224);
    let sector_count = be_u64(&koly, 492);
    let virtual_size_hint = sector_count.checked_mul(512).filter(|&v| v > 0);

    let reject_dmg = |reason: String, detail: &str| DetectedImageFormat {
        format: ImageFormat::Dmg,
        driver: Some("dmg"),
        force_read_only: true,
        supported: false,
        unsupported_reason: Some(reason),
        virtual_size_hint,
        detail: Some(detail.to_string()),
    };

    if xml_length == 0 || xml_length > MAX_DMG_XML_BYTES {
        return Some(reject_dmg(
            format!(
                "UDIF DMG 镜像 XML plist 长度异常 ({xml_length} B，上限 {MAX_DMG_XML_BYTES} B)，无法安全校验压缩块类型"
            ),
            "UDIF DMG (元数据异常)",
        ));
    }
    let xml_end = match xml_offset.checked_add(xml_length) {
        Some(end) if end <= file_len - KOLY_SIZE => end,
        _ => {
            return Some(reject_dmg(
                "UDIF DMG 镜像 XML plist 偏移越界，无法安全校验压缩块类型".to_string(),
                "UDIF DMG (元数据越界)",
            ));
        }
    };
    let _ = xml_end;

    let Ok(xml_len_usize) = usize::try_from(xml_length) else {
        return Some(reject_dmg(
            "UDIF DMG 镜像 XML plist 长度超出内存寻址范围".to_string(),
            "UDIF DMG (元数据异常)",
        ));
    };
    let mut xml_bytes = vec![0u8; xml_len_usize];
    if let Err(err) = read_exact_at_file(file, &mut xml_bytes, xml_offset) {
        return Some(reject_dmg(
            format!("读取 UDIF DMG XML plist 元数据失败: {err}"),
            "UDIF DMG (读取失败)",
        ));
    }

    let blkx_blobs = match extract_blkx_mish_blobs(&xml_bytes) {
        Ok(blobs) => blobs,
        Err(msg) => {
            return Some(reject_dmg(
                format!("解析 UDIF DMG XML plist 块表失败: {msg}"),
                "UDIF DMG (块表解析失败)",
            ));
        }
    };

    let mut saw_mish = false;
    let mut has_zlib = false;
    let mut has_bz2 = false;

    for mish in &blkx_blobs {
        if mish.len() < MISH_HEADER_SIZE || &mish[0..4] != MISH_MAGIC {
            continue;
        }
        saw_mish = true;
        let declared_runs = be_u32(mish, 200) as usize;
        let avail_runs = (mish.len() - MISH_HEADER_SIZE) / MISH_RUN_SIZE;
        if declared_runs > avail_runs {
            return Some(reject_dmg(
                format!(
                    "UDIF DMG mish 块表被截断（声明 {declared_runs} 项，实际仅 {avail_runs} 项），无法安全校验压缩块类型"
                ),
                "UDIF DMG (块表截断)",
            ));
        }
        let run_count = if declared_runs == 0 {
            avail_runs
        } else {
            declared_runs
        };
        for idx in 0..run_count {
            let entry = MISH_HEADER_SIZE + idx * MISH_RUN_SIZE;
            let chunk_type = be_u32(mish, entry);
            match chunk_type {
                UDIF_ZERO | UDRW | UDIF_IGNORE | UDIF_COMMENT | UDIF_LAST => {}
                UDZO => has_zlib = true,
                UDIF_BZ2 => has_bz2 = true,
                UDIF_ADC => {
                    return Some(reject_dmg(
                        "检测到 ADC 压缩的 DMG 镜像 (0x80000004)；当前内置静态 QEMU 10.2.4 不支持 ADC 解压（会静默读出无效数据），请在 macOS 上用 hdiutil convert 转换为 UDZO/UDBZ/UDRW 格式后再挂载".to_string(),
                        "压缩 UDIF (ADC，不支持)",
                    ));
                }
                UDIF_LZFSE => {
                    return Some(reject_dmg(
                        "检测到 LZFSE (ULFO) 压缩的 DMG 镜像 (0x80000007)；当前内置静态 QEMU 10.2.4 缺少 dmg-lzfse 模块（会静默读出无效数据），请在 macOS 上用 hdiutil convert 转换为 UDZO/UDBZ/UDRW 格式后再挂载".to_string(),
                        "压缩 UDIF (LZFSE，不支持)",
                    ));
                }
                UDIF_LZMA => {
                    return Some(reject_dmg(
                        "检测到 LZMA (ULMO) 压缩的 DMG 镜像 (0x80000008)；当前内置静态 QEMU 10.2.4 不支持 LZMA 解压（会静默读出无效数据），请在 macOS 上用 hdiutil convert 转换为 UDZO/UDBZ/UDRW 格式后再挂载".to_string(),
                        "压缩 UDIF (LZMA，不支持)",
                    ));
                }
                other => {
                    return Some(reject_dmg(
                        format!(
                            "检测到未知压缩类型的 DMG 镜像 ({other:#010x})；当前内置静态 QEMU 10.2.4 无法安全解压（可能静默读出无效数据），请在 macOS 上用 hdiutil convert 转换为 UDZO/UDBZ/UDRW 格式后再挂载"
                        ),
                        "UDIF DMG (未知压缩类型)",
                    ));
                }
            }
        }
    }

    if !saw_mish {
        return Some(reject_dmg(
            "UDIF DMG 镜像缺少有效的 resource-fork.blkx mish 块表，无法安全校验压缩块类型".to_string(),
            "UDIF DMG (缺少块表)",
        ));
    }

    let detail = match (has_zlib, has_bz2) {
        (false, false) => "未压缩 UDIF (UDRW)",
        (true, false) => "压缩 UDIF (zlib)",
        (false, true) => "压缩 UDIF (bzip2)",
        (true, true) => "压缩 UDIF (zlib/bzip2)",
    };

    Some(DetectedImageFormat {
        format: ImageFormat::Dmg,
        driver: Some("dmg"),
        force_read_only: true,
        supported: true,
        unsupported_reason: None,
        virtual_size_hint,
        detail: Some(detail.to_string()),
    })
}

/// Minimal zero-dependency XML plist extractor for `resource-fork.blkx[].Data` blobs.
fn extract_blkx_mish_blobs(xml: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
    let mut parser = XmlPlistParser { data: xml, pos: 0 };
    parser.skip_prolog()?;
    let (tag, self_closing) = parser.next_start_tag()?;
    if tag != b"plist" {
        return Err("根节点不是 <plist>");
    }
    if self_closing {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    parser.skip_ws_and_misc()?;
    if parser.peek_end_tag(b"plist") {
        return Ok(out);
    }
    let (root_tag, root_empty) = parser.next_start_tag()?;
    if root_tag != b"dict" {
        return Err("plist 根节点内容不是 <dict>");
    }
    if !root_empty {
        parser.parse_root_dict(&mut out, 1)?;
    }
    Ok(out)
}

struct XmlPlistParser<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> XmlPlistParser<'a> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.data.get(self.pos) {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_prolog(&mut self) -> Result<(), &'static str> {
        // Strip optional UTF-8 BOM.
        if self.data[self.pos..].starts_with(&[0xEF, 0xBB, 0xBF]) {
            self.pos += 3;
        }
        self.skip_ws_and_misc()
    }

    fn skip_ws_and_misc(&mut self) -> Result<(), &'static str> {
        loop {
            self.skip_ws();
            let rest = &self.data[self.pos..];
            if rest.starts_with(b"<!--") {
                let end = find_subslice(&rest[4..], b"-->").ok_or("XML 注释未闭合")?;
                self.pos += 4 + end + 3;
            } else if rest.starts_with(b"<?") {
                let end = find_subslice(&rest[2..], b"?>").ok_or("XML 处理指令未闭合")?;
                self.pos += 2 + end + 2;
            } else if rest.starts_with(b"<!DOCTYPE") || rest.starts_with(b"<!doctype") {
                self.skip_doctype()?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn skip_doctype(&mut self) -> Result<(), &'static str> {
        self.pos += 9;
        let mut bracket_depth = 0usize;
        while let Some(&b) = self.data.get(self.pos) {
            self.pos += 1;
            match b {
                b'[' => bracket_depth += 1,
                b']' if bracket_depth > 0 => bracket_depth -= 1,
                b'>' if bracket_depth == 0 => return Ok(()),
                _ => {}
            }
        }
        Err("DOCTYPE 未闭合")
    }

    fn peek_end_tag(&self, expected: &[u8]) -> bool {
        let rest = &self.data[self.pos..];
        if !rest.starts_with(b"</") {
            return false;
        }
        let after = &rest[2..];
        if !after.starts_with(expected) {
            return false;
        }
        matches!(
            after.get(expected.len()),
            Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n')
        )
    }

    fn consume_end_tag(&mut self, expected: &[u8]) -> Result<(), &'static str> {
        self.skip_ws_and_misc()?;
        let rest = &self.data[self.pos..];
        if !rest.starts_with(b"</") {
            return Err("缺少 XML 结束标签");
        }
        self.pos += 2;
        let name = self.read_name()?;
        if name != expected {
            return Err("XML 结束标签不匹配");
        }
        self.skip_ws();
        if self.data.get(self.pos) != Some(&b'>') {
            return Err("XML 结束标签缺少 '>'");
        }
        self.pos += 1;
        Ok(())
    }

    fn next_start_tag(&mut self) -> Result<(&'a [u8], bool), &'static str> {
        self.skip_ws_and_misc()?;
        if self.data.get(self.pos) != Some(&b'<') {
            return Err("预期 XML 开始标签");
        }
        if self.data.get(self.pos + 1) == Some(&b'/') {
            return Err("意外的 XML 结束标签");
        }
        self.pos += 1;
        let name = self.read_name()?;
        let mut quote: Option<u8> = None;
        while let Some(&b) = self.data.get(self.pos) {
            self.pos += 1;
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
                continue;
            }
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'/' => {
                    if self.data.get(self.pos) == Some(&b'>') {
                        self.pos += 1;
                        return Ok((name, true));
                    }
                }
                b'>' => return Ok((name, false)),
                _ => {}
            }
        }
        Err("XML 开始标签未闭合")
    }

    fn read_name(&mut self) -> Result<&'a [u8], &'static str> {
        let start = self.pos;
        while let Some(&b) = self.data.get(self.pos) {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err("XML 标签名为空");
        }
        Ok(&self.data[start..self.pos])
    }

    fn read_text_until_end(&mut self, tag: &[u8]) -> Result<&'a [u8], &'static str> {
        let start = self.pos;
        let close_needle = [b"</", tag].concat();
        while self.pos < self.data.len() {
            if self.data[self.pos..].starts_with(&close_needle) {
                let end = self.pos;
                self.consume_end_tag(tag)?;
                return Ok(&self.data[start..end]);
            }
            self.pos += 1;
        }
        Err("XML 元素文本未闭合")
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), &'static str> {
        if depth > MAX_PLIST_DEPTH {
            return Err("XML plist 嵌套过深");
        }
        let (tag, empty) = self.next_start_tag()?;
        if empty {
            return Ok(());
        }
        if tag == b"dict" || tag == b"array" {
            loop {
                self.skip_ws_and_misc()?;
                if self.peek_end_tag(tag) {
                    return self.consume_end_tag(tag);
                }
                self.skip_value(depth + 1)?;
            }
        } else {
            let _ = self.read_text_until_end(tag)?;
            Ok(())
        }
    }

    fn parse_root_dict(&mut self, out: &mut Vec<Vec<u8>>, depth: usize) -> Result<(), &'static str> {
        if depth > MAX_PLIST_DEPTH {
            return Err("XML plist 嵌套过深");
        }
        loop {
            self.skip_ws_and_misc()?;
            if self.peek_end_tag(b"dict") {
                return self.consume_end_tag(b"dict");
            }
            let key = self.read_key()?;
            if key == "resource-fork" {
                let (vtag, vempty) = self.next_start_tag()?;
                if vtag == b"dict" && !vempty {
                    self.parse_resource_fork_dict(out, depth + 1)?;
                } else if !vempty {
                    let _ = self.read_text_until_end(vtag)?;
                }
            } else {
                self.skip_value(depth + 1)?;
            }
        }
    }

    fn parse_resource_fork_dict(
        &mut self,
        out: &mut Vec<Vec<u8>>,
        depth: usize,
    ) -> Result<(), &'static str> {
        if depth > MAX_PLIST_DEPTH {
            return Err("XML plist 嵌套过深");
        }
        loop {
            self.skip_ws_and_misc()?;
            if self.peek_end_tag(b"dict") {
                return self.consume_end_tag(b"dict");
            }
            let key = self.read_key()?;
            if key == "blkx" {
                let (vtag, vempty) = self.next_start_tag()?;
                if vtag == b"array" && !vempty {
                    self.parse_blkx_array(out, depth + 1)?;
                } else if !vempty {
                    let _ = self.read_text_until_end(vtag)?;
                }
            } else {
                self.skip_value(depth + 1)?;
            }
        }
    }

    fn parse_blkx_array(
        &mut self,
        out: &mut Vec<Vec<u8>>,
        depth: usize,
    ) -> Result<(), &'static str> {
        if depth > MAX_PLIST_DEPTH {
            return Err("XML plist 嵌套过深");
        }
        loop {
            self.skip_ws_and_misc()?;
            if self.peek_end_tag(b"array") {
                return self.consume_end_tag(b"array");
            }
            let (tag, empty) = self.next_start_tag()?;
            if tag == b"dict" && !empty {
                self.parse_blkx_entry_dict(out, depth + 1)?;
            } else if !empty {
                if tag == b"dict" || tag == b"array" {
                    loop {
                        self.skip_ws_and_misc()?;
                        if self.peek_end_tag(tag) {
                            self.consume_end_tag(tag)?;
                            break;
                        }
                        self.skip_value(depth + 2)?;
                    }
                } else {
                    let _ = self.read_text_until_end(tag)?;
                }
            }
        }
    }

    fn parse_blkx_entry_dict(
        &mut self,
        out: &mut Vec<Vec<u8>>,
        depth: usize,
    ) -> Result<(), &'static str> {
        if depth > MAX_PLIST_DEPTH {
            return Err("XML plist 嵌套过深");
        }
        loop {
            self.skip_ws_and_misc()?;
            if self.peek_end_tag(b"dict") {
                return self.consume_end_tag(b"dict");
            }
            let key = self.read_key()?;
            if key == "Data" {
                let (vtag, vempty) = self.next_start_tag()?;
                if vtag == b"data" && !vempty {
                    let raw = self.read_text_until_end(b"data")?;
                    let decoded = decode_base64(raw)?;
                    out.push(decoded);
                } else if !vempty {
                    let _ = self.read_text_until_end(vtag)?;
                }
            } else {
                self.skip_value(depth + 1)?;
            }
        }
    }

    fn read_key(&mut self) -> Result<String, &'static str> {
        let (tag, empty) = self.next_start_tag()?;
        if tag != b"key" {
            return Err("plist <dict> 中预期 <key>");
        }
        if empty {
            return Ok(String::new());
        }
        let raw = self.read_text_until_end(b"key")?;
        let text = String::from_utf8_lossy(raw);
        if !text.contains('&') {
            return Ok(text.into_owned());
        }
        Ok(text
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'"))
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn decode_base64(input: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::with_capacity((input.len() / 4) * 3);
    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    let mut pad = 0usize;

    for &b in input {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            if qlen < 2 {
                return Err("Base64 填充位置无效");
            }
            quad[qlen] = 0;
            qlen += 1;
            pad += 1;
        } else {
            if pad > 0 {
                return Err("Base64 填充后出现非法数据");
            }
            let val = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return Err("Base64 包含非法字符"),
            };
            quad[qlen] = val;
            qlen += 1;
        }

        if qlen == 4 {
            out.push((quad[0] << 2) | (quad[1] >> 4));
            if pad < 2 {
                out.push((quad[1] << 4) | (quad[2] >> 2));
            }
            if pad < 1 {
                out.push((quad[2] << 6) | quad[3]);
            }
            qlen = 0;
            pad = 0;
        }
    }

    if qlen != 0 {
        return Err("Base64 长度未对齐到 4 字节");
    }
    Ok(out)
}

/// Cross-platform exact positional read without mutating the file's seek cursor on Unix.
pub(crate) fn read_exact_at_file(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut slice = buf;
        let mut cur_off = offset;
        while !slice.is_empty() {
            match file.seek_read(slice, cur_off) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "failed to fill whole buffer",
                    ));
                }
                Ok(n) => {
                    slice = &mut slice[n..];
                    cur_off = cur_off.saturating_add(n as u64);
                }
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Cross-platform check for Unix block device metadata.
pub(crate) fn is_block_device_meta(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        meta.file_type().is_block_device()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

/// Checks whether a path refers to a Windows raw device namespace path
/// (e.g. `\\.\PhysicalDrive0`, `\\?\PhysicalDrive0`, `\\.\Harddisk0Partition1`).
#[allow(dead_code)]
pub(crate) fn is_windows_raw_device_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    let rest = lower
        .strip_prefix(r"\\.\")
        .or_else(|| lower.strip_prefix(r"\\?\"));
    let Some(tail) = rest else {
        return false;
    };
    tail.starts_with("physicaldrive")
        || tail.starts_with("harddisk")
        || tail.starts_with("globalroot\\device\\harddisk")
}

/// Queries byte length of a block device or regular file across Linux and Windows.
pub(crate) fn probe_file_or_device_size(file: &File) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let mut bytes: u64 = 0;
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64, &mut bytes) };
        if rc == 0 && bytes > 0 {
            return Some(bytes);
        }
        if let Ok(meta) = file.metadata() {
            if meta.is_file() && meta.len() > 0 {
                return Some(meta.len());
            }
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::{
            GET_LENGTH_INFORMATION, IOCTL_DISK_GET_LENGTH_INFO,
        };

        let mut info = GET_LENGTH_INFORMATION { Length: 0 };
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle() as HANDLE,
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
            return Some(info.Length as u64);
        }
        if let Ok(meta) = file.metadata() {
            if meta.is_file() && meta.len() > 0 {
                return Some(meta.len());
            }
        }
        None
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        file.metadata()
            .ok()
            .filter(|m| m.is_file() && m.len() > 0)
            .map(|m| m.len())
    }
}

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
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(".tmp").join(format!("anymacfs-test-format-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn encode_base64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0];
            let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(b2 & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    fn build_udif_dmg(chunk_types: &[u32], sector_count: u64) -> Vec<u8> {
        let mut mish = vec![0u8; MISH_HEADER_SIZE + chunk_types.len() * MISH_RUN_SIZE];
        mish[0..4].copy_from_slice(MISH_MAGIC);
        mish[200..204].copy_from_slice(&(chunk_types.len() as u32).to_be_bytes());
        for (idx, &ct) in chunk_types.iter().enumerate() {
            let off = MISH_HEADER_SIZE + idx * MISH_RUN_SIZE;
            mish[off..off + 4].copy_from_slice(&ct.to_be_bytes());
        }
        let b64 = encode_base64(&mish);
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n\
  <key>other-section</key><dict><key>Data</key><data>AAAA</data></dict>\n\
  <key>resource-fork</key>\n  <dict>\n    <key>blkx</key>\n    <array>\n      <dict>\n\
        <key>Name</key><string>disk image</string>\n\
        <key>Data</key><data>\n{b64}\n</data>\n\
      </dict>\n    </array>\n  </dict>\n</dict>\n</plist>\n"
        );
        let xml_bytes = xml.into_bytes();
        let mut out = Vec::with_capacity(xml_bytes.len() + 512);
        let xml_offset = 0u64;
        let xml_length = xml_bytes.len() as u64;
        out.extend_from_slice(&xml_bytes);

        let mut koly = [0u8; 512];
        koly[0..4].copy_from_slice(KOLY_MAGIC);
        koly[4..8].copy_from_slice(&4u32.to_be_bytes());
        koly[8..12].copy_from_slice(&512u32.to_be_bytes());
        koly[216..224].copy_from_slice(&xml_offset.to_be_bytes());
        koly[224..232].copy_from_slice(&xml_length.to_be_bytes());
        koly[492..500].copy_from_slice(&sector_count.to_be_bytes());
        out.extend_from_slice(&koly);
        out
    }

    #[test]
    fn qcow_magic_overrides_extension_and_rejects_encrypted_and_v1() {
        let dir = make_temp_dir("qcow");

        // Renamed .img carrying QCOW2 v3 magic -> detected as qcow2
        let renamed = dir.join("disk.img");
        let mut buf = vec![0u8; 104];
        buf[0..4].copy_from_slice(&QCOW_MAGIC);
        buf[4..8].copy_from_slice(&3u32.to_be_bytes());
        buf[24..32].copy_from_slice(&(16u64 * 1024 * 1024).to_be_bytes());
        fs::write(&renamed, &buf).unwrap();
        let fmt = probe_image_format(&renamed).unwrap();
        assert_eq!(fmt.format, ImageFormat::Qcow2);
        assert_eq!(fmt.driver, Some("qcow2"));
        assert!(fmt.supported);
        assert!(!fmt.force_read_only);
        assert_eq!(fmt.virtual_size_hint, Some(16 * 1024 * 1024));

        // AES encrypted QCOW2 (crypt_method=1) -> rejected
        buf[32..36].copy_from_slice(&1u32.to_be_bytes());
        let aes_path = dir.join("aes.qcow2");
        fs::write(&aes_path, &buf).unwrap();
        let fmt = probe_image_format(&aes_path).unwrap();
        assert!(!fmt.supported);
        assert!(fmt.unsupported_reason.unwrap().contains("AES"));

        // LUKS encrypted QCOW2 (crypt_method=2) -> rejected
        buf[32..36].copy_from_slice(&2u32.to_be_bytes());
        let luks_path = dir.join("luks.qcow2");
        fs::write(&luks_path, &buf).unwrap();
        let fmt = probe_image_format(&luks_path).unwrap();
        assert!(!fmt.supported);
        assert!(fmt.unsupported_reason.unwrap().contains("LUKS"));

        // QCOW1 (version=1) -> rejected
        buf[4..8].copy_from_slice(&1u32.to_be_bytes());
        buf[32..36].copy_from_slice(&0u32.to_be_bytes());
        let v1_path = dir.join("old.qcow2");
        fs::write(&v1_path, &buf).unwrap();
        let fmt = probe_image_format(&v1_path).unwrap();
        assert_eq!(fmt.format, ImageFormat::Qcow1);
        assert!(!fmt.supported);
        assert!(fmt.driver.is_none());
        assert!(fmt.unsupported_reason.unwrap().contains("QCOW1"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dmg_checks_encrypted_and_mish_chunk_types() {
        let dir = make_temp_dir("dmg");

        // Encrypted DMG (`encrcdsa`) renamed as `.raw`
        let enc = dir.join("secret.raw");
        let mut enc_buf = vec![0u8; 64];
        enc_buf[0..8].copy_from_slice(&ENCRCDSA_MAGIC);
        fs::write(&enc, &enc_buf).unwrap();
        let fmt = probe_image_format(&enc).unwrap();
        assert_eq!(fmt.format, ImageFormat::EncryptedDmg);
        assert!(!fmt.supported);
        assert!(fmt.force_read_only);
        assert!(fmt.unsupported_reason.unwrap().contains("encrcdsa"));

        // Uncompressed UDIF (UDRW/ZERO/IGNORE/COMMENT/LAST)
        let udrw = dir.join("plain.bin");
        fs::write(
            &udrw,
            build_udif_dmg(
                &[UDIF_ZERO, UDRW, UDIF_IGNORE, UDIF_COMMENT, UDIF_LAST],
                4096,
            ),
        )
        .unwrap();
        let fmt = probe_image_format(&udrw).unwrap();
        assert_eq!(fmt.format, ImageFormat::Dmg);
        assert_eq!(fmt.driver, Some("dmg"));
        assert!(fmt.supported);
        assert!(fmt.force_read_only);
        assert_eq!(fmt.virtual_size_hint, Some(4096 * 512));
        assert!(fmt.detail.unwrap().contains("UDRW"));

        // Compressed UDZO + UDBZ
        let udzo = dir.join("comp.dmg");
        fs::write(&udzo, build_udif_dmg(&[UDZO, UDIF_BZ2, UDIF_LAST], 2048)).unwrap();
        let fmt = probe_image_format(&udzo).unwrap();
        assert!(fmt.supported);
        assert!(fmt.force_read_only);
        assert!(fmt.detail.unwrap().contains("zlib/bzip2"));

        // Rejected: LZFSE, LZMA, ADC, unknown
        for (name, ct, needle) in [
            ("lzfse.dmg", UDIF_LZFSE, "LZFSE"),
            ("lzma.dmg", UDIF_LZMA, "LZMA"),
            ("adc.dmg", UDIF_ADC, "ADC"),
            ("unk.dmg", 0x8000_00ff, "0x800000ff"),
        ] {
            let p = dir.join(name);
            fs::write(&p, build_udif_dmg(&[UDRW, ct, UDIF_LAST], 1024)).unwrap();
            let fmt = probe_image_format(&p).unwrap();
            assert_eq!(fmt.format, ImageFormat::Dmg);
            assert!(!fmt.supported, "{name} should be rejected");
            assert!(fmt.force_read_only);
            let reason = fmt.unsupported_reason.unwrap();
            assert!(reason.contains(needle), "reason={reason}");
        }

        // Trailer-less `.dmg` falls back to raw (RW allowed)
        let bare = dir.join("bare_udrw.dmg");
        fs::write(&bare, vec![0u8; 4096]).unwrap();
        let fmt = probe_image_format(&bare).unwrap();
        assert_eq!(fmt.format, ImageFormat::Raw);
        assert_eq!(fmt.driver, Some("raw"));
        assert!(fmt.supported);
        assert!(!fmt.force_read_only);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_vmdk_vhdx_vpc_optical_apm_and_rejects_unsupported_containers() {
        let dir = make_temp_dir("containers");

        // Sparse VMDK v1 (RW allowed) with capacity hint
        let vmdk_rw = dir.join("rw.img");
        let mut sparse = vec![0u8; 64];
        sparse[0..4].copy_from_slice(&VMDK_SPARSE_MAGIC);
        sparse[4..8].copy_from_slice(&1u32.to_le_bytes());
        sparse[8..12].copy_from_slice(&0u32.to_le_bytes());
        sparse[12..20].copy_from_slice(&32768u64.to_le_bytes()); // 16 MiB
        fs::write(&vmdk_rw, &sparse).unwrap();
        let fmt = probe_image_format(&vmdk_rw).unwrap();
        assert_eq!(fmt.format, ImageFormat::Vmdk);
        assert_eq!(fmt.driver, Some("vmdk"));
        assert!(fmt.supported);
        assert!(!fmt.force_read_only);
        assert_eq!(fmt.virtual_size_hint, Some(16 * 1024 * 1024));

        // streamOptimized VMDK (v3 or flag 0x10000) -> forced RO
        let mut so = sparse.clone();
        so[4..8].copy_from_slice(&3u32.to_le_bytes());
        let vmdk_v3 = dir.join("so_v3.vmdk");
        fs::write(&vmdk_v3, &so).unwrap();
        assert!(probe_image_format(&vmdk_v3).unwrap().force_read_only);

        let mut so_flag = sparse;
        so_flag[8..12].copy_from_slice(&VMDK_SP_FLAG_COMPRESSED.to_le_bytes());
        let vmdk_flag = dir.join("so_flag.vmdk");
        fs::write(&vmdk_flag, &so_flag).unwrap();
        assert!(probe_image_format(&vmdk_flag).unwrap().force_read_only);

        // VMDK descriptor text with UTF-8 BOM
        let vmdk_desc = dir.join("desc.bin");
        fs::write(
            &vmdk_desc,
            b"\xEF\xBB\xBF\n  # Disk DescriptorFile\nversion=1\n",
        )
        .unwrap();
        let fmt = probe_image_format(&vmdk_desc).unwrap();
        assert_eq!(fmt.format, ImageFormat::Vmdk);
        assert_eq!(fmt.driver, Some("vmdk"));
        assert!(!fmt.force_read_only);

        // VHDX
        let vhdx = dir.join("disk.raw");
        let mut vhdx_buf = vec![0u8; 64];
        vhdx_buf[0..8].copy_from_slice(&VHDX_MAGIC);
        fs::write(&vhdx, &vhdx_buf).unwrap();
        let fmt = probe_image_format(&vhdx).unwrap();
        assert_eq!(fmt.format, ImageFormat::Vhdx);
        assert_eq!(fmt.driver, Some("vhdx"));
        assert!(fmt.supported);
        assert!(!fmt.force_read_only);

        // VPC / VHD (512B footer and 511B legacy footer)
        let vhd_512 = dir.join("disk.vhd");
        let mut vhd_buf = vec![0u8; 1024];
        vhd_buf[512..520].copy_from_slice(&VPC_MAGIC);
        vhd_buf[512 + 48..512 + 56].copy_from_slice(&(16u64 * 1024 * 1024).to_be_bytes());
        vhd_buf[512 + 60..512 + 64].copy_from_slice(&3u32.to_be_bytes());
        fs::write(&vhd_512, &vhd_buf).unwrap();
        let fmt = probe_image_format(&vhd_512).unwrap();
        assert_eq!(fmt.format, ImageFormat::Vpc);
        assert_eq!(fmt.driver, Some("vpc"));
        assert_eq!(fmt.virtual_size_hint, Some(16 * 1024 * 1024));
        assert!(!fmt.force_read_only);

        let vhd_511 = dir.join("legacy.vhd");
        vhd_buf.truncate(1023);
        vhd_buf[512..520].copy_from_slice(&VPC_MAGIC);
        fs::write(&vhd_511, &vhd_buf).unwrap();
        assert_eq!(probe_image_format(&vhd_511).unwrap().format, ImageFormat::Vpc);

        // ISO9660 & CDR
        let mut iso_buf = vec![0u8; 0x9800];
        iso_buf[0x8001..0x8006].copy_from_slice(&ISO9660_MAGIC);
        let iso = dir.join("disc.img");
        fs::write(&iso, &iso_buf).unwrap();
        let fmt = probe_image_format(&iso).unwrap();
        assert_eq!(fmt.format, ImageFormat::Iso);
        assert_eq!(fmt.driver, Some("raw"));
        assert!(fmt.force_read_only);

        let cdr = dir.join("disc.cdr");
        fs::write(&cdr, &iso_buf).unwrap();
        let fmt = probe_image_format(&cdr).unwrap();
        assert_eq!(fmt.format, ImageFormat::Cdr);
        assert!(fmt.force_read_only);

        // UDF
        let mut udf_buf = vec![0u8; 0x9800];
        udf_buf[0x8001..0x8006].copy_from_slice(&UDF_BEA01_MAGIC);
        udf_buf[0x8801..0x8806].copy_from_slice(&UDF_NSR02_MAGIC);
        let udf = dir.join("udf.bin");
        fs::write(&udf, &udf_buf).unwrap();
        let fmt = probe_image_format(&udf).unwrap();
        assert_eq!(fmt.format, ImageFormat::Iso);
        assert!(fmt.force_read_only);
        assert!(fmt.detail.unwrap().contains("UDF"));

        // APM (512B and 2048B)
        let mut apm_buf = vec![0u8; 4096];
        apm_buf[0..2].copy_from_slice(b"ER");
        apm_buf[2..4].copy_from_slice(&512u16.to_be_bytes());
        apm_buf[512..514].copy_from_slice(b"PM");
        let apm = dir.join("apm.dmg");
        fs::write(&apm, &apm_buf).unwrap();
        let fmt = probe_image_format(&apm).unwrap();
        assert_eq!(fmt.format, ImageFormat::Iso);
        assert_eq!(fmt.driver, Some("raw"));
        assert!(fmt.force_read_only);
        assert!(fmt.detail.unwrap().contains("APM"));

        // Unsupported: VDI, Parallels, QED, Bochs, Cloop
        let mut vdi = vec![0u8; 128];
        vdi[0x40..0x44].copy_from_slice(&VDI_MAGIC_LE.to_le_bytes());
        let p_vdi = dir.join("test.vdi");
        fs::write(&p_vdi, &vdi).unwrap();
        let fmt = probe_image_format(&p_vdi).unwrap();
        assert_eq!(fmt.format, ImageFormat::Vdi);
        assert!(!fmt.supported);
        assert!(fmt.driver.is_none());

        let p_par = dir.join("test.hdd");
        fs::write(&p_par, b"WithoutFreeSpace________________").unwrap();
        let fmt = probe_image_format(&p_par).unwrap();
        assert_eq!(fmt.format, ImageFormat::Parallels);
        assert!(!fmt.supported);

        let p_qed = dir.join("test.qed");
        fs::write(&p_qed, b"QED\x00____").unwrap();
        let fmt = probe_image_format(&p_qed).unwrap();
        assert_eq!(fmt.format, ImageFormat::Qed);
        assert!(!fmt.supported);

        let p_bochs = dir.join("test.bochs");
        fs::write(&p_bochs, b"Bochs Virtual HD Image__________").unwrap();
        let fmt = probe_image_format(&p_bochs).unwrap();
        assert_eq!(fmt.format, ImageFormat::Bochs);
        assert!(!fmt.supported);

        let mut cloop = vec![0u8; 128];
        cloop[..22].copy_from_slice(b"#!/bin/sh\n#V2.0 Format");
        let p_cloop = dir.join("test.cloop");
        fs::write(&p_cloop, &cloop).unwrap();
        let fmt = probe_image_format(&p_cloop).unwrap();
        assert_eq!(fmt.format, ImageFormat::Cloop);
        assert!(!fmt.supported);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_and_malformed_headers_for_vmdk_vhdx_vpc_dmg_and_qcow() {
        let dir = make_temp_dir("malformed");

        // --- Truncated QCOW (< 8 bytes) ---
        let short_qcow = dir.join("short.qcow2");
        fs::write(&short_qcow, b"QFI\xfb\x00\x00").unwrap();
        let fmt = probe_image_format(&short_qcow).unwrap();
        assert_eq!(fmt.format, ImageFormat::Qcow2);
        assert!(!fmt.supported);
        assert!(fmt.driver.is_none());
        assert!(fmt.unsupported_reason.unwrap().contains("头部过短"));

        // --- Truncated & malformed VMDK ---
        // 4-byte KDMV sparse header (missing version/flags/capacity): safely classified without panic
        let short_vmdk = dir.join("short.vmdk");
        fs::write(&short_vmdk, b"KDMV").unwrap();
        let fmt = probe_image_format(&short_vmdk).unwrap();
        assert_eq!(fmt.format, ImageFormat::Vmdk);
        assert_eq!(fmt.driver, Some("vmdk"));
        assert!(fmt.virtual_size_hint.is_none());
        assert!(!fmt.force_read_only);

        // 16-byte KDMV sparse header with capacity overflow (u64::MAX sectors)
        let overflow_vmdk = dir.join("overflow.vmdk");
        let mut ov = vec![0u8; 20];
        ov[0..4].copy_from_slice(&VMDK_SPARSE_MAGIC);
        ov[4..8].copy_from_slice(&1u32.to_le_bytes());
        ov[12..20].copy_from_slice(&u64::MAX.to_le_bytes());
        fs::write(&overflow_vmdk, &ov).unwrap();
        let fmt = probe_image_format(&overflow_vmdk).unwrap();
        assert_eq!(fmt.format, ImageFormat::Vmdk);
        assert!(fmt.virtual_size_hint.is_none());

        // Malformed VMDK descriptor (truncated marker) -> falls back to Raw
        let bad_desc_vmdk = dir.join("bad_desc.vmdk");
        fs::write(&bad_desc_vmdk, b"# Disk Descriptor\nversion=1\n").unwrap();
        let fmt = probe_image_format(&bad_desc_vmdk).unwrap();
        assert_eq!(fmt.format, ImageFormat::Raw);

        // --- Truncated & minimal VHDX ---
        // 7-byte truncated magic -> falls back to Raw
        let short_vhdx = dir.join("short.vhdx");
        fs::write(&short_vhdx, b"vhdxfil").unwrap();
        let fmt = probe_image_format(&short_vhdx).unwrap();
        assert_eq!(fmt.format, ImageFormat::Raw);

        // Exact 8-byte VHDX magic without region/header payload -> recognized without panic
        let min_vhdx = dir.join("min.vhdx");
        fs::write(&min_vhdx, b"vhdxfile").unwrap();
        let fmt = probe_image_format(&min_vhdx).unwrap();
        assert_eq!(fmt.format, ImageFormat::Vhdx);
        assert_eq!(fmt.driver, Some("vhdx"));
        assert!(fmt.supported);
        assert!(fmt.virtual_size_hint.is_none());

        // --- Truncated & malformed VHD / VPC ---
        // File shorter than 511 bytes containing conectix magic -> NOT Vpc
        let short_vpc = dir.join("short.vhd");
        let mut short_vpc_buf = vec![0u8; 256];
        short_vpc_buf[0..8].copy_from_slice(&VPC_MAGIC);
        fs::write(&short_vpc, &short_vpc_buf).unwrap();
        let fmt = probe_image_format(&short_vpc).unwrap();
        assert_eq!(fmt.format, ImageFormat::Raw);

        // 512-byte VPC footer with corrupted magic -> falls back to Raw
        let bad_magic_vpc = dir.join("bad_magic.vhd");
        let mut bad_vpc_buf = vec![0u8; 512];
        bad_vpc_buf[0..8].copy_from_slice(b"conectiX");
        fs::write(&bad_magic_vpc, &bad_vpc_buf).unwrap();
        let fmt = probe_image_format(&bad_magic_vpc).unwrap();
        assert_eq!(fmt.format, ImageFormat::Raw);

        // 512-byte VPC footer with unknown disk_type and zero current_size -> Vpc, None hint
        let unk_vpc = dir.join("unk_type.vhd");
        let mut unk_vpc_buf = vec![0u8; 512];
        unk_vpc_buf[0..8].copy_from_slice(&VPC_MAGIC);
        unk_vpc_buf[60..64].copy_from_slice(&99u32.to_be_bytes());
        fs::write(&unk_vpc, &unk_vpc_buf).unwrap();
        let fmt = probe_image_format(&unk_vpc).unwrap();
        assert_eq!(fmt.format, ImageFormat::Vpc);
        assert_eq!(fmt.driver, Some("vpc"));
        assert!(fmt.virtual_size_hint.is_none());
        assert_eq!(fmt.detail.as_deref(), Some("VHD (VPC)"));

        // --- Truncated & malformed DMG ---
        // File shorter than KOLY_SIZE (512B) with koly prefix -> Raw fallback
        let short_dmg = dir.join("short.dmg");
        fs::write(&short_dmg, b"koly\x00\x00\x00\x04").unwrap();
        let fmt = probe_image_format(&short_dmg).unwrap();
        assert_eq!(fmt.format, ImageFormat::Raw);

        // koly trailer with invalid version (3 instead of 4) -> not valid UDIF -> Raw fallback
        let bad_ver_dmg = dir.join("bad_ver.dmg");
        let mut bad_koly = [0u8; 512];
        bad_koly[0..4].copy_from_slice(KOLY_MAGIC);
        bad_koly[4..8].copy_from_slice(&3u32.to_be_bytes());
        bad_koly[8..12].copy_from_slice(&512u32.to_be_bytes());
        fs::write(&bad_ver_dmg, &bad_koly).unwrap();
        let fmt = probe_image_format(&bad_ver_dmg).unwrap();
        assert_eq!(fmt.format, ImageFormat::Raw);

        // koly trailer with xml_length = 0 -> rejected DMG
        let zero_xml_dmg = dir.join("zero_xml.dmg");
        let mut koly_zero = [0u8; 512];
        koly_zero[0..4].copy_from_slice(KOLY_MAGIC);
        koly_zero[4..8].copy_from_slice(&4u32.to_be_bytes());
        koly_zero[8..12].copy_from_slice(&512u32.to_be_bytes());
        fs::write(&zero_xml_dmg, &koly_zero).unwrap();
        let fmt = probe_image_format(&zero_xml_dmg).unwrap();
        assert_eq!(fmt.format, ImageFormat::Dmg);
        assert!(!fmt.supported);
        assert!(fmt.unsupported_reason.unwrap().contains("长度异常"));

        // koly trailer with out-of-bounds xml_offset + xml_length -> rejected DMG
        let oob_xml_dmg = dir.join("oob_xml.dmg");
        let mut koly_oob = koly_zero;
        koly_oob[216..224].copy_from_slice(&100u64.to_be_bytes());
        koly_oob[224..232].copy_from_slice(&200u64.to_be_bytes());
        fs::write(&oob_xml_dmg, &koly_oob).unwrap();
        let fmt = probe_image_format(&oob_xml_dmg).unwrap();
        assert_eq!(fmt.format, ImageFormat::Dmg);
        assert!(!fmt.supported);
        assert!(fmt.unsupported_reason.unwrap().contains("越界"));

        // koly trailer pointing to malformed XML plist -> rejected DMG
        let bad_xml_dmg = dir.join("bad_xml.dmg");
        let bad_xml = b"<notplist><broken>";
        let mut bad_xml_file = Vec::new();
        bad_xml_file.extend_from_slice(bad_xml);
        let mut koly_bad_xml = koly_zero;
        koly_bad_xml[216..224].copy_from_slice(&0u64.to_be_bytes());
        koly_bad_xml[224..232].copy_from_slice(&(bad_xml.len() as u64).to_be_bytes());
        bad_xml_file.extend_from_slice(&koly_bad_xml);
        fs::write(&bad_xml_dmg, &bad_xml_file).unwrap();
        let fmt = probe_image_format(&bad_xml_dmg).unwrap();
        assert_eq!(fmt.format, ImageFormat::Dmg);
        assert!(!fmt.supported);
        assert!(fmt.unsupported_reason.unwrap().contains("块表失败"));
        assert!(fmt.detail.unwrap().contains("块表解析失败"));

        // koly trailer with valid plist but missing blkx mish -> rejected DMG
        let no_mish_dmg = dir.join("no_mish.dmg");
        let empty_plist = b"<plist version=\"1.0\"><dict><key>foo</key><string>bar</string></dict></plist>";
        let mut no_mish_file = Vec::new();
        no_mish_file.extend_from_slice(empty_plist);
        let mut koly_no_mish = koly_zero;
        koly_no_mish[216..224].copy_from_slice(&0u64.to_be_bytes());
        koly_no_mish[224..232].copy_from_slice(&(empty_plist.len() as u64).to_be_bytes());
        no_mish_file.extend_from_slice(&koly_no_mish);
        fs::write(&no_mish_dmg, &no_mish_file).unwrap();
        let fmt = probe_image_format(&no_mish_dmg).unwrap();
        assert_eq!(fmt.format, ImageFormat::Dmg);
        assert!(!fmt.supported);
        assert!(fmt.unsupported_reason.unwrap().contains("缺少有效"));

        // koly trailer with truncated mish table (declares 5 runs, only 1 present) -> rejected DMG
        let trunc_mish_dmg = dir.join("trunc_mish.dmg");
        let mut mish = vec![0u8; MISH_HEADER_SIZE + MISH_RUN_SIZE];
        mish[0..4].copy_from_slice(MISH_MAGIC);
        mish[200..204].copy_from_slice(&5u32.to_be_bytes());
        let b64 = encode_base64(&mish);
        let xml = format!(
            "<plist version=\"1.0\"><dict><key>resource-fork</key><dict><key>blkx</key><array><dict><key>Data</key><data>{b64}</data></dict></array></dict></dict></plist>"
        );
        let xml_bytes = xml.into_bytes();
        let mut trunc_mish_file = Vec::new();
        trunc_mish_file.extend_from_slice(&xml_bytes);
        let mut koly_trunc = koly_zero;
        koly_trunc[216..224].copy_from_slice(&0u64.to_be_bytes());
        koly_trunc[224..232].copy_from_slice(&(xml_bytes.len() as u64).to_be_bytes());
        trunc_mish_file.extend_from_slice(&koly_trunc);
        fs::write(&trunc_mish_dmg, &trunc_mish_file).unwrap();
        let fmt = probe_image_format(&trunc_mish_dmg).unwrap();
        assert_eq!(fmt.format, ImageFormat::Dmg);
        assert!(!fmt.supported);
        assert!(fmt.unsupported_reason.unwrap().contains("被截断"));

        let _ = fs::remove_dir_all(&dir);
    }
}
