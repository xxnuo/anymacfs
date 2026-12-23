// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Ring geometry, placement and the checkpoint a build lays out.

use super::*;

fn r(index: u32, len: u32) -> Region {
    Region { index, len }
}

#[test]
fn regions_overlap_across_the_wrap() {
    assert!(r(6, 4).overlaps(&r(0, 1), 8));
    assert!(!r(6, 4).overlaps(&r(2, 4), 8));
    assert!(r(0, 2).overlaps(&r(1, 1), 8));
    assert!(!r(0, 2).overlaps(&r(2, 2), 8));
}

#[test]
fn placement_follows_the_newest_and_avoids_the_kept_regions() {
    // Newest at 0..2: the next goes at 2.
    assert_eq!(Rings::place(8, 2, &r(0, 2), &[r(0, 2)]), Some(2));
    // Newest at 6..8, fallback at 4..6: the next wraps to 0.
    assert_eq!(Rings::place(8, 2, &r(6, 2), &[r(6, 2), r(4, 2)]), Some(0));
    // No room: three checkpoints of three blocks in a ring of eight.
    assert_eq!(Rings::place(8, 4, &r(4, 2), &[r(4, 2), r(0, 4)]), None);
    // A run that does not fit before the ring's end jumps to the start.
    assert_eq!(Rings::place(8, 3, &r(4, 3), &[r(4, 3), r(0, 0)]), Some(0));
    // ... and stays where it is when the start is kept.
    assert_eq!(Rings::place(8, 3, &r(4, 3), &[r(4, 3), r(0, 2)]), None);
    // Hostile: an index that overflows.
    assert_eq!(Rings::place(8, 2, &r(u32::MAX, 5), &[]), Some(4));
}
