// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The containers the Mac run checks (`tools/y3/mac-check.sh` in Disk Atlas): the writer
//! makes a few containers with folders, files, a symbolic link, a hard link, extended
//! attributes and a clone, and an `.expect.json` beside each that lists what the reader
//! finds in it (one entry a line: path, size, POSIX `cksum`). The Mac side lists its own
//! mount the same way and compares. Run by hand, with the folder in `ATLAS_APFS_MAC_OUT`.

use std::fmt::Write as _;
use std::sync::Arc;

use atlas_fs_core::fs::{
    DirBatch, DirProgress, FileSystem, LinkKind, NewTimes, NodeId, NodeKind, Stream, VolumeState,
};
use atlas_fs_core::io::block::BlockSource;

use super::mount::{WriteOptions, mount_writable};
use super::testkit::{Sparse, apfsck};

/// POSIX `cksum` (the CRC of `cksum(1)`: polynomial 0x04C11DB7, then the length).
pub(crate) fn posix_cksum(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = (i as u32) << 24;
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 {
                (c << 1) ^ 0x04C1_1DB7
            } else {
                c << 1
            };
        }
        *slot = c;
    }
    let mut crc = 0u32;
    let mut feed = |b: u8| {
        crc = (crc << 8) ^ table[usize::from((crc >> 24) as u8 ^ b)];
    };
    data.iter().copied().for_each(&mut feed);
    let mut len = data.len() as u64;
    while len != 0 {
        feed((len & 0xFF) as u8);
        len >>= 8;
    }
    !crc
}

