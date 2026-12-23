// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Directory name hashing and the name order (design `y3-apfs-write.md` §5.4).
//!
//! Volumes that ignore case or normalisation key their directory records by
//! `name_len_and_hash`: the length in bytes with the NUL (10 bits) and a
//! 22-bit hash of the folded name. Measured on `mkapfs` volumes (design
//! "Changes during build", A1): CRC-32C (Castagnoli, reflected 0x82F63B78),
//! start value 0xFFFFFFFF, **no final complement**, over the UTF-32LE code
//! points of the folded name without the NUL, the low 22 bits.
//!
//! The folded name is the canonical decomposition (NFD) of the name and, on
//! a case-insensitive volume, its full Unicode case folding, taken as
//! "NFD, fold, NFD" (Unicode's canonical caseless match, D145), so two names
//! the volume treats as the same name fold to the same text.

use std::cmp::Ordering;

use super::fold_table::{FOLD, NEWER_FOLDS};
use unicode_normalization::UnicodeNormalization;

/// Bits of the hash in `name_len_and_hash`.
const HASH_BITS: u32 = 22;
/// Bits of the length.
const LEN_BITS: u32 = 10;
/// The length bits of `name_len_and_hash`.
const LEN_MASK: u32 = (1 << LEN_BITS) - 1;
/// Longest name stored, with its NUL (`LEN_BITS`).
pub(crate) const MAX_NAME_BYTES: usize = 255;

#[allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing,
    reason = "a constant table: both counters stop at the loop's bound"
)]
const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC: [u32; 256] = crc_table();

/// How a volume compares names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NameRules {
    /// Directory keys carry a hash (case- or normalisation-insensitive).
    pub hashed: bool,
    /// Case is folded.
    pub case_fold: bool,
}

/// Full case folding (Unicode's `toCasefold`, the C and F lines of
/// `CaseFolding.txt`) as of the Unicode version macOS hashes with
/// ([`super::fold_table::FOLD_VERSION`]).
pub(crate) fn fold_full(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match FOLD.binary_search_by_key(&(c as u32), |e| e.0) {
            Ok(i) => out.push_str(FOLD.get(i).map_or("", |e| e.1)),
            Err(_) => out.push(c),
        }
    }
    out
}

/// The folded form of `name`: what the hash and the duplicate check use.
pub(crate) fn folded(name: &str, case_fold: bool) -> String {
    #[cfg(test)]
    if let Some(v) = test_variant::get() {
        return test_variant::fold(name, case_fold, v);
    }
    if case_fold {
        let d: String = name.nfd().collect();
        fold_full(&d).nfd().collect()
    } else {
        name.nfd().collect()
    }
}

/// The 22-bit hash of the folded name.
pub(crate) fn name_hash(name: &str, case_fold: bool) -> u32 {
    hash_text(&folded(name, case_fold))
}

/// The hash of text that is already folded.
pub(crate) fn hash_text(text: &str) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for c in text.chars() {
        for b in u32::from(c).to_le_bytes() {
            let [low, ..] = (crc ^ u32::from(b)).to_le_bytes();
            crc = CRC.get(usize::from(low)).copied().unwrap_or(0) ^ (crc >> 8);
        }
    }
    crc & ((1 << HASH_BITS) - 1)
}

/// `name_len_and_hash` for `name` (the length counts the NUL).
pub(crate) fn len_and_hash(name: &str, case_fold: bool) -> u32 {
    let len = u32::try_from(name.len().saturating_add(1)).unwrap_or(u32::MAX) & LEN_MASK;
    (name_hash(name, case_fold) << LEN_BITS) | len
}

/// The key of a directory record: header, then hash and length (hashed
/// volumes) or length, then the name and its NUL.
pub(crate) fn drec_key(parent: u64, name: &str, rules: NameRules) -> Vec<u8> {
    let mut k = (parent | (9u64 << 60)).to_le_bytes().to_vec();
    if rules.hashed {
        k.extend_from_slice(&len_and_hash(name, rules.case_fold).to_le_bytes());
    } else {
        k.extend_from_slice(
            &u16::try_from(name.len().saturating_add(1))
                .unwrap_or(u16::MAX)
                .to_le_bytes(),
        );
    }
    k.extend_from_slice(name.as_bytes());
    k.push(0);
    k
}

