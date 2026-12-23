// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Writing an encrypted volume: the unlock, every operation through the traits
//! the app uses read back after a fresh unlock, nothing in plain on the disk,
//! the keys left alone, and the refusals.
#![allow(clippy::print_stdout)]

use std::ops::ControlFlow;
use std::sync::Arc;

use atlas_fs_core::error::Error;
use atlas_fs_core::fs::{FileSystem, LinkKind, NewFile, NewTimes, NodeId, Stream, VolumeState};

use crate::crypt::testkit::Secrets;
use crate::write::encrypted_testkit::{
    SHIFTED_FILE, SHIFTED_LEN, SHIFTED_XATTR, VOLUME, encrypted_fixture, shifted_bytes,
};
use crate::write::testkit::{BS, Sparse};
use crate::write::tx::ContainerWriter;
use crate::{ApfsWrite, WriteOptions, mount_writable};

const NOW: u64 = 1_700_000_000_000_000_000;

fn go() -> impl FnMut(u64) -> ControlFlow<()> {
    |_| ControlFlow::Continue(())
}

fn fixture() -> Arc<Sparse> {
    encrypted_fixture(&Secrets::default())
}

fn mounted(t: &Arc<Sparse>) -> ApfsWrite {
    mount_writable(t.clone(), WriteOptions::default()).unwrap()
}

fn content(fs: &dyn FileSystem, node: NodeId, stream: Stream) -> Vec<u8> {
    let source = fs.open(node, stream).unwrap();
    let mut out = vec![0u8; usize::try_from(source.len()).unwrap()];
    source.read_at(0, &mut out).unwrap();
    out
}

/// The volume of `t` as a reader unlocks it from the disk.
fn unlocked(t: &Arc<Sparse>) -> Arc<dyn FileSystem> {
    let mut volumes = crate::mount(t.clone()).unwrap();
    let VolumeState::Locked(locked) = volumes.remove(0).state else {
        panic!("the volume is not locked");
    };
    locked.unlock(&Secrets::default().password).unwrap()
}

/// Writes one of everything under the root. Every name, content, attribute
/// and link target starts with `mark`.
fn write_everything(w: &ApfsWrite, mark: &str) -> Vec<(String, Vec<u8>)> {
    let v = w.volume(0).unwrap();
    let wr = v.writer().unwrap();
    let none = NewTimes::default();
    let root = v.root();
    let text = |what: &str, n: usize| -> Vec<u8> {
        format!("{mark}-{what} ").bytes().cycle().take(n).collect()
    };
    let dir = wr.create_dir(root, &format!("{mark}-dir"), &none).unwrap();
    let mut files = Vec::new();
    let big = text("data", 3 * 1024 * 1024 + 123);
    let f = wr
        .create_file(
            dir,
            &format!("{mark}-big"),
            &mut &big[..],
            big.len() as u64,
            &none,
            &mut go(),
        )
        .unwrap();
    let over = text("before", 20_000);
    let o = wr
        .create_file(
            root,
            "over",
            &mut &over[..],
            over.len() as u64,
            &none,
            &mut go(),
        )
        .unwrap();
    let after = text("after", 70_001);
    wr.overwrite(o, &mut &after[..], after.len() as u64, &none, &mut go())
        .unwrap();
    let empty = wr
        .create_file(root, "empty", &mut &b""[..], 0, &none, &mut go())
        .unwrap();
    let late = text("late", 5_000);
    wr.overwrite(empty, &mut &late[..], late.len() as u64, &none, &mut go())
        .unwrap();
    // A sparse file: data, a hole of eight blocks, data.
    let hole = 4096u64..9 * 4096;
    let head = text("sparse", 4096);
    let mut stored = head.clone();
    stored.extend_from_slice(&text("tail", 100));
    let spec = NewFile {
        len: 9 * 4096 + 100,
        holes: vec![hole],
        ..NewFile::default()
    };
    wr.create_file_with(root, "sparse", &mut &stored[..], &spec, &mut go())
        .unwrap();
    let mut whole = head;
    whole.resize(9 * 4096, 0);
    whole.extend_from_slice(&text("tail", 100));
    // Attributes: one in the record, one in a stream of its own.
    let small = text("small", 40);
    let large = text("large", 90_000);
    for (name, value) in [("user.small", &small), ("user.large", &large)] {
        wr.write_xattr(f, name, &mut &value[..], value.len() as u64, &mut go())
            .unwrap();
    }
    wr.create_link(
        root,
        "link",
        &format!("{mark}-target"),
        LinkKind::Symlink { directory: false },
        &none,
    )
    .unwrap();
    wr.link(o, dir, &format!("{mark}-second")).unwrap();
    // The file made before the volume was encrypted: its data units are not
    // numbered by address, and a clone keeps that.
    let shifted = v.lookup(root, SHIFTED_FILE).unwrap().expect("the old file");
    assert_eq!(
        content(&*v, shifted, Stream::Data),
        shifted_bytes(SHIFTED_LEN)
    );
    wr.clone_file(shifted, root, "clone").unwrap();
    let replaced = text("replaced", 8_192);
    wr.overwrite(
        shifted,
        &mut &replaced[..],
        replaced.len() as u64,
        &none,
        &mut go(),
    )
    .unwrap();
    let gone = wr
        .create_file(root, "gone", &mut &big[..9000], 9000, &none, &mut go())
        .unwrap();
    wr.rename(gone, dir, "going").unwrap();
    wr.remove(gone).unwrap();
    files.push((format!("/{mark}-dir/{mark}-big"), big));
    files.push((format!("/{mark}-dir/{mark}-second"), after.clone()));
    files.push(("/over".into(), after));
    files.push(("/empty".into(), late));
    files.push(("/sparse".into(), whole));
    files.push(("/clone".into(), shifted_bytes(SHIFTED_LEN)));
    files.push((format!("/{SHIFTED_FILE}"), replaced));
    files
}

