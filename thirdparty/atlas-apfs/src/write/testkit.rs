// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Test support for the writer: a sparse block target that logs every write
//! and flush (so a test can replay any prefix, a crash cut), and the
//! `mkapfs` 64 MiB container the tests start from.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::io::block::{BlockSource, BlockTarget, check_range};

pub(crate) const BS: usize = 4096;
/// A container made by `mkapfs -L T` (64 MiB, one volume, case-sensitive).
const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/mkapfs-64m.blocks");
pub(crate) const FIXTURE_BLOCKS: u64 = 16384;

/// One logged event of a target.
#[derive(Debug, Clone)]
pub(crate) enum Event {
    Write { paddr: u64, data: Vec<u8> },
    Flush,
}

struct State {
    blocks: HashMap<u64, Vec<u8>>,
    log: Vec<Event>,
    /// Fail every write after this many.
    fail_after: Option<usize>,
    writes: usize,
}

/// A sparse target: blocks never written read as zeros.
pub(crate) struct Sparse {
    total: u64,
    state: Mutex<State>,
}

impl Sparse {
    pub fn new(total: u64) -> Arc<Self> {
        Arc::new(Self {
            total,
            state: Mutex::new(State {
                blocks: HashMap::new(),
                log: Vec::new(),
                fail_after: None,
                writes: 0,
            }),
        })
    }

    /// The `mkapfs` fixture, expanded.
    pub fn fixture() -> Arc<Self> {
        let s = Self::new(FIXTURE_BLOCKS);
        for rec in FIXTURE.as_chunks::<{ 8 + BS }>().0 {
            let idx = u64::from_le_bytes(rec[..8].try_into().unwrap());
            s.state
                .lock()
                .unwrap()
                .blocks
                .insert(idx, rec[8..].to_vec());
        }
        s
    }

    /// The blocks that hold something, with their contents, in block order.
    pub fn populated(&self) -> Vec<(u64, Vec<u8>)> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut all: Vec<(u64, Vec<u8>)> =
            state.blocks.iter().map(|(k, v)| (*k, v.clone())).collect();
        all.sort_by_key(|(k, _)| *k);
        all
    }

    /// A copy of the current contents (without the log).
    pub fn snapshot(&self) -> Arc<Self> {
        let s = Self::new(self.total);
        s.state.lock().unwrap().blocks = self.state.lock().unwrap().blocks.clone();
        s
    }

    pub fn block(&self, paddr: u64) -> Vec<u8> {
        self.state
            .lock()
            .unwrap()
            .blocks
            .get(&paddr)
            .cloned()
            .unwrap_or_else(|| vec![0u8; BS])
    }

    pub fn set_block(&self, paddr: u64, data: &[u8]) {
        self.state
            .lock()
            .unwrap()
            .blocks
            .insert(paddr, data.to_vec());
    }

    pub fn log(&self) -> Vec<Event> {
        self.state.lock().unwrap().log.clone()
    }

    pub fn clear_log(&self) {
        self.state.lock().unwrap().log.clear();
    }

    /// Writes fail once `n` more writes have been made.
    pub fn fail_after(&self, n: usize) {
        let mut s = self.state.lock().unwrap();
        s.fail_after = Some(s.writes + n);
    }

    /// Writes work again.
    pub fn heal(&self) {
        self.state.lock().unwrap().fail_after = None;
    }

    /// Applies the writes of `events[..cut]` to a copy of `self` as it was
    /// before the logged events: the disk after a crash at that point.
    pub fn replay(base: &Arc<Self>, events: &[Event]) -> Arc<Self> {
        let s = base.snapshot();
        for e in events {
            if let Event::Write { paddr, data } = e {
                s.raw_write(paddr * BS as u64, data);
            }
        }
        s
    }

    fn raw_write(&self, offset: u64, buf: &[u8]) {
        let mut st = self.state.lock().unwrap();
        let mut at = offset;
        let mut rest = buf;
        while !rest.is_empty() {
            let blk = at / BS as u64;
            let within = (at % BS as u64) as usize;
            let n = rest.len().min(BS - within);
            let e = st.blocks.entry(blk).or_insert_with(|| vec![0u8; BS]);
            e[within..within + n].copy_from_slice(&rest[..n]);
            at += n as u64;
            rest = &rest[n..];
        }
    }
}