/// True when the two names are one name on a volume with these rules.
pub(crate) fn same_name(a: &str, b: &str, rules: NameRules) -> bool {
    if rules.hashed {
        folded(a, rules.case_fold) == folded(b, rules.case_fold)
    } else {
        a == b
    }
}

/// Orders the names of two directory records of one folder: by the hashed
/// length-and-hash word, then by the stored bytes.
pub(crate) fn cmp_drec(a: &[u8], b: &[u8], hashed: bool) -> Ordering {
    let name = |k: &[u8]| -> (u32, Vec<u8>) {
        if hashed {
            let w = k
                .get(8..12)
                .and_then(|s| s.try_into().ok())
                .map_or(0, u32::from_le_bytes);
            (w, k.get(12..).unwrap_or(&[]).to_vec())
        } else {
            (0, k.get(10..).unwrap_or(&[]).to_vec())
        }
    };
    name(a).cmp(&name(b))
}

/// True when `c` folds in Unicode 16 and not in the table macOS hashes with
/// (measured with `apfsck`: Unicode 9 and 10 letters fold, from Unicode 11 on
/// they do not). What a Mac does with them is not measured, so they are refused.
fn folds_only_in_newer_unicode(c: char) -> bool {
    let u = c as u32;
    NEWER_FOLDS.iter().any(|&(lo, hi)| (lo..=hi).contains(&u))
}

/// The polytonic Greek block: `apfsck` hashes U+1F80 as if its first part
/// were not decomposed, which is not NFD; until that is understood such names
/// are refused rather than hashed wrongly.
const GREEK_EXTENDED: std::ops::RangeInclusive<u32> = 0x1F00..=0x1FFF;

/// Test-only: the experiments that measure the refused letters write them anyway.
#[cfg(test)]
pub(crate) static ALLOW_REFUSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Why a name cannot be stored (design §6.2), or `None` when it can.
pub(crate) fn name_problem(name: &str, rules: NameRules) -> Option<&'static str> {
    #[cfg(test)]
    let allow = ALLOW_REFUSED.load(std::sync::atomic::Ordering::SeqCst);
    #[cfg(not(test))]
    let allow = false;
    if name.is_empty() {
        Some("A name cannot be empty")
    } else if name.len() >= MAX_NAME_BYTES {
        Some("A name can be at most 254 bytes")
    } else if name.contains('\0') || name.contains('/') {
        Some("A name cannot contain a slash or a NUL")
    } else if name == "." || name == ".." {
        Some("A name cannot be . or ..")
    } else if allow {
        None
    } else if rules.hashed && name.chars().any(|c| GREEK_EXTENDED.contains(&(c as u32))) {
        Some("Names with polytonic Greek letters cannot be written to this volume yet")
    } else if rules.case_fold && name.chars().any(folds_only_in_newer_unicode) {
        Some(
            "This name has letters whose case macOS folds differently: it cannot be written to this volume",
        )
    } else {
        None
    }
}

/// Test-only switch between candidate folds, for the experiment that found
/// out which one Apple's table follows.
#[cfg(test)]
pub(crate) mod test_variant {
    use super::{UnicodeNormalization, fold_full as default_case_fold_str};
    use std::sync::atomic::{AtomicU8, Ordering};

