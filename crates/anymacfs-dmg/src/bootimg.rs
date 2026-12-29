use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{DmgError, Result};

pub const BOOT_IMG_SIZE: u64 = 256 * 1024 * 1024; // 268,435,456 bytes
pub const SECTOR_SIZE: u64 = 512;
pub const TOTAL_SECTORS: u64 = BOOT_IMG_SIZE / SECTOR_SIZE; // 524,288
pub const FIRST_LBA: u64 = 34;
pub const START_SECTOR: u64 = 2048;
pub const PARTITION_OFFSET: u64 = START_SECTOR * SECTOR_SIZE; // 1,048,576
pub const LAST_LBA: u64 = (BOOT_IMG_SIZE - (FIRST_LBA * SECTOR_SIZE)) / SECTOR_SIZE; // 524,254
pub const SECTOR_COUNT: u64 = LAST_LBA - (START_SECTOR - 1); // 522,207
pub const CLUSTER_SIZE: u64 = 4;

pub const DISK_GUID_STR: &str = "1ACB1E00-3B8F-4B2A-86A4-D99ED21DCAEB";
pub const ESP_TYPE_GUID_STR: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const ESP_UNIQUE_GUID_STR: &str = "05157F6E-0AE8-4D1A-BEA5-AC172453D02C";
pub const ESP_PARTITION_NAME: &str = "primary";

pub const DEFAULT_MODEL: &str = "iMacPro1,1";
pub const BOOT_IMG_REV: u32 = 2;
pub const APPLE_NVRAM_GUID: &str = "7C436110-AB2A-4BBB-A880-FE41995C9F82";
#[cfg(not(target_os = "windows"))]
pub const BASE_BOOT_ARGS: &str =
    "amfi_get_out_of_my_way=1 keepsyms=1 -lilubeta -wegbeta vmhState=enabled";
#[cfg(target_os = "windows")]
pub const BASE_BOOT_ARGS: &str =
    "amfi_get_out_of_my_way=1 keepsyms=1 slide=16 -vmhoff";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub model: String,
    pub serial: String,
    pub mlb: String,
    pub uuid: String,
    pub mac: String,
}

#[derive(Debug, Clone)]
pub struct BootImgOptions {
    pub cache_dir: PathBuf,
    pub opencore_dir: PathBuf,
    pub config_tmpl_path: Option<PathBuf>,
    pub model: Option<String>,
    pub debug: bool,
}

#[derive(Debug, Clone)]
pub struct BootImgArtifacts {
    pub boot_img_path: PathBuf,
    pub boot_sig_path: PathBuf,
    pub identity: Identity,
    pub signature: String,
    pub rebuilt: bool,
}

pub fn parse_mac_bytes(mac: &str) -> Result<[u8; 6]> {
    let hex_only: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex_only.len() != 12 {
        return Err(DmgError::BootImg(format!(
            "invalid MAC address '{mac}' (expected 12 hex digits)"
        )));
    }
    let decoded = hex::decode(&hex_only)?;
    let mut out = [0u8; 6];
    out.copy_from_slice(&decoded);
    Ok(out)
}

pub fn derive_apple_mac_from_uuid(uuid: &str) -> String {
    let digest = Sha256::digest(uuid.as_bytes());
    format!("00:16:CB:{:02X}:{:02X}:{:02X}", digest[0], digest[1], digest[2])
}

pub fn validate_identity(id: &Identity) -> Result<()> {
    if id.model.trim().is_empty() {
        return Err(DmgError::BootImg("SMBIOS model cannot be empty".into()));
    }
    if !(11..=12).contains(&id.serial.len())
        || !id
            .serial
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return Err(DmgError::BootImg(format!(
            "unexpected serial format: '{}'",
            id.serial
        )));
    }
    if !(13..=17).contains(&id.mlb.len())
        || !id
            .mlb
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return Err(DmgError::BootImg(format!(
            "unexpected MLB format: '{}'",
            id.mlb
        )));
    }
    if Uuid::parse_str(&id.uuid).is_err() {
        return Err(DmgError::BootImg(format!(
            "unexpected UUID format: '{}'",
            id.uuid
        )));
    }
    let _ = parse_mac_bytes(&id.mac)?;
    Ok(())
}

