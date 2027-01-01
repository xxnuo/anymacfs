use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(4);
const NVME_DATA_UNIT_BYTES: u128 = 512_000;

/// Cross-platform disk health & SMART telemetry snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskHealthInfo {
    pub device: String,
    /// `"healthy" | "warning" | "critical" | "standby" | "unsupported" | "permission_denied"`
    pub status: String,
    /// `"smartctl" | "win_nvme_ioctl" | "win_storage_ioctl" | "win_reliability_counter" | "linux_sysfs" | "none"`
    pub source: String,
    /// `"NVMe" | "SATA" | "USB" | "SAS" | "SCSI" | "Virtual" | "Image"`
    pub interface_type: Option<String>,
    /// `"SSD" | "HDD" | "Unknown"`
    pub media_type: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub firmware: Option<String>,
    pub smart_passed: Option<bool>,
    pub temperature_c: Option<i32>,
    pub power_on_hours: Option<u64>,
    pub power_cycle_count: Option<u64>,
    /// NVMe wear / percentage used (`0..=100`, saturated at 100 when exceeding rated endurance).
    pub percentage_used: Option<u8>,
    /// NVMe available spare capacity percentage (`0..=100`).
    pub available_spare: Option<u8>,
    pub data_read_bytes: Option<u64>,
    pub data_written_bytes: Option<u64>,
    pub media_errors: Option<u64>,
    pub reallocated_sectors: Option<u64>,
    pub pending_sectors: Option<u64>,
    pub critical_warning: Option<u8>,
    pub message: Option<String>,
    pub collected_at_unix: u64,
}

/// Parsed fields from the 512-byte NVMe 1.4 SMART / Health Information Log (Log ID 02h).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NvmeHealthParsed {
    pub critical_warning: u8,
    pub temperature_c: Option<i32>,
    pub available_spare: u8,
    pub available_spare_threshold: u8,
    pub percentage_used: u8,
    pub data_read_bytes: u64,
    pub data_written_bytes: u64,
    pub power_cycle_count: u64,
    pub power_on_hours: u64,
    pub media_errors: u64,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn trim_nonempty(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn read_u128_le(slice: &[u8]) -> u128 {
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&slice[..16]);
    u128::from_le_bytes(bytes)
}

fn u128_to_u64_sat(v: u128) -> u64 {
    u64::try_from(v).unwrap_or(u64::MAX)
}

/// Parses a raw 512-byte NVMe 1.4 SMART / Health Information Log page (Log ID `0x02`).
pub fn parse_nvme_health_log_page_512(raw: &[u8; 512]) -> NvmeHealthParsed {
    let critical_warning = raw[0];
    let composite_temp_kelvin = u16::from_le_bytes([raw[1], raw[2]]);
    let temperature_c = if composite_temp_kelvin > 0 {
        let c = i32::from(composite_temp_kelvin) - 273;
        (-100..=200).contains(&c).then_some(c)
    } else {
        None
    };
    let available_spare = raw[3].min(100);
    let available_spare_threshold = raw[4].min(100);
    let percentage_used = raw[5].min(100);

    let data_units_read = read_u128_le(&raw[32..48]);
    let data_units_written = read_u128_le(&raw[48..64]);
    let power_cycles = read_u128_le(&raw[112..128]);
    let power_on_hours = read_u128_le(&raw[128..144]);
    let media_errors = read_u128_le(&raw[160..176]);

    NvmeHealthParsed {
        critical_warning,
        temperature_c,
        available_spare,
        available_spare_threshold,
        percentage_used,
        data_read_bytes: u128_to_u64_sat(data_units_read.saturating_mul(NVME_DATA_UNIT_BYTES)),
        data_written_bytes: u128_to_u64_sat(
            data_units_written.saturating_mul(NVME_DATA_UNIT_BYTES),
        ),
        power_cycle_count: u128_to_u64_sat(power_cycles),
        power_on_hours: u128_to_u64_sat(power_on_hours),
        media_errors: u128_to_u64_sat(media_errors),
    }
}

/// Evaluates overall disk health severity (`"critical"`, `"warning"`, or `"healthy"`)
/// from collected SMART indicators.
pub fn evaluate_health_status(info: &DiskHealthInfo) -> &'static str {
    if info.smart_passed == Some(false)
        || info.critical_warning.is_some_and(|w| w > 0)
        || info.temperature_c.is_some_and(|t| t >= 80)
        || info.percentage_used.is_some_and(|u| u >= 100)
        || info.pending_sectors.is_some_and(|s| s >= 10)
        || info.reallocated_sectors.is_some_and(|s| s >= 100)
    {
        return "critical";
    }

    if info.media_errors.is_some_and(|e| e > 0)
        || info.reallocated_sectors.is_some_and(|s| s > 0)
        || info.pending_sectors.is_some_and(|s| s > 0)
        || info.percentage_used.is_some_and(|u| u >= 90)
        || info.temperature_c.is_some_and(|t| t >= 70)
        || info.available_spare.is_some_and(|s| s <= 10)
    {
        return "warning";
    }

    "healthy"
}

fn has_smart_metrics(info: &DiskHealthInfo) -> bool {
    info.smart_passed.is_some()
        || info.temperature_c.is_some()
        || info.power_on_hours.is_some()
        || info.power_cycle_count.is_some()
        || info.percentage_used.is_some()
        || info.available_spare.is_some()
        || info.data_read_bytes.is_some()
        || info.data_written_bytes.is_some()
        || info.media_errors.is_some()
        || info.reallocated_sectors.is_some()
        || info.pending_sectors.is_some()
        || info.critical_warning.is_some()
}