    static VARIANT: AtomicU8 = AtomicU8::new(0);
    pub fn set(v: Option<u8>) {
        VARIANT.store(v.map_or(0, |v| v + 1), Ordering::SeqCst);
    }
    pub fn get() -> Option<u8> {
        VARIANT.load(Ordering::SeqCst).checked_sub(1)
    }
    pub const NAMES: [&str; 5] = [
        "nfd-fold-nfd",
        "fold-nfd",
        "nfd-only",
        "fold-only",
        "one-level",
    ];
    pub fn fold(n: &str, case_fold: bool, v: u8) -> String {
        if !case_fold {
            return n.nfd().collect();
        }
        match v {
            0 => default_case_fold_str(&n.nfd().collect::<String>())
                .nfd()
                .collect(),
            1 => default_case_fold_str(n).nfd().collect(),
            2 => n.nfd().collect(),
            4 => n
                .chars()
                .flat_map(|c| match c {
                    '\u{1e09}' => vec!['\u{e7}', '\u{301}'],
                    '\u{1d6}' => vec!['\u{fc}', '\u{304}'],
                    '\u{1ebf}' => vec!['\u{ea}', '\u{301}'],
                    c => c.to_string().nfd().collect(),
                })
                .collect(),
            _ => default_case_fold_str(n),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_hashes_measured_on_mkapfs() {
        // design "Changes during build", A1.
        assert_eq!(name_hash("private-dir", true), 0x2b29a3);
        assert_eq!(name_hash("root", true), 0x2d9c79);
        assert_eq!(len_and_hash("private-dir", false) & 0x3FF, 12);
    }

    #[test]
    fn case_and_normalisation_fold_together() {
        let r = |s: &str| name_hash(s, true);
        assert_eq!(r("ABC"), r("abc"));
        assert_eq!(r("caf\u{e9}"), r("cafe\u{301}"));
        assert_eq!(r("Stra\u{df}e"), r("STRASSE"));
        assert_ne!(name_hash("ABC", false), name_hash("abc", false));
        assert_eq!(
            name_hash("caf\u{e9}", false),
            name_hash("cafe\u{301}", false)
        );
    }

    #[test]
    fn names_are_checked() {
        let r = NameRules {
            hashed: true,
            case_fold: true,
        };
        assert!(name_problem("a", r).is_none());
        assert!(name_problem(&"x".repeat(254), r).is_none());
        assert!(name_problem(&"x".repeat(255), r).is_some());
        for bad in [
            "", ".", "..", "a/b", "a\0b", "\u{1f80}", "\u{1c90}", "\u{a7ba}",
        ] {
            assert!(name_problem(bad, r).is_some(), "{bad:?}");
        }
        // Without a fold the newer letters hash like any other.
        let s = NameRules {
            hashed: true,
            case_fold: false,
        };
        assert!(name_problem("\u{1c90}", s).is_none());
        assert!(name_problem("\u{1f80}", s).is_some());
    }

    #[test]
    fn the_fold_table_is_sorted_idempotent_and_what_unicode_10_says() {
        assert!(FOLD.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(FOLD.len(), 1401);
        for (c, to) in &FOLD {
            let c = char::from_u32(*c).unwrap();
            assert_eq!(
                fold_full(to),
                *to,
                "{c:?} folds to something that folds again"
            );
            assert_ne!(c.to_string(), *to);
        }
        assert_eq!(fold_full("Stra\u{df}e"), "strasse");
        assert_eq!(fold_full("\u{1e9e}"), "ss");
        assert_eq!(fold_full("\u{130}"), "i\u{307}");
        assert_eq!(fold_full("\u{3a3}\u{3c2}"), "\u{3c3}\u{3c3}");
        assert_eq!(fold_full("\u{13a0}\u{ab70}"), "\u{13a0}\u{13a0}");
        assert_eq!(fold_full("\u{104b0}\u{1e900}"), "\u{104d8}\u{1e922}");
        // Folded in Unicode 11 and later: not in the table, and refused.
        for later in [
            "\u{a7b8}",
            "\u{1c90}",
            "\u{16e40}",
            "\u{10570}",
            "\u{10d50}",
        ] {
            assert_eq!(fold_full(later), later);
            assert!(folds_only_in_newer_unicode(later.chars().next().unwrap()));
        }
        // Letters of Unicode 9 and 10 are not on the refused list.
        for earlier in [
            "\u{1c88}",
            "\u{a7ae}",
            "\u{a7b3}",
            "\u{104b0}",
            "\u{1e900}",
            "A",
        ] {
            assert!(!folds_only_in_newer_unicode(
                earlier.chars().next().unwrap()
            ));
        }
    }

    #[test]
    fn the_key_is_the_reader_s_key() {
        let k = drec_key(
            2,
            "root",
            NameRules {
                hashed: true,
                case_fold: true,
            },
        );
        assert_eq!(crate::records::drec_name(&k, true), Some(&b"root\0"[..]));
    }
}
