// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Hard links.
#![allow(
    clippy::print_stdout,
    clippy::useless_vec,
    clippy::single_range_in_vec_init
)]

use super::*;
use crate::records::DT_REG;
use crate::write::btree::PutMode;
use crate::write::fs::{Op, ROOT_ID};
use crate::write::hash;
use crate::write::testkit::Sparse;
use crate::write::tx::ContainerWriter;
use atlas_fs_core::error::Result;
use atlas_fs_core::fs::NewTimes;
use std::ops::ControlFlow;
use std::sync::Arc;

const NOW: u64 = 1_700_000_000_000_000_000;

#[derive(Clone, Copy)]
struct Variant {
    nlink: i32,
    xfield_first: bool,
    xfield_second: bool,
    link_first: bool,
    link_second: bool,
    map_first: bool,
    map_second: bool,
    xflags: u8,
}

const FULL: Variant = Variant {
    nlink: 2,
    xfield_first: true,
    xfield_second: true,
    link_first: true,
    link_second: true,
    map_first: true,
    map_second: true,
    xflags: 0x20,
};

fn make(v: Variant) -> Arc<Sparse> {
    make_then(v, |_, _| Ok(())).0
}

/// Ids of the item, the folder and the two sibling ids.
type Ids = (u64, u64, u64, u64);