fn find_macserial_bin(opencore_dir: Option<&Path>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(oc) = opencore_dir {
        candidates.push(oc.join("macserial.linux"));
        candidates.push(oc.join("macserial"));
    }
    candidates.push(PathBuf::from("/usr/local/bin/macserial"));
    candidates.push(PathBuf::from(
        "/usr/local/share/anymacfs/opencore/macserial.linux",
    ));

    for cand in candidates {
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn try_macserial(bin: &Path, model: &str) -> Result<(String, String)> {
    let mut cmd = Command::new(bin);
    cmd.args(["--num", "1", "--model", model]);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd
        .output()
        .map_err(|e| DmgError::BootImg(format!("failed running {}: {e}", bin.display())))?;

    if !out.status.success() {
        return Err(DmgError::BootImg(format!(
            "macserial exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let last_line = stdout
        .lines()
        .rev()
        .find(|l| l.contains('|'))
        .ok_or_else(|| DmgError::BootImg(format!("unexpected macserial output: {stdout}")))?;

    let (sn_raw, mlb_raw) = last_line
        .split_once('|')
        .ok_or_else(|| DmgError::BootImg(format!("invalid macserial line: {last_line}")))?;

    Ok((sn_raw.trim().to_string(), mlb_raw.trim().to_string()))
}

/// Generates a random valid-format Apple serial (12 chars) and MLB (17 chars) without
/// hardcoding any real/owned Apple serial.
pub fn generate_synthetic_serial_pair() -> (String, String) {
    // Exclude ambiguous letters I, O in Apple base-34 style serials
    const ALNUM: &[u8] = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut rng = rand::thread_rng();

    let mut sn = String::with_capacity(12);
    sn.push_str("C02");
    for _ in 0..9 {
        sn.push(ALNUM[rng.gen_range(0..ALNUM.len())] as char);
    }

    let mut mlb = String::with_capacity(17);
    mlb.push_str("C02");
    for _ in 0..14 {
        mlb.push(ALNUM[rng.gen_range(0..ALNUM.len())] as char);
    }

    (sn, mlb)
}

pub fn load_or_create_identity(
    cache_dir: &Path,
    requested_model: Option<&str>,
    opencore_dir: Option<&Path>,
) -> Result<Identity> {
    let identity_path = cache_dir.join("identity.json");
    if identity_path.is_file() {
        if let Ok(bytes) = fs::read(&identity_path) {
            if let Ok(existing) = serde_json::from_slice::<Identity>(&bytes) {
                let model_ok = requested_model
                    .map(|m| m == existing.model)
                    .unwrap_or(true);
                if model_ok && validate_identity(&existing).is_ok() {
                    debug!(path = %identity_path.display(), "reusing cached SMBIOS identity");
                    return Ok(existing);
                }
            }
        }
    }

    let model = requested_model.unwrap_or(DEFAULT_MODEL).to_string();
    let uuid = Uuid::new_v4().to_string().to_uppercase();
    let mac = derive_apple_mac_from_uuid(&uuid);

    let (serial, mlb) = match find_macserial_bin(opencore_dir) {
        Some(bin) => match try_macserial(&bin, &model) {
            Ok(pair) => {
                debug!(bin = %bin.display(), "generated SMBIOS serial/MLB via macserial");
                pair
            }
            Err(e) => {
                warn!(error = %e, "macserial invocation failed; falling back to synthetic serial generator");
                generate_synthetic_serial_pair()
            }
        },
        None => generate_synthetic_serial_pair(),
    };

    let identity = Identity {
        model,
        serial,
        mlb,
        uuid,
        mac,
    };
    validate_identity(&identity)?;

    fs::create_dir_all(cache_dir)?;
    crate::try_set_nocow(cache_dir);
    let tmp_dir = cache_dir.join(".tmp");
    fs::create_dir_all(&tmp_dir)?;
    crate::try_set_nocow(&tmp_dir);
    static IDENTITY_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = IDENTITY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nonce: u64 = rand::random();
    let tmp_file = tmp_dir.join(format!(
        "identity-{}-{seq}-{nonce:016x}.json.tmp",
        std::process::id()
    ));
    let json = serde_json::to_vec_pretty(&identity)?;
    fs::write(&tmp_file, json)?;
    fs::rename(&tmp_file, &identity_path)?;

    Ok(identity)
}

fn dict_get_mut<'a>(
    dict: &'a mut plist::Dictionary,
    key: &str,
) -> Result<&'a mut plist::Value> {
    dict.get_mut(key)
        .ok_or_else(|| DmgError::BootImg(format!("config.plist missing key '{key}'")))
}

fn as_dict_mut<'a>(val: &'a mut plist::Value, ctx: &str) -> Result<&'a mut plist::Dictionary> {
    val.as_dictionary_mut()
        .ok_or_else(|| DmgError::BootImg(format!("config.plist '{ctx}' is not a dict")))
}

/// Renders `config.plist.tmpl` with runtime SMBIOS identity and debug settings,
/// returning valid OpenCore XML plist bytes verified by round-trip parsing.
pub fn render_config_plist(tmpl_bytes: &[u8], identity: &Identity, debug: bool) -> Result<Vec<u8>> {
    validate_identity(identity)?;
    let rom_bytes = parse_mac_bytes(&identity.mac)?;

    let mut root = plist::Value::from_reader_xml(Cursor::new(tmpl_bytes))?;
    let root_dict = as_dict_mut(&mut root, "root")?;

    // PlatformInfo -> Generic
    {
        let pi = as_dict_mut(dict_get_mut(root_dict, "PlatformInfo")?, "PlatformInfo")?;
        let generic = as_dict_mut(dict_get_mut(pi, "Generic")?, "PlatformInfo.Generic")?;
        generic.insert(
            "SystemProductName".into(),
            plist::Value::String(identity.model.clone()),
        );
        generic.insert(
            "SystemSerialNumber".into(),
            plist::Value::String(identity.serial.clone()),
        );
        generic.insert("MLB".into(), plist::Value::String(identity.mlb.clone()));
        generic.insert(
            "SystemUUID".into(),
            plist::Value::String(identity.uuid.clone()),
        );
        generic.insert("ROM".into(), plist::Value::Data(rom_bytes.to_vec()));
    }

    // Misc -> Boot & Debug
    {
        let misc = as_dict_mut(dict_get_mut(root_dict, "Misc")?, "Misc")?;
        let boot = as_dict_mut(dict_get_mut(misc, "Boot")?, "Misc.Boot")?;
        boot.insert("ShowPicker".into(), plist::Value::Boolean(false));
        // Keep Timeout=1 unconditionally: normal boots with ShowPicker=false still take 0s,
        // while any fallback into the OpenCore Boot Menu auto-boots entry #1 after 1s instead
        // of hanging indefinitely (Timeout=0 disables auto-boot countdown in OpenCore).
        boot.insert("Timeout".into(), plist::Value::Integer(1.into()));

        let dbg = as_dict_mut(dict_get_mut(misc, "Debug")?, "Misc.Debug")?;
        dbg.insert("AppleDebug".into(), plist::Value::Boolean(debug));
        dbg.insert("ApplePanic".into(), plist::Value::Boolean(debug));
        dbg.insert("DisableWatchDog".into(), plist::Value::Boolean(debug));
        // Bit 0 (1) = enable logging, bit 1 (2) = basic console, bit 4 (16) = serial.
        // Never set bit 6 (64 = save to file): `boot.img` is attached read-only (`readonly=on`),
        // so bit 64 causes OpenCore to abort with `OCL: There is no place to write log file to - Not Found`.
        dbg.insert(
            "Target".into(),
            plist::Value::Integer(if debug { 19 } else { 0 }.into()),
        );
        dbg.insert(
            "DisplayLevel".into(),
            plist::Value::Integer(if debug { 2147483714i64 } else { 2147483650i64 }.into()),
        );

        let serial = as_dict_mut(dict_get_mut(misc, "Serial")?, "Misc.Serial")?;
        serial.insert("Init".into(), plist::Value::Boolean(true));
        serial.insert("Override".into(), plist::Value::Boolean(true));
    }

    // NVRAM -> Add -> 7C436110-AB2A-4BBB-A880-FE41995C9F82 -> boot-args
    {
        let nvram = as_dict_mut(dict_get_mut(root_dict, "NVRAM")?, "NVRAM")?;
        let add = as_dict_mut(dict_get_mut(nvram, "Add")?, "NVRAM.Add")?;
        let apple_nvram = as_dict_mut(dict_get_mut(add, APPLE_NVRAM_GUID)?, APPLE_NVRAM_GUID)?;
        let boot_args = if debug {
            format!("{BASE_BOOT_ARGS} -v serial=3 debug=0x100")
        } else {
            BASE_BOOT_ARGS.to_string()
        };
        apple_nvram.insert("boot-args".into(), plist::Value::String(boot_args));
    }

    let mut rendered = Vec::new();
    plist::to_writer_xml(&mut rendered, &root)?;

    // Round-trip verify rendered plist
    let parsed = plist::Value::from_reader_xml(Cursor::new(&rendered))?;
    let g = parsed
        .as_dictionary()
        .and_then(|d| d.get("PlatformInfo"))
        .and_then(|v| v.as_dictionary())
        .and_then(|d| d.get("Generic"))
        .and_then(|v| v.as_dictionary())
        .ok_or_else(|| DmgError::BootImg("rendered config.plist missing PlatformInfo.Generic".into()))?;

    let check_str = |key: &str, expected: &str| -> Result<()> {
        let got = g.get(key).and_then(|v| v.as_string()).unwrap_or("");
        if got != expected {
            return Err(DmgError::BootImg(format!(
                "rendered config.plist {key} mismatch: got '{got}', expected '{expected}'"
            )));
        }
        Ok(())
    };
    check_str("SystemProductName", &identity.model)?;
    check_str("SystemSerialNumber", &identity.serial)?;
    check_str("MLB", &identity.mlb)?;
    check_str("SystemUUID", &identity.uuid)?;

    let got_rom = g.get("ROM").and_then(|v| v.as_data()).unwrap_or(&[]);
    if got_rom != rom_bytes {
        return Err(DmgError::BootImg(
            "rendered config.plist ROM bytes mismatch".into(),
        ));
    }

    Ok(rendered)
}

fn collect_files_sorted(base: &Path, dir: &Path, out: &mut BTreeMap<String, PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files_sorted(base, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base)
                .map_err(|e| DmgError::BootImg(format!("strip_prefix failed: {e}")))?;
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str == "OC/config.plist" {
                continue;
            }
            out.insert(rel_str, path);
        }
    }
    Ok(())
}