fn resolve(fs: &dyn FileSystem, path: &str) -> NodeId {
    path.split('/')
        .filter(|p| !p.is_empty())
        .fold(fs.root(), |dir, name| {
            fs.lookup(dir, name).unwrap().expect(name)
        })
}

fn read_back(fs: &dyn FileSystem, mark: &str, files: &[(String, Vec<u8>)]) {
    for (path, want) in files {
        let got = content(fs, resolve(fs, path), Stream::Data);
        assert!(
            &got == want,
            "{path}: {} bytes, {} wanted",
            got.len(),
            want.len()
        );
    }
    let big = resolve(fs, &format!("/{mark}-dir/{mark}-big"));
    for (name, n) in [("user.small", 40), ("user.large", 90_000)] {
        let value = fs.read_xattr(big, name, 1 << 20).unwrap().expect(name);
        assert_eq!(value.len(), n);
        assert!(value.starts_with(mark.as_bytes()), "{name}");
    }
    let clone = resolve(fs, "/clone");
    assert_eq!(
        fs.read_xattr(clone, "user.shifted", 1 << 20)
            .unwrap()
            .expect("the cloned attribute"),
        shifted_bytes(SHIFTED_XATTR)
    );
}

/// The blocks of `t` that hold `needle` in plain.
fn plain_blocks(t: &Arc<Sparse>, needle: &str) -> Vec<u64> {
    t.populated()
        .into_iter()
        .filter(|(_, b)| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
        .map(|(paddr, _)| paddr)
        .collect()
}

#[test]
fn a_locked_volume_needs_its_password_or_recovery_key() {
    let t = fixture();
    let w = mounted(&t);
    assert!(w.volumes()[0].locked);
    assert!(w.volumes()[0].refusal.is_some());
    assert!(matches!(w.volume(0), Err(Error::ReadOnly { .. })));
    assert!(matches!(w.unlock(0, "wrong"), Err(Error::WrongPassword)));
    assert!(matches!(w.volume(0), Err(Error::ReadOnly { .. })));
    assert!(w.unlock(7, "correct horse").is_err());
    // A locked volume is never reported clean: its files were not looked at.
    let report = w.check().unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.unchecked.len(), 1);
    assert!(!report.is_clean());
    // The writer itself will not touch it without the key.
    let mut raw = ContainerWriter::open(t.clone()).unwrap();
    let refused = raw.operate(VOLUME, NOW, |op| {
        op.create_dir(NodeId(2), "x", None, &NewTimes::default())
    });
    assert!(
        matches!(refused, Err(Error::ReadOnly { .. })),
        "{refused:?}"
    );
    t.clear_log();
    let recovery = Secrets::default().recovery.unwrap();
    let v = w.unlock(0, &recovery.to_lowercase()).unwrap();
    assert!(v.writer().is_some());
    assert!(t.log().is_empty(), "unlocking wrote to the disk");
    assert!(w.volume(0).is_ok());
    assert!(w.check().unwrap().is_clean());
}

