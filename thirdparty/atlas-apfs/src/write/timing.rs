// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Timings for rule 11 (Y3 A7): open a container for writing, the reader's open for
//! comparison, a copy that lists the folder after every file (the volume commits before
//! every read), the same files in one batch, and the checker. Run by hand in release on
//! local images (`ATLAS_APFS_TIME_IMGS`, a list of paths separated by `;`, each a copy the
//! test may write):
//! `cargo test --release --lib write::timing -- --ignored --nocapture`.

#![allow(clippy::print_stdout)]

use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Instant;

use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NewTimes};
use atlas_fs_core::io::block::BlockSource;
use atlas_fs_core::io::file::FileTarget;

use super::mount::{WriteOptions, mount_writable};

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn list_count(fs: &dyn FileSystem, dir: atlas_fs_core::fs::NodeId) -> usize {
    let mut stream = fs.read_dir(dir).expect("lists");
    let mut batch = DirBatch::new();
    let mut n = 0;
    loop {
        batch.clear();
        let progress = stream.next_batch(&mut batch, 1024).expect("batch");
        n += batch.iter().count();
        if progress == DirProgress::Done {
            return n;
        }
    }
}

#[test]
#[ignore = "timings; needs ATLAS_APFS_TIME_IMGS"]
fn time_open_copy_and_check() {
    let imgs = std::env::var("ATLAS_APFS_TIME_IMGS").expect("ATLAS_APFS_TIME_IMGS");
    for path in imgs.split(';').filter(|p| !p.is_empty()) {
        let target = Arc::new(FileTarget::open(std::path::Path::new(path)).expect("opens"));
        let t = Instant::now();
        let w = mount_writable(target.clone(), WriteOptions::default()).expect("mounts");
        let open_ms = ms(t);
        let t = Instant::now();
        let source: Arc<dyn BlockSource> = target.clone();
        let _ = crate::mount(source).expect("reads");
        let reader_ms = ms(t);

        let v = w.volume(0).expect("volume");
        let wr = v.writer().expect("writer");
        let times = NewTimes::default();
        let tag = std::process::id();
        let root = v.root();
        let folder = wr
            .create_dir(root, &format!("bench-{tag}"), &times)
            .expect("folder");
        let n = 300usize;
        let body = [7u8; 600];
        // A listing after every file: the volume commits before each read.
        let t = Instant::now();
        for i in 0..n {
            wr.create_file(
                folder,
                &format!("a{i:04}"),
                &mut &body[..],
                body.len() as u64,
                &times,
                &mut |_| ControlFlow::Continue(()),
            )
            .expect("file");
            assert_eq!(list_count(&*v, folder), i + 1);
        }
        let listed_ms = ms(t);
        // The same number of files in one batch, one listing at the end.
        let folder2 = wr
            .create_dir(root, &format!("batch-{tag}"), &times)
            .expect("folder");
        let t = Instant::now();
        wr.batch(&mut |w2| {
            for i in 0..n {
                w2.create_file(
                    folder2,
                    &format!("b{i:04}"),
                    &mut &body[..],
                    body.len() as u64,
                    &times,
                    &mut |_| ControlFlow::Continue(()),
                )?;
            }
            Ok(())
        })
        .expect("batch");
        let batch_ms = ms(t);
        assert_eq!(list_count(&*v, folder2), n);
        // The space manager's own loops: allocating a large file's blocks and freeing them.
        // The write includes the medium; the removal is bitmap work and one commit.
        if std::fs::metadata(path).expect("metadata").len() >= 1 << 30 {
            use std::io::Read as _;
            let big = 256u64 << 20;
            let t = Instant::now();
            let node = wr
                .create_file(
                    root,
                    &format!("big-{tag}"),
                    &mut std::io::repeat(1).take(big),
                    big,
                    &times,
                    &mut |_| ControlFlow::Continue(()),
                )
                .expect("big file");
            let write_ms = ms(t);
            let t = Instant::now();
            wr.batch(&mut |w2| w2.remove(node)).expect("removes");
            println!(
                "TIMING {path}: 256 MiB written {write_ms:.0} ms, removed {:.1} ms",
                ms(t)
            );
        }
        // One plain listing of a folder after the commit.
        let t = Instant::now();
        let _ = list_count(&*v, folder);
        let list_ms = ms(t);
        let t = Instant::now();
        let report = w.check().expect("checks");
        let check_ms = ms(t);
        assert!(report.is_clean(), "{report:?}");
        println!(
            "TIMING {path}: open {open_ms:.1} ms, reader open {reader_ms:.1} ms, \
             {n} files with a listing after each {listed_ms:.0} ms ({:.2} ms a file), \
             {n} files in a batch {batch_ms:.0} ms ({:.2} ms a file), one listing {list_ms:.2} ms, \
             check {check_ms:.0} ms",
            listed_ms / n as f64,
            batch_ms / n as f64,
        );
        w.close().expect("closes");
    }
}
