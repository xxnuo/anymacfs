use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anymacfs_dmg::bootimg::{ensure_boot_img, BootImgOptions, PARTITION_OFFSET};

struct CleanupGuard(std::path::PathBuf);
impl Drop for CleanupGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn fat32_subdirs_start_with_dot_and_dotdot_without_spurious_lfn() {
    let tmp_base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.tmp")
        .join(format!("test-bootimg-fat32-spec-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_base);
    let _guard = CleanupGuard(tmp_base.clone());

    let oc_dir = tmp_base.join("oc");
    let cache_dir = tmp_base.join("cache");
    fs::create_dir_all(oc_dir.join("EFI/BOOT")).unwrap();
    fs::create_dir_all(oc_dir.join("EFI/OC/Drivers")).unwrap();
    fs::create_dir_all(oc_dir.join("EFI/OC/Kexts/Lilu.kext/Contents/MacOS")).unwrap();
    fs::write(oc_dir.join("EFI/BOOT/BOOTx64.efi"), b"BOOTX64").unwrap();
    fs::write(oc_dir.join("EFI/OC/OpenCore.efi"), b"OPENCORE").unwrap();
    fs::write(oc_dir.join("EFI/OC/Drivers/OpenRuntime.efi"), b"RT").unwrap();
    fs::write(oc_dir.join("EFI/OC/Drivers/OpenHfsPlus.efi"), b"HFS").unwrap();
    fs::write(oc_dir.join("EFI/OC/Kexts/Lilu.kext/Contents/MacOS/Lilu"), b"LILU").unwrap();
    fs::write(oc_dir.join("opencore.version"), "1.0.7\n").unwrap();

    let tmpl = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/opencore/config.plist.tmpl");
    let artifacts = ensure_boot_img(&BootImgOptions {
        cache_dir,
        opencore_dir: oc_dir,
        config_tmpl_path: Some(tmpl),
        model: None,
        debug: false,
    })
    .expect("ensure_boot_img succeeds");

    let mut f = File::open(&artifacts.boot_img_path).unwrap();
    let mut bpb = [0u8; 512];
    f.seek(SeekFrom::Start(PARTITION_OFFSET)).unwrap();
    f.read_exact(&mut bpb).unwrap();

    let bps = u16::from_le_bytes(bpb[11..13].try_into().unwrap()) as u64;
    let spc = bpb[13] as u64;
    let rsvd = u16::from_le_bytes(bpb[14..16].try_into().unwrap()) as u64;
    let nfats = bpb[16] as u64;
    let fat_sz32 = u32::from_le_bytes(bpb[36..40].try_into().unwrap()) as u64;
    let root_clus = u32::from_le_bytes(bpb[44..48].try_into().unwrap()) as u64;

    let data_offset = PARTITION_OFFSET + (rsvd + nfats * fat_sz32) * bps;
    let cluster_bytes = (spc * bps) as usize;

    let mut root_buf = vec![0u8; cluster_bytes];
    f.seek(SeekFrom::Start(data_offset + (root_clus - 2) * cluster_bytes as u64))
        .unwrap();
    f.read_exact(&mut root_buf).unwrap();

    let mut efi_clus = None;
    for chunk in root_buf.chunks_exact(32) {
        if chunk[0] == 0 {
            break;
        }
        if chunk[11] != 0x0F && &chunk[0..11] == b"EFI        " && (chunk[11] & 0x10) != 0 {
            let hi = u16::from_le_bytes(chunk[20..22].try_into().unwrap()) as u64;
            let lo = u16::from_le_bytes(chunk[26..28].try_into().unwrap()) as u64;
            efi_clus = Some((hi << 16) | lo);
            break;
        }
    }
    let efi_clus = efi_clus.expect("EFI directory entry in root");

    let mut efi_buf = vec![0u8; cluster_bytes];
    f.seek(SeekFrom::Start(data_offset + (efi_clus - 2) * cluster_bytes as u64))
        .unwrap();
    f.read_exact(&mut efi_buf).unwrap();

    let slot0 = &efi_buf[0..32];
    let slot1 = &efi_buf[32..64];
    assert_ne!(
        slot0[11], 0x0F,
        "slot 0 of FAT32 subdirectory /EFI must be '.', not a spurious LFN entry: {:02x?}",
        &slot0[0..12]
    );
    assert_eq!(&slot0[0..11], b".          ");
    assert_ne!(
        slot1[11], 0x0F,
        "slot 1 of FAT32 subdirectory /EFI must be '..', not a spurious LFN entry: {:02x?}",
        &slot1[0..12]
    );
    assert_eq!(&slot1[0..11], b"..         ");
}