#[test]
fn every_operation_is_encrypted_and_reads_back_after_a_fresh_unlock() {
    let t = fixture();
    let keys = (0..crate::write::testkit::FIXTURE_BLOCKS)
        .filter(|&p| t.block(p) != vec![0u8; BS])
        .collect::<Vec<_>>();
    assert!(!keys.is_empty());
    let w = mounted(&t);
    w.unlock(0, &Secrets::default().password).unwrap();
    let nx = crate::container::Container::open(t.clone()).unwrap();
    let (bag, _) = nx.superblock.keylocker;
    let (ranges, read) =
        crate::crypt::key_ranges(&nx.blocks, nx.superblock.keylocker, &nx.superblock.uuid);
    assert!(read);
    assert_eq!(ranges.len(), 2);
    let before: Vec<_> = [bag - 1, bag].iter().map(|&p| t.block(p)).collect();
    let files = write_everything(&w, "zq7mark");
    let report = w.check().unwrap();
    assert!(report.is_clean(), "{:?}", report.errors);
    read_back(&*w.volume(0).unwrap(), "zq7mark", &files);
    w.close().unwrap();
    // Nothing written is on the disk in plain: names, contents, attributes,
    // link targets.
    assert_eq!(plain_blocks(&t, "zq7mark"), Vec::<u64>::new());
    // The keys were not touched.
    let after: Vec<_> = [bag - 1, bag].iter().map(|&p| t.block(p)).collect();
    assert!(before == after, "a keybag changed");
    // A fresh unlock from the disk reads the same.
    read_back(&*unlocked(&t), "zq7mark", &files);
}

/// The control for the scan above: the same writes on a plain volume are
/// there to be found.
#[test]
fn the_plaintext_scan_finds_a_plain_volume_s_writes() {
    let t = Sparse::fixture();
    let w = mounted(&t);
    let v = w.volume(0).unwrap();
    let data = b"zq7mark-data ".repeat(1000);
    v.writer()
        .unwrap()
        .create_file(
            v.root(),
            "zq7mark-name",
            &mut &data[..],
            data.len() as u64,
            &NewTimes::default(),
            &mut go(),
        )
        .unwrap();
    w.close().unwrap();
    assert!(plain_blocks(&t, "zq7mark-data").len() >= 3);
    assert!(!plain_blocks(&t, "zq7mark-name").is_empty());
}

#[test]
fn filling_the_disk_never_takes_the_keys() {
    let t = fixture();
    let w = mounted(&t);
    let v = w.unlock(0, &Secrets::default().password).unwrap();
    let wr = v.writer().unwrap();
    let (bag, _) = crate::container::Container::open(t.clone())
        .unwrap()
        .superblock
        .keylocker;
    let before = [t.block(bag - 1), t.block(bag)];
    let chunk = vec![0x77u8; 4 << 20];
    let mut made = 0u32;
    let mut len = chunk.len();
    // Until not even one block fits.
    while len >= BS {
        match wr.create_file(
            v.root(),
            &format!("f{made}"),
            &mut &chunk[..len],
            len as u64,
            &NewTimes::default(),
            &mut go(),
        ) {
            Ok(_) => made += 1,
            Err(Error::NoSpace { .. }) => len /= 2,
            Err(e) => panic!("{e}"),
        }
    }
    assert!(made > 5);
    assert!(
        [t.block(bag - 1), t.block(bag)] == before,
        "a keybag changed"
    );
    assert!(w.check().unwrap().is_clean());
}

