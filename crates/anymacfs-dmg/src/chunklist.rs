use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use num_bigint_dig::BigUint;
use sha2::{Digest, Sha256};
use tracing::debug;

use crate::{DmgError, Result};

/// Apple EFI ROM RSA-2048 public key modulus (`Apple_EFI_ROM_public_key_1`) used solely to verify
/// `.chunklist` cryptographic signatures (public key, exponent `0x10001`).
pub const APPLE_EFI_ROM_PUBLIC_KEY_1_HEX: &str = "C3E748CAD9CD384329E10E25A91E43E1A762FF529ADE578C935BDDF9B13F2179D4855E6FC89E9E29CA12517D17DFA1EDCE0BEBF0EA7B461FFE61D94E2BDF72C196F89ACD3536B644064014DAE25A15DB6BB0852ECBD120916318D1CCDEA3C84C92ED743FC176D0BACA920D3FCF3158AFF731F88CE0623182A8ED67E650515F75745909F07D415F55FC15A35654D118C55A462D37A3ACDA08612F3F3F6571761EFCCBCC299AEE99B3A4FD6212CCFFF5EF37A2C334E871191F7E1C31960E010A54E86FA3F62E6D6905E1CD57732410A3EB0C6B4DEFDABE9F59BF1618758C751CD56CEF851D1C0EAA1C558E37AC108DA9089863D20E2E7E4BF475EC66FE6B3EFDCF";

pub const CNKL_MAGIC: &[u8; 4] = b"CNKL";
pub const CNKL_HEADER_SIZE: usize = 0x24;
pub const CNKL_ENTRY_SIZE: usize = 0x24;
pub const CNKL_SIGNATURE_SIZE: usize = 256;
pub const RSA_PUBLIC_EXPONENT: u32 = 0x10001;

