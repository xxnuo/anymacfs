//! Host-side `virtio-vsock` (`/dev/vhost-vsock` + `AF_VSOCK`) probing and host-global CID
//! reservation.
//!
//! Linux `/dev/vhost-vsock` CIDs (`>= 3`) are global across the entire host (including across
//! containers sharing `/dev/vhost-vsock`). [`VsockReservation::allocate`] probes both
//! `socket(AF_VSOCK, SOCK_STREAM)` (which fails under default Docker seccomp if `seccomp=unconfined`
//! was not passed) and `/dev/vhost-vsock`, then claims a free CID with `VHOST_SET_OWNER` +
//! `VHOST_VSOCK_SET_GUEST_CID`. Holding the fd reserves the CID until right before QEMU spawns
//! ([`VsockReservation::release`]), avoiding CID collisions across concurrent VMs.

use std::fs::OpenOptions;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::debug;

pub const AF_VSOCK: libc::c_int = 40;
/// Preferred deterministic CID so single-VM `FAST_BOOT` snapshots reuse the same CID across runs.
pub const DEFAULT_VSOCK_CID: u32 = 100;

const MIN_GUEST_CID: u32 = 3;
const VHOST_SET_OWNER: libc::Ioctl = 0xAF01 as libc::Ioctl;
const VHOST_VSOCK_SET_GUEST_CID: libc::Ioctl = 0x4008_AF60 as libc::Ioctl;

/// Probes whether the host kernel & seccomp policy allow creating `AF_VSOCK` stream sockets.
pub fn probe_af_vsock() -> bool {
    let fd = unsafe { libc::socket(AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd >= 0 {
        unsafe { libc::close(fd) };
        true
    } else {
        debug!(
            error = %io::Error::last_os_error(),
            "AF_VSOCK socket probe failed"
        );
        false
    }
}

/// Probes whether `/dev/vhost-vsock` exists and can be opened `O_RDWR` (auto-loading `vhost_vsock`).
pub fn probe_vhost_vsock_device() -> bool {
    let p = Path::new("/dev/vhost-vsock");
    if !p.exists() {
        return false;
    }
    OpenOptions::new().read(true).write(true).open(p).is_ok()
}

/// Holds a reserved `/dev/vhost-vsock` CID until right before QEMU is spawned.
#[derive(Debug)]
pub struct VsockReservation {
    cid: u32,
    fd: Option<OwnedFd>,
}

impl VsockReservation {
    /// Probes `AF_VSOCK` + `/dev/vhost-vsock` and reserves a free host-global CID.
    /// Tries `preferred_cid` (if `>= 3`), then [`DEFAULT_VSOCK_CID`], then pseudo-random CIDs.
    pub fn allocate(preferred_cid: Option<u32>) -> Result<Self, String> {
        if !probe_af_vsock() {
            return Err("AF_VSOCK stream socket unavailable (kernel/seccomp)".into());
        }

        let mut candidates = Vec::with_capacity(34);
        if let Some(c) = preferred_cid {
            if c >= MIN_GUEST_CID {
                candidates.push(c);
            }
        }
        if !candidates.contains(&DEFAULT_VSOCK_CID) {
            candidates.push(DEFAULT_VSOCK_CID);
        }

        let seed = (std::process::id() as u64).wrapping_mul(2_654_435_761)
            ^ SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
        for i in 0..32u64 {
            let mixed = seed.wrapping_add(i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let cid = 101 + ((mixed ^ (mixed >> 32)) % 900_000) as u32;
            if !candidates.contains(&cid) {
                candidates.push(cid);
            }
        }

        for cid in candidates {
            match try_claim_cid(cid) {
                Ok(fd) => {
                    debug!(cid, "reserved host-global /dev/vhost-vsock CID");
                    return Ok(Self { cid, fd: Some(fd) });
                }
                Err(ClaimError::InUse) => {
                    debug!(cid, "vhost-vsock CID already in use; trying next candidate");
                    continue;
                }
                Err(ClaimError::Fatal(reason)) => return Err(reason),
            }
        }

        Err("exhausted /dev/vhost-vsock CID candidates (all in use)".into())
    }

    pub fn cid(&self) -> u32 {
        self.cid
    }

    /// Releases the probe fd so QEMU's `vhost-vsock-pci` can claim `self.cid()`.
    pub fn release(&mut self) {
        self.fd = None;
    }
}

enum ClaimError {
    InUse,
    Fatal(String),
}

fn try_claim_cid(cid: u32) -> Result<OwnedFd, ClaimError> {
    let raw = unsafe {
        libc::open(
            b"/dev/vhost-vsock\0".as_ptr().cast::<libc::c_char>(),
            libc::O_RDWR | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(ClaimError::Fatal(format!(
            "open(/dev/vhost-vsock) failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: `raw` is a valid freshly opened fd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };

    if unsafe { libc::ioctl(raw, VHOST_SET_OWNER, 0 as libc::c_ulong) } < 0 {
        return Err(ClaimError::Fatal(format!(
            "ioctl(VHOST_SET_OWNER) on /dev/vhost-vsock failed: {}",
            io::Error::last_os_error()
        )));
    }

    let mut cid64: u64 = cid as u64;
    if unsafe { libc::ioctl(raw, VHOST_VSOCK_SET_GUEST_CID, &mut cid64 as *mut u64) } < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EADDRINUSE) {
            return Err(ClaimError::InUse);
        }
        return Err(ClaimError::Fatal(format!(
            "ioctl(VHOST_VSOCK_SET_GUEST_CID={cid}) failed: {err}"
        )));
    }

    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocate_and_conflict_detection_or_skip() {
        let mut r1 = match VsockReservation::allocate(Some(42420)) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("skipping vsock reservation test: {e}");
                return;
            }
        };
        assert_eq!(r1.cid(), 42420);

        // Requesting the same CID while r1 holds it must transparently allocate another free CID.
        let r2 = VsockReservation::allocate(Some(42420)).expect("second CID should succeed");
        assert_ne!(r2.cid(), 42420);
        assert!(r2.cid() >= MIN_GUEST_CID);

        // Releasing r1 makes 42420 available again immediately.
        r1.release();
        let r3 = VsockReservation::allocate(Some(42420)).expect("re-acquiring released CID");
        assert_eq!(r3.cid(), 42420);
        drop(r3);
        drop(r2);
    }
}