impl BlockSource for Sparse {
    fn len(&self) -> u64 {
        self.total * BS as u64
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_range(offset, buf.len(), self.len())?;
        let st = self.state.lock().unwrap();
        for (i, out) in buf.iter_mut().enumerate() {
            let at = offset + i as u64;
            *out = st
                .blocks
                .get(&(at / BS as u64))
                .map_or(0, |b| b[(at % BS as u64) as usize]);
        }
        Ok(())
    }
}

impl BlockTarget for Sparse {
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        check_range(offset, buf.len(), self.len())?;
        {
            let mut st = self.state.lock().unwrap();
            if st.fail_after.is_some_and(|n| st.writes >= n) {
                return Err(Error::unsupported("test target: write failed"));
            }
            st.writes += 1;
            if offset.is_multiple_of(BS as u64) && buf.len().is_multiple_of(BS) {
                st.log.push(Event::Write {
                    paddr: offset / BS as u64,
                    data: buf.to_vec(),
                });
            }
        }
        self.raw_write(offset, buf);
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        self.state.lock().unwrap().log.push(Event::Flush);
        Ok(())
    }
}

impl Sparse {
    /// Writes the whole target to `path` (zeros included) for the outside checker.
    pub fn dump(&self, path: &std::path::Path) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::File::create(path)?;
        f.set_len(self.total * BS as u64)?;
        let st = self.state.lock().unwrap();
        let mut keys: Vec<_> = st.blocks.keys().copied().collect();
        keys.sort_unstable();
        for k in keys {
            f.seek(SeekFrom::Start(k * BS as u64))?;
            f.write_all(&st.blocks[&k])?;
        }
        f.sync_all()
    }
}

/// Runs `apfsck` (WSL, Kali) on `path` under `X:\disk-atlas-testing`: any
/// output is a failure (it exits 0 after printing a complaint; measured in A2).
pub(crate) fn apfsck(path: &std::path::Path) -> String {
    let p = path.to_string_lossy().replace('\\', "/");
    let wsl = format!("/mnt/{}{}", p[..1].to_lowercase(), &p[2..]);
    let out = std::process::Command::new("wsl")
        .args(["-d", "kali-linux", "--", "apfsck", &wsl])
        .output()
        .expect("wsl runs");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Where the images for the outside checker go: inside WSL (reading a
/// 64 MiB file over the Windows drive share costs seconds, a sparse file
/// written over the WSL share costs milliseconds).
const WSL_DIR: &str = "//wsl.localhost/kali-linux/home/julian/a4";

impl Sparse {
    /// Writes the target into WSL's `~/a4/<name>` and runs `apfsck` on it.
    /// Any output is a failure.
    pub fn apfsck_in_wsl(&self, name: &str) -> String {
        let p = std::path::PathBuf::from(format!("{WSL_DIR}/{name}"));
        self.dump(&p).expect("write the image into WSL");
        let out = std::process::Command::new("wsl")
            .args([
                "-d",
                "kali-linux",
                "--",
                "timeout",
                "15",
                "apfsck",
                &format!("/home/julian/a4/{name}"),
            ])
            .output()
            .expect("wsl runs");
        format!(
            "{}{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
            if out.status.code() == Some(124) {
                "apfsck timed out
"
            } else {
                ""
            }
        )
    }
}

/// A fresh copy of `~/a1/<base>.img` as `~/a4/<name>.img`, opened for
/// writing over the WSL share (for the images too big to hold in memory).
pub(crate) fn wsl_copy(base: &str, name: &str) -> Arc<dyn BlockTarget> {
    let st = std::process::Command::new("wsl")
        .args([
            "-d",
            "kali-linux",
            "--",
            "cp",
            "--sparse=always",
            &format!("/home/julian/a1/{base}.img"),
            &format!("/home/julian/a4/{name}.img"),
        ])
        .status()
        .expect("wsl runs");
    assert!(st.success(), "copying {base}");
    let path = format!("{WSL_DIR}/{name}.img");
    Arc::new(atlas_fs_core::io::file::FileTarget::open(std::path::Path::new(&path)).unwrap())
}

/// `apfsck` on `~/a4/<name>.img` (any output is a failure).
pub(crate) fn apfsck_wsl(name: &str) -> String {
    let out = std::process::Command::new("wsl")
        .args([
            "-d",
            "kali-linux",
            "--",
            "apfsck",
            &format!("/home/julian/a4/{name}.img"),
        ])
        .output()
        .expect("wsl runs");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}