/// DER DigestInfo prefix for SHA-256 (19 bytes).
pub const SHA256_DIGEST_INFO_PREFIX: [u8; 19] = [
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkListHeader {
    pub magic: [u8; 4],
    pub header_size: u32,
    pub file_version: u8,
    pub chunk_method: u8,
    pub signature_method: u8,
    pub chunk_count: u64,
    pub chunk_offset: u64,
    pub signature_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkEntry {
    pub size: u32,
    pub sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkList {
    pub header: ChunkListHeader,
    pub chunks: Vec<ChunkEntry>,
    pub signature_le: [u8; CNKL_SIGNATURE_SIZE],
    pub signed_digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedImageInfo {
    pub total_bytes: u64,
    pub chunk_count: usize,
    pub dmg_sha256_hex: String,
}

pub fn apple_efi_rom_public_key_bytes() -> [u8; 256] {
    let decoded = hex::decode(APPLE_EFI_ROM_PUBLIC_KEY_1_HEX)
        .expect("hardcoded Apple EFI ROM public key hex is valid");
    let mut out = [0u8; 256];
    out.copy_from_slice(&decoded);
    out
}

/// Parses a `.chunklist` byte slice and verifies its RSA-2048 PKCS#1 v1.5 signature
/// against `APPLE_EFI_ROM_PUBLIC_KEY_1_HEX` (or a custom 256-byte modulus in tests).
pub fn parse_and_verify_chunklist(data: &[u8]) -> Result<ChunkList> {
    let modulus = apple_efi_rom_public_key_bytes();
    parse_and_verify_chunklist_with_modulus(data, &modulus)
}

pub fn parse_and_verify_chunklist_with_modulus(
    data: &[u8],
    modulus_be: &[u8; 256],
) -> Result<ChunkList> {
    if data.len() < CNKL_HEADER_SIZE {
        return Err(DmgError::ChunkList(format!(
            "chunklist too small: {} bytes",
            data.len()
        )));
    }

    let magic: [u8; 4] = data[0..4].try_into().unwrap();
    if &magic != CNKL_MAGIC {
        return Err(DmgError::ChunkList(format!(
            "invalid CNKL magic: {:?}",
            magic
        )));
    }

    let header_size = u32::from_le_bytes(data[4..8].try_into().unwrap());
    let file_version = data[8];
    let chunk_method = data[9];
    let signature_method = data[10];
    // data[11] is 1-byte padding
    let chunk_count = u64::from_le_bytes(data[12..20].try_into().unwrap());
    let chunk_offset = u64::from_le_bytes(data[20..28].try_into().unwrap());
    let signature_offset = u64::from_le_bytes(data[28..36].try_into().unwrap());

    if header_size as usize != CNKL_HEADER_SIZE {
        return Err(DmgError::ChunkList(format!(
            "unexpected header size: {header_size}"
        )));
    }
    if file_version != 1 {
        return Err(DmgError::ChunkList(format!(
            "unsupported file version: {file_version}"
        )));
    }
    if chunk_method != 1 {
        return Err(DmgError::ChunkList(format!(
            "unsupported chunk method: {chunk_method}"
        )));
    }
    if chunk_count == 0 {
        return Err(DmgError::ChunkList("chunk_count must be > 0".into()));
    }
    if chunk_offset as usize != CNKL_HEADER_SIZE {
        return Err(DmgError::ChunkList(format!(
            "unexpected chunk_offset: {chunk_offset:#x}"
        )));
    }

    let expected_sig_offset = chunk_offset
        .checked_add(chunk_count.saturating_mul(CNKL_ENTRY_SIZE as u64))
        .ok_or_else(|| DmgError::ChunkList("chunklist size overflow".into()))?;
    if signature_offset != expected_sig_offset {
        return Err(DmgError::ChunkList(format!(
            "signature_offset mismatch: got {signature_offset}, expected {expected_sig_offset}"
        )));
    }

    match signature_method {
        1 => {}
        2 => {
            return Err(DmgError::ChunkList(
                "chunklist missing digital signature (signature_method=2)".into(),
            ));
        }
        other => {
            return Err(DmgError::ChunkList(format!(
                "unsupported signature_method: {other}"
            )));
        }
    }

    let sig_offset_usize = usize::try_from(signature_offset)
        .map_err(|_| DmgError::ChunkList("signature_offset exceeds usize".into()))?;
    let expected_total_len = sig_offset_usize
        .checked_add(CNKL_SIGNATURE_SIZE)
        .ok_or_else(|| DmgError::ChunkList("chunklist total length overflow".into()))?;

    if data.len() != expected_total_len {
        return Err(DmgError::ChunkList(format!(
            "chunklist length mismatch: got {} bytes, expected {}",
            data.len(),
            expected_total_len
        )));
    }

    let chunk_count_usize = usize::try_from(chunk_count)
        .map_err(|_| DmgError::ChunkList("chunk_count exceeds usize".into()))?;
    let mut chunks = Vec::with_capacity(chunk_count_usize);
    let mut hasher = Sha256::new();
    hasher.update(&data[..CNKL_HEADER_SIZE]);

    for idx in 0..chunk_count_usize {
        let start = CNKL_HEADER_SIZE + idx * CNKL_ENTRY_SIZE;
        let entry = &data[start..start + CNKL_ENTRY_SIZE];
        hasher.update(entry);

        let size = u32::from_le_bytes(entry[0..4].try_into().unwrap());
        let sha256: [u8; 32] = entry[4..36].try_into().unwrap();
        chunks.push(ChunkEntry { size, sha256 });
    }

    let signed_digest: [u8; 32] = hasher.finalize().into();
    let signature_le: [u8; CNKL_SIGNATURE_SIZE] =
        data[sig_offset_usize..sig_offset_usize + CNKL_SIGNATURE_SIZE]
            .try_into()
            .unwrap();

    verify_rsa2048_pkcs1v15_le(&signature_le, &signed_digest, modulus_be)?;

    Ok(ChunkList {
        header: ChunkListHeader {
            magic,
            header_size,
            file_version,
            chunk_method,
            signature_method,
            chunk_count,
            chunk_offset,
            signature_offset,
        },
        chunks,
        signature_le,
        signed_digest,
    })
}

/// Verifies a 256-byte **little-endian** RSA-2048 PKCS#1 v1.5 SHA-256 signature.
pub fn verify_rsa2048_pkcs1v15_le(
    signature_le: &[u8; CNKL_SIGNATURE_SIZE],
    digest: &[u8; 32],
    modulus_be: &[u8; 256],
) -> Result<()> {
    let n = BigUint::from_bytes_be(modulus_be);
    let sig = BigUint::from_bytes_le(signature_le);

    if sig >= n {
        return Err(DmgError::ChunkList(
            "RSA signature value is >= modulus".into(),
        ));
    }

    let e = BigUint::from(RSA_PUBLIC_EXPONENT);
    let decrypted = sig.modpow(&e, &n);
    let decrypted_be = decrypted.to_bytes_be();

    if decrypted_be.len() > 256 {
        return Err(DmgError::ChunkList(
            "decrypted RSA block exceeds 256 bytes".into(),
        ));
    }

    let mut padded = [0u8; 256];
    padded[256 - decrypted_be.len()..].copy_from_slice(&decrypted_be);

    // Expect: 0x00 || 0x01 || 0xFF * 202 || 0x00 || DigestInfo(19) || Digest(32)
    if padded[0] != 0x00 || padded[1] != 0x01 {
        return Err(DmgError::ChunkList(
            "RSA signature verification failed (invalid PKCS#1 v1.5 header)".into(),
        ));
    }
    if !padded[2..204].iter().all(|&b| b == 0xFF) {
        return Err(DmgError::ChunkList(
            "RSA signature verification failed (invalid PKCS#1 v1.5 padding)".into(),
        ));
    }
    if padded[204] != 0x00 {
        return Err(DmgError::ChunkList(
            "RSA signature verification failed (missing 0x00 separator)".into(),
        ));
    }
    if padded[205..224] != SHA256_DIGEST_INFO_PREFIX {
        return Err(DmgError::ChunkList(
            "RSA signature verification failed (DigestInfo mismatch)".into(),
        ));
    }
    if padded[224..256] != *digest {
        return Err(DmgError::ChunkList(
            "RSA signature verification failed (digest mismatch)".into(),
        ));
    }

    Ok(())
}

/// Verifies `dmg_path` chunk-by-chunk against the RSA-verified `.chunklist` at `chunklist_path`.
pub fn verify_dmg_with_chunklist(
    dmg_path: &Path,
    chunklist_path: &Path,
) -> Result<VerifiedImageInfo> {
    let modulus = apple_efi_rom_public_key_bytes();
    verify_dmg_with_chunklist_and_modulus(dmg_path, chunklist_path, &modulus)
}

pub fn verify_dmg_with_chunklist_and_modulus(
    dmg_path: &Path,
    chunklist_path: &Path,
    modulus_be: &[u8; 256],
) -> Result<VerifiedImageInfo> {
    let chunklist_bytes = std::fs::read(chunklist_path)?;
    let chunklist = parse_and_verify_chunklist_with_modulus(&chunklist_bytes, modulus_be)?;

    let dmg_file = File::open(dmg_path)?;
    let mut reader = BufReader::with_capacity(1024 * 1024, dmg_file);
    let mut whole_hasher = Sha256::new();
    let mut buf = Vec::new();
    let mut total_bytes = 0u64;

    for (idx, chunk) in chunklist.chunks.iter().enumerate() {
        let expected_len = chunk.size as usize;
        buf.resize(expected_len, 0);
        if let Err(e) = reader.read_exact(&mut buf) {
            return Err(DmgError::ChunkList(format!(
                "chunk {} failed to read {} bytes: {e}",
                idx + 1,
                expected_len
            )));
        }
        let actual_hash: [u8; 32] = Sha256::digest(&buf).into();
        if actual_hash != chunk.sha256 {
            return Err(DmgError::ChunkList(format!(
                "chunk {} SHA-256 mismatch (expected {}, got {})",
                idx + 1,
                hex::encode(chunk.sha256),
                hex::encode(actual_hash)
            )));
        }
        whole_hasher.update(&buf);
        total_bytes += expected_len as u64;
        if (idx + 1) % 32 == 0 {
            debug!(
                chunk = idx + 1,
                total_chunks = chunklist.chunks.len(),
                "verified chunklist progress"
            );
        }
    }

    let mut trailing = [0u8; 1];
    if reader.read(&mut trailing)? != 0 {
        return Err(DmgError::ChunkList(
            "invalid image: DMG is larger than chunklist".into(),
        ));
    }

    let dmg_sha256_hex = hex::encode(whole_hasher.finalize());

    Ok(VerifiedImageInfo {
        total_bytes,
        chunk_count: chunklist.chunks.len(),
        dmg_sha256_hex,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::OsRng;
    use rsa::traits::PublicKeyParts;
    use rsa::{Pkcs1v15Sign, RsaPrivateKey};

    fn build_signed_chunklist(
        chunks_data: &[&[u8]],
        priv_key: &RsaPrivateKey,
        signature_method: u8,
    ) -> Vec<u8> {
        let chunk_count = chunks_data.len() as u64;
        let chunk_offset = CNKL_HEADER_SIZE as u64;
        let signature_offset = chunk_offset + chunk_count * (CNKL_ENTRY_SIZE as u64);

        let mut out = Vec::new();
        out.extend_from_slice(CNKL_MAGIC);
        out.extend_from_slice(&(CNKL_HEADER_SIZE as u32).to_le_bytes());
        out.push(1); // file_version
        out.push(1); // chunk_method
        out.push(signature_method);
        out.push(0); // padding
        out.extend_from_slice(&chunk_count.to_le_bytes());
        out.extend_from_slice(&chunk_offset.to_le_bytes());
        out.extend_from_slice(&signature_offset.to_le_bytes());
        assert_eq!(out.len(), CNKL_HEADER_SIZE);

        for chunk in chunks_data {
            let digest: [u8; 32] = Sha256::digest(chunk).into();
            out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            out.extend_from_slice(&digest);
        }

        let digest: [u8; 32] = Sha256::digest(&out).into();
        if signature_method == 1 {
            // Raw PKCS#1 v1.5 signing: DigestInfo(19) || digest(32)
            let mut msg = Vec::with_capacity(SHA256_DIGEST_INFO_PREFIX.len() + 32);
            msg.extend_from_slice(&SHA256_DIGEST_INFO_PREFIX);
            msg.extend_from_slice(&digest);

            let mut sig_be = priv_key
                .sign(Pkcs1v15Sign::new_unprefixed(), &msg)
                .expect("RSA sign");
            assert_eq!(sig_be.len(), 256);
            // Apple CNKL stores RSA-2048 signatures in little-endian byte order.
            sig_be.reverse();
            out.extend_from_slice(&sig_be);
        } else if signature_method == 2 {
            out.extend_from_slice(&digest);
        }
        out
    }

    #[test]
    fn apple_public_key_is_256_bytes() {
        let key = apple_efi_rom_public_key_bytes();
        assert_eq!(key.len(), 256);
        assert_eq!(key[0], 0xC3);
        assert_eq!(key[255], 0xCF);
    }

    #[test]
    fn verify_synthetic_cnkl_le_signature_and_chunks() {
        let mut rng = OsRng;
        let priv_key = RsaPrivateKey::new(&mut rng, 2048).expect("2048-bit keypair");
        assert_eq!(priv_key.e(), &BigUint::from(RSA_PUBLIC_EXPONENT));

        let n_bytes_vec = priv_key.n().to_bytes_be();
        assert_eq!(n_bytes_vec.len(), 256);
        let mut modulus_be = [0u8; 256];
        modulus_be.copy_from_slice(&n_bytes_vec);

        let chunk1 = vec![0xAAu8; 4096];
        let chunk2 = vec![0x55u8; 1024];
        let dmg_bytes = [chunk1.as_slice(), chunk2.as_slice()].concat();

        let cnkl_bytes = build_signed_chunklist(&[&chunk1, &chunk2], &priv_key, 1);
        let parsed = parse_and_verify_chunklist_with_modulus(&cnkl_bytes, &modulus_be)
            .expect("valid signed chunklist");
        assert_eq!(parsed.chunks.len(), 2);
        assert_eq!(parsed.chunks[0].size, 4096);
        assert_eq!(parsed.chunks[1].size, 1024);

        // Verify disk-backed DMG + chunklist
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-cnkl")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dmg_path = dir.join("test.dmg");
        let cnk_path = dir.join("test.chunklist");
        std::fs::write(&dmg_path, &dmg_bytes).unwrap();
        std::fs::write(&cnk_path, &cnkl_bytes).unwrap();

        let info = verify_dmg_with_chunklist_and_modulus(&dmg_path, &cnk_path, &modulus_be)
            .expect("dmg verifies cleanly");
        assert_eq!(info.total_bytes, 5120);
        assert_eq!(info.chunk_count, 2);

        // Tamper 1 byte in DMG -> must fail chunk hash check
        let mut bad_dmg = dmg_bytes.clone();
        bad_dmg[4200] ^= 0x01;
        std::fs::write(&dmg_path, &bad_dmg).unwrap();
        let err = verify_dmg_with_chunklist_and_modulus(&dmg_path, &cnk_path, &modulus_be)
            .expect_err("tampered dmg must fail");
        assert!(err.to_string().contains("SHA-256 mismatch"));

        // Tamper 1 byte in CNKL signature -> must fail RSA verification
        let mut bad_cnkl = cnkl_bytes.clone();
        let last = bad_cnkl.len() - 1;
        bad_cnkl[last] ^= 0x01;
        let err = parse_and_verify_chunklist_with_modulus(&bad_cnkl, &modulus_be)
            .expect_err("tampered signature must fail");
        assert!(err.to_string().contains("RSA signature"));

        // Unsigned method=2 must be rejected
        let unsigned_cnkl = build_signed_chunklist(&[&chunk1], &priv_key, 2);
        let err = parse_and_verify_chunklist_with_modulus(&unsigned_cnkl, &modulus_be)
            .expect_err("unsigned chunklist must fail");
        assert!(err.to_string().contains("missing digital signature"));

        // Truncated DMG (missing trailing bytes) must fail chunk read
        let trunc_dmg = &dmg_bytes[..dmg_bytes.len() - 1];
        std::fs::write(&dmg_path, trunc_dmg).unwrap();
        let err = verify_dmg_with_chunklist_and_modulus(&dmg_path, &cnk_path, &modulus_be)
            .expect_err("truncated dmg must fail");
        assert!(err.to_string().contains("failed to read"));

        // Oversized DMG (extra trailing byte past chunklist total) must fail
        let mut oversized_dmg = dmg_bytes.clone();
        oversized_dmg.push(0x99);
        std::fs::write(&dmg_path, &oversized_dmg).unwrap();
        let err = verify_dmg_with_chunklist_and_modulus(&dmg_path, &cnk_path, &modulus_be)
            .expect_err("oversized dmg must fail");
        assert!(err.to_string().contains("DMG is larger than chunklist"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_chunklist_header_fields_rejected() {
        let dummy_mod = [0xFFu8; 256];

        // Helper building a structurally valid 1-chunk header + entry + dummy 256-byte sig
        let valid_skeleton = || -> Vec<u8> {
            let chunk_count = 1u64;
            let chunk_offset = CNKL_HEADER_SIZE as u64;
            let sig_offset = chunk_offset + chunk_count * (CNKL_ENTRY_SIZE as u64);
            let mut buf = Vec::new();
            buf.extend_from_slice(CNKL_MAGIC);
            buf.extend_from_slice(&(CNKL_HEADER_SIZE as u32).to_le_bytes());
            buf.push(1); // file_version
            buf.push(1); // chunk_method
            buf.push(1); // signature_method
            buf.push(0); // padding
            buf.extend_from_slice(&chunk_count.to_le_bytes());
            buf.extend_from_slice(&chunk_offset.to_le_bytes());
            buf.extend_from_slice(&sig_offset.to_le_bytes());
            buf.extend_from_slice(&[0u8; CNKL_ENTRY_SIZE]);
            buf.extend_from_slice(&[0u8; CNKL_SIGNATURE_SIZE]);
            buf
        };

        // Too small (< CNKL_HEADER_SIZE)
        let err = parse_and_verify_chunklist_with_modulus(&[0u8; 10], &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("too small"));

        // Invalid magic
        let mut bad_magic = valid_skeleton();
        bad_magic[0..4].copy_from_slice(b"NOPE");
        let err = parse_and_verify_chunklist_with_modulus(&bad_magic, &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("invalid CNKL magic"));

        // Unexpected header_size
        let mut bad_hdr_size = valid_skeleton();
        bad_hdr_size[4..8].copy_from_slice(&32u32.to_le_bytes());
        let err = parse_and_verify_chunklist_with_modulus(&bad_hdr_size, &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("unexpected header size"));

        // Unsupported file_version
        let mut bad_ver = valid_skeleton();
        bad_ver[8] = 2;
        let err = parse_and_verify_chunklist_with_modulus(&bad_ver, &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("unsupported file version"));

        // Unsupported chunk_method
        let mut bad_cm = valid_skeleton();
        bad_cm[9] = 9;
        let err = parse_and_verify_chunklist_with_modulus(&bad_cm, &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("unsupported chunk method"));

        // Zero chunk_count
        let mut zero_chunks = valid_skeleton();
        zero_chunks[12..20].copy_from_slice(&0u64.to_le_bytes());
        zero_chunks[28..36].copy_from_slice(&(CNKL_HEADER_SIZE as u64).to_le_bytes());
        let err = parse_and_verify_chunklist_with_modulus(&zero_chunks, &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("chunk_count must be > 0"));

        // Unexpected chunk_offset
        let mut bad_co = valid_skeleton();
        bad_co[20..28].copy_from_slice(&40u64.to_le_bytes());
        let err = parse_and_verify_chunklist_with_modulus(&bad_co, &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("unexpected chunk_offset"));

        // signature_offset mismatch
        let mut bad_so = valid_skeleton();
        bad_so[28..36].copy_from_slice(&999u64.to_le_bytes());
        let err = parse_and_verify_chunklist_with_modulus(&bad_so, &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("signature_offset mismatch"));

        // Unsupported signature_method (3)
        let mut bad_sm = valid_skeleton();
        bad_sm[10] = 3;
        let err = parse_and_verify_chunklist_with_modulus(&bad_sm, &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("unsupported signature_method"));

        // Length mismatch (short & trailing)
        let mut short_len = valid_skeleton();
        short_len.pop();
        let err = parse_and_verify_chunklist_with_modulus(&short_len, &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("chunklist length mismatch"));

        let mut long_len = valid_skeleton();
        long_len.push(0);
        let err = parse_and_verify_chunklist_with_modulus(&long_len, &dummy_mod).unwrap_err();
        assert!(err.to_string().contains("chunklist length mismatch"));

        // RSA signature >= modulus rejected
        let sig_ge_mod = [0xFFu8; CNKL_SIGNATURE_SIZE];
        let err = verify_rsa2048_pkcs1v15_le(&sig_ge_mod, &[0u8; 32], &dummy_mod).unwrap_err();
        assert!(err.to_string().contains(">= modulus"));
    }
}
