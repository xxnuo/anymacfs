// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! AES key wrap and unwrap (RFC 3394), for 128-bit and 256-bit wrapping keys.

use aes::cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes256};
use zeroize::Zeroizing;

/// The integrity check value of RFC 3394 §2.2.3.1.
const ICV: u64 = 0xA6A6_A6A6_A6A6_A6A6;
/// Longest key wrapped or unwrapped, in bytes (APFS wraps 16 or 32).
const MAX_KEY: usize = 64;

enum Cipher {
    Aes128(Box<Aes128>),
    Aes256(Box<Aes256>),
}

impl Cipher {
    fn new(key: &[u8]) -> Option<Self> {
        match key.len() {
            16 => Aes128::new_from_slice(key)
                .ok()
                .map(|c| Self::Aes128(Box::new(c))),
            32 => Aes256::new_from_slice(key)
                .ok()
                .map(|c| Self::Aes256(Box::new(c))),
            _ => None,
        }
    }

    fn decrypt(&self, block: &mut [u8; 16]) {
        let b: &mut Block<Aes128> = block.into();
        match self {
            Self::Aes128(c) => c.decrypt_block(b),
            Self::Aes256(c) => c.decrypt_block(b),
        }
    }

    fn encrypt(&self, block: &mut [u8; 16]) {
        let b: &mut Block<Aes128> = block.into();
        match self {
            Self::Aes128(c) => c.encrypt_block(b),
            Self::Aes256(c) => c.encrypt_block(b),
        }
    }
}

/// The 64-bit words of a wrapped or plain key: a whole number of them, at
/// least two and at most [`MAX_KEY`] bytes.
fn words(data: &[u8]) -> Option<Zeroizing<Vec<u64>>> {
    let (chunks, rest) = data.as_chunks::<8>();
    if !rest.is_empty() || chunks.len() < 2 || data.len() > MAX_KEY.saturating_add(8) {
        return None;
    }
    Some(Zeroizing::new(
        chunks.iter().map(|c| u64::from_be_bytes(*c)).collect(),
    ))
}

fn join(a: u64, r: u64) -> [u8; 16] {
    (u128::from(a) << 64 | u128::from(r)).to_be_bytes()
}

fn split(block: [u8; 16]) -> (u64, u64) {
    let v = u128::from_be_bytes(block);
    // The two halves of a 128-bit value: each fits in 64 bits.
    (
        u64::try_from(v >> 64).unwrap_or(0),
        u64::try_from(v & u128::from(u64::MAX)).unwrap_or(0),
    )
}

/// The key inside `wrapped` (8 bytes longer than the key), unwrapped with
/// `kek` (16 or 32 bytes). `None` when the integrity check fails (the wrong
/// key) or a length is not one RFC 3394 allows.
pub(crate) fn unwrap(kek: &[u8], wrapped: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let cipher = Cipher::new(kek)?;
    let mut w = words(wrapped)?;
    let mut a = *w.first()?;
    let r = w.get_mut(1..)?;
    let n = u64::try_from(r.len()).ok()?;
    for j in (0..6u64).rev() {
        for (i, word) in r.iter_mut().enumerate().rev() {
            // n <= 8 and j < 6: t is at most 48.
            let t = n
                .saturating_mul(j)
                .saturating_add(u64::try_from(i).ok()?)
                .saturating_add(1);
            let mut block = join(a ^ t, *word);
            cipher.decrypt(&mut block);
            (a, *word) = split(block);
        }
    }
    (a == ICV).then(|| Zeroizing::new(r.iter().flat_map(|v| v.to_be_bytes()).collect()))
}

/// `key` (a multiple of 8 bytes, at least 16) wrapped with `kek`.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "the tests build volumes with it; the writer will")
)]
pub(crate) fn wrap(kek: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    let cipher = Cipher::new(kek)?;
    let mut r = words(key)?;
    let n = u64::try_from(r.len()).ok()?;
    let mut a = ICV;
    for j in 0..6u64 {
        for (i, word) in r.iter_mut().enumerate() {
            let t = n
                .saturating_mul(j)
                .saturating_add(u64::try_from(i).ok()?)
                .saturating_add(1);
            let mut block = join(a, *word);
            cipher.encrypt(&mut block);
            let (hi, lo) = split(block);
            a = hi ^ t;
            *word = lo;
        }
    }
    Some(
        std::iter::once(a)
            .chain(r.iter().copied())
            .flat_map(u64::to_be_bytes)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// RFC 3394 §4.1 and §4.6.
    #[test]
    fn rfc_3394_vectors() {
        for (kek, key, wrapped) in [
            (
                "000102030405060708090A0B0C0D0E0F",
                "00112233445566778899AABBCCDDEEFF",
                "1FA68B0A8112B447AEF34BD8FB5A7B829D3E862371D2CFE5",
            ),
            (
                "000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F",
                "00112233445566778899AABBCCDDEEFF000102030405060708090A0B0C0D0E0F",
                "28C9F404C4B810F4CBCCB35CFB87F8263F5786E2D80ED326CBC7F0E71A99F43BFB988B9B7A02DD21",
            ),
        ] {
            let (kek, key, wrapped) = (hex(kek), hex(key), hex(wrapped));
            assert_eq!(wrap(&kek, &key).unwrap(), wrapped);
            assert_eq!(*unwrap(&kek, &wrapped).unwrap(), key);
            let mut bad = wrapped.clone();
            bad[3] ^= 1;
            assert!(unwrap(&kek, &bad).is_none());
        }
    }

    #[test]
    fn refuses_lengths_outside_the_rfc() {
        let kek = [0u8; 32];
        for len in [0usize, 7, 8, 12, 23, 80, 4096] {
            assert!(unwrap(&kek, &vec![0; len]).is_none(), "{len}");
        }
        assert!(unwrap(&[0u8; 24], &[0; 40]).is_none());
    }
}