/// One line per entry, sorted: `{"path":"a/b","kind":"file","size":3,"cksum":123}`.
pub(crate) fn expect_lines(fs: &dyn FileSystem) -> Vec<String> {
    let mut lines = Vec::new();
    let mut stack: Vec<(NodeId, String)> = vec![(fs.root(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(mut stream) = fs.read_dir(dir) else {
            continue;
        };
        let mut batch = DirBatch::new();
        loop {
            batch.clear();
            let Ok(progress) = stream.next_batch(&mut batch, 256) else {
                break;
            };
            for e in batch.iter() {
                let path = format!("{prefix}{}", e.name);
                match e.kind {
                    NodeKind::Directory => {
                        lines.push(format!(r#"{{"path":"{path}","kind":"dir"}}"#));
                        stack.push((e.node, format!("{path}/")));
                    }
                    NodeKind::File => {
                        let mut data = Vec::new();
                        if let Ok(src) = fs.open(e.node, Stream::Data) {
                            data = vec![0u8; src.len() as usize];
                            let _ = src.read_at(0, &mut data);
                        }
                        lines.push(format!(
                            r#"{{"path":"{path}","kind":"file","size":{},"cksum":{}}}"#,
                            data.len(),
                            posix_cksum(&data)
                        ));
                    }
                    _ => lines.push(format!(r#"{{"path":"{path}","kind":"other"}}"#)),
                }
            }
            if progress == DirProgress::Done {
                break;
            }
        }
    }
    lines.sort();
    lines
}

/// `.expect.json`: the volume name and the entries, a line each.
pub(crate) fn expect_json(volume: &str, lines: &[String]) -> String {
    let mut out = format!("{{\"volume\":\"{volume}\",\"entries\":[\n");
    for (i, line) in lines.iter().enumerate() {
        let comma = if i + 1 == lines.len() { "" } else { "," };
        let _ = writeln!(out, "{line}{comma}");
    }
    out.push_str("]}\n");
    out
}

fn sample(target: &Arc<Sparse>, big: bool) {
    let w = mount_writable(target.clone(), WriteOptions::default()).expect("mounts");
    let v = w.volume(0).expect("writable");
    let wr = v.writer().expect("write side");
    let t = NewTimes::default();
    let root = v.root();
    let docs = wr.create_dir(root, "Documents", &t).expect("folder");
    let deep = wr.create_dir(docs, "Deep folder", &t).expect("folder");
    let file = |parent: NodeId, name: &str, bytes: &[u8]| {
        wr.create_file(
            parent,
            name,
            &mut &bytes[..],
            bytes.len() as u64,
            &t,
            &mut |_| std::ops::ControlFlow::Continue(()),
        )
        .expect("file")
    };
    let hello = file(docs, "hello.txt", b"hello from Disk Atlas\n");
    file(deep, "empty", b"");
    file(root, "caf\u{e9}.txt", b"unicode name\n");
    wr.link(hello, deep, "hello link").expect("hard link");
    wr.create_link(
        docs,
        "symlink",
        "hello.txt",
        LinkKind::Symlink { directory: false },
        &t,
    )
    .expect("symlink");
    let note = b"a note";
    wr.write_xattr(hello, "user.note", &mut &note[..], 6, &mut |_| {
        std::ops::ControlFlow::Continue(())
    })
    .expect("xattr");
    wr.clone_file(hello, root, "hello clone.txt")
        .expect("clone");
    if big {
        // Many files: file-system tree nodes split.
        for i in 0..400u32 {
            file(
                deep,
                &format!("file {i:04}"),
                format!("content {i}\n").as_bytes(),
            );
        }
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        file(root, "data.bin", &data);
    }
    w.close().expect("closes");
}

/// Writes the Mac queue into `ATLAS_APFS_MAC_OUT` (one image and its `.expect.json` each);
/// `apfsck` must be silent on each.
#[test]
#[ignore = "writes the Mac queue; needs ATLAS_APFS_MAC_OUT (and WSL's apfsck)"]
fn write_the_mac_queue() {
    let out = std::env::var("ATLAS_APFS_MAC_OUT").expect("ATLAS_APFS_MAC_OUT");
    let out = std::path::Path::new(&out);
    std::fs::create_dir_all(out).expect("folder");
    for (name, big) in [("a7-small", false), ("a7-big", true)] {
        let target = Sparse::fixture();
        sample(&target, big);
        let image = out.join(format!("{name}.img"));
        target.dump(&image).expect("dump");
        let report = super::mount::mount_writable(target.snapshot(), WriteOptions::default())
            .expect("mounts again")
            .check()
            .expect("checks");
        assert!(report.is_clean(), "{report:?}");
        let source: Arc<dyn BlockSource> = target.snapshot();
        let volumes = crate::mount(source).expect("reads");
        let VolumeState::Ready(fs) = &volumes[0].state else {
            panic!("the volume does not mount");
        };
        let lines = expect_lines(fs.as_ref());
        assert!(lines.len() >= 8);
        std::fs::write(
            out.join(format!("{name}.expect.json")),
            expect_json(&volumes[0].name, &lines),
        )
        .expect("expect");
        let said = apfsck(&image);
        assert!(said.is_empty(), "apfsck said: {said}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cksum_matches_the_posix_tool() {
        // `printf 'abc' | cksum` -> 1219131554 3; `printf '' | cksum` -> 4294967295 0.
        assert_eq!(posix_cksum(b"abc"), 1_219_131_554);
        assert_eq!(posix_cksum(b""), 4_294_967_295);
    }

    #[test]
    fn the_sample_container_lists_what_was_written() {
        let target = Sparse::fixture();
        sample(&target, false);
        let source: Arc<dyn BlockSource> = target.snapshot();
        let volumes = crate::mount(source).unwrap();
        let VolumeState::Ready(fs) = &volumes[0].state else {
            panic!("no volume");
        };
        let lines = expect_lines(fs.as_ref());
        assert!(lines.iter().any(|l| l.contains("Documents/hello.txt")));
        assert!(lines.iter().any(|l| l.contains("hello clone.txt")));
        assert!(lines.iter().any(|l| l.contains("Deep folder/hello link")));
        assert!(lines.iter().any(|l| l.contains("caf\u{e9}.txt")));
    }
}