fn parse_leading_i32(raw: &str) -> Option<i32> {
    let trimmed = raw.trim();
    let mut end = 0;
    for (idx, ch) in trimmed.char_indices() {
        if idx == 0 && (ch == '-' || ch == '+') {
            end = idx + ch.len_utf8();
        } else if ch.is_ascii_digit() {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    trimmed[..end].parse::<i32>().ok()
}

fn parse_leading_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let mut end = 0;
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_ascii_digit() {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    trimmed[..end].parse::<u64>().ok()
}

fn ata_lba_bytes_multiplier(attr_name: &str) -> u64 {
    let lower = attr_name.to_ascii_lowercase();
    if lower.contains("32mib") || lower.contains("32mb") {
        32 * 1024 * 1024
    } else if lower.contains("gib") || lower.contains("gb") {
        1024 * 1024 * 1024
    } else if lower.contains("mib") || lower.contains("mb") {
        1024 * 1024
    } else {
        512
    }
}

fn map_smartctl_interface(val: &serde_json::Value) -> Option<String> {
    let protocol = val
        .get("device")
        .and_then(|d| d.get("protocol"))
        .and_then(|p| p.as_str())
        .map(|s| s.trim().to_ascii_lowercase());
    let dev_type = val
        .get("device")
        .and_then(|d| d.get("type"))
        .and_then(|p| p.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if dev_type.contains("usb") {
        return Some("USB".to_string());
    }

    match protocol.as_deref() {
        Some("nvme") => Some("NVMe".to_string()),
        Some("ata") | Some("sata") => Some("SATA".to_string()),
        Some("sas") => Some("SAS".to_string()),
        Some("usb") => Some("USB".to_string()),
        Some("scsi") => {
            if dev_type.contains("sas") {
                Some("SAS".to_string())
            } else if dev_type.contains("sat") {
                Some("SATA".to_string())
            } else {
                Some("SCSI".to_string())
            }
        }
        _ => {
            if dev_type.contains("nvme") {
                Some("NVMe".to_string())
            } else if dev_type.contains("sat") || dev_type.contains("ata") {
                Some("SATA".to_string())
            } else if dev_type.contains("scsi") {
                Some("SCSI".to_string())
            } else {
                None
            }
        }
    }
}

/// Parses `smartctl --json=c -n standby,0 -a <dev>` stdout into a `DiskHealthInfo`.
///
/// Tolerates non-zero `smartctl` bitmask exit statuses as long as stdout is valid JSON.
pub fn parse_smartctl_json(device: &str, json_text: &str) -> Option<DiskHealthInfo> {
    let root: serde_json::Value = serde_json::from_str(json_text).ok()?;
    if !root.is_object() {
        return None;
    }

    let mut info = DiskHealthInfo {
        device: device.trim().to_string(),
        status: "unsupported".to_string(),
        source: "smartctl".to_string(),
        collected_at_unix: now_unix_secs(),
        ..Default::default()
    };

    // Collect smartctl messages for permission / standby / unsupported diagnosis.
    let mut messages: Vec<String> = Vec::new();
    if let Some(arr) = root
        .get("smartctl")
        .and_then(|s| s.get("messages"))
        .and_then(|m| m.as_array())
    {
        for item in arr {
            if let Some(msg) = item
                .get("string")
                .and_then(|s| s.as_str())
                .and_then(trim_nonempty)
            {
                messages.push(msg);
            }
        }
    }

    let exit_status = root
        .get("smartctl")
        .and_then(|s| s.get("exit_status"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let msg_has_permission_denied = messages.iter().any(|m| {
        let low = m.to_ascii_lowercase();
        low.contains("permission denied")
            || low.contains("operation not permitted")
            || low.contains("access is denied")
            || low.contains("requires administrator")
    });

    let power_mode = root
        .get("power_mode")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_uppercase());

    let msg_has_standby = messages.iter().any(|m| {
        let low = m.to_ascii_lowercase();
        low.contains("device is in standby")
            || low.contains("device is in sleep")
            || (low.contains("standby") && low.contains("exit"))
    });

    // Identity fields
    info.interface_type = map_smartctl_interface(&root);
    info.model = root
        .get("model_name")
        .and_then(|v| v.as_str())
        .and_then(trim_nonempty)
        .or_else(|| {
            root.get("scsi_model_name")
                .and_then(|v| v.as_str())
                .and_then(trim_nonempty)
        });
    info.serial = root
        .get("serial_number")
        .and_then(|v| v.as_str())
        .and_then(trim_nonempty);
    info.firmware = root
        .get("firmware_version")
        .and_then(|v| v.as_str())
        .and_then(trim_nonempty)
        .or_else(|| {
            root.get("scsi_revision")
                .and_then(|v| v.as_str())
                .and_then(trim_nonempty)
        });

    if let Some(rot) = root.get("rotation_rate").and_then(|v| v.as_u64()) {
        info.media_type = Some(if rot == 0 {
            "SSD".to_string()
        } else {
            "HDD".to_string()
        });
    } else if info.interface_type.as_deref() == Some("NVMe") {
        info.media_type = Some("SSD".to_string());
    }

    // Overall SMART pass/fail
    if let Some(passed) = root
        .get("smart_status")
        .and_then(|s| s.get("passed"))
        .and_then(|p| p.as_bool())
    {
        info.smart_passed = Some(passed);
    }

    // Top-level normalized fields provided by smartctl across protocols
    if let Some(temp) = root
        .get("temperature")
        .and_then(|t| t.get("current"))
        .and_then(|v| v.as_i64())
    {
        if (-100..=200).contains(&temp) {
            info.temperature_c = Some(temp as i32);
        }
    }
    if let Some(hours) = root
        .get("power_on_time")
        .and_then(|p| p.get("hours"))
        .and_then(|v| v.as_u64())
    {
        info.power_on_hours = Some(hours);
    }
    if let Some(cycles) = root.get("power_cycle_count").and_then(|v| v.as_u64()) {
        info.power_cycle_count = Some(cycles);
    }

    // NVMe SMART / Health Information Log
    if let Some(nvme) = root.get("nvme_smart_health_information_log") {
        if info.interface_type.is_none() {
            info.interface_type = Some("NVMe".to_string());
        }
        if info.media_type.is_none() {
            info.media_type = Some("SSD".to_string());
        }
        if let Some(cw) = nvme.get("critical_warning").and_then(|v| v.as_u64()) {
            info.critical_warning = Some(cw.min(u8::MAX as u64) as u8);
        }
        if let Some(temp) = nvme.get("temperature").and_then(|v| v.as_i64()) {
            if (-100..=200).contains(&temp) {
                info.temperature_c = Some(temp as i32);
            }
        }
        if let Some(spare) = nvme.get("available_spare").and_then(|v| v.as_u64()) {
            info.available_spare = Some(spare.min(100) as u8);
        }
        if let Some(used) = nvme.get("percentage_used").and_then(|v| v.as_u64()) {
            info.percentage_used = Some(used.min(100) as u8);
        }
        if let Some(dur) = nvme.get("data_units_read").and_then(|v| v.as_u64()) {
            info.data_read_bytes = Some(u128_to_u64_sat(
                u128::from(dur).saturating_mul(NVME_DATA_UNIT_BYTES),
            ));
        }
        if let Some(duw) = nvme.get("data_units_written").and_then(|v| v.as_u64()) {
            info.data_written_bytes = Some(u128_to_u64_sat(
                u128::from(duw).saturating_mul(NVME_DATA_UNIT_BYTES),
            ));
        }
        if let Some(cycles) = nvme.get("power_cycles").and_then(|v| v.as_u64()) {
            info.power_cycle_count = Some(cycles);
        }
        if let Some(hours) = nvme.get("power_on_hours").and_then(|v| v.as_u64()) {
            info.power_on_hours = Some(hours);
        }
        if let Some(errs) = nvme.get("media_errors").and_then(|v| v.as_u64()) {
            info.media_errors = Some(errs);
        }
    }

    // ATA / SATA SMART attributes table
    if let Some(table) = root
        .get("ata_smart_attributes")
        .and_then(|a| a.get("table"))
        .and_then(|t| t.as_array())
    {
        for attr in table {
            let Some(id) = attr.get("id").and_then(|v| v.as_u64()) else {
                continue;
            };
            let name = attr.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let norm_val = attr.get("value").and_then(|v| v.as_u64());
            let raw_val = attr
                .get("raw")
                .and_then(|r| r.get("value"))
                .and_then(|v| v.as_u64());
            let raw_str = attr
                .get("raw")
                .and_then(|r| r.get("string"))
                .and_then(|v| v.as_str())
                .unwrap_or("");

            match id {
                5 => {
                    // Reallocated_Sector_Ct
                    if let Some(v) = raw_val {
                        info.reallocated_sectors = Some(v);
                    }
                }
                9 => {
                    // Power_On_Hours
                    if info.power_on_hours.is_none() {
                        let parsed = parse_leading_u64(raw_str)
                            .or_else(|| raw_val.map(|v| v & 0xFFFF_FFFF));
                        if let Some(h) = parsed {
                            info.power_on_hours = Some(h);
                        }
                    }
                }
                12 => {
                    // Power_Cycle_Count
                    if info.power_cycle_count.is_none() {
                        if let Some(v) = raw_val {
                            info.power_cycle_count = Some(v);
                        }
                    }
                }
                177 | 231 | 233 => {
                    // Wear_Leveling_Count / SSD_Life_Left / Media_Wearout_Indicator
                    if info.percentage_used.is_none() {
                        let lower_name = name.to_ascii_lowercase();
                        if lower_name.contains("used") {
                            if let Some(v) = raw_val.or(norm_val) {
                                info.percentage_used = Some(v.min(100) as u8);
                            }
                        } else if let Some(val) = norm_val {
                            if val <= 100 {
                                info.percentage_used = Some(100u8.saturating_sub(val as u8));
                            }
                        }
                    }
                }
                190 | 194 => {
                    // Airflow_Temperature_Cel / Temperature_Celsius
                    if info.temperature_c.is_none() {
                        let candidate = parse_leading_i32(raw_str)
                            .or_else(|| raw_val.map(|v| (v & 0xFF) as i32));
                        if let Some(t) = candidate {
                            if (-40..=150).contains(&t) {
                                info.temperature_c = Some(t);
                            }
                        }
                    }
                }
                197 => {
                    // Current_Pending_Sector
                    if let Some(v) = raw_val {
                        info.pending_sectors = Some(v);
                    }
                }
                198 => {
                    // Offline_Uncorrectable
                    if let Some(v) = raw_val {
                        info.media_errors = Some(info.media_errors.unwrap_or(0).max(v));
                    }
                }
                241 => {
                    // Total_LBAs_Written
                    if info.data_written_bytes.is_none() {
                        if let Some(v) = raw_val {
                            let mult = ata_lba_bytes_multiplier(name);
                            info.data_written_bytes = Some(v.saturating_mul(mult));
                        }
                    }
                }
                242 => {
                    // Total_LBAs_Read
                    if info.data_read_bytes.is_none() {
                        if let Some(v) = raw_val {
                            let mult = ata_lba_bytes_multiplier(name);
                            info.data_read_bytes = Some(v.saturating_mul(mult));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // SCSI / SAS grown defect list fallback
    if info.media_errors.is_none() {
        if let Some(defects) = root.get("scsi_grown_defect_list").and_then(|v| v.as_u64()) {
            info.media_errors = Some(defects);
        }
    }

    // Final status classification
    let is_standby = matches!(power_mode.as_deref(), Some("STANDBY" | "SLEEP"))
        || (msg_has_standby && !has_smart_metrics(&info))
        || ((exit_status & 0x02) != 0 && msg_has_standby);

    if is_standby {
        info.status = "standby".to_string();
        info.message = Some("磁盘当前处于休眠/待机状态，已跳过唤醒以保护磁盘".to_string());
    } else if msg_has_permission_denied && !has_smart_metrics(&info) {
        info.status = "permission_denied".to_string();
        info.message = Some("读取 SMART 健康信息需要特权后台服务或管理员权限".to_string());
    } else if has_smart_metrics(&info) {
        info.status = evaluate_health_status(&info).to_string();
    } else {
        info.status = "unsupported".to_string();
        info.message = messages
            .into_iter()
            .next()
            .or_else(|| Some("当前设备不支持 SMART 健康信息查询".to_string()));
    }

    Some(info)
}

/// Parses PowerShell `Get-StorageReliabilityCounter | ConvertTo-Json -Compress` output.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn parse_win_reliability_counter_json(
    device: &str,
    json_text: &str,
) -> Option<DiskHealthInfo> {
    let parsed: serde_json::Value = serde_json::from_str(json_text.trim()).ok()?;
    let obj = if parsed.is_array() {
        parsed.as_array()?.first()?
    } else {
        &parsed
    };
    if !obj.is_object() {
        return None;
    }

    let mut info = DiskHealthInfo {
        device: device.trim().to_string(),
        status: "unsupported".to_string(),
        source: "win_reliability_counter".to_string(),
        collected_at_unix: now_unix_secs(),
        ..Default::default()
    };

    if let Some(t) = obj.get("Temperature").and_then(|v| v.as_i64()) {
        if t != 0 && (-40..=150).contains(&t) {
            info.temperature_c = Some(t as i32);
        }
    }
    if let Some(w) = obj.get("Wear").and_then(|v| v.as_u64()) {
        info.percentage_used = Some(w.min(100) as u8);
    }
    if let Some(h) = obj.get("PowerOnHours").and_then(|v| v.as_u64()) {
        info.power_on_hours = Some(h);
    }
    let read_uncorr = obj.get("ReadErrorsUncorrected").and_then(|v| v.as_u64());
    let write_uncorr = obj.get("WriteErrorsUncorrected").and_then(|v| v.as_u64());
    let read_total = obj.get("ReadErrorsTotal").and_then(|v| v.as_u64());
    let write_total = obj.get("WriteErrorsTotal").and_then(|v| v.as_u64());
    if read_uncorr.is_some() || write_uncorr.is_some() {
        info.media_errors = Some(read_uncorr.unwrap_or(0).saturating_add(write_uncorr.unwrap_or(0)));
    } else if read_total.is_some() || write_total.is_some() {
        info.media_errors = Some(read_total.unwrap_or(0).saturating_add(write_total.unwrap_or(0)));
    }

    if !has_smart_metrics(&info) {
        return None;
    }

    info.status = evaluate_health_status(&info).to_string();
    Some(info)
}

const IMAGE_EXTENSIONS: &[&str] = &[
    ".img", ".dmg", ".raw", ".qcow2", ".vmdk", ".vhdx", ".vhd", ".iso", ".cdr", ".vdi",
];

fn is_image_device_path(device: &str) -> bool {
    let trimmed = device.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if IMAGE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
        return true;
    }
    if lower.starts_with("/dev/loop") {
        return true;
    }
    // On Unix, `metadata.file_type().is_file()` is false for block devices and true for regular image files.
    if let Ok(meta) = std::fs::metadata(trimmed) {
        if meta.file_type().is_file() {
            return true;
        }
    }
    false
}

fn is_virtual_linux_dev_name(base_dev: &str) -> bool {
    let lower = base_dev.to_ascii_lowercase();
    lower.starts_with("vd")
        || lower.starts_with("xvd")
        || lower.starts_with("zram")
        || lower.starts_with("ram")
}

/// Normalizes a Linux device path or name (e.g. `/dev/nvme0n1p2`, `/dev/sda2`) to the whole-disk
/// block device name (`nvme0n1`, `sda`).
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn normalize_linux_whole_disk_name(device: &str) -> String {
    let trimmed = device.trim();
    let base = trimmed
        .strip_prefix("/dev/")
        .unwrap_or(trimmed)
        .trim_matches('/');

    // If sysfs already has /sys/block/<base>, it is already a whole disk.
    if !base.is_empty() && Path::new("/sys/block").join(base).exists() {
        return base.to_string();
    }

    // Check /sys/class/block/<base>/.. for parent whole disk (handles partitions accurately).
    if !base.is_empty() {
        let class_entry = Path::new("/sys/class/block").join(base);
        if let Ok(canon) = std::fs::canonicalize(&class_entry) {
            if let Some(parent) = canon.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str())
            {
                if Path::new("/sys/block").join(parent).exists() {
                    return parent.to_string();
                }
            }
        }
    }

    // Fallback string normalization for offline/unit-test paths.
    // nvme0n1p2 -> nvme0n1, mmcblk0p1 -> mmcblk0, loop0p1 -> loop0
    if let Some((prefix, suffix)) = base.rsplit_once('p') {
        if !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && (prefix.starts_with("nvme")
                || prefix.starts_with("mmcblk")
                || prefix.starts_with("loop"))
            && prefix.as_bytes().last().is_some_and(u8::is_ascii_digit)
        {
            return prefix.to_string();
        }
    }

    // sda2 -> sda, vda1 -> vda, xvda1 -> xvda, hda1 -> hda
    if base.starts_with("sd")
        || base.starts_with("vd")
        || base.starts_with("xvd")
        || base.starts_with("hd")
    {
        let stripped = base.trim_end_matches(|c: char| c.is_ascii_digit());
        if !stripped.is_empty() {
            return stripped.to_string();
        }
    }

    base.to_string()
}

/// Extracts the physical drive number from `\\.\PhysicalDriveN`, `\\?\PhysicalDriveN`, or `PhysicalDriveN`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn parse_windows_physical_drive_number(device: &str) -> Option<u32> {
    let trimmed = device.trim();
    let rest = trimmed
        .strip_prefix(r"\\.\")
        .or_else(|| trimmed.strip_prefix(r"\\?\"))
        .unwrap_or(trimmed);
    let lower = rest.to_ascii_lowercase();
    let digits = lower.strip_prefix("physicaldrive")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok()
}

#[allow(dead_code)]
struct CommandCapture {
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
    timed_out: bool,
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<CommandCapture> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait()? {
            Some(status) => break status.code(),
            None => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(CommandCapture {
        stdout,
        stderr,
        exit_code,
        timed_out,
    })
}

/// Fills missing metadata/metric fields in `dst` from `fallback`.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
fn merge_fallback_fields(dst: &mut DiskHealthInfo, fallback: &DiskHealthInfo) {
    if dst.interface_type.is_none() {
        dst.interface_type = fallback.interface_type.clone();
    }
    if dst.media_type.is_none() {
        dst.media_type = fallback.media_type.clone();
    }
    if dst.model.is_none() {
        dst.model = fallback.model.clone();
    }
    if dst.serial.is_none() {
        dst.serial = fallback.serial.clone();
    }
    if dst.firmware.is_none() {
        dst.firmware = fallback.firmware.clone();
    }
    if dst.temperature_c.is_none() {
        dst.temperature_c = fallback.temperature_c;
    }
    if dst.power_on_hours.is_none() {
        dst.power_on_hours = fallback.power_on_hours;
    }
    if dst.power_cycle_count.is_none() {
        dst.power_cycle_count = fallback.power_cycle_count;
    }
    if dst.percentage_used.is_none() {
        dst.percentage_used = fallback.percentage_used;
    }
    if dst.available_spare.is_none() {
        dst.available_spare = fallback.available_spare;
    }
    if dst.data_read_bytes.is_none() {
        dst.data_read_bytes = fallback.data_read_bytes;
    }
    if dst.data_written_bytes.is_none() {
        dst.data_written_bytes = fallback.data_written_bytes;
    }
    if dst.media_errors.is_none() {
        dst.media_errors = fallback.media_errors;
    }
    if dst.reallocated_sectors.is_none() {
        dst.reallocated_sectors = fallback.reallocated_sectors;
    }
    if dst.pending_sectors.is_none() {
        dst.pending_sectors = fallback.pending_sectors;
    }
    if dst.critical_warning.is_none() {
        dst.critical_warning = fallback.critical_warning;
    }
}

/// Queries cross-platform disk health / SMART telemetry synchronously.
///
/// Designed to be called from `tokio::task::spawn_blocking` inside the web API.
pub fn query_disk_health(device: &str) -> DiskHealthInfo {
    let trimmed = device.trim();
    if trimmed.is_empty() {
        return DiskHealthInfo {
            device: String::new(),
            status: "unsupported".to_string(),
            source: "none".to_string(),
            message: Some("设备路径不能为空".to_string()),
            collected_at_unix: now_unix_secs(),
            ..Default::default()
        };
    }

    if is_image_device_path(trimmed) {
        return DiskHealthInfo {
            device: trimmed.to_string(),
            status: "unsupported".to_string(),
            source: "none".to_string(),
            interface_type: Some("Image".to_string()),
            message: Some("磁盘镜像不支持 SMART 健康检测".to_string()),
            collected_at_unix: now_unix_secs(),
            ..Default::default()
        };
    }

    // Cross-platform virtual disk name check for Linux-style paths
    if trimmed.starts_with("/dev/") {
        let base_dev = normalize_linux_whole_disk_name(trimmed);
        if base_dev.starts_with("loop") {
            return DiskHealthInfo {
                device: trimmed.to_string(),
                status: "unsupported".to_string(),
                source: "none".to_string(),
                interface_type: Some("Image".to_string()),
                message: Some("磁盘镜像不支持 SMART 健康检测".to_string()),
                collected_at_unix: now_unix_secs(),
                ..Default::default()
            };
        }
        if is_virtual_linux_dev_name(&base_dev) {
            return DiskHealthInfo {
                device: trimmed.to_string(),
                status: "unsupported".to_string(),
                source: "none".to_string(),
                interface_type: Some("Virtual".to_string()),
                message: Some("虚拟磁盘不支持 SMART 健康检测".to_string()),
                collected_at_unix: now_unix_secs(),
                ..Default::default()
            };
        }
    }

    #[cfg(target_os = "linux")]
    {
        linux_health::query_linux_disk_health(trimmed)
    }
    #[cfg(target_os = "windows")]
    {
        windows_health::query_windows_disk_health(trimmed)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        DiskHealthInfo {
            device: trimmed.to_string(),
            status: "unsupported".to_string(),
            source: "none".to_string(),
            message: Some("当前操作系统暂不支持 SMART 健康检测".to_string()),
            collected_at_unix: now_unix_secs(),
            ..Default::default()
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_health {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn read_sysfs_string(path: &Path) -> Option<String> {
        fs::read_to_string(path).ok().and_then(|s| trim_nonempty(&s))
    }

    fn read_hwmon_temp_in_dir(dir: &Path) -> Option<i32> {
        for candidate in ["temp1_input", "temp2_input"] {
            if let Some(raw) = read_sysfs_string(&dir.join(candidate)) {
                if let Ok(milli_c) = raw.parse::<i64>() {
                    let c = (milli_c / 1000) as i32;
                    if (-40..=150).contains(&c) {
                        return Some(c);
                    }
                }
            }
        }
        None
    }

    fn read_hwmon_temp_under(root: &Path) -> Option<i32> {
        let entries = fs::read_dir(root).ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with("hwmon") {
                if let Some(t) = read_hwmon_temp_in_dir(&entry.path()) {
                    return Some(t);
                }
            }
        }
        None
    }

    fn read_sysfs_temperature(sys_block: &Path) -> Option<i32> {
        let device_dir = sys_block.join("device");
        // Modern Linux NVMe exposes `/sys/block/nvme0n1/device/hwmonN/temp1_input` directly;
        // older kernels / SCSI drivers expose `.../hwmon/hwmonN/temp1_input`.
        for root in [
            device_dir.clone(),
            device_dir.join("hwmon"),
            device_dir.join("device"),
            device_dir.join("device").join("hwmon"),
            sys_block.join("hwmon"),
        ] {
            if let Some(t) = read_hwmon_temp_under(&root) {
                return Some(t);
            }
        }
        None
    }

    fn detect_sysfs_interface(base_dev: &str, sys_block: &Path) -> Option<String> {
        if base_dev.starts_with("nvme") {
            return Some("NVMe".to_string());
        }
        if is_virtual_linux_dev_name(base_dev) {
            return Some("Virtual".to_string());
        }
        let target = fs::canonicalize(sys_block.join("device"))
            .or_else(|_| fs::canonicalize(sys_block))
            .ok();
        if let Some(canon) = target {
            let path_str = canon.to_string_lossy().to_ascii_lowercase();
            if path_str.contains("/usb") {
                return Some("USB".to_string());
            }
            if path_str.contains("/nvme") {
                return Some("NVMe".to_string());
            }
            if path_str.contains("/ata") {
                return Some("SATA".to_string());
            }
            if path_str.contains("/sas") {
                return Some("SAS".to_string());
            }
            if path_str.contains("/virtio") {
                return Some("Virtual".to_string());
            }
        }
        Some("SCSI".to_string())
    }

    fn collect_sysfs_info(device: &str, base_dev: &str) -> Option<DiskHealthInfo> {
        let sys_block = PathBuf::from("/sys/block").join(base_dev);
        if !sys_block.exists() {
            return None;
        }
        let device_dir = sys_block.join("device");
        let interface_type = detect_sysfs_interface(base_dev, &sys_block);
        let media_type = match read_sysfs_string(&sys_block.join("queue/rotational")).as_deref() {
            Some("0") => Some("SSD".to_string()),
            Some("1") => Some("HDD".to_string()),
            _ if interface_type.as_deref() == Some("NVMe") => Some("SSD".to_string()),
            _ => None,
        };

        let vendor = read_sysfs_string(&device_dir.join("vendor"));
        let model_raw = read_sysfs_string(&device_dir.join("model"));
        let model = match (vendor.as_deref(), model_raw.as_deref()) {
            (Some(v), Some(m)) if !m.to_ascii_lowercase().starts_with(&v.to_ascii_lowercase()) => {
                Some(format!("{v} {m}"))
            }
            (_, Some(m)) => Some(m.to_string()),
            (Some(v), None) => Some(v.to_string()),
            (None, None) => None,
        };
        let serial = read_sysfs_string(&device_dir.join("serial"));
        let firmware = read_sysfs_string(&device_dir.join("firmware_rev"))
            .or_else(|| read_sysfs_string(&device_dir.join("rev")));
        let temperature_c = read_sysfs_temperature(&sys_block);

        Some(DiskHealthInfo {
            device: device.to_string(),
            status: "unsupported".to_string(),
            source: "linux_sysfs".to_string(),
            interface_type,
            media_type,
            model,
            serial,
            firmware,
            temperature_c,
            collected_at_unix: now_unix_secs(),
            ..Default::default()
        })
    }

    fn find_smartctl_binary() -> Option<String> {
        for candidate in [
            "/usr/sbin/smartctl",
            "/usr/bin/smartctl",
            "/sbin/smartctl",
            "smartctl",
        ] {
            if candidate.starts_with('/') {
                if Path::new(candidate).is_file() {
                    return Some(candidate.to_string());
                }
            } else if Command::new(candidate)
                .arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok()
            {
                return Some(candidate.to_string());
            }
        }
        None
    }

    pub(super) fn query_linux_disk_health(device: &str) -> DiskHealthInfo {
        let resolved_path = fs::canonicalize(device)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| device.to_string());
        let base_dev = normalize_linux_whole_disk_name(&resolved_path);

        if base_dev.starts_with("loop") {
            return DiskHealthInfo {
                device: device.to_string(),
                status: "unsupported".to_string(),
                source: "none".to_string(),
                interface_type: Some("Image".to_string()),
                message: Some("磁盘镜像不支持 SMART 健康检测".to_string()),
                collected_at_unix: now_unix_secs(),
                ..Default::default()
            };
        }

        if is_virtual_linux_dev_name(&base_dev) {
            return DiskHealthInfo {
                device: device.to_string(),
                status: "unsupported".to_string(),
                source: "none".to_string(),
                interface_type: Some("Virtual".to_string()),
                message: Some("虚拟磁盘不支持 SMART 健康检测".to_string()),
                collected_at_unix: now_unix_secs(),
                ..Default::default()
            };
        }

        let sysfs_info = collect_sysfs_info(device, &base_dev);
        if sysfs_info
            .as_ref()
            .is_some_and(|s| s.interface_type.as_deref() == Some("Virtual"))
        {
            return DiskHealthInfo {
                device: device.to_string(),
                status: "unsupported".to_string(),
                source: "linux_sysfs".to_string(),
                interface_type: Some("Virtual".to_string()),
                model: sysfs_info.as_ref().and_then(|s| s.model.clone()),
                message: Some("虚拟磁盘不支持 SMART 健康检测".to_string()),
                collected_at_unix: now_unix_secs(),
                ..Default::default()
            };
        }

        let whole_dev_path = if base_dev.is_empty() {
            device.to_string()
        } else {
            format!("/dev/{base_dev}")
        };

        if let Some(smartctl_bin) = find_smartctl_binary() {
            if let Ok(capture) = run_command_with_timeout(
                &smartctl_bin,
                &["--json=c", "-n", "standby,0", "-a", &whole_dev_path],
                SUBPROCESS_TIMEOUT,
            ) {
                if !capture.timed_out {
                    if let Some(mut parsed) = parse_smartctl_json(device, &capture.stdout) {
                        if let Some(ref sysfs) = sysfs_info {
                            merge_fallback_fields(&mut parsed, sysfs);
                        }
                        if parsed.status == "permission_denied"
                            && sysfs_info
                                .as_ref()
                                .is_some_and(|s| s.temperature_c.is_some())
                        {
                            // Keep permission_denied so UI informs user that full SMART needs
                            // background service privileges, while exposing hwmon temp & metadata.
                            parsed.source = "linux_sysfs".to_string();
                        }
                        return parsed;
                    }
                } else if let Some(mut sysfs) = sysfs_info {
                    sysfs.status = if sysfs.temperature_c.is_some() {
                        evaluate_health_status(&sysfs).to_string()
                    } else {
                        "unsupported".to_string()
                    };
                    sysfs.message =
                        Some("smartctl 查询超时，已回退展示系统基础信息".to_string());
                    return sysfs;
                }
            }
        }

        if let Some(mut sysfs) = sysfs_info {
            let is_priv = unsafe { libc::geteuid() == 0 };
            if sysfs.temperature_c.is_some() {
                sysfs.status = evaluate_health_status(&sysfs).to_string();
                sysfs.message = Some(if find_smartctl_binary().is_none() {
                    "未安装 smartctl（smartmontools），仅展示系统传感器基础信息".to_string()
                } else if !is_priv {
                    "读取完整 SMART 健康信息需要特权后台服务或管理员权限".to_string()
                } else {
                    "仅获取到系统传感器基础信息".to_string()
                });
            } else if !is_priv && find_smartctl_binary().is_some() {
                sysfs.status = "permission_denied".to_string();
                sysfs.message =
                    Some("读取 SMART 健康信息需要特权后台服务或管理员权限".to_string());
            } else {
                sysfs.status = "unsupported".to_string();
                sysfs.message = Some(if find_smartctl_binary().is_none() {
                    "未安装 smartctl（smartmontools），无法读取完整 SMART 数据".to_string()
                } else {
                    "当前设备不支持 SMART 健康信息查询".to_string()
                });
            }
            return sysfs;
        }

        DiskHealthInfo {
            device: device.to_string(),
            status: "unsupported".to_string(),
            source: "none".to_string(),
            message: Some("未找到对应的物理块设备或无法读取 SMART 信息".to_string()),
            collected_at_unix: now_unix_secs(),
            ..Default::default()
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_health {
    use super::*;
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BusType1394, BusTypeAta, BusTypeAtapi, BusTypeFileBackedVirtual, BusTypeMmc, BusTypeNvme,
        BusTypeSas, BusTypeSata, BusTypeScsi, BusTypeSd, BusTypeSpaces, BusTypeUsb, BusTypeVirtual,
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        STORAGE_BUS_TYPE,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, NVMeDataTypeLogPage,
        PropertyStandardQuery, ProtocolTypeNvme, STORAGE_DEVICE_DESCRIPTOR,
        STORAGE_PROPERTY_ID, STORAGE_PROPERTY_QUERY, STORAGE_PROTOCOL_DATA_DESCRIPTOR,
        STORAGE_PROTOCOL_SPECIFIC_DATA, STORAGE_TEMPERATURE_DATA_DESCRIPTOR,
        StorageAdapterProtocolSpecificProperty, StorageDeviceProperty,
        StorageDeviceProtocolSpecificProperty, StorageDeviceSeekPenaltyProperty,
        StorageDeviceTemperatureProperty,
    };

    const NVME_LOG_PAGE_HEALTH_INFO: u32 = 2;
    const NVME_NAMESPACE_ALL: u32 = 0xFFFF_FFFF;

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

    fn extract_cstr_at(buf: &[u8], offset: u32) -> Option<String> {
        let off = offset as usize;
        if off == 0 || off >= buf.len() {
            return None;
        }
        let tail = &buf[off..];
        let nul_pos = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        trim_nonempty(&String::from_utf8_lossy(&tail[..nul_pos]))
    }

    #[allow(non_upper_case_globals)]
    fn map_win_bus_type(bus: STORAGE_BUS_TYPE) -> Option<&'static str> {
        match bus {
            BusTypeNvme => Some("NVMe"),
            BusTypeSata | BusTypeAta | BusTypeAtapi => Some("SATA"),
            BusTypeUsb | BusType1394 | BusTypeSd | BusTypeMmc => Some("USB"),
            BusTypeSas => Some("SAS"),
            BusTypeScsi => Some("SCSI"),
            BusTypeVirtual | BusTypeFileBackedVirtual | BusTypeSpaces => Some("Virtual"),
            _ => None,
        }
    }

    fn query_device_property(handle: HANDLE, info: &mut DiskHealthInfo) -> bool {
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
            return false;
        }
        let desc =
            unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>()) };
        let valid_slice = &buf[..valid_len];
        let vendor = extract_cstr_at(valid_slice, desc.VendorIdOffset);
        let product = extract_cstr_at(valid_slice, desc.ProductIdOffset);
        info.model = match (vendor.as_deref(), product.as_deref()) {
            (Some(v), Some(m)) if !m.to_ascii_lowercase().starts_with(&v.to_ascii_lowercase()) => {
                Some(format!("{v} {m}"))
            }
            (_, Some(m)) => Some(m.to_string()),
            (Some(v), None) => Some(v.to_string()),
            (None, None) => None,
        };
        info.firmware = extract_cstr_at(valid_slice, desc.ProductRevisionOffset);
        info.serial = extract_cstr_at(valid_slice, desc.SerialNumberOffset);
        info.interface_type = map_win_bus_type(desc.BusType).map(str::to_string);
        if info.interface_type.as_deref() == Some("NVMe") {
            info.media_type = Some("SSD".to_string());
        }
        true
    }

    fn query_seek_penalty(handle: HANDLE, info: &mut DiskHealthInfo) {
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceSeekPenaltyProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut desc: DEVICE_SEEK_PENALTY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&query as *const STORAGE_PROPERTY_QUERY).cast(),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                (&mut desc as *mut DEVICE_SEEK_PENALTY_DESCRIPTOR).cast(),
                std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 && (returned as usize) >= std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() {
            info.media_type = Some(if desc.IncursSeekPenalty == 0 {
                "SSD".to_string()
            } else {
                "HDD".to_string()
            });
        }
    }

    fn query_temperature_property(handle: HANDLE, info: &mut DiskHealthInfo) {
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceTemperatureProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut buf = vec![0u8; 512];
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
        if ok == 0 || valid_len < std::mem::size_of::<STORAGE_TEMPERATURE_DATA_DESCRIPTOR>() {
            return;
        }
        let desc = unsafe {
            std::ptr::read_unaligned(buf.as_ptr().cast::<STORAGE_TEMPERATURE_DATA_DESCRIPTOR>())
        };
        if desc.InfoCount > 0 {
            let temp = i32::from(desc.TemperatureInfo[0].Temperature);
            if temp != 0 && (-40..=150).contains(&temp) {
                info.temperature_c = Some(temp);
            }
        }
    }

    #[repr(C)]
    struct NvmeLogPageQueryBuffer {
        property_id: STORAGE_PROPERTY_ID,
        query_type: i32,
        protocol_data: STORAGE_PROTOCOL_SPECIFIC_DATA,
        data: [u8; 512],
    }

    fn query_nvme_health_ioctl_once(
        handle: HANDLE,
        property_id: STORAGE_PROPERTY_ID,
        sub_value: u32,
    ) -> Option<NvmeHealthParsed> {
        let proto_size = std::mem::size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>() as u32;
        let mut req = NvmeLogPageQueryBuffer {
            property_id,
            query_type: PropertyStandardQuery,
            protocol_data: STORAGE_PROTOCOL_SPECIFIC_DATA {
                ProtocolType: ProtocolTypeNvme,
                DataType: NVMeDataTypeLogPage as u32,
                ProtocolDataRequestValue: NVME_LOG_PAGE_HEALTH_INFO,
                ProtocolDataRequestSubValue: sub_value,
                ProtocolDataOffset: proto_size,
                ProtocolDataLength: 512,
                FixedProtocolReturnData: 0,
                ProtocolDataRequestSubValue2: 0,
                ProtocolDataRequestSubValue3: 0,
                ProtocolDataRequestSubValue4: 0,
            },
            data: [0u8; 512],
        };

        let mut out_buf = vec![0u8; std::mem::size_of::<STORAGE_PROTOCOL_DATA_DESCRIPTOR>() + 512];
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&mut req as *mut NvmeLogPageQueryBuffer).cast(),
                std::mem::size_of::<NvmeLogPageQueryBuffer>() as u32,
                out_buf.as_mut_ptr().cast(),
                out_buf.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        let valid_len = (returned as usize).min(out_buf.len());
        if ok == 0 || valid_len < std::mem::size_of::<STORAGE_PROTOCOL_DATA_DESCRIPTOR>() {
            return None;
        }
        let desc = unsafe {
            std::ptr::read_unaligned(out_buf.as_ptr().cast::<STORAGE_PROTOCOL_DATA_DESCRIPTOR>())
        };
        let proto_offset_in_desc = std::mem::offset_of!(
            STORAGE_PROTOCOL_DATA_DESCRIPTOR,
            ProtocolSpecificData
        );
        let data_start =
            proto_offset_in_desc.saturating_add(desc.ProtocolSpecificData.ProtocolDataOffset as usize);
        let data_len = desc.ProtocolSpecificData.ProtocolDataLength as usize;
        if data_len < 512 || data_start.saturating_add(512) > valid_len {
            return None;
        }
        let mut raw = [0u8; 512];
        raw.copy_from_slice(&out_buf[data_start..data_start + 512]);
        Some(parse_nvme_health_log_page_512(&raw))
    }

    fn query_nvme_health_ioctl(handle: HANDLE) -> Option<NvmeHealthParsed> {
        for (prop_id, sub_val) in [
            (StorageAdapterProtocolSpecificProperty, 0),
            (StorageDeviceProtocolSpecificProperty, 0),
            (StorageAdapterProtocolSpecificProperty, NVME_NAMESPACE_ALL),
            (StorageDeviceProtocolSpecificProperty, NVME_NAMESPACE_ALL),
        ] {
            if let Some(parsed) = query_nvme_health_ioctl_once(handle, prop_id, sub_val) {
                return Some(parsed);
            }
        }
        None
    }

    fn find_windows_smartctl() -> Option<String> {
        for candidate in [
            r"C:\Program Files\smartmontools\bin\smartctl.exe",
            r"C:\Program Files (x86)\smartmontools\bin\smartctl.exe",
            "smartctl.exe",
            "smartctl",
        ] {
            if candidate.contains('\\') {
                if Path::new(candidate).is_file() {
                    return Some(candidate.to_string());
                }
            } else if run_command_with_timeout(candidate, &["--version"], Duration::from_secs(2))
                .is_ok()
            {
                return Some(candidate.to_string());
            }
        }
        None
    }

    fn query_via_powershell_reliability(device: &str, drive_num: u32) -> Option<DiskHealthInfo> {
        let script = format!(
            "Get-PhysicalDisk -DeviceNumber {drive_num} | Get-StorageReliabilityCounter | Select-Object Temperature,Wear,PowerOnHours,ReadErrorsTotal,WriteErrorsTotal,ReadErrorsUncorrected,WriteErrorsUncorrected | ConvertTo-Json -Compress"
        );
        let capture = run_command_with_timeout(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", &script],
            SUBPROCESS_TIMEOUT,
        )
        .ok()?;
        if capture.timed_out || capture.stdout.trim().is_empty() {
            return None;
        }
        parse_win_reliability_counter_json(device, &capture.stdout)
    }

    pub(super) fn query_windows_disk_health(device: &str) -> DiskHealthInfo {
        let Some(drive_num) = parse_windows_physical_drive_number(device) else {
            return DiskHealthInfo {
                device: device.to_string(),
                status: "unsupported".to_string(),
                source: "none".to_string(),
                message: Some("仅支持物理磁盘（\\\\.\\PhysicalDriveN）的 SMART 健康检测".to_string()),
                collected_at_unix: now_unix_secs(),
                ..Default::default()
            };
        };

        let win_path = format!(r"\\.\PhysicalDrive{drive_num}");
        let mut base_info = DiskHealthInfo {
            device: device.to_string(),
            status: "unsupported".to_string(),
            source: "none".to_string(),
            collected_at_unix: now_unix_secs(),
            ..Default::default()
        };

        let mut access_denied = false;
        let mut got_device_prop = false;
        let mut got_full_nvme = false;

        let opened = open_device_handle(&win_path, GENERIC_READ | GENERIC_WRITE)
            .or_else(|e| {
                if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                    access_denied = true;
                }
                open_device_handle(&win_path, GENERIC_READ)
            })
            .or_else(|e| {
                if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                    access_denied = true;
                }
                open_device_handle(&win_path, 0)
            });

        if let Ok(file) = opened {
            let handle = file.as_raw_handle() as HANDLE;
            got_device_prop = query_device_property(handle, &mut base_info);
            if base_info.interface_type.as_deref() == Some("Virtual") {
                base_info.status = "unsupported".to_string();
                base_info.source = "win_storage_ioctl".to_string();
                base_info.message = Some("虚拟磁盘不支持 SMART 健康检测".to_string());
                return base_info;
            }
            query_seek_penalty(handle, &mut base_info);
            query_temperature_property(handle, &mut base_info);

            if matches!(base_info.interface_type.as_deref(), Some("NVMe") | None) {
                if let Some(nvme) = query_nvme_health_ioctl(handle) {
                    base_info.interface_type = Some("NVMe".to_string());
                    base_info.media_type = Some("SSD".to_string());
                    base_info.critical_warning = Some(nvme.critical_warning);
                    base_info.smart_passed = Some(nvme.critical_warning == 0);
                    if nvme.temperature_c.is_some() {
                        base_info.temperature_c = nvme.temperature_c;
                    }
                    base_info.available_spare = Some(nvme.available_spare);
                    base_info.percentage_used = Some(nvme.percentage_used);
                    base_info.data_read_bytes = Some(nvme.data_read_bytes);
                    base_info.data_written_bytes = Some(nvme.data_written_bytes);
                    base_info.power_cycle_count = Some(nvme.power_cycle_count);
                    base_info.power_on_hours = Some(nvme.power_on_hours);
                    base_info.media_errors = Some(nvme.media_errors);
                    base_info.source = "win_nvme_ioctl".to_string();
                    base_info.status = evaluate_health_status(&base_info).to_string();
                    got_full_nvme = true;
                }
            }
        } else if let Err(e) = opened {
            if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                access_denied = true;
            }
        }

        if got_full_nvme {
            return base_info;
        }

        // 2) Fallback: smartctl.exe for SATA / USB bridges
        if let Some(smartctl_bin) = find_windows_smartctl() {
            let pd_arg = format!("/dev/pd{drive_num}");
            if let Ok(capture) = run_command_with_timeout(
                &smartctl_bin,
                &["--json=c", "-n", "standby,0", "-a", &pd_arg],
                SUBPROCESS_TIMEOUT,
            ) {
                if !capture.timed_out {
                    if let Some(mut parsed) = parse_smartctl_json(device, &capture.stdout) {
                        merge_fallback_fields(&mut parsed, &base_info);
                        if parsed.status != "unsupported" {
                            return parsed;
                        }
                    }
                }
            }
        }

        // 3) Fallback: PowerShell Get-StorageReliabilityCounter
        if let Some(mut ps_info) = query_via_powershell_reliability(device, drive_num) {
            merge_fallback_fields(&mut ps_info, &base_info);
            ps_info.status = evaluate_health_status(&ps_info).to_string();
            return ps_info;
        }

        if access_denied && !has_smart_metrics(&base_info) {
            base_info.status = "permission_denied".to_string();
            base_info.source = if got_device_prop {
                "win_storage_ioctl".to_string()
            } else {
                "none".to_string()
            };
            base_info.message =
                Some("读取完整 SMART 健康信息需要管理员或后台服务权限".to_string());
            return base_info;
        }

        if has_smart_metrics(&base_info) {
            base_info.source = "win_storage_ioctl".to_string();
            base_info.status = evaluate_health_status(&base_info).to_string();
            return base_info;
        }

        base_info.source = if got_device_prop {
            "win_storage_ioctl".to_string()
        } else {
            "none".to_string()
        };
        base_info.status = "unsupported".to_string();
        base_info.message = Some("当前设备或 USB 桥接芯片不支持 SMART 健康信息查询".to_string());
        base_info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_smartctl_nvme_json_complete() {
        let sample = r#"{
            "smartctl": { "exit_status": 0 },
            "device": { "name": "/dev/nvme0n1", "type": "nvme", "protocol": "NVMe" },
            "model_name": "Samsung SSD 990 PRO 2TB",
            "serial_number": "S73WNJ0W123456",
            "firmware_version": "4B2QJXD7",
            "rotation_rate": 0,
            "smart_status": { "passed": true },
            "temperature": { "current": 41 },
            "power_cycle_count": 128,
            "power_on_time": { "hours": 1450 },
            "nvme_smart_health_information_log": {
                "critical_warning": 0,
                "temperature": 41,
                "available_spare": 100,
                "available_spare_threshold": 10,
                "percentage_used": 3,
                "data_units_read": 20000,
                "data_units_written": 30000,
                "power_cycles": 128,
                "power_on_hours": 1450,
                "media_errors": 0
            }
        }"#;

        let info = parse_smartctl_json("/dev/nvme0n1", sample).expect("parsed nvme");
        assert_eq!(info.device, "/dev/nvme0n1");
        assert_eq!(info.status, "healthy");
        assert_eq!(info.source, "smartctl");
        assert_eq!(info.interface_type.as_deref(), Some("NVMe"));
        assert_eq!(info.media_type.as_deref(), Some("SSD"));
        assert_eq!(info.model.as_deref(), Some("Samsung SSD 990 PRO 2TB"));
        assert_eq!(info.serial.as_deref(), Some("S73WNJ0W123456"));
        assert_eq!(info.firmware.as_deref(), Some("4B2QJXD7"));
        assert_eq!(info.smart_passed, Some(true));
        assert_eq!(info.temperature_c, Some(41));
        assert_eq!(info.power_on_hours, Some(1450));
        assert_eq!(info.power_cycle_count, Some(128));
        assert_eq!(info.percentage_used, Some(3));
        assert_eq!(info.available_spare, Some(100));
        assert_eq!(info.data_read_bytes, Some(20_000u64 * 512_000));
        assert_eq!(info.data_written_bytes, Some(30_000u64 * 512_000));
        assert_eq!(info.media_errors, Some(0));
        assert_eq!(info.critical_warning, Some(0));
    }

    #[test]
    fn parse_smartctl_ata_sata_json_with_warnings_and_non_zero_exit() {
        let sample = r#"{
            "smartctl": { "exit_status": 64 },
            "device": { "name": "/dev/sda", "type": "sat", "protocol": "ATA" },
            "model_name": "TOSHIBA MQ04ABB400",
            "serial_number": "1234567890",
            "firmware_version": "JU001A",
            "rotation_rate": 5400,
            "smart_status": { "passed": true },
            "ata_smart_attributes": {
                "table": [
                    { "id": 5, "name": "Reallocated_Sector_Ct", "value": 100, "worst": 100, "thresh": 50, "raw": { "value": 4, "string": "4" } },
                    { "id": 9, "name": "Power_On_Hours", "value": 90, "worst": 90, "thresh": 0, "raw": { "value": 4321, "string": "4321" } },
                    { "id": 12, "name": "Power_Cycle_Count", "value": 100, "worst": 100, "thresh": 0, "raw": { "value": 512, "string": "512" } },
                    { "id": 194, "name": "Temperature_Celsius", "value": 64, "worst": 55, "thresh": 0, "raw": { "value": 193275199524, "string": "36 (Min/Max 19/45)" } },
                    { "id": 197, "name": "Current_Pending_Sector", "value": 100, "worst": 100, "thresh": 0, "raw": { "value": 1, "string": "1" } },
                    { "id": 198, "name": "Offline_Uncorrectable", "value": 100, "worst": 100, "thresh": 0, "raw": { "value": 2, "string": "2" } },
                    { "id": 231, "name": "SSD_Life_Left", "value": 85, "worst": 85, "thresh": 10, "raw": { "value": 0, "string": "0" } },
                    { "id": 241, "name": "Total_LBAs_Written", "value": 100, "worst": 100, "thresh": 0, "raw": { "value": 1000000, "string": "1000000" } },
                    { "id": 242, "name": "Total_LBAs_Read", "value": 100, "worst": 100, "thresh": 0, "raw": { "value": 2000000, "string": "2000000" } }
                ]
            }
        }"#;

        let info = parse_smartctl_json("/dev/sda", sample).expect("parsed ata");
        assert_eq!(info.status, "warning");
        assert_eq!(info.interface_type.as_deref(), Some("SATA"));
        assert_eq!(info.media_type.as_deref(), Some("HDD"));
        assert_eq!(info.temperature_c, Some(36));
        assert_eq!(info.power_on_hours, Some(4321));
        assert_eq!(info.power_cycle_count, Some(512));
        assert_eq!(info.reallocated_sectors, Some(4));
        assert_eq!(info.pending_sectors, Some(1));
        assert_eq!(info.media_errors, Some(2));
        assert_eq!(info.percentage_used, Some(15));
        assert_eq!(info.data_written_bytes, Some(1_000_000 * 512));
        assert_eq!(info.data_read_bytes, Some(2_000_000 * 512));
    }

    #[test]
    fn parse_smartctl_standby_and_permission_denied() {
        let standby_json = r#"{
            "smartctl": {
                "exit_status": 2,
                "messages": [
                    { "string": "Device is in STANDBY mode, exit(2)", "severity": "information" }
                ]
            },
            "power_mode": "STANDBY",
            "device": { "name": "/dev/sdb", "protocol": "ATA" }
        }"#;
        let standby = parse_smartctl_json("/dev/sdb", standby_json).expect("standby");
        assert_eq!(standby.status, "standby");
        assert!(standby.message.is_some());

        let perm_json = r#"{
            "smartctl": {
                "exit_status": 2,
                "messages": [
                    { "string": "Smartctl open device: /dev/nvme0n1 failed: Permission denied", "severity": "error" }
                ]
            }
        }"#;
        let perm = parse_smartctl_json("/dev/nvme0n1", perm_json).expect("perm");
        assert_eq!(perm.status, "permission_denied");
        assert!(perm.message.is_some());
    }

    #[test]
    fn parse_nvme_health_log_page_512_exact_spec_offsets() {
        let mut raw = [0u8; 512];
        raw[0] = 0x02; // critical_warning (temperature threshold)
        let kelvin: u16 = 318; // 45 C
        raw[1..3].copy_from_slice(&kelvin.to_le_bytes());
        raw[3] = 95; // available_spare
        raw[4] = 10; // available_spare_threshold
        raw[5] = 112; // percentage_used > 100 -> saturates to 100
        raw[32..48].copy_from_slice(&1_000u128.to_le_bytes()); // data_units_read
        raw[48..64].copy_from_slice(&2_500u128.to_le_bytes()); // data_units_written
        raw[112..128].copy_from_slice(&77u128.to_le_bytes()); // power_cycles
        raw[128..144].copy_from_slice(&8_760u128.to_le_bytes()); // power_on_hours
        raw[160..176].copy_from_slice(&3u128.to_le_bytes()); // media_errors

        let parsed = parse_nvme_health_log_page_512(&raw);
        assert_eq!(parsed.critical_warning, 0x02);
        assert_eq!(parsed.temperature_c, Some(45));
        assert_eq!(parsed.available_spare, 95);
        assert_eq!(parsed.available_spare_threshold, 10);
        assert_eq!(parsed.percentage_used, 100);
        assert_eq!(parsed.data_read_bytes, 1_000 * 512_000);
        assert_eq!(parsed.data_written_bytes, 2_500 * 512_000);
        assert_eq!(parsed.power_cycle_count, 77);
        assert_eq!(parsed.power_on_hours, 8_760);
        assert_eq!(parsed.media_errors, 3);
    }

    #[test]
    fn evaluate_health_status_thresholds() {
        let base = DiskHealthInfo {
            smart_passed: Some(true),
            temperature_c: Some(42),
            percentage_used: Some(12),
            available_spare: Some(100),
            media_errors: Some(0),
            reallocated_sectors: Some(0),
            pending_sectors: Some(0),
            critical_warning: Some(0),
            ..Default::default()
        };
        assert_eq!(evaluate_health_status(&base), "healthy");

        let mut warn_temp = base.clone();
        warn_temp.temperature_c = Some(72);
        assert_eq!(evaluate_health_status(&warn_temp), "warning");

        let mut warn_wear = base.clone();
        warn_wear.percentage_used = Some(92);
        assert_eq!(evaluate_health_status(&warn_wear), "warning");

        let mut warn_media = base.clone();
        warn_media.media_errors = Some(1);
        assert_eq!(evaluate_health_status(&warn_media), "warning");

        let mut crit_smart = base.clone();
        crit_smart.smart_passed = Some(false);
        assert_eq!(evaluate_health_status(&crit_smart), "critical");

        let mut crit_cw = base.clone();
        crit_cw.critical_warning = Some(1);
        assert_eq!(evaluate_health_status(&crit_cw), "critical");

        let mut crit_temp = base.clone();
        crit_temp.temperature_c = Some(82);
        assert_eq!(evaluate_health_status(&crit_temp), "critical");
    }

    #[test]
    fn image_and_virtual_disks_gracefully_return_unsupported() {
        for img in [
            "/data/macos.dmg",
            "/tmp/disk.img",
            "C:\\Users\\test\\backup.vhdx",
            "/dev/loop0",
        ] {
            let info = query_disk_health(img);
            assert_eq!(info.status, "unsupported", "img={img}");
            assert_eq!(info.interface_type.as_deref(), Some("Image"), "img={img}");
            assert_eq!(info.source, "none");
        }

        for virt in ["/dev/vda", "/dev/xvda1", "/dev/zram0"] {
            let info = query_disk_health(virt);
            assert_eq!(info.status, "unsupported", "virt={virt}");
            assert_eq!(info.interface_type.as_deref(), Some("Virtual"), "virt={virt}");
        }
    }

    #[test]
    fn path_normalization_and_win_reliability_counter_helpers() {
        assert_eq!(normalize_linux_whole_disk_name("/dev/nvme0n1p2"), "nvme0n1");
        assert_eq!(normalize_linux_whole_disk_name("/dev/sda3"), "sda");
        assert_eq!(normalize_linux_whole_disk_name("/dev/mmcblk0p1"), "mmcblk0");

        assert_eq!(parse_windows_physical_drive_number(r"\\.\PhysicalDrive2"), Some(2));
        assert_eq!(parse_windows_physical_drive_number(r"\\?\physicaldrive0"), Some(0));
        assert_eq!(parse_windows_physical_drive_number("PhysicalDrive10"), Some(10));
        assert_eq!(parse_windows_physical_drive_number(r"C:\test.img"), None);

        let ps_json = r#"{"Temperature":39,"Wear":8,"PowerOnHours":512,"ReadErrorsUncorrected":0,"WriteErrorsUncorrected":0}"#;
        let ps = parse_win_reliability_counter_json(r"\\.\PhysicalDrive0", ps_json).unwrap();
        assert_eq!(ps.status, "healthy");
        assert_eq!(ps.source, "win_reliability_counter");
        assert_eq!(ps.temperature_c, Some(39));
        assert_eq!(ps.percentage_used, Some(8));
        assert_eq!(ps.power_on_hours, Some(512));
        assert_eq!(ps.media_errors, Some(0));
    }
}