fn hash_efi_tree(efi_dir: &Path) -> Result<String> {
    if !efi_dir.is_dir() {
        return Err(DmgError::BootImg(format!(
            "missing OpenCore EFI directory: {}",
            efi_dir.display()
        )));
    }
    let mut files = BTreeMap::new();
    collect_files_sorted(efi_dir, efi_dir, &mut files)?;

    let mut hasher = Sha256::new();
    for (rel, path) in files {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        let data = fs::read(&path)?;
        hasher.update((data.len() as u64).to_le_bytes());
        hasher.update(&data);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if src_path.is_file() {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

pub fn compute_boot_signature(
    identity: &Identity,
    opencore_version: &str,
    config_tmpl_bytes: &[u8],
    efi_tree_hash: &str,
    debug: bool,
) -> String {
    let tmpl_hash = hex::encode(Sha256::digest(config_tmpl_bytes));
    let mut hasher = Sha256::new();
    for line in [
        format!("MODEL={}", identity.model),
        format!("SN={}", identity.serial),
        format!("MLB={}", identity.mlb),
        format!("UUID={}", identity.uuid),
        format!("MAC={}", identity.mac),
        format!("OPENCORE={opencore_version}"),
        format!("CONFIG_TMPL={tmpl_hash}"),
        format!("EFI={efi_tree_hash}"),
        format!("DEBUG={}", if debug { "1" } else { "0" }),
        format!("RENDER_REV={BOOT_IMG_REV}"),
    ] {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

fn check_opencore_tree(efi_dir: &Path) -> Result<()> {
    for rel in [
        "BOOT/BOOTx64.efi",
        "OC/OpenCore.efi",
        "OC/config.plist",
        "OC/Drivers/OpenRuntime.efi",
        "OC/Drivers/OpenHfsPlus.efi",
        "OC/Kexts/Lilu.kext",
    ] {
        let p = efi_dir.join(rel);
        if !p.exists() {
            return Err(DmgError::BootImg(format!(
                "OpenCore EFI missing required path: {}",
                p.display()
            )));
        }
    }
    Ok(())
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Parses a standard hyphenated GUID string into UEFI mixed-endian 16-byte layout
/// (`u32` LE, `u16` LE, `u16` LE, `[u8; 8]` BE).
pub fn parse_guid_mixed_endian(s: &str) -> Result<[u8; 16]> {
    let u = Uuid::parse_str(s)
        .map_err(|e| DmgError::BootImg(format!("invalid GUID '{s}': {e}")))?;
    let (d1, d2, d3, d4) = u.as_fields();
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&d1.to_le_bytes());
    out[4..6].copy_from_slice(&d2.to_le_bytes());
    out[6..8].copy_from_slice(&d3.to_le_bytes());
    out[8..16].copy_from_slice(d4);
    Ok(out)
}

fn build_protective_mbr(total_sectors: u64) -> [u8; SECTOR_SIZE as usize] {
    let mut mbr = [0u8; SECTOR_SIZE as usize];
    // Protective GPT partition entry at offset 446
    mbr[446] = 0x00; // boot_indicator
    mbr[447..450].copy_from_slice(&[0x00, 0x02, 0x00]); // start_chs
    mbr[450] = 0xEE; // os_type (GPT protective)
    mbr[451..454].copy_from_slice(&[0xFF, 0xFF, 0xFF]); // end_chs
    mbr[454..458].copy_from_slice(&1u32.to_le_bytes()); // starting_lba
    let size_lba = u32::try_from(total_sectors.saturating_sub(1)).unwrap_or(u32::MAX);
    mbr[458..462].copy_from_slice(&size_lba.to_le_bytes()); // size_in_lba
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    mbr
}

fn build_gpt_entries(
    type_guid: [u8; 16],
    unique_guid: [u8; 16],
    starting_lba: u64,
    ending_lba: u64,
    name: &str,
) -> Vec<u8> {
    const NUM_ENTRIES: usize = 128;
    const ENTRY_SIZE: usize = 128;
    let mut entries = vec![0u8; NUM_ENTRIES * ENTRY_SIZE];

    entries[0..16].copy_from_slice(&type_guid);
    entries[16..32].copy_from_slice(&unique_guid);
    entries[32..40].copy_from_slice(&starting_lba.to_le_bytes());
    entries[40..48].copy_from_slice(&ending_lba.to_le_bytes());
    entries[48..56].copy_from_slice(&0u64.to_le_bytes()); // attributes

    for (idx, unit) in name.encode_utf16().take(36).enumerate() {
        let off = 56 + idx * 2;
        entries[off..off + 2].copy_from_slice(&unit.to_le_bytes());
    }

    entries
}

fn build_gpt_header(
    my_lba: u64,
    alt_lba: u64,
    entry_lba: u64,
    disk_guid: [u8; 16],
    entries_crc: u32,
) -> [u8; SECTOR_SIZE as usize] {
    let mut hdr = [0u8; SECTOR_SIZE as usize];
    hdr[0..8].copy_from_slice(b"EFI PART");
    hdr[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes()); // revision 1.0
    hdr[12..16].copy_from_slice(&92u32.to_le_bytes()); // header_size
    // hdr[16..20] zeroed for header CRC32 calculation
    // hdr[20..24] reserved = 0
    hdr[24..32].copy_from_slice(&my_lba.to_le_bytes());
    hdr[32..40].copy_from_slice(&alt_lba.to_le_bytes());
    hdr[40..48].copy_from_slice(&FIRST_LBA.to_le_bytes());
    hdr[48..56].copy_from_slice(&LAST_LBA.to_le_bytes());
    hdr[56..72].copy_from_slice(&disk_guid);
    hdr[72..80].copy_from_slice(&entry_lba.to_le_bytes());
    hdr[80..84].copy_from_slice(&128u32.to_le_bytes()); // num_entries
    hdr[84..88].copy_from_slice(&128u32.to_le_bytes()); // entry_size
    hdr[88..92].copy_from_slice(&entries_crc.to_le_bytes());

    let header_crc = crc32fast::hash(&hdr[..92]);
    hdr[16..20].copy_from_slice(&header_crc.to_le_bytes());
    hdr
}

fn write_protective_mbr_and_gpt(file: &mut File) -> Result<()> {
    let disk_guid = parse_guid_mixed_endian(DISK_GUID_STR)?;
    let esp_type_guid = parse_guid_mixed_endian(ESP_TYPE_GUID_STR)?;
    let esp_unique_guid = parse_guid_mixed_endian(ESP_UNIQUE_GUID_STR)?;

    let mbr = build_protective_mbr(TOTAL_SECTORS);
    let entries = build_gpt_entries(
        esp_type_guid,
        esp_unique_guid,
        START_SECTOR,
        LAST_LBA,
        ESP_PARTITION_NAME,
    );
    let entries_crc = crc32fast::hash(&entries);

    let backup_header_lba = TOTAL_SECTORS - 1; // 524,287
    let backup_entries_lba = TOTAL_SECTORS - 33; // 524,255

    let primary_hdr = build_gpt_header(1, backup_header_lba, 2, disk_guid, entries_crc);
    let backup_hdr = build_gpt_header(
        backup_header_lba,
        1,
        backup_entries_lba,
        disk_guid,
        entries_crc,
    );

    // LBA 0: Protective MBR
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&mbr)?;

    // LBA 1: Primary GPT header
    file.seek(SeekFrom::Start(SECTOR_SIZE))?;
    file.write_all(&primary_hdr)?;

    // LBA 2..=33: Primary partition entries
    file.seek(SeekFrom::Start(2 * SECTOR_SIZE))?;
    file.write_all(&entries)?;

    // LBA 524,255..=524,286: Backup partition entries
    file.seek(SeekFrom::Start(backup_entries_lba * SECTOR_SIZE))?;
    file.write_all(&entries)?;

    // LBA 524,287: Backup GPT header
    file.seek(SeekFrom::Start(backup_header_lba * SECTOR_SIZE))?;
    file.write_all(&backup_hdr)?;

    Ok(())
}

/// Bounded byte window over an open [`File`], exposing a partition region `[offset .. offset + len)`
/// as an independent seekable stream starting at 0.
struct PartitionSlice<'a> {
    file: &'a mut File,
    offset: u64,
    len: u64,
    pos: u64,
}

impl<'a> PartitionSlice<'a> {
    fn new(file: &'a mut File, offset: u64, len: u64) -> Self {
        Self {
            file,
            offset,
            len,
            pos: 0,
        }
    }
}

impl Read for PartitionSlice<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let avail = (self.len - self.pos).min(buf.len() as u64) as usize;
        if avail == 0 {
            return Ok(0);
        }
        self.file.seek(SeekFrom::Start(self.offset + self.pos))?;
        let n = self.file.read(&mut buf[..avail])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for PartitionSlice<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let avail = (self.len - self.pos).min(buf.len() as u64) as usize;
        if avail == 0 {
            return Ok(0);
        }
        self.file.seek(SeekFrom::Start(self.offset + self.pos))?;
        let n = self.file.write(&buf[..avail])?;
        self.pos += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for PartitionSlice<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new_pos: i128 = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::Current(delta) => self.pos as i128 + delta as i128,
            SeekFrom::End(delta) => self.len as i128 + delta as i128,
        };
        if new_pos < 0 || new_pos > self.len as i128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek position out of partition slice bounds",
            ));
        }
        self.pos = new_pos as u64;
        Ok(self.pos)
    }
}

fn copy_host_dir_to_fat<T: fatfs::ReadWriteSeek>(
    src_dir: &Path,
    dst_dir: &fatfs::Dir<'_, T>,
) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(src_dir)?.collect::<std::result::Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let src_path = entry.path();
        let file_name_os = entry.file_name();
        let name = file_name_os.to_str().ok_or_else(|| {
            DmgError::BootImg(format!(
                "non-UTF-8 filename in EFI tree: {}",
                src_path.display()
            ))
        })?;
        if name.contains('/') || name.contains('\0') {
            return Err(DmgError::BootImg(format!(
                "invalid FAT filename '{name}' in EFI tree"
            )));
        }

        if src_path.is_dir() {
            let sub_dir = dst_dir.create_dir(name)?;
            copy_host_dir_to_fat(&src_path, &sub_dir)?;
        } else if src_path.is_file() {
            let mut fat_file = dst_dir.create_file(name)?;
            fat_file.truncate()?;
            let mut host_file = File::open(&src_path)?;
            io::copy(&mut host_file, &mut fat_file)?;
            fat_file.flush()?;
        }
    }
    Ok(())
}