#[test]
fn a_failed_transaction_keeps_the_volume_unlocked() {
    let t = fixture();
    let mut w = ContainerWriter::open(t.clone()).unwrap();
    let cipher = crate::crypt::cipher_of(t.clone(), 0, "correct horse").unwrap();
    w.unlock(VOLUME, cipher).unwrap();
    w.abort().unwrap();
    w.operate(VOLUME, NOW, |op| {
        op.create_dir(NodeId(2), "after", None, &NewTimes::default())
    })
    .unwrap();
    w.commit(false).unwrap();
    assert!(unlocked(&t).lookup(NodeId(2), "after").unwrap().is_some());
}

#[test]
fn a_volume_without_a_usable_encryption_record_is_not_written() {
    use crate::write::btree::PutMode;
    use crate::write::encrypted::CRYPTO_SW_ID;
    use crate::write::recs::{T_CRYPTO_STATE, key};
    for damaged in [None, Some([0u8; 24].to_vec()), Some(vec![1, 0, 0])] {
        let t = fixture();
        let cipher = crate::crypt::cipher_of(t.clone(), 0, "correct horse").unwrap();
        let mut w = ContainerWriter::open(t.clone()).unwrap();
        w.unlock(VOLUME, cipher.clone()).unwrap();
        w.operate(VOLUME, NOW, |op| {
            let k = key(CRYPTO_SW_ID, T_CRYPTO_STATE);
            match &damaged {
                Some(value) => op.fs_put(&k, value, PutMode::Replace),
                None => op.fs_remove(&k).map(|_| ()),
            }
        })
        .unwrap();
        w.commit(false).unwrap();
        drop(w);
        let w = mounted(&t);
        t.clear_log();
        let refused = w.unlock(0, "correct horse");
        assert!(
            matches!(&refused, Err(Error::ReadOnly { reason }) if reason.contains("encryption record")),
            "{damaged:?}"
        );
        assert!(t.log().is_empty());
        let report = crate::check::check_with(
            t.clone(),
            &std::collections::BTreeMap::from([(VOLUME, cipher)]),
        )
        .unwrap();
        assert!(!report.errors.is_empty(), "{damaged:?}");
    }
}

/// A volume without `APFS_FS_ONEKEY` keeps its keys in a Mac's Secure
/// Enclave: it is refused for reading and writing, and nothing is written.
#[test]
fn a_volume_with_per_file_keys_is_refused() {
    let t = fixture();
    let nx = crate::container::Container::open(t.clone()).unwrap();
    let oid = nx.superblock.fs_oids[0];
    let paddr = nx
        .omap
        .lookup(&nx.blocks, oid, nx.xid())
        .unwrap()
        .unwrap()
        .paddr;
    let mut block = t.block(paddr);
    // `apfs_fs_flags` at 264: clear the one-key bit and seal the block again.
    let flags = u64::from_le_bytes(block[264..272].try_into().unwrap()) & !0x8;
    block[264..272].copy_from_slice(&flags.to_le_bytes());
    crate::object::seal(&mut block);
    t.set_block(paddr, &block);
    t.clear_log();
    let w = mounted(&t);
    let refusal = w.volumes()[0].refusal.clone().unwrap();
    assert!(refusal.contains("only be unlocked on the Mac"), "{refusal}");
    let refused = w.unlock(0, "correct horse");
    assert!(
        matches!(&refused, Err(Error::ReadOnly { reason }) if reason.contains("only be unlocked on the Mac")),
        "refused for another reason"
    );
    assert!(matches!(w.volume(0), Err(Error::ReadOnly { .. })));
    assert!(t.log().is_empty(), "something was written");
}

#[test]
fn keys_the_free_space_map_calls_free_refuse_the_container() {
    let t = fixture();
    // Every superblock points the keylocker at a block nothing uses.
    for (paddr, mut block) in t.populated() {
        if &block[32..36] == b"NXSB" {
            block[1296..1304].copy_from_slice(&16_000u64.to_le_bytes());
            crate::object::seal(&mut block);
            t.set_block(paddr, &block);
        }
    }
    t.clear_log();
    let refused = mount_writable(t.clone(), WriteOptions::default());
    assert!(matches!(refused, Err(Error::ReadOnly { .. })));
    // A wild range is refused the same way, not followed.
    for (paddr, mut block) in t.populated() {
        if &block[32..36] == b"NXSB" {
            block[1296..1304].copy_from_slice(&u64::MAX.to_le_bytes());
            crate::object::seal(&mut block);
            t.set_block(paddr, &block);
        }
    }
    assert!(mount_writable(t.clone(), WriteOptions::default()).is_err());
    assert!(t.log().is_empty());
}

