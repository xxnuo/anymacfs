# Patches to atlas-apfs 26.1.1-a

This directory vendors `atlas-apfs` v26.1.1-a (MPL-2.0, Copyright Julian A. Loy)
with minimal targeted fixes required by `anymacfs`.

## 0001: Allow `INCOMPAT_ENC_ROLLED` when encryption rolling is complete

- File: `src/volume.rs` (`check_features`)
- Change: Removed the unconditional 5-line rejection of `INCOMPAT_ENC_ROLLED` (`0x4`).
- Rationale: On macOS Sequoia FileVault volumes that have completed encryption
  setup (including historical encryption key rolling), `INCOMPAT_ENC_ROLLED`
  remains set permanently on the volume superblock even though encryption is
  not in progress (`apfs_er_state_oid == 0`). Unconditionally rejecting this
  flag causes valid FileVault volumes to fail with
  `this volume is part-way through changing its encryption`.
- Safety: Active encryption/decryption transitions remain guarded in
  `src/crypt/unlock.rs` line 118 (`if sb.er_state_oid != 0`).
