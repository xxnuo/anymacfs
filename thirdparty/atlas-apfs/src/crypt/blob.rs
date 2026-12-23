// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The wrapped keys a keybag holds, in the DER layout measured on a published
//! sample (and described in published format notes):
//!
//! ```text
//! SEQUENCE {
//!   [0] version, [1] HMAC-SHA256, [2] HMAC salt,
//!   [3] SEQUENCE { [0] version, [1] uuid, [2] flags, [3] wrapped key,
//!                  [4] iterations (KEK), [5] password salt (KEK) } }
//! ```
//!
//! The HMAC is over the whole encoding of `[3]`, keyed with
//! SHA-256(`01 16 20 17 15 05` ‖ HMAC salt).

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use super::der::{self, Tlv};

const SEQUENCE: u8 = 0x30;
const F0: u8 = 0x80;
const F1: u8 = 0x81;
const F2: u8 = 0x82;
const KEYBLOB: u8 = 0xA3;
const F3: u8 = 0x83;
const F4: u8 = 0x84;
const F5: u8 = 0x85;

/// The constant the HMAC key is derived from.
const HMAC_MAGIC: [u8; 6] = [0x01, 0x16, 0x20, 0x17, 0x15, 0x05];
/// Longest salt read.
const MAX_SALT: usize = 64;

/// A wrapped key's lengths: a 128-bit or a 256-bit key plus the 8-byte
/// RFC 3394 check value.
const WRAPPED_128: usize = 24;
const WRAPPED_256: usize = 40;

/// What both kinds of wrapped key carry, parsed but not yet checked against
/// the HMAC. Everything is parsed before the check, so damaged and hostile
/// input reaches every parser.
struct Common<'a> {
    inner: Vec<Tlv<'a>>,
    wrapped: &'a [u8],
    mac: &'a [u8],
    salt: &'a [u8],
    keyblob: &'a [u8],
}

impl<'a> Common<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        // Anything after the outer sequence is padding of the entry.
        let (outer, _) = der::next(data)?;
        if outer.tag != SEQUENCE {
            return None;
        }
        let fields = der::fields(outer.value)?;
        der::field(&fields, F0)?;
        let mac = der::field(&fields, F1)?.value;
        let salt = der::field(&fields, F2)?.value;
        let keyblob = der::field(&fields, KEYBLOB)?;
        if salt.len() > MAX_SALT {
            return None;
        }
        let inner = der::fields(keyblob.value)?;
        let wrapped = der::field(&inner, F3)?.value;
        if wrapped.len() != WRAPPED_128 && wrapped.len() != WRAPPED_256 {
            return None;
        }
        Some(Self {
            inner,
            wrapped,
            mac,
            salt,
            keyblob: keyblob.raw,
        })
    }

    /// `Some` when the HMAC matches the wrapped key's encoding.
    fn verify(&self) -> Option<()> {
        let key = Sha256::new()
            .chain_update(HMAC_MAGIC)
            .chain_update(self.salt)
            .finalize();
        let mut hmac = Hmac::<Sha256>::new_from_slice(&key).ok()?;
        hmac.update(self.keyblob);
        hmac.verify_slice(self.mac).ok()
    }
}

/// `KEK_FLAG_CORESTORAGE`: a key kept from a CoreStorage volume, wrapped
/// with a 128-bit password key.
const KEK_FLAG_CORESTORAGE: u64 = 0x0001_0000_0000_0000;

/// A wrapped key encryption key, from a volume keybag.
pub(crate) struct Kek {
    /// 24 or 40 bytes.
    pub wrapped: Vec<u8>,
    /// Bytes of the key PBKDF2 makes from the secret: 16 or 32.
    pub password_key: usize,
    /// PBKDF2-HMAC-SHA256 iterations.
    pub iterations: u64,
    pub salt: Vec<u8>,
}

