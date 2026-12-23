// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Unlocking: the built encrypted container against its plain original,
//! damaged and hostile keybags, and (ignored) the published sample.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::keybag::{Keybag, TAG_VOLUME_UNLOCK_RECORDS, TYPE_VOLUME_KEYBAG};
use super::keywrap;
use super::testkit::{Secrets, encrypt, write_keybag};
use super::unlock::recovery_key;
use crate::test_container::{BS, BuiltContainer, ContainerBuilder, standard_volume};
use atlas_fs_core::error::Error;
use atlas_fs_core::fs::{
    DirBatch, DirProgress, FileSystem, LockedVolume, NodeKind, Stream, VolumeState,
};
use atlas_fs_core::io::block::MemSource;
use atlas_luks::kdf::{Hash, pbkdf2};

fn built() -> BuiltContainer {
    ContainerBuilder::new()
        .volumes(vec![standard_volume("Secret", 0)])
        .free_blocks(4)
        .build()
}

fn first_state(image: Vec<u8>) -> VolumeState {
    crate::mount(Arc::new(MemSource::new(image)))
        .unwrap()
        .remove(0)
        .state
}

fn locked(image: Vec<u8>) -> Arc<dyn LockedVolume> {
    match first_state(image) {
        VolumeState::Locked(locked) => locked,
        VolumeState::Failed(e) => panic!("failed: {e}"),
        _ => panic!("not locked"),
    }
}

fn plain(built: &BuiltContainer) -> Arc<dyn FileSystem> {
    match first_state(built.image.clone()) {
        VolumeState::Ready(fs) => fs,
        _ => panic!("the plain volume should mount"),
    }
}

/// Every file's data and resource fork and every attribute, by path.
fn everything(fs: &dyn FileSystem) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(fs.root(), String::new())];
    while let Some((dir, path)) = stack.pop() {
        let mut listing = fs.read_dir(dir).unwrap();
        loop {
            let mut batch = DirBatch::new();
            let progress = listing.next_batch(&mut batch, 64).unwrap();
            for entry in batch.iter() {
                let path = format!("{path}/{}", entry.name);
                for x in fs.xattrs(entry.node).unwrap() {
                    let value = fs.read_xattr(entry.node, &x.name, 1 << 20).unwrap();
                    out.insert(format!("{path}@{}", x.name), value.unwrap());
                }
                if entry.kind == NodeKind::Directory {
                    stack.push((entry.node, path));
                    continue;
                }
                for stream in [Stream::Data, Stream::Resource] {
                    let source = match fs.open(entry.node, stream) {
                        Ok(source) => source,
                        Err(Error::NoSuchStream { .. }) => continue,
                        Err(e) => panic!("{path}: {e}"),
                    };
                    let mut data = vec![0; source.len() as usize];
                    source.read_at(0, &mut data).unwrap();
                    // Ranges that start and end inside a data unit.
                    for (from, len) in [(1usize, 1usize), (500, 40), (511, 1026), (4090, 4200)] {
                        if from + len <= data.len() {
                            let mut part = vec![0; len];
                            source.read_at(from as u64, &mut part).unwrap();
                            assert_eq!(part, data[from..from + len], "{path} at {from}");
                        }
                    }
                    out.insert(format!("{path}:{stream:?}"), data);
                }
            }
            if progress == DirProgress::Done {
                break;
            }
        }
    }
    out
}

