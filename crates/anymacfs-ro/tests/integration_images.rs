// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anymacfs_ro::vfs::{ACCESS_R_OK, ACCESS_W_OK, ACCESS_X_OK};
use anymacfs_ro::{
    RoDiskSession, RoError, RoFileKind, RoFsKind, RoOpenOptions, RoVfs, RoVfsOptions, FUSE_ROOT_ID,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

fn skip_or_fail_missing_fixture(reason: &str) {
    if std::env::var("ANYMACFS_STRICT_FIXTURES")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false)
    {
        panic!("ANYMACFS_STRICT_FIXTURES=1: required fixture missing ({reason})");
    }
    eprintln!("skipping: {reason}");
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let digest = h.finalize();
    let mut s = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

#[derive(Debug, Deserialize)]
struct GroundTruth {
    files: BTreeMap<String, GtFile>,
    xattrs: GtXattrs,
    symlinks: BTreeMap<String, String>,
    hardlinks: Vec<[String; 2]>,
}

#[derive(Debug, Deserialize)]
struct GtFile {
    size: u64,
    sha256: String,
    #[serde(default)]
    slices_4k: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct GtXattrs {
    path: String,
    entries: BTreeMap<String, GtXattrEntry>,
}

#[derive(Debug, Deserialize)]
struct GtXattrEntry {
    size: u64,
    sha256: String,
}

fn load_ground_truth() -> GroundTruth {
    let p = repo_root().join(".tmp/ro-smoke-test/fixtures/ground_truth.json");
    let raw = fs::read_to_string(&p).expect("read ground_truth.json");
    serde_json::from_str(&raw).expect("parse ground_truth.json")
}

fn resolve_path(vfs: &RoVfs, path: &str) -> u64 {
    let mut cur = FUSE_ROOT_ID;
    for comp in path.trim_matches('/').split('/') {
        if comp.is_empty() {
            continue;
        }
        let (next, _) = vfs
            .lookup(cur, comp)
            .unwrap_or_else(|e| panic!("lookup '{comp}' in '{path}' failed: {e}"));
        cur = next;
    }
    cur
}

fn read_all(vfs: &RoVfs, ino: u64) -> Vec<u8> {
    let attr = vfs.getattr(ino).expect("getattr");
    let fh = vfs.open(ino).expect("open");
    let mut out = Vec::with_capacity(attr.size as usize);
    let mut offset = 0u64;
    let chunk = 1024 * 1024u32;
    loop {
        let data = vfs.read(fh, offset, chunk).expect("read");
        if data.is_empty() {
            break;
        }
        offset += data.len() as u64;
        out.extend_from_slice(&data);
    }
    vfs.release(fh);
    out
}

fn verify_rich_fixture(vfs: &RoVfs, gt: &GroundTruth, check_slices: bool, is_hfs: bool) {
    // Verify every file in ground_truth.json (size + full SHA-256)
    for (path, expected) in &gt.files {
        if is_hfs && (path == "/clone_128m.bin" || path == "/sparse_32m.bin") {
            // HFS+ does not support APFS clonefile or sparse files.
            continue;
        }
        if path.starts_with("/compressed_zlib/") {
            // Matches ro-smoke-test/src/rich.rs: compressed_zlib is absent on Sequoia fixtures.
            continue;
        }
        let ino = resolve_path(vfs, path);
        let attr = vfs.getattr(ino).expect("getattr");
        assert_eq!(attr.kind, RoFileKind::RegularFile, "kind for {path}");
        assert_eq!(attr.size, expected.size, "size mismatch for {path}");

        let data = read_all(vfs, ino);
        assert_eq!(data.len() as u64, expected.size, "read len for {path}");
        assert_eq!(sha256_hex(&data), expected.sha256, "sha256 mismatch for {path}");

        if check_slices && !expected.slices_4k.is_empty() {
            let fh = vfs.open(ino).expect("open for slice");
            for (off_str, exp_hash) in &expected.slices_4k {
                let off: u64 = off_str.parse().unwrap();
                let slice = vfs.read(fh, off, 4096).expect("slice read");
                assert_eq!(slice.len(), 4096, "slice len {path}@{off}");
                assert_eq!(sha256_hex(&slice), *exp_hash, "slice hash {path}@{off}");
            }
            vfs.release(fh);
        }
    }

    // Verify symlinks
    for (path, expected_target) in &gt.symlinks {
        let ino = resolve_path(vfs, path);
        let attr = vfs.getattr(ino).expect("symlink getattr");
        assert_eq!(attr.kind, RoFileKind::Symlink, "symlink kind for {path}");
        let target = vfs.readlink(ino).expect("readlink");
        assert_eq!(target, *expected_target, "readlink mismatch for {path}");
    }

    // Verify hardlinks share the exact same stable u64 inode
    for [a, b] in &gt.hardlinks {
        let ino_a = resolve_path(vfs, a);
        let ino_b = resolve_path(vfs, b);
        assert_eq!(ino_a, ino_b, "hardlink inode mismatch for {a} vs {b}");
    }

    // Verify xattrs
    let xino = resolve_path(vfs, &gt.xattrs.path);
    let names = vfs.listxattr(xino).expect("listxattr");
    for (xname, xexp) in &gt.xattrs.entries {
        assert!(
            names.iter().any(|n| n == xname),
            "missing xattr {xname} in {names:?}"
        );
        assert_eq!(vfs.getxattr_size(xino, xname).expect("xattr size"), Some(xexp.size));
        // Buffer too small must return BufferTooSmall (ERANGE)
        if xexp.size > 4 {
            assert!(matches!(
                vfs.getxattr(xino, xname, 4),
                Err(RoError::BufferTooSmall { .. })
            ));
        }
        let val = vfs
            .getxattr(xino, xname, 1024 * 1024)
            .expect("getxattr")
            .expect("xattr present");
        assert_eq!(val.len() as u64, xexp.size, "xattr len {xname}");
        assert_eq!(sha256_hex(&val), xexp.sha256, "xattr sha256 {xname}");
    }

    // Verify NFC/NFD bidirectional lookup on unicode filename
    let unicode_nfc = "/unicode/中文目录/测试文档_你好世界.txt";
    let unicode_nfd: String = unicode_nfc.nfd().collect();
    let ino_nfc = resolve_path(vfs, unicode_nfc);
    let ino_nfd = resolve_path(vfs, &unicode_nfd);
    assert_eq!(ino_nfc, ino_nfd, "NFC/NFD lookup must resolve same inode");

    // Verify readdir pagination across /small_files (500 entries)
    let small_dir = resolve_path(vfs, "/small_files");
    let mut collected = Vec::new();
    let mut off = 0u64;
    loop {
        let batch = vfs.readdir(small_dir, off, 128).expect("readdir");
        if batch.is_empty() {
            break;
        }
        off = batch.last().unwrap().off;
        collected.extend(batch);
    }
    assert_eq!(collected.len(), 500, "small_files count");

    // Verify readdirplus populates attr
    let root_plus = vfs.readdirplus(FUSE_ROOT_ID, 0, 64).expect("readdirplus");
    assert!(!root_plus.is_empty());
    assert!(root_plus.iter().all(|e| e.attr.is_some()));

    // Verify statfs & access
    let st = vfs.statfs(FUSE_ROOT_ID).expect("statfs");
    assert!(st.blocks > 0 && st.bsize >= 4096);
    assert!(matches!(
        vfs.access(FUSE_ROOT_ID, ACCESS_W_OK, 0, 0),
        Err(RoError::ReadOnly)
    ));
    vfs.access(FUSE_ROOT_ID, ACCESS_R_OK | ACCESS_X_OK, 1000, 1000)
        .expect("read+exec access with ignore_permissions");

    // Verify handle table cleanup and bounds
    assert_eq!(vfs.open_handle_count(), 0);
}

#[test]
fn rich_apfs_plain_full_verification() {
    let img = repo_root().join(".tmp/ro-smoke-test/fixtures/rich_apfs_plain.img");
    if !img.exists() {
        skip_or_fail_missing_fixture(&format!("{} not found", img.display()));
        return;
    }
    let gt = load_ground_truth();
    let session = RoDiskSession::open(&img, &RoOpenOptions::default()).expect("open plain APFS");
    assert!(!session.is_dmg());
    let vols = session.volumes();
    assert_eq!(vols.len(), 1);
    assert_eq!(vols[0].container_kind, RoFsKind::Apfs);
    assert_eq!(vols[0].fs_type, "apfs");
    assert!(!vols[0].locked);
    assert!(vols[0].read_only);

    let vfs = session
        .build_vfs(
            None,
            RoVfsOptions {
                ignore_permissions: true,
                puid: 1000,
                pgid: 1000,
                max_open_handles: 64,
            },
        )
        .expect("build_vfs");
    verify_rich_fixture(&vfs, &gt, true, false);

    let (hits, misses) = session.cache_stats();
    assert!(hits + misses > 0, "expected block cache activity");
}

#[test]
fn rich_apfs_filevault_unlock_and_full_verification() {
    let img = repo_root().join(".tmp/ro-smoke-test/fixtures/rich_apfs_fv.img");
    let keyfile = repo_root().join(".tmp/test-disks/fv.keyfile");
    if !img.exists() || !keyfile.exists() {
        skip_or_fail_missing_fixture("FV fixture missing");
        return;
    }
    let gt = load_ground_truth();

    // Opening without password keeps volume Locked and build_vfs reports Locked.
    let locked_session = RoDiskSession::open(&img, &RoOpenOptions::default()).expect("open locked FV");
    assert_eq!(locked_session.volumes().len(), 1);
    assert!(locked_session.volumes()[0].locked);
    assert!(matches!(
        locked_session.build_vfs(None, RoVfsOptions::default()),
        Err(RoError::Locked { .. })
    ));

    // Wrong password returns WrongPassword.
    assert!(matches!(
        locked_session.unlock("", "definitely-wrong-password"),
        Err(RoError::WrongPassword)
    ));

    // Unlocking via session.unlock succeeds and verifies all files + xattrs + links.
    let pw = fs::read_to_string(&keyfile)
        .unwrap()
        .trim_end_matches(&['\r', '\n'][..])
        .to_string();
    let unlocked = locked_session.unlock("", &pw).expect("unlock FV");
    assert!(!unlocked.locked);
    assert!(unlocked.encrypted);
    assert_eq!(unlocked.fs_type, "apfs");

    let vfs = locked_session
        .build_vfs(
            None,
            RoVfsOptions {
                ignore_permissions: true,
                puid: 1000,
                pgid: 1000,
                max_open_handles: 64,
            },
        )
        .expect("build_vfs after unlock");
    verify_rich_fixture(&vfs, &gt, true, false);

    // Also verify direct unlock through RoOpenOptions::key_file.
    let mut opts = RoOpenOptions::default();
    opts.key_file = Some(keyfile);
    let direct = RoDiskSession::open(&img, &opts).expect("open FV with key_file");
    assert!(!direct.volumes()[0].locked);
}

#[test]
fn rich_hfs_plain_full_verification() {
    let img = repo_root().join(".tmp/ro-smoke-test/fixtures/rich_hfs_plain.img");
    if !img.exists() {
        skip_or_fail_missing_fixture(&format!("{} not found", img.display()));
        return;
    }
    let gt = load_ground_truth();
    let session = RoDiskSession::open(&img, &RoOpenOptions::default()).expect("open plain HFS+");
    let vols = session.volumes();
    assert_eq!(vols.len(), 1);
    assert_eq!(vols[0].container_kind, RoFsKind::HfsPlus);
    assert!(!vols[0].locked);

    let vfs = session
        .build_vfs(
            None,
            RoVfsOptions {
                ignore_permissions: true,
                puid: 1000,
                pgid: 1000,
                max_open_handles: 64,
            },
        )
        .expect("build_vfs");
    verify_rich_fixture(&vfs, &gt, true, true);
}

#[test]
fn apfs_local_snapshot_r3_snap_1() {
    let img = repo_root().join(".tmp/verify-r3/disk_r3.img");
    if !img.exists() {
        skip_or_fail_missing_fixture(&format!("{} not found", img.display()));
        return;
    }
    let session = RoDiskSession::open(&img, &RoOpenOptions::default()).expect("open disk_r3.img");
    let vols = session.volumes();
    assert!(!vols.is_empty());
    let snaps = session.list_snapshots(&vols[0].dev_id).expect("list_snapshots");
    assert!(
        snaps.iter().any(|s| s.name == "r3_snap_1"),
        "expected r3_snap_1 in {snaps:?}"
    );

    let snap_vfs = session
        .open_snapshot_vfs(&vols[0].dev_id, "r3_snap_1", RoVfsOptions::default())
        .expect("open_snapshot_vfs");
    assert_eq!(snap_vfs.volumes()[0].snapshot.as_deref(), Some("r3_snap_1"));
    let entries = snap_vfs.readdir(FUSE_ROOT_ID, 0, 64).expect("readdir snap root");
    assert!(!entries.is_empty(), "snapshot root should not be empty");

    // Also verify opening snapshot directly via RoOpenOptions::snapshot
    let mut snap_opts = RoOpenOptions::default();
    snap_opts.snapshot = Some("r3_snap_1".to_string());
    let snap_session = RoDiskSession::open(&img, &snap_opts).expect("open with snapshot option");
    assert_eq!(
        snap_session.volumes()[0].snapshot.as_deref(),
        Some("r3_snap_1")
    );
}

#[test]
fn sequoia_basesystem_raw_hfs_plus() {
    let Some(img) = find_basesystem_artifact("BaseSystem.raw") else {
        skip_or_fail_missing_fixture("no BaseSystem.raw found in candidate paths");
        return;
    };
    let session = RoDiskSession::open(&img, &RoOpenOptions::default()).expect("open BaseSystem.raw");
    let vols = session.volumes();
    assert!(!vols.is_empty());
    let vfs = session
        .build_vfs(None, RoVfsOptions::default())
        .expect("build_vfs BaseSystem.raw");
    let entries = vfs.readdir(FUSE_ROOT_ID, 0, 128).expect("readdir BaseSystem root");
    assert!(
        entries.iter().any(|e| e.name == "System"),
        "expected System folder in BaseSystem.raw"
    );
    assert!(
        entries.iter().any(|e| e.name == "usr"),
        "expected usr folder in BaseSystem.raw"
    );
}

#[test]
fn unsupported_image_formats_return_named_unsupported() {
    let tmp_dir = repo_root().join(".tmp/ro-engine-unit-tests");
    fs::create_dir_all(&tmp_dir).unwrap();

    let cases: &[(&str, Vec<u8>)] = &[
        ("fake.qcow2", {
            let mut b = vec![0u8; 4096];
            b[0..4].copy_from_slice(b"QFI\xfb");
            b
        }),
        ("fake.vmdk", {
            let mut b = vec![0u8; 4096];
            b[0..4].copy_from_slice(b"KDMV");
            b
        }),
        ("fake.vhdx", {
            let mut b = vec![0u8; 4096];
            b[0..8].copy_from_slice(b"vhdxfile");
            b
        }),
        ("fake.vhd", {
            let mut b = vec![0u8; 4096];
            let off = b.len() - 512;
            b[off..off + 8].copy_from_slice(b"conectix");
            b
        }),
        ("fake.vdi", {
            let mut b = vec![0u8; 4096];
            b[64..68].copy_from_slice(&[0x7F, 0x10, 0xDA, 0xBE]);
            b
        }),
        ("blank.raw", vec![0u8; 4096]),
    ];

    for (name, data) in cases {
        let path = tmp_dir.join(name);
        fs::write(&path, data).unwrap();
        let err = match RoDiskSession::open(&path, &RoOpenOptions::default()) {
            Ok(_) => panic!("{name} should fail with Unsupported"),
            Err(e) => e,
        };
        assert!(
            matches!(err, RoError::Unsupported(_)),
            "{name}: expected Unsupported, got {err:?}"
        );
        let _ = fs::remove_file(&path);
    }
    let _ = fs::remove_dir(&tmp_dir);
}

#[test]
fn open_handle_limit_is_enforced() {
    let img = repo_root().join(".tmp/ro-smoke-test/fixtures/rich_apfs_plain.img");
    if !img.exists() {
        skip_or_fail_missing_fixture(&format!("{} not found", img.display()));
        return;
    }
    let session = RoDiskSession::open(&img, &RoOpenOptions::default()).unwrap();
    let vfs = session
        .build_vfs(
            None,
            RoVfsOptions {
                max_open_handles: 2,
                ..Default::default()
            },
        )
        .unwrap();
    let ino = resolve_path(&vfs, "/small_files/000.txt");
    let h1 = vfs.open(ino).unwrap();
    let h2 = vfs.open(ino).unwrap();
    assert!(matches!(vfs.open(ino), Err(RoError::TooManyOpenFiles(2))));
    vfs.release(h1);
    let h3 = vfs.open(ino).unwrap();
    vfs.release(h2);
    vfs.release(h3);
    assert_eq!(vfs.open_handle_count(), 0);
}

#[test]
fn apfs_multivol_routing_and_volume_filter() {
    let img = repo_root().join(".tmp/test-disks/apfs_multivol.img");
    if !img.exists() {
        skip_or_fail_missing_fixture(&format!("{} not found", img.display()));
        return;
    }
    let session = RoDiskSession::open(&img, &RoOpenOptions::default()).expect("open multivol APFS");
    let vols = session.volumes();
    assert!(vols.len() >= 2, "expected >=2 volumes, got {vols:?}");

    let multi_vfs = session
        .build_vfs(None, RoVfsOptions::default())
        .expect("build multi-volume vfs");
    assert!(multi_vfs.is_multi_volume());
    let root_entries = multi_vfs
        .readdirplus(FUSE_ROOT_ID, 0, 32)
        .expect("readdirplus virtual root");
    assert_eq!(root_entries.len(), vols.len());
    for entry in &root_entries {
        assert_eq!(entry.kind, RoFileKind::Directory);
        assert!(entry.attr.is_some());
        let (looked_ino, _) = multi_vfs.lookup(FUSE_ROOT_ID, &entry.name).expect("lookup vol dir");
        assert_eq!(looked_ino, entry.ino);
    }

    // Filtering by first volume name produces a single-volume VFS.
    let single_vfs = session
        .build_vfs(Some(&vols[0].name), RoVfsOptions::default())
        .expect("build filtered single vfs");
    assert!(!single_vfs.is_multi_volume());
}

fn find_basesystem_artifact(filename: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cache_dir) = std::env::var("CACHE_DIR") {
        if !cache_dir.trim().is_empty() {
            candidates.push(PathBuf::from(cache_dir).join("sequoia").join(filename));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            candidates.push(
                PathBuf::from(home)
                    .join(".cache/anymacfs/sequoia")
                    .join(filename),
            );
        }
    }
    candidates.push(repo_root().join(".tmp/cache-sudo/sequoia").join(filename));
    candidates.push(repo_root().join(".tmp/m1-cache/sequoia").join(filename));
    candidates.into_iter().find(|p| p.is_file())
}

#[test]
fn dmg_image_opens_read_only_if_present() {
    let Some(dmg) = find_basesystem_artifact("BaseSystem.dmg") else {
        skip_or_fail_missing_fixture("no BaseSystem.dmg found in candidate paths");
        return;
    };
    eprintln!("testing real BaseSystem.dmg: {}", dmg.display());
    let session = RoDiskSession::open(&dmg, &RoOpenOptions::default()).expect("open BaseSystem.dmg");
    assert!(session.is_dmg());
    let vfs = session
        .build_vfs(None, RoVfsOptions::default())
        .expect("build_vfs BaseSystem.dmg");
    let entries = vfs.readdir(FUSE_ROOT_ID, 0, 128).expect("readdir DMG root");
    assert!(entries.iter().any(|e| e.name == "System"));

    let plist_ino = resolve_path(&vfs, "/System/Library/CoreServices/SystemVersion.plist");
    let plist_bytes = read_all(&vfs, plist_ino);
    assert!(
        plist_bytes.starts_with(b"<?xml") || plist_bytes.starts_with(b"bplist"),
        "unexpected SystemVersion.plist header: {:?}",
        &plist_bytes[..plist_bytes.len().min(16)]
    );
    let plist_text = String::from_utf8_lossy(&plist_bytes);
    assert!(
        plist_text.contains("15."),
        "expected Sequoia 15.x in SystemVersion.plist, got: {plist_text}"
    );

    let mount_ino = resolve_path(&vfs, "/sbin/mount");
    let mount_bytes = read_all(&vfs, mount_ino);
    assert!(
        mount_bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]),
        "expected MH_MAGIC_64 for /sbin/mount"
    );

    if let Some(raw) = find_basesystem_artifact("BaseSystem.raw") {
        let raw_session =
            RoDiskSession::open(&raw, &RoOpenOptions::default()).expect("open BaseSystem.raw");
        assert!(!raw_session.is_dmg());
        let raw_vfs = raw_session
            .build_vfs(None, RoVfsOptions::default())
            .expect("build_vfs BaseSystem.raw");
        let raw_plist = read_all(
            &raw_vfs,
            resolve_path(&raw_vfs, "/System/Library/CoreServices/SystemVersion.plist"),
        );
        let raw_mount = read_all(&raw_vfs, resolve_path(&raw_vfs, "/sbin/mount"));
        assert_eq!(
            sha256_hex(&plist_bytes),
            sha256_hex(&raw_plist),
            "DMG vs RAW SystemVersion.plist SHA-256 mismatch"
        );
        assert_eq!(
            sha256_hex(&mount_bytes),
            sha256_hex(&raw_mount),
            "DMG vs RAW /sbin/mount SHA-256 mismatch"
        );
        eprintln!("DMG vs RAW cross-check passed for SystemVersion.plist and /sbin/mount");
    }
}

