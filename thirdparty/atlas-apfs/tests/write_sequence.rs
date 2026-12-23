// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The `apfs_write` fuzz target's entry point on pseudo-random inputs: it never
//! panics or hangs, whatever the script and the patched disk bytes are.
#![cfg(feature = "test-util")]

fn next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 33
}

fn input(seed: u64, steps: usize, patches: usize) -> Vec<u8> {
    let mut state = seed;
    let n = steps * 3;
    let mut out = (n as u16).to_le_bytes().to_vec();
    for _ in 0..n {
        out.push(next(&mut state) as u8);
    }
    for _ in 0..patches * 4 {
        out.push(next(&mut state) as u8);
    }
    out
}

#[test]
fn random_scripts_on_the_fixture_never_panic() {
    for seed in 0..120u64 {
        atlas_apfs::fuzzing::write_sequence(&input(seed, 40, 0));
    }
}

#[test]
fn random_scripts_on_a_patched_fixture_never_panic() {
    for seed in 1000..1120u64 {
        atlas_apfs::fuzzing::write_sequence(&input(seed, 25, 6));
    }
}

/// The same input for the encrypted fixture: the top bit of the length.
fn encrypted(mut input: Vec<u8>) -> Vec<u8> {
    input[1] |= 0x80;
    input
}

#[test]
fn random_scripts_on_the_encrypted_fixture_never_panic() {
    for seed in 2000..2060u64 {
        atlas_apfs::fuzzing::write_sequence(&encrypted(input(seed, 40, 0)));
    }
    for seed in 3000..3060u64 {
        atlas_apfs::fuzzing::write_sequence(&encrypted(input(seed, 25, 6)));
    }
}

#[test]
fn short_and_empty_inputs_are_fine() {
    for len in 0..8 {
        atlas_apfs::fuzzing::write_sequence(&vec![0u8; len]);
    }
    atlas_apfs::fuzzing::write_sequence(&[0xFF, 0xFF, 1, 2, 3]);
}

fn pack(steps: &[[u8; 3]], patches: &[u8]) -> Vec<u8> {
    let mut out = ((steps.len() * 3) as u16).to_le_bytes().to_vec();
    steps.iter().for_each(|s| out.extend_from_slice(s));
    out.extend_from_slice(patches);
    out
}

/// Writes the seeds of the `apfs_write` target into `ATLAS_APFS_FUZZ_SEEDS` (the folder is
/// not kept in git): scripts that reach every operation, and random ones with patched bytes.
#[test]
#[ignore = "writes the fuzz seeds; needs ATLAS_APFS_FUZZ_SEEDS"]
fn write_apfs_write_seeds() {
    let dir = std::path::PathBuf::from(std::env::var("ATLAS_APFS_FUZZ_SEEDS").expect("folder"));
    std::fs::create_dir_all(&dir).expect("folder");
    let hand: Vec<[u8; 3]> = vec![
        [1, 0, 1],
        [0, 1, 2],
        [0, 1, 3],
        [6, 2, 1],
        [7, 2, 4],
        [3, 2, 5],
        [8, 0, 0],
        [4, 1, 9],
        [2, 3, 0],
        [1, 1, 7],
        [0, 3, 8],
        [6, 4, 2],
        [8, 0, 2],
        [5, 2, 1],
        [0, 5, 200],
        [6, 6, 3],
        [2, 1, 0],
        [8, 0, 4],
    ];
    std::fs::write(dir.join("hand-1"), pack(&hand, &[])).expect("seed");
    let many: Vec<[u8; 3]> = (1..30u8)
        .map(|i| [1, 0, i])
        .chain((1..30u8).map(|i| [0, i, i.wrapping_mul(7)]))
        .collect();
    std::fs::write(dir.join("hand-2"), pack(&many, &[])).expect("seed");
    let clones = [
        [0, 0, 250],
        [6, 1, 1],
        [6, 1, 2],
        [2, 1, 0],
        [4, 1, 255],
        [8, 0, 0],
        [2, 1, 0],
    ];
    std::fs::write(dir.join("hand-3"), pack(&clones, &[])).expect("seed");
    std::fs::write(dir.join("enc-hand-1"), encrypted(pack(&hand, &[]))).expect("seed");
    std::fs::write(dir.join("enc-hand-3"), encrypted(pack(&clones, &[]))).expect("seed");
    for seed in 0..4u64 {
        std::fs::write(
            dir.join(format!("enc-random-{seed}")),
            encrypted(input(2000 + seed, 40, (seed % 2 * 6) as usize)),
        )
        .expect("seed");
    }
    for seed in 0..6u64 {
        std::fs::write(
            dir.join(format!("random-{seed}")),
            input(1000 + seed, 40, (seed % 2 * 6) as usize),
        )
        .expect("seed");
    }
}