#[test]
fn an_encrypted_volume_opens_with_its_password_and_reads_like_the_plain_one() {
    let built = built();
    let image = encrypt(&built, &Secrets::default());
    let content: Vec<u8> = (0..20_000u32).map(|i| (i * 7 % 253) as u8).collect();
    assert!(
        built.image.windows(512).any(|w| w == &content[..512]),
        "the plain image holds the content"
    );
    assert!(!image.windows(512).any(|w| w == &content[..512]));

    let locked = locked(image);
    assert_eq!(locked.hint().as_deref(), Some("the usual one"));
    assert!(matches!(
        locked.unlock("correct horsf"),
        Err(Error::WrongPassword)
    ));
    assert!(matches!(locked.unlock(""), Err(Error::WrongPassword)));
    let fs = locked.unlock("correct horse").unwrap();
    let expected = everything(plain(&built).as_ref());
    assert!(expected.len() > 15);
    assert_eq!(everything(fs.as_ref()), expected);

    // No raw extents are offered: the container's bytes are not the file's.
    let docs = fs.lookup(fs.root(), "Documents").unwrap().unwrap();
    let big = fs.lookup(docs, "big.bin").unwrap().unwrap();
    assert!(fs.extents(big, Stream::Data).unwrap().is_empty());
    let mut seen = 0;
    let summary = fs
        .scan(&mut |_| {
            seen += 1;
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(summary.entries, seen);
    assert!(seen > 15);
}

#[test]
fn a_recovery_key_opens_the_volume_however_it_is_typed() {
    let image = encrypt(&built(), &Secrets::default());
    let locked = locked(image);
    for typed in [
        "ABCD-EFGH-JKLM-NPQR-STUV-WXYZ",
        "abcdefghjklmnpqrstuvwxyz",
        " abcd efgh jklm npqr stuv wxyz ",
    ] {
        assert!(locked.unlock(typed).is_ok(), "{typed}");
    }
    assert!(matches!(
        locked.unlock("ABCD-EFGH-JKLM-NPQR-STUV-WXYA"),
        Err(Error::WrongPassword)
    ));
    assert_eq!(recovery_key("abcd"), None);
    assert_eq!(recovery_key("abcd-efgh-jklm-npqr-stuv-wxy!"), None);
    assert_eq!(recovery_key(&"a".repeat(200)), None);
}

/// No published sample has either: these hold the choices to the published
/// notes (the flag sizes the password key; both forms of a recovery key).
#[test]
fn the_corestorage_flag_and_an_unhyphenated_recovery_record_are_honoured() {
    use super::blob::encode;
    use super::unlock::PERSONAL_RECOVERY_UUID;
    let image = encrypt(&built(), &Secrets::default());
    let bag = (image.len() / BS - 2) as u64;
    let record = |who: [u8; 16], flags: u64, secret: &str, size: usize| {
        let mut derived = vec![0u8; size];
        pbkdf2(Hash::Sha256, secret.as_bytes(), &[3; 16], 10, &mut derived);
        let wrapped = keywrap::wrap(&derived, &[0x5C; 32]).unwrap();
        let blob = encode::kek_flagged(&who, flags, &wrapped, 10, &[3; 16]);
        (who, TAG_VOLUME_UNLOCK_RECORDS, blob)
    };
    let with = |entry| {
        let mut image = image.clone();
        write_keybag(&mut image, bag, &[0x11; 16], TYPE_VOLUME_KEYBAG, &[entry]);
        locked(image)
    };
    // A 128-bit password key opens a flagged record: the KEK (whole here) then
    // opens the volume key.
    let flagged = with(record([0x22; 16], 1 << 48, "old filevault", 16));
    assert!(flagged.unlock("old filevault").is_ok());
    let unflagged = with(record([0x22; 16], 0, "old filevault", 16));
    assert!(matches!(
        unflagged.unlock("old filevault"),
        Err(Error::WrongPassword)
    ));
    let plain = with(record(
        PERSONAL_RECOVERY_UUID,
        0,
        "ABCDEFGHJKLMNPQRSTUVWXYZ",
        32,
    ));
    assert!(plain.unlock("abcd-efgh-jklm-npqr-stuv-wxyz").is_ok());
}

#[test]
fn volumes_no_secret_can_open_are_failed_with_a_reason() {
    let built = built();
    let image = encrypt(&built, &Secrets::default());
    // Hardware encryption: the container is not flagged as software.
    let mut hardware = image.clone();
    for block in hardware.chunks_mut(BS) {
        if &block[32..36] == b"NXSB" {
            block[1264..1272].fill(0);
            crate::object::seal(block);
        }
    }
    assert!(matches!(
        first_state(hardware),
        VolumeState::Failed(Error::Unsupported(why)) if why.contains("Mac it came from")
    ));
    // Part-way through encrypting: nothing is read through the key.
    let mut rolling = image.clone();
    let volume = built.volume_paddrs[0] as usize * BS;
    rolling[volume + 976] = 9;
    crate::object::seal(&mut rolling[volume..volume + BS]);
    assert!(matches!(
        first_state(rolling),
        VolumeState::Failed(Error::Unsupported(why)) if why.contains("part-way")
    ));
    // A record asking for more key-derivation work than the cap is never run.
    let mut costly = image.clone();
    let blocks = costly.len() / BS;
    let record = super::blob::encode::kek(&[0x22; 16], &[0; 40], 30_000_000, &[1; 16]);
    write_keybag(
        &mut costly,
        (blocks - 2) as u64,
        &[0x11; 16],
        TYPE_VOLUME_KEYBAG,
        &[([0x22; 16], TAG_VOLUME_UNLOCK_RECORDS, record)],
    );
    assert!(matches!(
        locked(costly).unlock("correct horse"),
        Err(Error::Unsupported(why)) if why.contains("key-derivation")
    ));
}

#[test]
fn damaged_keybags_are_errors() {
    let built = built();
    let image = encrypt(&built, &Secrets::default());
    let blocks = image.len() / BS;
    let uuid = [0x11u8; 16];
    // Either keybag overwritten, or its pointer wild.
    for paddr in [blocks - 1, blocks - 2] {
        let mut broken = image.clone();
        broken[paddr * BS + 100] ^= 1;
        assert!(matches!(
            first_state(broken),
            VolumeState::Failed(Error::Corrupt(_))
        ));
    }
    let mut wild = image.clone();
    for block in wild.chunks_mut(BS) {
        if &block[32..36] == b"NXSB" {
            block[1304..1312].copy_from_slice(&u64::MAX.to_le_bytes());
            crate::object::seal(block);
        }
    }
    assert!(matches!(
        first_state(wild),
        VolumeState::Failed(Error::Corrupt(_))
    ));
    // A volume keybag whose only record is not a wrapped key.
    let mut junk = image.clone();
    write_keybag(
        &mut junk,
        (blocks - 2) as u64,
        &uuid,
        TYPE_VOLUME_KEYBAG,
        &[(
            [0x22; 16],
            TAG_VOLUME_UNLOCK_RECORDS,
            vec![0x30, 0x82, 0xFF, 0xFF, 1],
        )],
    );
    assert!(matches!(
        first_state(junk),
        VolumeState::Failed(Error::Unsupported(_))
    ));
    // Every truncation of a locker parses or errors; so does every byte flip.
    let locker = super::testkit::locker(&[([1; 16], 3, vec![5; 100]), ([2; 16], 4, vec![6; 7])]);
    assert_eq!(Keybag::parse(&locker, 0).unwrap().entries.len(), 2);
    for len in 0..locker.len() {
        let _ = Keybag::parse(&locker[..len], 0);
    }
    for at in 0..16 {
        let mut bad = locker.clone();
        bad[at] = 0xFF;
        let _ = Keybag::parse(&bad, 0);
    }
    for (at, value) in [(2usize, 0xFFFFu16), (34, 512), (34, 400)] {
        let mut bad = locker.clone();
        bad[at..at + 2].copy_from_slice(&value.to_le_bytes());
        assert!(Keybag::parse(&bad, 0).is_err(), "{at} {value}");
    }
}

/// Opens the published dfvfs sample (`apfs_encrypted.dmg`, a raw GPT image
/// with the container at LBA 40). Run with
/// `ATLAS_APFS_SAMPLE=<path> cargo test --lib published_sample -- --ignored`.
#[test]
#[ignore = "needs ATLAS_APFS_SAMPLE"]
#[allow(clippy::print_stdout)]
fn published_sample_opens_with_its_password() {
    let path = std::env::var("ATLAS_APFS_SAMPLE").expect("ATLAS_APFS_SAMPLE");
    let image = std::fs::read(path).unwrap();
    let container = image[40 * 512..].to_vec();
    let locked = locked(container);
    assert!(matches!(
        locked.unlock("apfs-test"),
        Err(Error::WrongPassword)
    ));
    let fs = locked.unlock("apfs-TEST").unwrap();
    let all = everything(fs.as_ref());
    for (path, data) in &all {
        println!("{path} ({} bytes)", data.len());
    }
    assert!(
        all["/passwords.txt:Data"].starts_with(b"place,user,password\nbank,joesmith,superrich\n")
    );
    assert_eq!(all["/passwords.txt:Data"].len(), 116);
    assert_eq!(
        all["/a_directory/a_file:Data"],
        b"This is a text file.\n\nWe should be able to parse it.\n"
    );
    assert_eq!(
        all["/a_directory/another_file:Data"],
        b"This is another file.\n"
    );
}

/// Decryption throughput of one thread. Run with
/// `cargo test --release --lib decrypt_throughput -- --ignored --nocapture`.
#[test]
#[ignore = "a timing, for release builds"]
#[allow(clippy::print_stdout)]
fn decrypt_throughput() {
    let cipher = super::cipher::VolumeCipher::new(&super::testkit::VEK, 4096, 1).unwrap();
    let mut data = vec![0x5A_u8; 256 << 20];
    let started = std::time::Instant::now();
    for (i, chunk) in data.chunks_mut(1 << 20).enumerate() {
        cipher.decrypt(i as u64 * 2048, chunk);
    }
    let seconds = started.elapsed().as_secs_f64();
    println!("AES-128-XTS: {:.0} MiB/s", 256.0 / seconds);
    assert_ne!(data[0], 0x5A);
}

/// A buffer big enough to be split over threads gives the bytes the sector
/// by sector loop gives, with an odd unit count and a first unit near the end
/// of the numbering.
#[test]
fn a_big_buffer_encrypts_the_same_on_several_threads() {
    let cipher = super::VolumeCipher::new(&super::testkit::VEK, 4096, 1).unwrap();
    let plain: Vec<u8> = (0..(3 << 20) + 512 * 5)
        .map(|i: usize| (i * 7 % 251) as u8)
        .collect();
    for first in [0u64, 12_345, u64::MAX - 3] {
        let mut split = plain.clone();
        cipher.encrypt(first, &mut split);
        let mut serial = plain.clone();
        for (i, sector) in serial.chunks_mut(512).enumerate() {
            cipher.encrypt(first.wrapping_add(i as u64), sector);
        }
        assert!(split == serial, "first unit {first}");
        cipher.decrypt(first, &mut split);
        assert!(split == plain, "round trip from unit {first}");
    }
}