#[test]
fn bare_partition_without_gpt_opens_read_only() {
    use std::io::{Read, Seek, SeekFrom, Write};

    let img = repo_root().join(".tmp/test-disks/apfs_plain.img");
    if !img.exists() {
        skip_or_fail_missing_fixture(&format!("{} not found", img.display()));
        return;
    }

    // Open GPT image first to read expected files and partition geometry.
    let gpt_src = atlas_fs_core::io::file::FileSource::open(&img).expect("FileSource::open");
    let map = atlas_partition::read(&gpt_src)
        .expect("read GPT")
        .expect("GPT present");
    let part = map
        .partitions
        .iter()
        .find(|p| p.hint == atlas_partition::TypeHint::Apfs)
        .expect("APFS partition");

    let tmp_dir = repo_root().join(format!(".tmp/ro-bare-part-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).unwrap();
    let bare_path = tmp_dir.join("bare_apfs.img");

    // Copy partition slice sparsely (skip all-zero chunks so it stays tiny on disk).
    let copy_res = (|| {
        let mut src = fs::File::open(&img).unwrap();
        let mut dst = fs::File::create(&bare_path).unwrap();
        src.seek(SeekFrom::Start(part.start)).unwrap();
        dst.set_len(part.len).unwrap();
        let mut buf = vec![0u8; 1024 * 1024];
        let mut rem = part.len;
        let mut off = 0u64;
        while rem > 0 {
            let n = rem.min(buf.len() as u64) as usize;
            src.read_exact(&mut buf[..n]).unwrap();
            if buf[..n].iter().any(|&b| b != 0) {
                dst.seek(SeekFrom::Start(off)).unwrap();
                dst.write_all(&buf[..n]).unwrap();
            }
            off += n as u64;
            rem -= n as u64;
        }
        dst.flush().unwrap();

        let gpt_session =
            RoDiskSession::open(&img, &RoOpenOptions::default()).expect("open GPT apfs_plain");
        let gpt_vfs = gpt_session.build_vfs(None, RoVfsOptions::default()).unwrap();

        let bare_session =
            RoDiskSession::open(&bare_path, &RoOpenOptions::default()).expect("open bare APFS");
        assert_eq!(bare_session.partition_scheme(), Some("raw"));
        let bare_vfs = bare_session.build_vfs(None, RoVfsOptions::default()).unwrap();

        let mut checked = 0usize;
        let mut stack = vec![(FUSE_ROOT_ID, String::new())];
        while let Some((dir_ino, prefix)) = stack.pop() {
            for ent in gpt_vfs.readdir(dir_ino, 0, 256).unwrap() {
                let rel = if prefix.is_empty() {
                    format!("/{}", ent.name)
                } else {
                    format!("{prefix}/{}", ent.name)
                };
                match ent.kind {
                    RoFileKind::Directory => stack.push((ent.ino, rel)),
                    RoFileKind::RegularFile => {
                        let bare_ino = resolve_path(&bare_vfs, &rel);
                        assert_eq!(
                            sha256_hex(&read_all(&gpt_vfs, ent.ino)),
                            sha256_hex(&read_all(&bare_vfs, bare_ino)),
                            "bare vs GPT SHA-256 mismatch for {rel}"
                        );
                        checked += 1;
                    }
                    _ => {}
                }
            }
        }
        assert!(checked > 0, "expected >=1 file verified on bare APFS partition");
        eprintln!("bare APFS partition verified: scheme=raw files={checked}");
    })();

    let _ = fs::remove_dir_all(&tmp_dir);
    copy_res
}
