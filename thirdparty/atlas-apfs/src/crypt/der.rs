// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The little of DER the wrapped keys use: single-byte tags with definite
//! lengths. Hostile input gives `None`, never a panic or a loop.

/// One tag-length-value.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tlv<'a> {
    pub tag: u8,
    pub value: &'a [u8],
    /// The whole encoding, tag and length included.
    pub raw: &'a [u8],
}

/// The first TLV of `data` and what follows it.
pub(crate) fn next(data: &[u8]) -> Option<(Tlv<'_>, &[u8])> {
    let (&tag, rest) = data.split_first()?;
    // Multi-byte tags do not occur.
    if tag & 0x1F == 0x1F {
        return None;
    }
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        // 0x80 is the indefinite form, which DER forbids.
        let count = usize::from(first & 0x7F);
        if count == 0 || count > 2 {
            return None;
        }
        let (bytes, rest) = rest.split_at_checked(count)?;
        let len = bytes
            .iter()
            .fold(0usize, |len, &b| len.wrapping_shl(8) | usize::from(b));
        (len, rest)
    };
    let (value, after) = rest.split_at_checked(len)?;
    let raw = data.get(..data.len().checked_sub(after.len())?)?;
    Some((Tlv { tag, value, raw }, after))
}

/// Most fields read from one sequence.
const MAX_FIELDS: usize = 16;

/// The fields inside a sequence's value, all of which must parse.
pub(crate) fn fields(mut data: &[u8]) -> Option<Vec<Tlv<'_>>> {
    let mut out = Vec::new();
    while !data.is_empty() {
        if out.len() >= MAX_FIELDS {
            return None;
        }
        let (tlv, rest) = next(data)?;
        out.push(tlv);
        data = rest;
    }
    Some(out)
}

/// The first field of `fields` tagged `tag`.
pub(crate) fn field<'a>(fields: &[Tlv<'a>], tag: u8) -> Option<Tlv<'a>> {
    fields.iter().find(|f| f.tag == tag).copied()
}

/// An integer's value as a `u64` (big-endian, at most 9 bytes with a leading
/// zero).
pub(crate) fn uint(value: &[u8]) -> Option<u64> {
    let value = match value.split_first() {
        Some((0, rest)) if rest.len() == 8 => rest,
        _ => value,
    };
    if value.is_empty() || value.len() > 8 {
        return None;
    }
    Some(
        value
            .iter()
            .fold(0u64, |v, &b| v.wrapping_shl(8) | u64::from(b)),
    )
}