/// Writes to a copy of the published sample (a volume macOS made) and saves it
/// for the outside reader. Run with `ATLAS_APFS_SAMPLE=<apfs_encrypted.dmg>
/// ATLAS_APFS_OUT=<folder> cargo test --lib written_sample -- --ignored --nocapture`.
#[test]
#[ignore = "needs ATLAS_APFS_SAMPLE and ATLAS_APFS_OUT"]
fn written_sample_reads_back_and_is_saved() {
    let path = std::env::var("ATLAS_APFS_SAMPLE").expect("ATLAS_APFS_SAMPLE");
    let out = std::path::PathBuf::from(std::env::var("ATLAS_APFS_OUT").expect("ATLAS_APFS_OUT"));
    let image = std::fs::read(path).unwrap();
    // The container starts at LBA 40 and is 8,112 sectors long.
    let container = &image[40 * 512..(40 + 8112) * 512];
    let t = Sparse::new((container.len() / BS) as u64);
    for (i, block) in container.as_chunks::<BS>().0.iter().enumerate() {
        t.set_block(i as u64, block);
    }
    let w = mounted(&t);
    println!("{:?}", w.volumes());
    let v = w.unlock(0, "apfs-TEST").unwrap();
    let report = w.check().unwrap();
    assert!(report.is_clean(), "before writing: {report:?}");
    let wr = v.writer().unwrap();
    let none = NewTimes::default();
    let root = v.root();
    let dir = wr.create_dir(root, "atlas", &none).unwrap();
    let data = shifted_bytes(200_000);
    let f = wr
        .create_file(
            dir,
            "new.bin",
            &mut &data[..],
            data.len() as u64,
            &none,
            &mut go(),
        )
        .unwrap();
    wr.write_xattr(f, "user.atlas", &mut &data[..50_000], 50_000, &mut go())
        .unwrap();
    let old = resolve(&*v, "/passwords.txt");
    wr.clone_file(old, dir, "passwords-clone.txt").unwrap();
    let new = b"place,user,password\nnowhere,nobody,nothing\n".repeat(200);
    wr.overwrite(old, &mut &new[..], new.len() as u64, &none, &mut go())
        .unwrap();
    let other = resolve(&*v, "/a_directory/another_file");
    wr.rename(other, dir, "moved_file").unwrap();
    let a_file = resolve(&*v, "/a_directory/a_file");
    wr.remove(a_file).unwrap();
    w.commit().unwrap();
    let report = w.check().unwrap();
    assert!(report.is_clean(), "after writing: {report:?}");
    w.close().unwrap();

    let VolumeState::Locked(locked) = crate::mount(t.clone()).unwrap().remove(0).state else {
        panic!("not locked");
    };
    let fs = locked.unlock("apfs-TEST").unwrap();
    assert_eq!(
        content(&*fs, resolve(&*fs, "/atlas/new.bin"), Stream::Data),
        data
    );
    assert_eq!(
        content(&*fs, resolve(&*fs, "/passwords.txt"), Stream::Data),
        new
    );
    assert_eq!(
        content(&*fs, resolve(&*fs, "/atlas/moved_file"), Stream::Data),
        b"This is another file.\n"
    );
    assert_eq!(
        content(
            &*fs,
            resolve(&*fs, "/atlas/passwords-clone.txt"),
            Stream::Data
        )
        .len(),
        116
    );
    t.dump(&out.join("sample-written.apfs")).unwrap();
}

