use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{DmgError, Result};

pub const BOOT_IMG_SIZE: u64 = 256 * 1024 * 1024; // 268,435,456 bytes
pub const SECTOR_SIZE: u64 = 512;
pub const FIRST_LBA: u64 = 34;
pub const START_SECTOR: u64 = 2048;
pub const PARTITION_OFFSET: u64 = START_SECTOR * SECTOR_SIZE; // 1,048,576
pub const LAST_LBA: u64 = (BOOT_IMG_SIZE - (FIRST_LBA * SECTOR_SIZE)) / SECTOR_SIZE; // 524,254
pub const SECTOR_COUNT: u64 = LAST_LBA - (START_SECTOR - 1); // 522,207
pub const CLUSTER_SIZE: u64 = 4;

pub const DEFAULT_MODEL: &str = "iMacPro1,1";
pub const APPLE_NVRAM_GUID: &str = "7C436110-AB2A-4BBB-A880-FE41995C9F82";
pub const BASE_BOOT_ARGS: &str =
    "amfi_get_out_of_my_way=1 keepsyms=1 -lilubeta -wegbeta vmhState=enabled";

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
    let out = Command::new(bin)
        .args(["--num", "1", "--model", model])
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
    let tmp_dir = cache_dir.join(".tmp");
    fs::create_dir_all(&tmp_dir)?;
    let tmp_file = tmp_dir.join(format!("identity-{}.json.tmp", std::process::id()));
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
        boot.insert(
            "Timeout".into(),
            plist::Value::Integer(if debug { 1 } else { 0 }.into()),
        );

        let dbg = as_dict_mut(dict_get_mut(misc, "Debug")?, "Misc.Debug")?;
        dbg.insert("AppleDebug".into(), plist::Value::Boolean(debug));
        dbg.insert("ApplePanic".into(), plist::Value::Boolean(debug));
        dbg.insert("DisableWatchDog".into(), plist::Value::Boolean(debug));
        dbg.insert(
            "Target".into(),
            plist::Value::Integer(if debug { 67 } else { 0 }.into()),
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

/// Builds (or reuses cached) 256 MiB GPT + FAT32 OpenCore `boot.img` purely in userspace
/// using `sfdisk`, `mformat`, and `mcopy` (with private `MTOOLSRC`, zero loop devices).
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

    let tmp_root = opts.cache_dir.join(".tmp");
    fs::create_dir_all(&tmp_root)?;
    let nonce: u64 = rand::random();
    let work_dir = tmp_root.join(format!("boot-{}-{nonce:016x}", std::process::id()));
    fs::create_dir_all(&work_dir)?;
    let _guard = TempDirGuard(work_dir.clone());

    let work_efi = work_dir.join("EFI");
    copy_dir_recursive(&efi_src, &work_efi)?;

    let rendered_plist = render_config_plist(&tmpl_bytes, &identity, opts.debug)?;
    fs::write(work_efi.join("OC/config.plist"), &rendered_plist)?;
    check_opencore_tree(&work_efi)?;

    let work_img = work_dir.join("boot.img");
    {
        let f = File::create(&work_img)?;
        f.set_len(BOOT_IMG_SIZE)?;
        f.sync_all()?;
    }

    let sfdisk_script = format!(
        "label: gpt\n\
label-id: 1ACB1E00-3B8F-4B2A-86A4-D99ED21DCAEB\n\
device: OpenCore.img\n\
unit: sectors\n\
first-lba: {FIRST_LBA}\n\
last-lba: {LAST_LBA}\n\
sector-size: {SECTOR_SIZE}\n\n\
OpenCore.img1 : start={START_SECTOR}, size={SECTOR_COUNT}, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, uuid=05157F6E-0AE8-4D1A-BEA5-AC172453D02C, name=\"primary\"\n"
    );

    let mut sfdisk = Command::new("sfdisk")
        .arg("-q")
        .arg(&work_img)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| DmgError::BootImg(format!("failed spawning sfdisk: {e}")))?;

    if let Some(mut stdin) = sfdisk.stdin.take() {
        stdin.write_all(sfdisk_script.as_bytes())?;
    }
    let sfdisk_out = sfdisk.wait_with_output()?;
    if !sfdisk_out.status.success() {
        return Err(DmgError::BootImg(format!(
            "sfdisk failed ({}): {}",
            sfdisk_out.status,
            String::from_utf8_lossy(&sfdisk_out.stderr)
        )));
    }

    let mtools_conf = work_dir.join("mtools.conf");
    fs::write(
        &mtools_conf,
        format!(
            "drive c: file=\"{}\" partition=0 offset={PARTITION_OFFSET}\n",
            work_img.display()
        ),
    )?;

    let mformat_out = Command::new("mformat")
        .env("MTOOLSRC", &mtools_conf)
        .args([
            "-F",
            "-M",
            &SECTOR_SIZE.to_string(),
            "-c",
            &CLUSTER_SIZE.to_string(),
            "-T",
            &SECTOR_COUNT.to_string(),
            "-v",
            "EFI",
            "C:",
        ])
        .output()
        .map_err(|e| DmgError::BootImg(format!("failed running mformat: {e}")))?;

    if !mformat_out.status.success() {
        return Err(DmgError::BootImg(format!(
            "mformat failed ({}): {}",
            mformat_out.status,
            String::from_utf8_lossy(&mformat_out.stderr)
        )));
    }

    let mcopy_out = Command::new("mcopy")
        .env("MTOOLSRC", &mtools_conf)
        .arg("-bspmQ")
        .arg(&work_efi)
        .arg("C:")
        .output()
        .map_err(|e| DmgError::BootImg(format!("failed running mcopy: {e}")))?;

    if !mcopy_out.status.success() {
        return Err(DmgError::BootImg(format!(
            "mcopy failed ({}): {}",
            mcopy_out.status,
            String::from_utf8_lossy(&mcopy_out.stderr)
        )));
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
        assert!(args.contains("vmhState=enabled"));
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
        assert_eq!(dbg.get("Target").unwrap().as_signed_integer(), Some(67));
        assert_eq!(dbg.get("DisableWatchDog").unwrap().as_boolean(), Some(true));
        let serial = misc.get("Serial").unwrap().as_dictionary().unwrap();
        assert_eq!(serial.get("Init").unwrap().as_boolean(), Some(true));
        assert_eq!(serial.get("Override").unwrap().as_boolean(), Some(true));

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

        // Verify GPT protective MBR + EFI PART header at LBA 1
        let mut f = File::open(&first.boot_img_path).unwrap();
        let mut lba1 = [0u8; 8];
        use std::io::{Read, Seek, SeekFrom};
        f.seek(SeekFrom::Start(512)).unwrap();
        f.read_exact(&mut lba1).unwrap();
        assert_eq!(&lba1, b"EFI PART");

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

        // Verify FAT32 partition inside boot.img actually holds EFI/OC/config.plist via mdir
        let mtools_conf = tmp_base.join("verify_mtools.conf");
        fs::write(
            &mtools_conf,
            format!(
                "drive c: file=\"{}\" partition=0 offset={PARTITION_OFFSET}\n",
                third.boot_img_path.display()
            ),
        )
        .unwrap();
        let mdir_out = Command::new("mdir")
            .env("MTOOLSRC", &mtools_conf)
            .args(["-/", "C:"])
            .output()
            .expect("run mdir");
        assert!(mdir_out.status.success());
        let listing = String::from_utf8_lossy(&mdir_out.stdout);
        assert!(listing.contains("BOOTX64.EFI") || listing.contains("BOOTx64.efi"));
        assert!(listing.contains("OpenCore.efi") || listing.contains("OPENCORE.EFI"));
        assert!(listing.contains("config.plist") || listing.contains("CONFIG.PLIST"));

        let _ = fs::remove_dir_all(&tmp_base);
    }
}