fn collect_fat32_chain(fat0: &[u8], start_cluster: u32, max_cluster: u32) -> Result<Vec<u32>> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = start_cluster;

    while (2..=max_cluster).contains(&cur) {
        if !seen.insert(cur) {
            return Err(DmgError::BootImg(format!(
                "FAT32 cluster chain cycle detected at cluster {cur}"
            )));
        }
        chain.push(cur);

        let off = (cur as usize) * 4;
        if off + 4 > fat0.len() {
            return Err(DmgError::BootImg(format!(
                "FAT32 cluster {cur} out of FAT bounds"
            )));
        }
        let next = u32::from_le_bytes(fat0[off..off + 4].try_into().unwrap()) & 0x0FFF_FFFF;
        if next >= 0x0FFF_FFF8 || next == 0 {
            break;
        }
        if next == 0x0FFF_FFF7 {
            return Err(DmgError::BootImg(format!(
                "FAT32 bad cluster encountered at {cur}"
            )));
        }
        cur = next;
    }

    if chain.is_empty() {
        return Err(DmgError::BootImg(format!(
            "invalid FAT32 start cluster {start_cluster}"
        )));
    }
    Ok(chain)
}

fn write_fat_entry_all_copies(
    file: &mut File,
    fat0: &mut [u8],
    fat0_offset: u64,
    fat_bytes: u64,
    nfats: u64,
    cluster: u32,
    new_val_28bit: u32,
) -> Result<()> {
    let off = (cluster as usize) * 4;
    let prev = u32::from_le_bytes(fat0[off..off + 4].try_into().unwrap());
    let updated = (prev & 0xF000_0000) | (new_val_28bit & 0x0FFF_FFFF);
    let bytes = updated.to_le_bytes();
    fat0[off..off + 4].copy_from_slice(&bytes);

    for fat_idx in 0..nfats {
        file.seek(SeekFrom::Start(
            fat0_offset + fat_idx * fat_bytes + off as u64,
        ))?;
        file.write_all(&bytes)?;
    }
    Ok(())
}

/// Repairs two `fatfs 0.3` spec deviations after `unmount()`:
/// 1. Strips spurious `0x0F` LFN entries emitted before `.` and `..` in every subdirectory,
///    compacting the directory stream so slot 0 is `.          ` and slot 1 is `..         `.
/// 2. Scans FAT0 and populates `FSI_Free_Count` and `FSI_Nxt_Free` in the FSInfo sector.
fn fixup_fat32_after_unmount(file: &mut File, partition_offset: u64) -> Result<()> {
    let mut bpb = [0u8; 512];
    file.seek(SeekFrom::Start(partition_offset))?;
    file.read_exact(&mut bpb)?;

    let bps = u16::from_le_bytes(bpb[11..13].try_into().unwrap()) as u64;
    let spc = bpb[13] as u64;
    let rsvd = u16::from_le_bytes(bpb[14..16].try_into().unwrap()) as u64;
    let nfats = bpb[16] as u64;
    let tot_sec32 = u32::from_le_bytes(bpb[32..36].try_into().unwrap()) as u64;
    let fat_sz32 = u32::from_le_bytes(bpb[36..40].try_into().unwrap()) as u64;
    let root_clus = u32::from_le_bytes(bpb[44..48].try_into().unwrap());
    let fsinfo_sec = u16::from_le_bytes(bpb[48..50].try_into().unwrap()) as u64;

    if bps < 512 || spc == 0 || nfats == 0 || fat_sz32 == 0 || root_clus < 2 {
        return Err(DmgError::BootImg("invalid FAT32 BPB parameters".into()));
    }

    let fat_bytes = fat_sz32 * bps;
    let fat0_offset = partition_offset + rsvd * bps;
    let data_offset = partition_offset + (rsvd + nfats * fat_sz32) * bps;
    let cluster_bytes = (spc * bps) as usize;
    let total_data_sectors = tot_sec32
        .checked_sub(rsvd + nfats * fat_sz32)
        .ok_or_else(|| DmgError::BootImg("FAT32 geometry underflow".into()))?;
    let total_data_clusters = (total_data_sectors / spc) as u32;
    let max_cluster = total_data_clusters + 1;

    let mut fat0 = vec![0u8; fat_bytes as usize];
    file.seek(SeekFrom::Start(fat0_offset))?;
    file.read_exact(&mut fat0)?;

    let mut visited_dirs = HashSet::new();
    let mut queue = VecDeque::new();
    visited_dirs.insert(root_clus);
    queue.push_back((root_clus, true, false));

    while let Some((dir_clus, is_root, parent_is_root)) = queue.pop_front() {
        let chain = collect_fat32_chain(&fat0, dir_clus, max_cluster)?;
        let mut dir_buf = vec![0u8; chain.len() * cluster_bytes];

        for (i, &c) in chain.iter().enumerate() {
            let c_off = data_offset + ((c - 2) as u64) * (cluster_bytes as u64);
            file.seek(SeekFrom::Start(c_off))?;
            file.read_exact(&mut dir_buf[i * cluster_bytes..(i + 1) * cluster_bytes])?;
        }

        if !is_root {
            let mut compacted: Vec<u8> = Vec::with_capacity(dir_buf.len());
            let mut pending_lfn: Vec<[u8; 32]> = Vec::new();
            let mut orig_used_len = 0usize;

            for slot in dir_buf.chunks_exact(32) {
                if slot[0] == 0x00 {
                    break;
                }
                orig_used_len += 32;

                if slot[0] != 0xE5 && slot[11] == 0x0F {
                    pending_lfn.push(slot.try_into().unwrap());
                    continue;
                }

                let is_dot = slot[0] != 0xE5
                    && (slot[11] & 0x10) != 0
                    && &slot[0..11] == b".          ";
                let is_dotdot = slot[0] != 0xE5
                    && (slot[11] & 0x10) != 0
                    && &slot[0..11] == b"..         ";

                if is_dot || is_dotdot {
                    // Discard spurious LFN entries emitted before '.' and '..'
                    pending_lfn.clear();
                    let mut entry: [u8; 32] = slot.try_into().unwrap();
                    if is_dotdot && parent_is_root {
                        // FAT32 spec: '..' pointing to the root directory must have cluster 0
                        entry[20..22].fill(0);
                        entry[26..28].fill(0);
                    }
                    compacted.extend_from_slice(&entry);
                } else {
                    for lfn in pending_lfn.drain(..) {
                        compacted.extend_from_slice(&lfn);
                    }
                    compacted.extend_from_slice(slot);
                }
            }
            for lfn in pending_lfn.drain(..) {
                compacted.extend_from_slice(&lfn);
            }

            if compacted.len() != orig_used_len || compacted != dir_buf[..orig_used_len] {
                let needed_clusters = compacted.len().div_ceil(cluster_bytes).max(1);
                let mut new_buf = vec![0u8; needed_clusters * cluster_bytes];
                new_buf[..compacted.len()].copy_from_slice(&compacted);

                for (i, &c) in chain[..needed_clusters].iter().enumerate() {
                    let c_off = data_offset + ((c - 2) as u64) * (cluster_bytes as u64);
                    file.seek(SeekFrom::Start(c_off))?;
                    file.write_all(&new_buf[i * cluster_bytes..(i + 1) * cluster_bytes])?;
                }

                if needed_clusters < chain.len() {
                    write_fat_entry_all_copies(
                        file,
                        &mut fat0,
                        fat0_offset,
                        fat_bytes,
                        nfats,
                        chain[needed_clusters - 1],
                        0x0FFF_FFFF,
                    )?;
                    for &freed_c in &chain[needed_clusters..] {
                        write_fat_entry_all_copies(
                            file,
                            &mut fat0,
                            fat0_offset,
                            fat_bytes,
                            nfats,
                            freed_c,
                            0,
                        )?;
                    }
                }
                dir_buf = new_buf;
            }
        }

        for slot in dir_buf.chunks_exact(32) {
            if slot[0] == 0x00 {
                break;
            }
            if slot[0] == 0xE5 || slot[11] == 0x0F {
                continue;
            }
            if (slot[11] & 0x10) != 0
                && (slot[11] & 0x08) == 0
                && &slot[0..11] != b".          "
                && &slot[0..11] != b"..         "
            {
                let hi = u16::from_le_bytes([slot[20], slot[21]]) as u32;
                let lo = u16::from_le_bytes([slot[26], slot[27]]) as u32;
                let sub_clus = (hi << 16) | lo;
                if sub_clus >= 2 && visited_dirs.insert(sub_clus) {
                    queue.push_back((sub_clus, false, is_root));
                }
            }
        }
    }

    // Recompute exact FSInfo free_count and nxt_free from FAT0
    let mut free_count: u32 = 0;
    let mut nxt_free: Option<u32> = None;
    for c in 2..=max_cluster {
        let off = (c as usize) * 4;
        let val = u32::from_le_bytes(fat0[off..off + 4].try_into().unwrap()) & 0x0FFF_FFFF;
        if val == 0 {
            free_count += 1;
            if nxt_free.is_none() {
                nxt_free = Some(c);
            }
        }
    }

    let fsinfo_offset = partition_offset + fsinfo_sec * bps;
    let mut fsinfo = [0u8; 512];
    file.seek(SeekFrom::Start(fsinfo_offset))?;
    file.read_exact(&mut fsinfo)?;

    let lead_sig = u32::from_le_bytes(fsinfo[0..4].try_into().unwrap());
    let struc_sig = u32::from_le_bytes(fsinfo[484..488].try_into().unwrap());
    let trail_sig = u32::from_le_bytes(fsinfo[508..512].try_into().unwrap());
    if lead_sig != 0x4161_5252 || struc_sig != 0x6141_7272 || trail_sig != 0xAA55_0000 {
        return Err(DmgError::BootImg(
            "invalid FAT32 FSInfo sector signatures".into(),
        ));
    }

    fsinfo[488..492].copy_from_slice(&free_count.to_le_bytes());
    fsinfo[492..496].copy_from_slice(&nxt_free.unwrap_or(0xFFFF_FFFF).to_le_bytes());

    file.seek(SeekFrom::Start(fsinfo_offset))?;
    file.write_all(&fsinfo)?;

    Ok(())
}