/// What encrypting costs a copy: 40 MiB into a file on the encrypted fixture
/// and on the plain one, both in memory. Run with
/// `cargo test --release --lib encrypted_copy_throughput -- --ignored --nocapture`.
#[test]
#[ignore = "a timing, for release builds"]
fn encrypted_copy_throughput() {
    let data = vec![0x5A_u8; 40 << 20];
    for (what, t) in [("plain", Sparse::fixture()), ("encrypted", fixture())] {
        let w = mounted(&t);
        if w.volumes()[0].locked {
            w.unlock(0, &Secrets::default().password).unwrap();
        }
        let v = w.volume(0).unwrap();
        let mut best = f64::MAX;
        for i in 0..5 {
            let started = std::time::Instant::now();
            let node = v
                .writer()
                .unwrap()
                .create_file(
                    v.root(),
                    "copy",
                    &mut &data[..],
                    data.len() as u64,
                    &NewTimes::default(),
                    &mut go(),
                )
                .unwrap();
            best = best.min(started.elapsed().as_secs_f64());
            v.writer().unwrap().remove(node).unwrap();
            for _ in 0..2 {
                w.commit().unwrap();
                v.writer()
                    .unwrap()
                    .create_dir(v.root(), &format!("d{i}"), &NewTimes::default())
                    .map(|d| v.writer().unwrap().remove(d))
                    .unwrap()
                    .unwrap();
            }
        }
        println!(
            "{what}: 40 MiB in {:.1} ms, {:.0} MiB/s",
            best * 1000.0,
            40.0 / best
        );
    }
    let cipher = crate::crypt::VolumeCipher::new(&crate::crypt::testkit::VEK, 4096, 1).unwrap();
    let mut data = vec![0x5A_u8; 256 << 20];
    // One thread: a sector at a time, which never takes the threaded path.
    let one_thread = |data: &mut [u8], f: &dyn Fn(u64, &mut [u8])| {
        let started = std::time::Instant::now();
        for (i, sector) in data.chunks_mut(512).enumerate() {
            f(i as u64, sector);
        }
        256.0 / started.elapsed().as_secs_f64()
    };
    println!(
        "AES-128-XTS encryption, one thread: {:.0} MiB/s",
        one_thread(&mut data, &|i, s| cipher.encrypt(i, s))
    );
    println!(
        "AES-128-XTS decryption, one thread: {:.0} MiB/s",
        one_thread(&mut data, &|i, s| cipher.decrypt(i, s))
    );
    // Up to four threads: 2 MiB at a time, as the writer and the reader hand it over.
    let split = |data: &mut [u8], f: &dyn Fn(u64, &mut [u8])| {
        let started = std::time::Instant::now();
        for (i, chunk) in data.chunks_mut(2 << 20).enumerate() {
            f(i as u64 * 4096, chunk);
        }
        256.0 / started.elapsed().as_secs_f64()
    };
    println!(
        "AES-128-XTS encryption, 2 MiB buffers (up to 4 threads): {:.0} MiB/s",
        split(&mut data, &|i, s| cipher.encrypt(i, s))
    );
    println!(
        "AES-128-XTS decryption, 2 MiB buffers (up to 4 threads): {:.0} MiB/s",
        split(&mut data, &|i, s| cipher.decrypt(i, s))
    );
}

/// Saves a written encrypted fixture and a list of what it holds, for the
/// outside reader. Run with `ATLAS_APFS_OUT=<folder> cargo test --lib
/// written_fixture -- --ignored`.
#[test]
#[ignore = "needs ATLAS_APFS_OUT"]
fn written_fixture_is_saved() {
    use sha2::{Digest, Sha256};
    let out = std::path::PathBuf::from(std::env::var("ATLAS_APFS_OUT").expect("ATLAS_APFS_OUT"));
    let t = fixture();
    let w = mounted(&t);
    w.unlock(0, &Secrets::default().password).unwrap();
    let files = write_everything(&w, "zq7mark");
    assert!(w.check().unwrap().is_clean());
    w.close().unwrap();
    let list: String = files
        .iter()
        .map(|(path, data)| {
            let sum: String = Sha256::digest(data)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("{sum} {} {path}\n", data.len())
        })
        .collect();
    t.dump(&out.join("fixture-written.apfs")).unwrap();
    std::fs::write(out.join("fixture-written.files"), list).unwrap();
}
