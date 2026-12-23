// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The APFS writer (design `y3-apfs-write.md`): built unit by unit, wired to
//! the public API in A3 and A7. Until then it is reached by tests only.

pub(crate) mod btree;
pub(crate) mod checkpoint;
pub(crate) mod clone;
pub(crate) mod encrypted;
#[cfg(any(test, feature = "test-util"))]
pub(crate) mod encrypted_testkit;
pub(crate) mod files;
pub(crate) mod fold_table;
pub(crate) mod freequeue;
pub(crate) mod fs;
pub(crate) mod hash;
pub(crate) mod links;
#[cfg(test)]
pub(crate) mod macqueue;
pub(crate) mod mount;
pub(crate) mod omap;
pub(crate) mod recs;
#[cfg(test)]
pub(crate) mod snapshot;
pub(crate) mod spaceman;
pub(crate) mod sparse;
#[cfg(any(test, feature = "test-util"))]
pub(crate) mod testkit;
#[cfg(test)]
pub(crate) mod timing;
pub(crate) mod tx;
pub(crate) mod volume;
pub(crate) mod xattr;