/// Builds (or reuses cached) 256 MiB GPT + FAT32 OpenCore `boot.img` purely in Rust
/// (Protective MBR + Primary/Backup GPT + `fatfs` FAT32 volume, zero external tools or loop devices).
pub fn ensure_boot_img(opts: &BootImgOptions) -> Result<BootImgArtifacts> {
    let identity = load_or_create_identity(
        &opts.cache_dir,
        opts.model.as_deref(),
        Some(&opts.opencore_dir),
    )?;

    let tmpl_path = opts
        .config_tmpl_path
        .clone()
        .unwrap_or_else(|| opts.opencore_dir.join("config.plist.tmpl"));
    let tmpl_bytes = fs::read(&tmpl_path).map_err(|e| {
        DmgError::BootImg(format!(
            "failed reading config.plist template {}: {e}",
            tmpl_path.display()
        ))
    })?;

    let efi_src = opts.opencore_dir.join("EFI");
    let efi_hash = hash_efi_tree(&efi_src)?;
    let oc_version = fs::read_to_string(opts.opencore_dir.join("opencore.version"))
        .unwrap_or_else(|_| "unknown".to_string())
        .trim()
        .to_string();

    let sig = compute_boot_signature(&identity, &oc_version, &tmpl_bytes, &efi_hash, opts.debug);

    let boot_img_path = opts.cache_dir.join("boot.img");
    let boot_sig_path = opts.cache_dir.join("boot.sig");

    if boot_img_path
        .metadata()
        .map(|m| m.len() == BOOT_IMG_SIZE)
        .unwrap_or(false)
    {
        if let Ok(prev_sig) = fs::read_to_string(&boot_sig_path) {
            if prev_sig.trim() == sig {
                info!(path = %boot_img_path.display(), "reusing cached OpenCore boot.img");
                return Ok(BootImgArtifacts {
                    boot_img_path,
                    boot_sig_path,
                    identity,
                    signature: sig,
                    rebuilt: false,
                });
            }
        }
    }

    info!(
        model = %identity.model,
        mac = %identity.mac,
        debug = opts.debug,
        "building 256 MiB OpenCore GPT/FAT32 boot.img"
    );

    fs::create_dir_all(&opts.cache_dir)?;
    crate::try_set_nocow(&opts.cache_dir);
    let tmp_root = opts.cache_dir.join(".tmp");
    fs::create_dir_all(&tmp_root)?;
    crate::try_set_nocow(&tmp_root);
    let nonce: u64 = rand::random();
    let work_dir = tmp_root.join(format!("boot-{}-{nonce:016x}", std::process::id()));
    fs::create_dir_all(&work_dir)?;
    crate::try_set_nocow(&work_dir);
    let _guard = TempDirGuard(work_dir.clone());

    let work_efi = work_dir.join("EFI");
    copy_dir_recursive(&efi_src, &work_efi)?;

    let rendered_plist = render_config_plist(&tmpl_bytes, &identity, opts.debug)?;
    fs::write(work_efi.join("OC/config.plist"), &rendered_plist)?;
    check_opencore_tree(&work_efi)?;

    let work_img = work_dir.join("boot.img");
    {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&work_img)?;
        file.set_len(BOOT_IMG_SIZE)?;

        write_protective_mbr_and_gpt(&mut file)?;

        let part_len = SECTOR_COUNT * SECTOR_SIZE;
        {
            let mut slice = PartitionSlice::new(&mut file, PARTITION_OFFSET, part_len);
            let format_opts = fatfs::FormatVolumeOptions::new()
                .fat_type(fatfs::FatType::Fat32)
                .bytes_per_sector(SECTOR_SIZE as u16)
                .bytes_per_cluster((CLUSTER_SIZE * SECTOR_SIZE) as u32)
                .volume_label(*b"EFI        ");
            fatfs::format_volume(&mut slice, format_opts)?;
        }

        let fat_fs = fatfs::FileSystem::new(
            PartitionSlice::new(&mut file, PARTITION_OFFSET, part_len),
            fatfs::FsOptions::new(),
        )?;
        {
            let root = fat_fs.root_dir();
            let efi_dir = root.create_dir("EFI")?;
            copy_host_dir_to_fat(&work_efi, &efi_dir)?;
        }
        fat_fs.unmount()?;
        fixup_fat32_after_unmount(&mut file, PARTITION_OFFSET)?;
        file.sync_all()?;
    }

    fs::create_dir_all(&opts.cache_dir)?;
    fs::rename(&work_img, &boot_img_path)?;
    fs::write(&boot_sig_path, format!("{sig}\n"))?;

    info!(path = %boot_img_path.display(), "OpenCore boot.img built successfully");

    Ok(BootImgArtifacts {
        boot_img_path,
        boot_sig_path,
        identity,
        signature: sig,
        rebuilt: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_plist_tmpl_parses_and_renders_valid_plist() {
        let tmpl_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/opencore/config.plist.tmpl");
        let tmpl_bytes = fs::read(&tmpl_path).expect("read config.plist.tmpl");

        // Template itself must be a valid XML plist
        let raw_parsed = plist::Value::from_reader_xml(Cursor::new(&tmpl_bytes))
            .expect("config.plist.tmpl must be valid XML plist");
        assert!(raw_parsed.as_dictionary().is_some());

        let id = Identity {
            model: "iMacPro1,1".to_string(),
            serial: "C02TEST12345".to_string(),
            mlb: "C02TEST1234567890".to_string(),
            uuid: "12345678-1234-4123-8123-123456789ABC".to_string(),
            mac: "00:16:CB:AA:BB:CC".to_string(),
        };

        let rendered = render_config_plist(&tmpl_bytes, &id, true).expect("render debug plist");
        let parsed = plist::Value::from_reader_xml(Cursor::new(&rendered)).unwrap();
        let root = parsed.as_dictionary().unwrap();

        let boot = root
            .get("Misc")
            .unwrap()
            .as_dictionary()
            .unwrap()
            .get("Boot")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert_eq!(boot.get("ShowPicker").unwrap().as_boolean(), Some(false));
        assert_eq!(boot.get("Timeout").unwrap().as_signed_integer(), Some(1));
        assert_eq!(
            boot.get("PickerMode").unwrap().as_string(),
            Some("External")
        );

        let security = root
            .get("Misc")
            .unwrap()
            .as_dictionary()
            .unwrap()
            .get("Security")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert_eq!(
            security.get("ScanPolicy").unwrap().as_signed_integer(),
            Some(769)
        );

        let nvram_add = root
            .get("NVRAM")
            .unwrap()
            .as_dictionary()
            .unwrap()
            .get("Add")
            .unwrap()
            .as_dictionary()
            .unwrap()
            .get(APPLE_NVRAM_GUID)
            .unwrap()
            .as_dictionary()
            .unwrap();
        let args = nvram_add.get("boot-args").unwrap().as_string().unwrap();
        #[cfg(not(target_os = "windows"))]
        assert!(args.contains("vmhState=enabled"));
        #[cfg(target_os = "windows")]
        assert!(args.contains("-vmhoff"));
        assert!(args.contains("-v serial=3 debug=0x100"));

        let uefi_output = root
            .get("UEFI")
            .unwrap()
            .as_dictionary()
            .unwrap()
            .get("Output")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert_eq!(
            uefi_output.get("TextRenderer").unwrap().as_string(),
            Some("SystemText")
        );
        assert_eq!(
            uefi_output.get("ProvideConsoleGop").unwrap().as_boolean(),
            Some(false)
        );

        let misc = root.get("Misc").unwrap().as_dictionary().unwrap();
        let dbg = misc.get("Debug").unwrap().as_dictionary().unwrap();
        assert_eq!(dbg.get("Target").unwrap().as_signed_integer(), Some(19));
        assert_eq!(dbg.get("DisableWatchDog").unwrap().as_boolean(), Some(true));
        let serial = misc.get("Serial").unwrap().as_dictionary().unwrap();
        assert_eq!(serial.get("Init").unwrap().as_boolean(), Some(true));
        assert_eq!(serial.get("Override").unwrap().as_boolean(), Some(true));

        // Non-debug render must also keep ShowPicker=false and Timeout=1 (never 0)
        // so OpenCore picker fallback auto-boots entry #1 instead of hanging indefinitely.
        let rendered_release =
            render_config_plist(&tmpl_bytes, &id, false).expect("render non-debug plist");
        let parsed_release = plist::Value::from_reader_xml(Cursor::new(&rendered_release)).unwrap();
        let boot_release = parsed_release
            .as_dictionary()
            .unwrap()
            .get("Misc")
            .unwrap()
            .as_dictionary()
            .unwrap()
            .get("Boot")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert_eq!(
            boot_release.get("ShowPicker").unwrap().as_boolean(),
            Some(false)
        );
        assert_eq!(
            boot_release.get("Timeout").unwrap().as_signed_integer(),
            Some(1)
        );

        let sig_a = compute_boot_signature(&id, "1.0.7", &tmpl_bytes, "efihash", false);
        let mut modified_tmpl = tmpl_bytes.clone();
        modified_tmpl.extend_from_slice(b"\n");
        let sig_b = compute_boot_signature(&id, "1.0.7", &modified_tmpl, "efihash", false);
        assert_ne!(sig_a, sig_b);
    }

    #[test]
    fn build_256mb_boot_img_with_cache_hit() {
        let tmp_base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-bootimg")
            .join(format!("{}", std::process::id()));
        let oc_dir = tmp_base.join("oc");
        let cache_dir = tmp_base.join("cache");

        // Create minimal dummy OpenCore EFI tree
        fs::create_dir_all(oc_dir.join("EFI/BOOT")).unwrap();
        fs::create_dir_all(oc_dir.join("EFI/OC/Drivers")).unwrap();
        fs::create_dir_all(oc_dir.join("EFI/OC/Kexts/Lilu.kext/Contents/MacOS")).unwrap();
        fs::write(oc_dir.join("EFI/BOOT/BOOTx64.efi"), b"BOOTX64").unwrap();
        fs::write(oc_dir.join("EFI/OC/OpenCore.efi"), b"OPENCORE").unwrap();
        fs::write(oc_dir.join("EFI/OC/Drivers/OpenRuntime.efi"), b"RT").unwrap();
        fs::write(oc_dir.join("EFI/OC/Drivers/OpenHfsPlus.efi"), b"HFS").unwrap();
        fs::write(
            oc_dir.join("EFI/OC/Kexts/Lilu.kext/Contents/MacOS/Lilu"),
            b"LILU",
        )
        .unwrap();
        fs::write(oc_dir.join("opencore.version"), "1.0.7\n").unwrap();

        let tmpl_src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/opencore/config.plist.tmpl");
        fs::copy(&tmpl_src, oc_dir.join("config.plist.tmpl")).unwrap();

        let opts = BootImgOptions {
            cache_dir: cache_dir.clone(),
            opencore_dir: oc_dir.clone(),
            config_tmpl_path: None,
            model: None,
            debug: false,
        };

        let first = ensure_boot_img(&opts).expect("first boot.img build succeeds");
        assert!(first.rebuilt);
        assert_eq!(fs::metadata(&first.boot_img_path).unwrap().len(), BOOT_IMG_SIZE);

        // Verify Protective MBR (LBA 0), Primary GPT (LBA 1..=33), and Backup GPT (LBA 524,255..=524,287)
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&first.boot_img_path)
            .unwrap();

        let mut mbr = [0u8; 512];
        f.seek(SeekFrom::Start(0)).unwrap();
        f.read_exact(&mut mbr).unwrap();
        assert_eq!(mbr[446], 0x00);
        assert_eq!(&mbr[447..450], &[0x00, 0x02, 0x00]);
        assert_eq!(mbr[450], 0xEE);
        assert_eq!(&mbr[451..454], &[0xFF, 0xFF, 0xFF]);
        assert_eq!(u32::from_le_bytes(mbr[454..458].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(mbr[458..462].try_into().unwrap()),
            (TOTAL_SECTORS - 1) as u32
        );
        assert_eq!(&mbr[510..512], &[0x55, 0xAA]);

        let expected_disk_guid = parse_guid_mixed_endian(DISK_GUID_STR).unwrap();
        let expected_esp_type = parse_guid_mixed_endian(ESP_TYPE_GUID_STR).unwrap();
        let expected_esp_unique = parse_guid_mixed_endian(ESP_UNIQUE_GUID_STR).unwrap();

        let mut primary_hdr = [0u8; 512];
        f.seek(SeekFrom::Start(512)).unwrap();
        f.read_exact(&mut primary_hdr).unwrap();
        assert_eq!(&primary_hdr[0..8], b"EFI PART");
        assert_eq!(
            u32::from_le_bytes(primary_hdr[8..12].try_into().unwrap()),
            0x0001_0000
        );
        assert_eq!(
            u32::from_le_bytes(primary_hdr[12..16].try_into().unwrap()),
            92
        );
        let primary_hdr_crc = u32::from_le_bytes(primary_hdr[16..20].try_into().unwrap());
        let mut primary_hdr_zero = primary_hdr[..92].to_vec();
        primary_hdr_zero[16..20].fill(0);
        assert_eq!(crc32fast::hash(&primary_hdr_zero), primary_hdr_crc);
        assert_eq!(
            u64::from_le_bytes(primary_hdr[24..32].try_into().unwrap()),
            1
        );
        assert_eq!(
            u64::from_le_bytes(primary_hdr[32..40].try_into().unwrap()),
            TOTAL_SECTORS - 1
        );
        assert_eq!(
            u64::from_le_bytes(primary_hdr[40..48].try_into().unwrap()),
            FIRST_LBA
        );
        assert_eq!(
            u64::from_le_bytes(primary_hdr[48..56].try_into().unwrap()),
            LAST_LBA
        );
        assert_eq!(&primary_hdr[56..72], &expected_disk_guid);
        assert_eq!(
            u64::from_le_bytes(primary_hdr[72..80].try_into().unwrap()),
            2
        );
        assert_eq!(
            u32::from_le_bytes(primary_hdr[80..84].try_into().unwrap()),
            128
        );
        assert_eq!(
            u32::from_le_bytes(primary_hdr[84..88].try_into().unwrap()),
            128
        );
        let entries_crc = u32::from_le_bytes(primary_hdr[88..92].try_into().unwrap());

        let mut primary_entries = vec![0u8; 128 * 128];
        f.seek(SeekFrom::Start(2 * SECTOR_SIZE)).unwrap();
        f.read_exact(&mut primary_entries).unwrap();
        assert_eq!(crc32fast::hash(&primary_entries), entries_crc);
        assert_eq!(&primary_entries[0..16], &expected_esp_type);
        assert_eq!(&primary_entries[16..32], &expected_esp_unique);
        assert_eq!(
            u64::from_le_bytes(primary_entries[32..40].try_into().unwrap()),
            START_SECTOR
        );
        assert_eq!(
            u64::from_le_bytes(primary_entries[40..48].try_into().unwrap()),
            LAST_LBA
        );
        assert_eq!(
            u64::from_le_bytes(primary_entries[48..56].try_into().unwrap()),
            0
        );
        let mut expected_name = [0u8; 72];
        for (i, u) in "primary".encode_utf16().enumerate() {
            expected_name[i * 2..i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        assert_eq!(&primary_entries[56..128], &expected_name);
        assert!(primary_entries[128..].iter().all(|&b| b == 0));

        // Verify Backup GPT Entries and Header
        let mut backup_entries = vec![0u8; 128 * 128];
        f.seek(SeekFrom::Start((TOTAL_SECTORS - 33) * SECTOR_SIZE))
            .unwrap();
        f.read_exact(&mut backup_entries).unwrap();
        assert_eq!(backup_entries, primary_entries);

        let mut backup_hdr = [0u8; 512];
        f.seek(SeekFrom::Start((TOTAL_SECTORS - 1) * SECTOR_SIZE))
            .unwrap();
        f.read_exact(&mut backup_hdr).unwrap();
        assert_eq!(&backup_hdr[0..8], b"EFI PART");
        let backup_hdr_crc = u32::from_le_bytes(backup_hdr[16..20].try_into().unwrap());
        let mut backup_hdr_zero = backup_hdr[..92].to_vec();
        backup_hdr_zero[16..20].fill(0);
        assert_eq!(crc32fast::hash(&backup_hdr_zero), backup_hdr_crc);
        assert_eq!(
            u64::from_le_bytes(backup_hdr[24..32].try_into().unwrap()),
            TOTAL_SECTORS - 1
        );
        assert_eq!(
            u64::from_le_bytes(backup_hdr[32..40].try_into().unwrap()),
            1
        );
        assert_eq!(
            u64::from_le_bytes(backup_hdr[72..80].try_into().unwrap()),
            TOTAL_SECTORS - 33
        );
        assert_eq!(
            u32::from_le_bytes(backup_hdr[88..92].try_into().unwrap()),
            entries_crc
        );
        drop(f);

        // Second call with identical config must reuse cache
        let second = ensure_boot_img(&opts).expect("second boot.img reuses cache");
        assert!(!second.rebuilt);
        assert_eq!(first.signature, second.signature);

        // Changing debug flag must invalidate signature and rebuild
        let mut opts_dbg = opts.clone();
        opts_dbg.debug = true;
        let third = ensure_boot_img(&opts_dbg).expect("debug change rebuilds boot.img");
        assert!(third.rebuilt);
        assert_ne!(first.signature, third.signature);

        // Verify FAT32 partition inside boot.img via fatfs (no external mdir)
        let mut f_fat = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&third.boot_img_path)
            .unwrap();
        let fat_fs = fatfs::FileSystem::new(
            PartitionSlice::new(&mut f_fat, PARTITION_OFFSET, SECTOR_COUNT * SECTOR_SIZE),
            fatfs::FsOptions::new(),
        )
        .expect("open FAT32 partition via fatfs");
        assert_eq!(fat_fs.fat_type(), fatfs::FatType::Fat32);
        assert_eq!(fat_fs.volume_label(), "EFI");

        {
            let root = fat_fs.root_dir();
            let mut bootx64 = Vec::new();
            root.open_file("EFI/BOOT/BOOTx64.efi")
                .expect("open EFI/BOOT/BOOTx64.efi")
                .read_to_end(&mut bootx64)
                .unwrap();
            assert_eq!(&bootx64, b"BOOTX64");

            let mut opencore = Vec::new();
            root.open_file("EFI/OC/OpenCore.efi")
                .expect("open EFI/OC/OpenCore.efi")
                .read_to_end(&mut opencore)
                .unwrap();
            assert_eq!(&opencore, b"OPENCORE");

            let mut config_plist = Vec::new();
            root.open_file("EFI/OC/config.plist")
                .expect("open EFI/OC/config.plist")
                .read_to_end(&mut config_plist)
                .unwrap();
            let plist_str = String::from_utf8(config_plist).unwrap();
            assert!(plist_str.contains(&third.identity.serial));
            assert!(plist_str.contains("-v serial=3 debug=0x100"));

            let mut lilu = Vec::new();
            root.open_file("EFI/OC/Kexts/Lilu.kext/Contents/MacOS/Lilu")
                .expect("open nested LFN kext file")
                .read_to_end(&mut lilu)
                .unwrap();
            assert_eq!(&lilu, b"LILU");

            // Verify exact LFN case preservation
            let boot_entries: Vec<String> = root
                .open_dir("EFI/BOOT")
                .unwrap()
                .iter()
                .map(|r| r.unwrap().file_name())
                .collect();
            assert!(boot_entries.iter().any(|n| n == "BOOTx64.efi"));
            let oc_entries: Vec<String> = root
                .open_dir("EFI/OC")
                .unwrap()
                .iter()
                .map(|r| r.unwrap().file_name())
                .collect();
            assert!(oc_entries.iter().any(|n| n == "OpenCore.efi"));
            assert!(oc_entries.iter().any(|n| n == "config.plist"));
        }

        fat_fs.unmount().unwrap();

        let _ = fs::remove_dir_all(&tmp_base);
    }

    #[test]
    fn mixed_endian_guid_and_partition_slice_seek_bounds() {
        assert_eq!(
            parse_guid_mixed_endian(ESP_TYPE_GUID_STR).unwrap(),
            [
                0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9,
                0x3E, 0xC9, 0x3B
            ]
        );
        assert!(parse_guid_mixed_endian("not-a-guid").is_err());

        let tmp_base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-slice")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(&tmp_base).unwrap();
        let file_path = tmp_base.join("slice.bin");

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&file_path)
            .unwrap();
        file.set_len(4096).unwrap();

        {
            let mut slice = PartitionSlice::new(&mut file, 1024, 1024);
            // SeekFrom::End must be relative to slice len (1024), NOT file len (4096)
            assert_eq!(slice.seek(SeekFrom::End(0)).unwrap(), 1024);
            assert_eq!(slice.seek(SeekFrom::End(-16)).unwrap(), 1008);
            slice.write_all(b"TAIL").unwrap();
            assert_eq!(slice.stream_position().unwrap(), 1012);

            // Out-of-bounds seeks must fail
            assert!(slice.seek(SeekFrom::End(1)).is_err());
            assert!(slice.seek(SeekFrom::Start(1025)).is_err());
            assert!(slice.seek(SeekFrom::Current(-2000)).is_err());

            slice.seek(SeekFrom::Start(1008)).unwrap();
            let mut buf = [0u8; 16];
            let n = slice.read(&mut buf).unwrap();
            assert_eq!(n, 16);
            assert_eq!(&buf[..4], b"TAIL");
        }

        let _ = fs::remove_dir_all(&tmp_base);
    }

    #[test]
    fn validate_identity_error_branches() {
        let valid = Identity {
            model: "iMacPro1,1".to_string(),
            serial: "C02TEST12345".to_string(),
            mlb: "C02TEST1234567890".to_string(),
            uuid: "12345678-1234-4123-8123-123456789ABC".to_string(),
            mac: "00:16:CB:AA:BB:CC".to_string(),
        };
        validate_identity(&valid).unwrap();

        // Empty/whitespace model
        let mut bad_model = valid.clone();
        bad_model.model = "   ".to_string();
        assert!(validate_identity(&bad_model).unwrap_err().to_string().contains("model"));

        // Serial too short, too long, lowercase, invalid char
        for bad_sn in ["C02SHORT", "C02TOOLONG123", "c02test12345", "C02TEST-1234"] {
            let mut id = valid.clone();
            id.serial = bad_sn.to_string();
            assert!(
                validate_identity(&id).unwrap_err().to_string().contains("serial"),
                "expected serial error for '{bad_sn}'"
            );
        }

        // MLB too short, too long, lowercase, invalid char
        for bad_mlb in ["C02SHORT1234", "C02TOOLONG12345678", "c02test1234567890", "C02TEST_123456789"] {
            let mut id = valid.clone();
            id.mlb = bad_mlb.to_string();
            assert!(
                validate_identity(&id).unwrap_err().to_string().contains("MLB"),
                "expected MLB error for '{bad_mlb}'"
            );
        }

        // Invalid UUID
        let mut bad_uuid = valid.clone();
        bad_uuid.uuid = "not-a-valid-uuid".to_string();
        assert!(validate_identity(&bad_uuid).unwrap_err().to_string().contains("UUID"));

        // Invalid MAC
        for bad_mac in ["00:16:CB:AA", "00:16:CB:AA:BB:CC:DD", "ZZ:16:CB:AA:BB:CC"] {
            let mut id = valid.clone();
            id.mac = bad_mac.to_string();
            assert!(
                validate_identity(&id).unwrap_err().to_string().contains("MAC"),
                "expected MAC error for '{bad_mac}'"
            );
        }
    }

    #[test]
    fn generate_synthetic_serial_pair_and_derive_apple_mac() {
        for _ in 0..16 {
            let (sn, mlb) = generate_synthetic_serial_pair();
            assert_eq!(sn.len(), 12);
            assert_eq!(mlb.len(), 17);
            assert!(sn.starts_with("C02"));
            assert!(mlb.starts_with("C02"));
            assert!(!sn.contains('I') && !sn.contains('O'));
            assert!(!mlb.contains('I') && !mlb.contains('O'));

            let uuid = Uuid::new_v4().to_string().to_uppercase();
            let mac = derive_apple_mac_from_uuid(&uuid);
            assert!(mac.starts_with("00:16:CB:"));
            assert_eq!(mac.len(), 17);
            let parsed_mac = parse_mac_bytes(&mac).unwrap();
            assert_eq!(&parsed_mac[..3], &[0x00, 0x16, 0xCB]);

            let id = Identity {
                model: DEFAULT_MODEL.to_string(),
                serial: sn,
                mlb,
                uuid,
                mac,
            };
            validate_identity(&id).unwrap();
        }

        // Deterministic derivation for same UUID, distinct for different UUIDs
        let m1 = derive_apple_mac_from_uuid("12345678-1234-4123-8123-123456789ABC");
        let m2 = derive_apple_mac_from_uuid("12345678-1234-4123-8123-123456789ABC");
        let m3 = derive_apple_mac_from_uuid("87654321-4321-4321-8321-CBA987654321");
        assert_eq!(m1, m2);
        assert_ne!(m1, m3);
    }

    #[test]
    fn fixup_fat32_updates_fsinfo_and_fixes_root_dotdot_cluster() {
        let tmp_base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-fixup-fat32")
            .join(format!("{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_base);
        fs::create_dir_all(&tmp_base).unwrap();
        let img_path = tmp_base.join("fat32.img");

        // 36 MiB with 512-byte sectors and 1 sector/cluster yields >65525 data clusters (valid FAT32)
        let part_len: u64 = 36 * 1024 * 1024;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&img_path)
            .unwrap();
        file.set_len(part_len).unwrap();

        {
            let mut slice = PartitionSlice::new(&mut file, 0, part_len);
            let opts = fatfs::FormatVolumeOptions::new()
                .fat_type(fatfs::FatType::Fat32)
                .bytes_per_sector(512)
                .bytes_per_cluster(512)
                .volume_label(*b"TESTFAT    ");
            fatfs::format_volume(&mut slice, opts).unwrap();
        }

        {
            let fat_fs = fatfs::FileSystem::new(
                PartitionSlice::new(&mut file, 0, part_len),
                fatfs::FsOptions::new(),
            )
            .unwrap();
            {
                let root = fat_fs.root_dir();
                let efi = root.create_dir("EFI").unwrap();
                let boot = efi.create_dir("BOOT").unwrap();
                let mut f = boot.create_file("BOOTx64.efi").unwrap();
                f.write_all(b"HELLO-EFI").unwrap();
                f.flush().unwrap();
            }
            fat_fs.unmount().unwrap();
        }

        // Read BPB geometry
        let mut bpb = [0u8; 512];
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_exact(&mut bpb).unwrap();
        let bps = u16::from_le_bytes(bpb[11..13].try_into().unwrap()) as u64;
        let spc = bpb[13] as u64;
        let rsvd = u16::from_le_bytes(bpb[14..16].try_into().unwrap()) as u64;
        let nfats = bpb[16] as u64;
        let tot_sec32 = u32::from_le_bytes(bpb[32..36].try_into().unwrap()) as u64;
        let fat_sz32 = u32::from_le_bytes(bpb[36..40].try_into().unwrap()) as u64;
        let root_clus = u32::from_le_bytes(bpb[44..48].try_into().unwrap());
        let fsinfo_sec = u16::from_le_bytes(bpb[48..50].try_into().unwrap()) as u64;
        let cluster_bytes = (spc * bps) as usize;
        let fat0_offset = rsvd * bps;
        let data_offset = (rsvd + nfats * fat_sz32) * bps;
        let max_cluster = ((tot_sec32 - (rsvd + nfats * fat_sz32)) / spc) as u32 + 1;

        // Force FSInfo free_count and nxt_free to unknown (0xFFFF_FFFF) before fixup
        let fsinfo_offset = fsinfo_sec * bps;
        let mut fsinfo_before = [0u8; 512];
        file.seek(SeekFrom::Start(fsinfo_offset)).unwrap();
        file.read_exact(&mut fsinfo_before).unwrap();
        fsinfo_before[488..496].fill(0xFF);
        file.seek(SeekFrom::Start(fsinfo_offset)).unwrap();
        file.write_all(&fsinfo_before).unwrap();

        fixup_fat32_after_unmount(&mut file, 0).unwrap();

        // Verify FSInfo matches exact FAT0 scan
        let mut fat0 = vec![0u8; (fat_sz32 * bps) as usize];
        file.seek(SeekFrom::Start(fat0_offset)).unwrap();
        file.read_exact(&mut fat0).unwrap();
        let mut expected_free: u32 = 0;
        let mut expected_nxt: Option<u32> = None;
        for c in 2..=max_cluster {
            let off = (c as usize) * 4;
            let val = u32::from_le_bytes(fat0[off..off + 4].try_into().unwrap()) & 0x0FFF_FFFF;
            if val == 0 {
                expected_free += 1;
                if expected_nxt.is_none() {
                    expected_nxt = Some(c);
                }
            }
        }

        let mut fsinfo_after = [0u8; 512];
        file.seek(SeekFrom::Start(fsinfo_offset)).unwrap();
        file.read_exact(&mut fsinfo_after).unwrap();
        let got_free = u32::from_le_bytes(fsinfo_after[488..492].try_into().unwrap());
        let got_nxt = u32::from_le_bytes(fsinfo_after[492..496].try_into().unwrap());
        assert_eq!(got_free, expected_free);
        assert_eq!(got_nxt, expected_nxt.unwrap());
        assert_ne!(got_free, 0xFFFF_FFFF);
        assert_ne!(got_nxt, 0xFFFF_FFFF);

        // Locate EFI cluster from root directory
        let read_cluster = |f: &mut File, clus: u32| -> Vec<u8> {
            let mut buf = vec![0u8; cluster_bytes];
            let off = data_offset + ((clus - 2) as u64) * (cluster_bytes as u64);
            f.seek(SeekFrom::Start(off)).unwrap();
            f.read_exact(&mut buf).unwrap();
            buf
        };
        let entry_cluster = |slot: &[u8]| -> u32 {
            let hi = u16::from_le_bytes([slot[20], slot[21]]) as u32;
            let lo = u16::from_le_bytes([slot[26], slot[27]]) as u32;
            (hi << 16) | lo
        };

        let root_buf = read_cluster(&mut file, root_clus);
        let efi_slot = root_buf
            .chunks_exact(32)
            .find(|s| &s[0..11] == b"EFI        ")
            .expect("EFI entry in root");
        let efi_clus = entry_cluster(efi_slot);
        assert!(efi_clus >= 2);

        // EFI (direct child of root): slot 0 == ".", slot 1 == ".." with cluster == 0
        let efi_buf = read_cluster(&mut file, efi_clus);
        assert_eq!(&efi_buf[0..11], b".          ");
        assert_eq!(entry_cluster(&efi_buf[0..32]), efi_clus);
        assert_eq!(&efi_buf[32..43], b"..         ");
        assert_eq!(
            entry_cluster(&efi_buf[32..64]),
            0,
            "direct child of root must have '..' cluster == 0"
        );

        // EFI/BOOT (nested subdir): slot 0 == ".", slot 1 == ".." with cluster == efi_clus
        let boot_slot = efi_buf
            .chunks_exact(32)
            .find(|s| &s[0..11] == b"BOOT       ")
            .expect("BOOT entry in EFI");
        let boot_clus = entry_cluster(boot_slot);
        let boot_buf = read_cluster(&mut file, boot_clus);
        assert_eq!(&boot_buf[0..11], b".          ");
        assert_eq!(&boot_buf[32..43], b"..         ");
        assert_eq!(entry_cluster(&boot_buf[32..64]), efi_clus);

        let _ = fs::remove_dir_all(&tmp_base);
    }

    #[test]
    fn concurrent_load_or_create_identity_is_thread_safe() {
        let tmp_base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-concurrent-identity")
            .join(format!("{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_base);
        fs::create_dir_all(&tmp_base).unwrap();

        let threads = 16usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);

        for _ in 0..threads {
            let dir = tmp_base.clone();
            let b = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                load_or_create_identity(&dir, Some("iMacPro1,1"), None)
            }));
        }

        for h in handles {
            let id = h
                .join()
                .expect("thread must not panic")
                .expect("concurrent load_or_create_identity must not fail");
            validate_identity(&id).unwrap();
            assert_eq!(id.model, "iMacPro1,1");
        }

        // Resulting identity.json on disk is valid and no leftover temp files remain
        let persisted: Identity =
            serde_json::from_slice(&fs::read(tmp_base.join("identity.json")).unwrap()).unwrap();
        validate_identity(&persisted).unwrap();
        if tmp_base.join(".tmp").exists() {
            let leftovers: Vec<_> = fs::read_dir(tmp_base.join(".tmp"))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                leftovers.is_empty(),
                "expected no leftover temp files, found: {leftovers:?}"
            );
        }

        let _ = fs::remove_dir_all(&tmp_base);
    }
}