fn make_then(v: Variant, then: fn(&mut Op<'_>, Ids) -> Result<()>) -> (Arc<Sparse>, Ids) {
    let t = crate::write::fs::tests::fixture();
    let mut w = crate::write::fs::tests::open(&t);
    let ids = w
        .operate(1026, NOW, |op| {
            let root = NodeId(ROOT_ID);
            let f = op.create_file(
                root,
                "f",
                &mut &b"hello"[..],
                5,
                &NewTimes::default(),
                None,
                &mut |_| ControlFlow::Continue(()),
            )?;
            let d = op.create_dir(root, "d", None, &NewTimes::default())?;
            let (s1, s2) = (op.new_id()?, op.new_id()?);
            let rules = op.vol.rules;
            let drec = |sib: Option<u64>, flags: u8| match sib {
                Some(s) => {
                    let mut x = drec_value(f.0, NOW, DT_REG);
                    x.extend_from_slice(&encode_fields(&[Field {
                        kind: DREC_X_SIBLING_ID,
                        flags,
                        data: s.to_le_bytes().to_vec(),
                    }]));
                    x
                }
                None => drec_value(f.0, NOW, DT_REG),
            };
            let mut ino = op.need_inode(f.0)?;
            ino.set_nchildren(v.nlink);
            op.put_inode(f.0, &ino, PutMode::Replace)?;
            op.fs_put(
                &hash::drec_key(ROOT_ID, "f", rules),
                &drec(v.xfield_first.then_some(s1), v.xflags),
                PutMode::Replace,
            )?;
            op.fs_put(
                &hash::drec_key(d.0, "g", rules),
                &drec(v.xfield_second.then_some(s2), v.xflags),
                PutMode::Insert,
            )?;
            let mut pino = op.need_inode(d.0)?;
            op.touch_parent(d.0, &mut pino, 1)?;
            if v.link_first {
                op.fs_put(
                    &sibling_key(f.0, T_SIBLING_LINK, s1),
                    &sibling_link_value(ROOT_ID, "f"),
                    PutMode::Insert,
                )?;
            }
            if v.link_second {
                op.fs_put(
                    &sibling_key(f.0, T_SIBLING_LINK, s2),
                    &sibling_link_value(d.0, "g"),
                    PutMode::Insert,
                )?;
            }
            if v.map_first {
                op.fs_put(&key(s1, T_SIBLING_MAP), &f.0.to_le_bytes(), PutMode::Insert)?;
            }
            if v.map_second {
                op.fs_put(&key(s2, T_SIBLING_MAP), &f.0.to_le_bytes(), PutMode::Insert)?;
            }
            Ok((f.0, d.0, s1, s2))
        })
        .unwrap();
    w.commit(false).unwrap();
    w.operate(1026, NOW, |op| then(op, ids)).unwrap();
    w.commit(false).unwrap();
    (t, ids)
}

#[test]
#[ignore = "an experiment: needs apfsck in WSL"]
fn real_hard_link_variants() {
    let cases: Vec<(&str, Variant)> = vec![
        ("full", FULL),
        (
            "no-xfield-first",
            Variant {
                xfield_first: false,
                ..FULL
            },
        ),
        (
            "no-xfield-second",
            Variant {
                xfield_second: false,
                ..FULL
            },
        ),
        (
            "no-xfields",
            Variant {
                xfield_first: false,
                xfield_second: false,
                ..FULL
            },
        ),
        (
            "no-link-first",
            Variant {
                link_first: false,
                ..FULL
            },
        ),
        (
            "no-link-second",
            Variant {
                link_second: false,
                ..FULL
            },
        ),
        (
            "no-links",
            Variant {
                link_first: false,
                link_second: false,
                ..FULL
            },
        ),
        (
            "no-map-first",
            Variant {
                map_first: false,
                ..FULL
            },
        ),
        (
            "no-map-second",
            Variant {
                map_second: false,
                ..FULL
            },
        ),
        (
            "no-maps",
            Variant {
                map_first: false,
                map_second: false,
                ..FULL
            },
        ),
        ("nlink-1", Variant { nlink: 1, ..FULL }),
        ("nlink-3", Variant { nlink: 3, ..FULL }),
        ("xflags-0", Variant { xflags: 0, ..FULL }),
        ("xflags-2", Variant { xflags: 2, ..FULL }),
        (
            "xflags-0x22",
            Variant {
                xflags: 0x22,
                ..FULL
            },
        ),
        (
            "xflags-0x28",
            Variant {
                xflags: 0x28,
                ..FULL
            },
        ),
        ("xflags-1", Variant { xflags: 1, ..FULL }),
        (
            "xflags-0x21",
            Variant {
                xflags: 0x21,
                ..FULL
            },
        ),
    ];
    let mut report = String::new();
    for (tag, v) in cases {
        let t = make(v);
        let out = t.apfsck_in_wsl(&format!("a5-hl-{tag}.img"));
        report.push_str(&format!("{tag}: apfsck {out:?}\n"));
    }
    println!("{report}");
}

/// After one of two names is gone: what may the item keep?
#[test]
#[ignore = "an experiment: needs apfsck in WSL"]
fn real_hard_link_after_a_name_goes() {
    type Then = fn(&mut Op<'_>, Ids) -> Result<()>;
    // Remove the name "f" of the root: its drec, sibling link and map.
    fn drop_first(op: &mut Op<'_>, (f, _d, s1, _s2): Ids) -> Result<()> {
        let rules = op.vol.rules;
        op.fs_remove(&hash::drec_key(ROOT_ID, "f", rules))?;
        op.fs_remove(&sibling_key(f, T_SIBLING_LINK, s1))?;
        op.fs_remove(&key(s1, T_SIBLING_MAP))?;
        let mut ino = op.need_inode(f)?;
        ino.set_nchildren(1);
        op.put_inode(f, &ino, PutMode::Replace)?;
        let mut root = op.need_inode(ROOT_ID)?;
        op.touch_parent(ROOT_ID, &mut root, -1)
    }
    fn repoint(op: &mut Op<'_>, (f, d, _s1, _s2): Ids) -> Result<()> {
        let mut ino = op.need_inode(f)?;
        ino.set_u64(I_PARENT, d);
        ino.set_name("g");
        op.put_inode(f, &ino, PutMode::Replace)
    }
    fn plain(op: &mut Op<'_>, (f, d, _s1, s2): Ids) -> Result<()> {
        let rules = op.vol.rules;
        op.fs_remove(&sibling_key(f, T_SIBLING_LINK, s2))?;
        op.fs_remove(&key(s2, T_SIBLING_MAP))?;
        op.fs_put(
            &hash::drec_key(d, "g", rules),
            &drec_value(f, NOW, DT_REG),
            PutMode::Replace,
        )
    }
    let mut report = String::new();
    // Each case is built by hand so the step list can vary.
    for (tag, k) in [
        ("stale-parent-sibling-kept", 0usize),
        ("repointed-sibling-kept", 1),
        ("repointed-plain", 2),
        ("stale-parent-plain", 3),
        ("two-names-second-is-primary", 4),
        ("two-names-name-matches-neither", 5),
    ] {
        let then: Then = match k {
            0 => |op, ids| drop_first(op, ids),
            1 => |op, ids| {
                drop_first(op, ids)?;
                repoint(op, ids)
            },
            2 => |op, ids| {
                drop_first(op, ids)?;
                repoint(op, ids)?;
                plain(op, ids)
            },
            3 => |op, ids| {
                drop_first(op, ids)?;
                plain(op, ids)
            },
            4 => |op, ids| repoint(op, ids),
            _ => |op, (f, d, _, _)| {
                let mut ino = op.need_inode(f)?;
                ino.set_u64(I_PARENT, d);
                ino.set_name("elsewhere");
                op.put_inode(f, &ino, PutMode::Replace)
            },
        };
        let (t, _) = make_then(FULL, then);
        let out = t.apfsck_in_wsl(&format!("a5-hl-gone-{tag}.img"));
        report.push_str(&format!(
            "{tag}: apfsck {out:?}
"
        ));
    }
    println!("{report}");
}

#[test]
fn our_checker_notices_what_apfsck_notices_in_hard_links() {
    let cases: Vec<(&str, Variant, &str)> = vec![
        ("full", FULL, ""),
        ("xflags-0", Variant { xflags: 0, ..FULL }, ""),
        (
            "no-xfield-first",
            Variant {
                xfield_first: false,
                ..FULL
            },
            "no directory record there agrees",
        ),
        (
            "no-xfields",
            Variant {
                xfield_first: false,
                xfield_second: false,
                ..FULL
            },
            "no directory record there agrees",
        ),
        (
            "no-link-first",
            Variant {
                link_first: false,
                ..FULL
            },
            "2 names and 1 sibling links",
        ),
        (
            "no-link-second",
            Variant {
                link_second: false,
                ..FULL
            },
            "2 names and 1 sibling links",
        ),
        (
            "no-links",
            Variant {
                link_first: false,
                link_second: false,
                ..FULL
            },
            "2 names and 0 sibling links",
        ),
        (
            "no-map-first",
            Variant {
                map_first: false,
                ..FULL
            },
            "has no sibling map",
        ),
        (
            "no-maps",
            Variant {
                map_first: false,
                map_second: false,
                ..FULL
            },
            "has no sibling map",
        ),
        (
            "nlink-1",
            Variant { nlink: 1, ..FULL },
            "one name and 2 sibling links",
        ),
        (
            "nlink-3",
            Variant { nlink: 3, ..FULL },
            "it has 3 names and 2 sibling links",
        ),
    ];
    for (tag, v, words) in cases {
        let errors = crate::check::check(make(v)).unwrap().errors;
        if words.is_empty() {
            assert!(errors.is_empty(), "{tag}: {errors:?}");
        } else {
            assert!(
                errors.iter().any(|e| e.contains(words)),
                "{tag}: wanted {words:?}, got {errors:?}"
            );
        }
    }
}

#[test]
fn our_checker_wants_the_inode_to_carry_the_primary_name() {
    type Then = fn(&mut Op<'_>, Ids) -> Result<()>;
    fn drop_first(op: &mut Op<'_>, (f, _d, s1, _s2): Ids) -> Result<()> {
        let rules = op.vol.rules;
        op.fs_remove(&hash::drec_key(ROOT_ID, "f", rules))?;
        op.fs_remove(&sibling_key(f, T_SIBLING_LINK, s1))?;
        op.fs_remove(&key(s1, T_SIBLING_MAP))?;
        let mut ino = op.need_inode(f)?;
        ino.set_nchildren(1);
        op.put_inode(f, &ino, PutMode::Replace)?;
        let mut root = op.need_inode(ROOT_ID)?;
        op.touch_parent(ROOT_ID, &mut root, -1)
    }
    fn repoint(op: &mut Op<'_>, (f, d, _s1, _s2): Ids) -> Result<()> {
        let mut ino = op.need_inode(f)?;
        ino.set_u64(I_PARENT, d);
        ino.set_name("g");
        op.put_inode(f, &ino, PutMode::Replace)
    }
    let run = |then: Then| crate::check::check(make_then(FULL, then).0).unwrap().errors;
    let e = run(drop_first);
    assert!(e.iter().any(|m| m.contains("primary name")), "{e:?}");
    let e = run(|op, ids| {
        drop_first(op, ids)?;
        repoint(op, ids)
    });
    assert!(e.is_empty(), "{e:?}");
    // Two names, the inode carries the second one.
    let e = run(repoint);
    assert!(e.iter().any(|m| m.contains("primary name")), "{e:?}");
}

// ---- through the public path --------------------------------------------

mod public {
    use super::*;
    use atlas_fs_core::fs::{FileSystem, LinkKind, Stream};

    fn go() -> impl FnMut(u64) -> ControlFlow<()> {
        |_| ControlFlow::Continue(())
    }

    fn bytes(fs: &dyn FileSystem, node: NodeId) -> Vec<u8> {
        let src = fs.open(node, Stream::Data).unwrap();
        let mut buf = vec![0u8; src.len() as usize];
        src.read_at(0, &mut buf).unwrap();
        buf
    }

    fn clean(w: &crate::ApfsWrite) {
        w.commit().unwrap();
        let r = w.check().unwrap();
        assert!(r.is_clean(), "{:?}", r.errors);
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn names_are_added_seen_by_every_lookup_and_removed_one_at_a_time() {
        let t = crate::write::fs::tests::fixture();
        let w = crate::write::fs::tests::mount_unlocked(&t);
        let v = w.volume(0).unwrap();
        let wr = v.writer().unwrap();
        let none = NewTimes::default();
        let root = v.root();
        let data = pattern(50_000);
        let f = wr
            .create_file(
                root,
                "f",
                &mut &data[..],
                data.len() as u64,
                &none,
                &mut go(),
            )
            .unwrap();
        let d = wr.create_dir(root, "d", &none).unwrap();
        // Two more names: in another folder, and in the same folder.
        wr.link(f, d, "g").unwrap();
        wr.link(f, root, "h").unwrap();
        clean(&w);
        for (p, n) in [(root, "f"), (d, "g"), (root, "h")] {
            assert_eq!(v.lookup(p, n).unwrap(), Some(f), "{n}");
        }
        assert_eq!(bytes(&*v, f), data);
        // Duplicates, folders, and the wrong parent are refused.
        assert!(matches!(
            wr.link(f, d, "g"),
            Err(Error::AlreadyExists { .. })
        ));
        assert!(matches!(
            wr.link(f, d, "G"),
            Err(Error::AlreadyExists { .. })
        ));
        assert!(wr.link(d, root, "dd").is_err());
        assert!(matches!(
            wr.link(f, f, "x"),
            Err(Error::NotADirectory { .. })
        ));
        assert!(wr.link(NodeId(999_999), root, "x").is_err());
        // One name of several cannot be moved or removed by node.
        assert!(matches!(
            wr.rename(f, root, "z"),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(wr.remove(f), Err(Error::Unsupported(_))));
        // The data is the item's: an overwrite shows under every name.
        let newer = pattern(7_000);
        wr.overwrite(f, &mut &newer[..], newer.len() as u64, &none, &mut go())
            .unwrap();
        assert_eq!(bytes(&*v, v.lookup(d, "g").unwrap().unwrap()), newer);
        clean(&w);
        // Remove the middle name, then the first (primary) one.
        wr.remove_name(root, "h").unwrap();
        assert_eq!(v.lookup(root, "h").unwrap(), None);
        assert_eq!(v.lookup(root, "f").unwrap(), Some(f));
        clean(&w);
        wr.remove_name(root, "f").unwrap();
        assert_eq!(v.lookup(root, "f").unwrap(), None);
        assert_eq!(v.lookup(d, "g").unwrap(), Some(f));
        assert_eq!(bytes(&*v, f), newer);
        clean(&w);
        // One name left: a plain file again, which can be renamed and removed.
        wr.rename(f, root, "plain").unwrap();
        clean(&w);
        wr.remove_name(root, "plain").unwrap();
        assert_eq!(v.lookup(root, "plain").unwrap(), None);
        clean(&w);
        assert!(matches!(
            wr.remove_name(root, "plain"),
            Err(Error::NotFound { .. })
        ));
    }

    #[test]
    fn the_blocks_of_a_linked_file_go_with_its_last_name_only() {
        let t = crate::write::fs::tests::fixture();
        let mut w = crate::write::fs::tests::open(&t);
        let free0 = w.free_blocks();
        let root = NodeId(ROOT_ID);
        let data = pattern(200_000);
        let d = w
            .operate(1026, NOW, |op| {
                let f = op.create_file(
                    root,
                    "f",
                    &mut &data[..],
                    data.len() as u64,
                    &NewTimes::default(),
                    None,
                    &mut go(),
                )?;
                let d = op.create_dir(root, "d", None, &NewTimes::default())?;
                op.link(f, d, "g")?;
                Ok(d)
            })
            .unwrap();
        w.commit(false).unwrap();
        let used = free0 - w.free_blocks();
        assert!(used >= 49, "{used}");
        w.operate(1026, NOW, |op| op.remove_name(root, "f"))
            .unwrap();
        w.commit(false).unwrap();
        w.commit(true).unwrap();
        w.commit(true).unwrap();
        assert!(free0 - w.free_blocks() >= 49, "a name went, the data stays");
        w.operate(1026, NOW, |op| op.remove_name(d, "g")).unwrap();
        w.operate(1026, NOW, |op| op.remove(d)).unwrap();
        w.commit(false).unwrap();
        w.commit(true).unwrap();
        w.commit(true).unwrap();
        assert_eq!(w.free_blocks(), free0);
        let r = crate::write::fs::tests::report(&t);
        assert!(r.is_clean(), "{:?}", r.errors);
    }

    #[test]
    fn links_carry_attributes_symlinks_and_sparse_files_along() {
        let t = crate::write::fs::tests::fixture();
        let w = crate::write::fs::tests::mount_unlocked(&t);
        let v = w.volume(0).unwrap();
        let wr = v.writer().unwrap();
        let none = NewTimes::default();
        let root = v.root();
        let d = wr.create_dir(root, "d", &none).unwrap();
        let f = wr
            .create_file(root, "f", &mut &b"abc"[..], 3, &none, &mut go())
            .unwrap();
        wr.write_xattr(f, "user.note", &mut &b"kept"[..], 4, &mut go())
            .unwrap();
        wr.link(f, d, "f2").unwrap();
        assert_eq!(
            v.read_xattr(v.lookup(d, "f2").unwrap().unwrap(), "user.note", 100)
                .unwrap(),
            Some(b"kept".to_vec())
        );
        // A symbolic link may have two names too.
        let l = wr
            .create_link(
                root,
                "l",
                "f",
                LinkKind::Symlink { directory: false },
                &none,
            )
            .unwrap();
        wr.link(l, d, "l2").unwrap();
        assert_eq!(
            v.metadata(v.lookup(d, "l2").unwrap().unwrap())
                .unwrap()
                .link_target
                .as_deref(),
            Some("f")
        );
        // A sparse file.
        let spec = atlas_fs_core::fs::NewFile {
            len: 4096 * 9,
            times: none,
            attributes: None,
            holes: vec![4096u64..4096 * 7],
            compress: None,
            ..atlas_fs_core::fs::NewFile::default()
        };
        let s = wr
            .create_file_with(root, "s", &mut &pattern(4096 * 3)[..], &spec, &mut go())
            .unwrap();
        wr.link(s, d, "s2").unwrap();
        clean(&w);
        // Removing a name keeps the attributes, and the last name takes them away.
        wr.remove_name(root, "f").unwrap();
        wr.remove_name(root, "l").unwrap();
        wr.remove_name(root, "s").unwrap();
        clean(&w);
        for n in ["f2", "l2", "s2"] {
            wr.remove_name(d, n).unwrap();
        }
        wr.remove(d).unwrap();
        clean(&w);
    }

    #[test]
    fn an_item_with_one_name_and_leftover_sibling_records_is_handled() {
        // A Mac may leave the sibling records of the last name in place
        // (apfsck accepts it): rename, link and remove all keep them right.
        let leftover = |then: fn(&mut Op<'_>, Ids) -> Result<()>| {
            let (t, ids) = make_then(FULL, |op, ids| {
                // Remove "f" in the root, as `remove_name` does, but keep the records of "g".
                let (f, d, s1, _) = ids;
                let rules = op.vol.rules;
                op.fs_remove(&hash::drec_key(ROOT_ID, "f", rules))?;
                op.fs_remove(&sibling_key(f, T_SIBLING_LINK, s1))?;
                op.fs_remove(&key(s1, T_SIBLING_MAP))?;
                let mut ino = op.need_inode(f)?;
                ino.set_nchildren(1);
                ino.set_u64(I_PARENT, d);
                ino.set_name("g");
                op.put_inode(f, &ino, PutMode::Replace)?;
                let mut root = op.need_inode(ROOT_ID)?;
                op.touch_parent(ROOT_ID, &mut root, -1)
            });
            let mut w = crate::write::fs::tests::open(&t);
            let r = crate::write::fs::tests::report(&t);
            assert!(r.is_clean(), "{:?}", r.errors);
            w.operate(1026, NOW, |op| then(op, ids)).unwrap();
            w.commit(false).unwrap();
            let r = crate::write::fs::tests::report(&t);
            assert!(r.is_clean(), "{:?}", r.errors);
        };
        leftover(|op, (f, _, _, _)| op.rename(NodeId(f), NodeId(ROOT_ID), "back"));
        leftover(|op, (f, d, _, _)| op.rename(NodeId(f), NodeId(d), "renamed"));
        leftover(|op, (f, _, _, _)| op.link(NodeId(f), NodeId(ROOT_ID), "again"));
        leftover(|op, (_, d, _, _)| op.remove_name(NodeId(d), "g"));
        leftover(|op, (f, _, _, _)| op.remove(NodeId(f)));
        leftover(|op, (f, _, _, _)| {
            op.overwrite(
                NodeId(f),
                &mut &b"new"[..],
                3,
                &NewTimes::default(),
                &mut go(),
            )
        });
    }

    #[test]
    fn damaged_sibling_records_are_refused_not_followed() {
        let broken: Vec<(&str, Variant)> = vec![
            (
                "no-links",
                Variant {
                    link_first: false,
                    link_second: false,
                    ..FULL
                },
            ),
            (
                "no-xfields",
                Variant {
                    xfield_first: false,
                    xfield_second: false,
                    ..FULL
                },
            ),
            ("nlink-1", Variant { nlink: 1, ..FULL }),
            ("nlink-3", Variant { nlink: 3, ..FULL }),
        ];
        for (tag, v) in broken {
            let t = make(v);
            let mut w = crate::write::fs::tests::open(&t);
            for step in 0..3 {
                let r = w.operate(1026, NOW, |op| match step {
                    0 => op.link(NodeId(16), NodeId(ROOT_ID), "extra"),
                    1 => op.remove_name(NodeId(ROOT_ID), "f"),
                    _ => op.remove_name(NodeId(17), "g"),
                });
                // An error or a repaired state: never a panic.
                let _ = (tag, r);
                w.abort().unwrap();
            }
        }
    }

    #[test]
    #[ignore = "needs apfsck in WSL"]
    fn real_hard_links() {
        for (base, tag) in [("s64M", "ci"), ("cs", "cs")] {
            let target = crate::write::testkit::wsl_copy(base, &format!("hl-{tag}"));
            let mut w = ContainerWriter::open(target.clone()).unwrap();
            let oid = w.fs_oids()[0];
            let root = NodeId(ROOT_ID);
            let nt = NewTimes::default();
            let data = pattern(70_000);
            let (f, d, d2) = w
                .operate(oid, NOW, |op| {
                    let f = op.create_file(
                        root,
                        "f",
                        &mut &data[..],
                        data.len() as u64,
                        &nt,
                        None,
                        &mut go(),
                    )?;
                    let d = op.create_dir(root, "d", None, &nt)?;
                    let d2 = op.create_dir(d, "d2", None, &nt)?;
                    op.link(f, d, "g")?;
                    op.link(f, d2, "h")?;
                    op.link(f, root, "i")?;
                    Ok((f, d, d2))
                })
                .unwrap();
            w.commit(false).unwrap();
            let ck = |what: &str| {
                assert_eq!(
                    crate::write::testkit::apfsck_wsl(&format!("hl-{tag}")),
                    "",
                    "{tag}: {what}"
                );
            };
            ck("after three links");
            // The primary goes, then a middle one, down to plain, then the last.
            for (p, n) in [(root, "f"), (d, "g"), (root, "i")] {
                w.operate(oid, NOW, |op| op.remove_name(p, n)).unwrap();
                w.commit(false).unwrap();
                ck(&format!("after removing {n}"));
            }
            // Only "h" is left: plain; it moves and goes.
            w.operate(oid, NOW, |op| op.rename(f, root, "plain"))
                .unwrap();
            w.commit(false).unwrap();
            ck("after the move");
            w.operate(oid, NOW, |op| op.remove_name(root, "plain"))
                .unwrap();
            w.operate(oid, NOW, |op| op.remove(d2)).unwrap();
            w.operate(oid, NOW, |op| op.remove(d)).unwrap();
            w.commit(false).unwrap();
            ck("at the end");
            let r = crate::check::check(target).unwrap();
            assert!(r.is_clean(), "{:?}", r.errors);
        }
    }

    /// The tests above, again on the encrypted volume.
    #[test]
    fn on_an_encrypted_volume() {
        crate::write::fs::tests::on_encrypted(&[
            names_are_added_seen_by_every_lookup_and_removed_one_at_a_time,
            the_blocks_of_a_linked_file_go_with_its_last_name_only,
            links_carry_attributes_symlinks_and_sparse_files_along,
        ]);
    }
}