impl Kek {
    /// `None` when `data` is not a wrapped KEK or its HMAC does not match.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let c = Common::parse(data)?;
        let flags = der::uint(der::field(&c.inner, F2)?.value)?;
        let iterations = der::uint(der::field(&c.inner, F4)?.value)?;
        let salt = der::field(&c.inner, F5)?.value;
        if salt.is_empty() || salt.len() > MAX_SALT {
            return None;
        }
        c.verify()?;
        Some(Self {
            wrapped: c.wrapped.to_vec(),
            password_key: if flags & KEK_FLAG_CORESTORAGE == 0 {
                32
            } else {
                16
            },
            iterations,
            salt: salt.to_vec(),
        })
    }
}

/// A wrapped volume encryption key, from the container keybag.
pub(crate) struct Vek {
    /// 24 (a volume converted from CoreStorage) or 40 bytes.
    pub wrapped: Vec<u8>,
}

impl Vek {
    /// `None` when `data` is not a wrapped VEK or its HMAC does not match.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let c = Common::parse(data)?;
        // Read so a blob missing them is refused as damaged.
        der::field(&c.inner, F1)?;
        der::uint(der::field(&c.inner, F2)?.value)?;
        c.verify()?;
        Some(Self {
            wrapped: c.wrapped.to_vec(),
        })
    }
}

/// DER for the tests' wrapped keys.
#[cfg(any(test, feature = "test-util"))]
pub(crate) mod encode {
    use super::*;

    fn tlv(tag: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        match value.len() {
            0..=127 => out.push(value.len() as u8),
            128..=255 => out.extend_from_slice(&[0x81, value.len() as u8]),
            n => out.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]),
        }
        out.extend_from_slice(value);
        out
    }

    fn sealed(keyblob: &[u8], salt: &[u8]) -> Vec<u8> {
        let keyblob = tlv(KEYBLOB, keyblob);
        let key = Sha256::new()
            .chain_update(HMAC_MAGIC)
            .chain_update(salt)
            .finalize();
        let mut hmac = Hmac::<Sha256>::new_from_slice(&key).expect("any length");
        hmac.update(&keyblob);
        let mac = hmac.finalize().into_bytes();
        let mut body = tlv(F0, &[0]);
        body.extend(tlv(F1, &mac));
        body.extend(tlv(F2, salt));
        body.extend(keyblob);
        tlv(SEQUENCE, &body)
    }

    fn keyblob(uuid: &[u8; 16], flags: u64, wrapped: &[u8]) -> Vec<u8> {
        let mut out = tlv(F0, &[0]);
        out.extend(tlv(F1, uuid));
        out.extend(tlv(F2, &flags.to_be_bytes()));
        out.extend(tlv(F3, wrapped));
        out
    }

    /// A wrapped VEK blob.
    pub(crate) fn vek(uuid: &[u8; 16], wrapped: &[u8]) -> Vec<u8> {
        sealed(&keyblob(uuid, 0x0100_a9ab, wrapped), &[7; 8])
    }

    /// A wrapped KEK blob.
    pub(crate) fn kek(uuid: &[u8; 16], wrapped: &[u8], iterations: u32, salt: &[u8]) -> Vec<u8> {
        kek_flagged(uuid, 0x0200_a9ab, wrapped, iterations, salt)
    }

    /// [`kek`] with other flags.
    pub(crate) fn kek_flagged(
        uuid: &[u8; 16],
        flags: u64,
        wrapped: &[u8],
        iterations: u32,
        salt: &[u8],
    ) -> Vec<u8> {
        let mut inner = keyblob(uuid, flags, wrapped);
        let be = iterations.to_be_bytes();
        let skip = be.iter().take_while(|&&b| b == 0).count().min(3);
        let mut number = be[skip..].to_vec();
        if number[0] & 0x80 != 0 {
            number.insert(0, 0);
        }
        inner.extend(tlv(F4, &number));
        inner.extend(tlv(F5, salt));
        sealed(&inner, &[9; 8])
    }
}
