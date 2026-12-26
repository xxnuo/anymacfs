use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
#[cfg(any(unix, windows))]
use std::sync::{mpsc, Condvar, Mutex};
use std::time::Instant;

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::{Compression, Decompress, FlushDecompress, Status};
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::{DmgError, Result};

pub const PATCH_VERSION: u32 = 2;

pub const UDIF_ZERO: u32 = 0x0000_0000;
pub const UDRW: u32 = 0x0000_0001;
pub const UDIF_IGNORE: u32 = 0x0000_0002;
pub const UDIF_ADC: u32 = 0x8000_0004;
pub const UDZO: u32 = 0x8000_0005;
pub const UDIF_BZ2: u32 = 0x8000_0006;
pub const UDIF_LZFSE: u32 = 0x8000_0007;
pub const UDIF_LZMA: u32 = 0x8000_0008;
pub const UDIF_COMMENT: u32 = 0x7FFF_FFFE;
pub const UDIF_LAST: u32 = 0xFFFF_FFFF;

pub const KOLY_SIZE: u64 = 512;
pub const KOLY_MAGIC: &[u8; 4] = b"koly";
pub const MISH_MAGIC: &[u8; 4] = b"mish";
pub const MISH_HEADER_SIZE: usize = 204;
pub const MISH_RUN_SIZE: usize = 40;
pub const MAX_DMG_XML_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_DMG_CHUNK_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_RAW_IMAGE_BYTES: u64 = 128 * 1024 * 1024 * 1024;
const SPARSE_BLOCK_SIZE: usize = 4096;

pub const SCRIPT_ORIGINAL: &[u8] = b"#\n# launchd passes the \"boot mode\" to us, if one is set for this boot\n#\n# in certain boot modes, we tell diskarbitrationd not to automatically\n# mount any other volumes. This has to happen here, before launchd\n# starts all the daemons, so we can be sure it is set before diskarbitrationd\n# starts up.\n";

pub const SCRIPT_ANCHOR: &[u8] = b"# launchd passes the \"boot mode\" to us";

pub const SEQUOIA_RC_START: &[u8] = b"#!/bin/sh\n";
pub const SEQUOIA_RC_MARKER: &[u8] = b"rc.cdrom -- Arguments";
pub const SEQUOIA_RC_END: &[u8] = b"/usr/libexec/bs-early-tasks \"$1\"\n";

/// Retry-safe bootstrap command:
/// - Does NOT create `/tmp/m` lockout marker before `exec`, so early transient failures retry cleanly.
/// - Exits loop immediately once `/tmp/anymacfs-launch.lock` exists (created inside `launch.sh`), preventing duplicate
///   invocation if `launchd` invokes `/private/etc/rc.cdrom.sh` after `recoveryosd` replacement.
/// - On Linux/Unix hosts, mounts the QEMU `virtio-9p` tag `anymacfs` to `/Volumes/anymacfs`.
/// - On Windows hosts (where QEMU lacks `virtio-9p`), scans `/dev/disk[0-9]` for the raw USTAR tar
///   disk image `agent.img` starting with `anymacfs/` and extracts it to `/tmp`.
#[cfg(not(target_os = "windows"))]
pub const SCRIPT_BOOTSTRAP: &[u8] = b"i=0;while [ ! -d /tmp/anymacfs-launch.lock ]&&[ $i -lt 60 ];do /sbin/mount_9p anymacfs >/dev/null 2>&1;[ -e /Volumes/anymacfs/launch.sh ]&&exec /Volumes/anymacfs/launch.sh;i=$((i+1));sleep 1;done\n";

#[cfg(target_os = "windows")]
pub const SCRIPT_BOOTSTRAP: &[u8] = b"i=0;while [ ! -d /tmp/anymacfs-launch.lock ]&&[ $i -lt 60 ];do for d in /dev/disk[0-9];do dd if=$d bs=512 count=1|grep -aq ^anymacfs/&&tar -xf $d -C /tmp&&exec /tmp/anymacfs/launch.sh;done;i=$((i+1));sleep 1;done\n";

/// Sequoia 15 `rc.cdrom.sh` replacement preserving early-boot setup on first invocation
/// (`/tmp/.rc_cdrom_done`) and running the retry-safe bootstrap on subsequent
/// invocations (`com.apple.recoveryosd`).
#[cfg(not(target_os = "windows"))]
pub const SEQUOIA_BOOTSTRAP_PREFIX: &[u8] = b"#!/bin/sh\nif [ ! -e /tmp/.rc_cdrom_done ];then : >/tmp/.rc_cdrom_done;mount -u -o ro /;/usr/libexec/rc.prelogindata;exec /usr/libexec/bs-early-tasks \"$1\";fi\ni=0;while [ ! -d /tmp/anymacfs-launch.lock ]&&[ $i -lt 60 ];do /sbin/mount_9p anymacfs >/dev/null 2>&1;[ -e /Volumes/anymacfs/launch.sh ]&&exec /Volumes/anymacfs/launch.sh;i=$((i+1));sleep 1;done\n";

#[cfg(target_os = "windows")]
pub const SEQUOIA_BOOTSTRAP_PREFIX: &[u8] = b"#!/bin/sh\nif [ ! -e /tmp/.rc_cdrom_done ];then : >/tmp/.rc_cdrom_done;mount -u -o ro /;/usr/libexec/rc.prelogindata;exec /usr/libexec/bs-early-tasks \"$1\";fi\nPATH=/usr/bin:/bin:/usr/sbin:/sbin;i=0;while [ ! -d /tmp/anymacfs-launch.lock ]&&[ $i -lt 60 ];do for d in /dev/disk[0-9];do dd if=$d bs=512 count=1|grep -aq ^anymacfs/&&tar -xf $d -C /tmp&&exec /tmp/anymacfs/launch.sh;done;i=$((i+1));sleep 1;done\n";

pub const RECOVERY_ORIGINAL: &[u8] = b"/usr/libexec/recoveryosd";
pub const RECOVERY_REPLACEMENT: &[u8] = b"/private/etc/rc.cdrom.sh";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KolyTrailer {
    pub file_size: u64,
    pub data_fork_offset: u64,
    pub xml_offset: u64,
    pub xml_length: u64,
    pub sector_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawExtractionMeta {
    pub total_sectors: u64,
    pub apparent_bytes: u64,
    pub written_bytes: u64,
    pub sparse_skipped_bytes: u64,
    pub raw_runs: u64,
    pub zlib_runs: u64,
    pub skipped_runs: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchedChunkLocation {
    pub blkx_index: usize,
    pub run_index: usize,
    pub run_type: u32,
    pub sector: u64,
    pub sectors: u64,
    pub physical_offset: u64,
    pub compressed_length: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchMeta {
    pub patch_version: u32,
    pub board_id: String,
    pub source_sha256: String,
    pub dmg_size: u64,
    pub patched_chunks: Vec<PatchedChunkLocation>,
}

type ChunkKey = (usize, usize);

#[derive(Debug, Clone)]
struct LoadedChunk {
    location: PatchedChunkLocation,
    decoded: Vec<u8>,
}

fn be32(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn be64(data: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn find_all(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start + needle.len() <= haystack.len() {
        if let Some(pos) = haystack[start..]
            .windows(needle.len())
            .position(|w| w == needle)
        {
            let abs = start + pos;
            out.push(abs);
            start = abs + 1;
        } else {
            break;
        }
    }
    out
}

/// Expands an anchor offset inside `decoded` to the contiguous `#`-prefixed comment block
/// surrounding it (inclusive of trailing `\n` on the final comment line).
fn extract_comment_block(decoded: &[u8], anchor_offset: usize) -> Result<(usize, usize)> {
    // Walk backward to the start of the line containing anchor_offset
    let mut block_start = match decoded[..anchor_offset].iter().rposition(|&b| b == b'\n') {
        Some(nl) => nl + 1,
        None => 0,
    };

    // Walk backward across preceding lines that begin with '#'
    while block_start > 0 {
        // Previous line ends at block_start - 1 (which is '\n')
        let prev_end = block_start - 1;
        let prev_start = match decoded[..prev_end].iter().rposition(|&b| b == b'\n') {
            Some(nl) => nl + 1,
            None => 0,
        };
        if decoded.get(prev_start) == Some(&b'#') {
            block_start = prev_start;
        } else {
            break;
        }
    }

    // Walk forward from anchor_offset across lines that begin with '#'
    let mut pos = match decoded[anchor_offset..].iter().position(|&b| b == b'\n') {
        Some(rel_nl) => anchor_offset + rel_nl + 1,
        None => return Err(DmgError::Udif("fallback comment block missing newline".into())),
    };

    while pos < decoded.len() && decoded[pos] == b'#' {
        match decoded[pos..].iter().position(|&b| b == b'\n') {
            Some(rel_nl) => {
                pos += rel_nl + 1;
            }
            None => break,
        }
    }

    Ok((block_start, pos))
}

pub fn build_padded_replacement(prefix: &[u8], original_len: usize) -> Result<Vec<u8>> {
    if prefix.len() + 2 > original_len {
        return Err(DmgError::Udif(format!(
            "bootstrap script ({} bytes + 2) exceeds replaceable rc.cdrom.sh block ({} bytes)",
            prefix.len(),
            original_len
        )));
    }
    let padding = original_len - prefix.len();
    let mut replacement = Vec::with_capacity(original_len);
    replacement.extend_from_slice(prefix);
    replacement.push(b'#');
    replacement.extend(std::iter::repeat_n(b' ', padding - 2));
    replacement.push(b'\n');
    debug_assert_eq!(replacement.len(), original_len);
    Ok(replacement)
}

pub fn build_padded_script_replacement(original_len: usize) -> Result<Vec<u8>> {
    build_padded_replacement(SCRIPT_BOOTSTRAP, original_len)
}

fn find_sequoia_rc_cdrom_spans(decoded: &[u8]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for marker_off in find_all(decoded, SEQUOIA_RC_MARKER) {
        let Some(start) = find_all(&decoded[..marker_off], SEQUOIA_RC_START)
            .into_iter()
            .last()
        else {
            continue;
        };
        let Some(rel_end) = find_all(&decoded[marker_off..], SEQUOIA_RC_END)
            .into_iter()
            .next()
        else {
            continue;
        };
        let end = marker_off + rel_end + SEQUOIA_RC_END.len();
        if end > start && end - start <= 4096 && !decoded[start..end].contains(&0) {
            if !spans.contains(&(start, end)) {
                spans.push((start, end));
            }
        }
    }
    spans
}

pub fn verify_koly_trailer(file: &mut File) -> Result<KolyTrailer> {
    let file_size = file.seek(SeekFrom::End(0))?;
    if file_size < KOLY_SIZE {
        return Err(DmgError::Udif(format!(
            "DMG too small ({file_size} bytes) to contain UDIF koly trailer"
        )));
    }

    file.seek(SeekFrom::Start(file_size - KOLY_SIZE))?;
    let mut koly = [0u8; 512];
    file.read_exact(&mut koly)?;

    if &koly[0..4] != KOLY_MAGIC {
        return Err(DmgError::Udif(
            "Recovery image has no UDIF koly trailer".into(),
        ));
    }

    let data_fork_offset = be64(&koly, 24);
    let xml_offset = be64(&koly, 216);
    let xml_length = be64(&koly, 224);
    let sector_count = be64(&koly, 492);

    if xml_length == 0 {
        return Err(DmgError::Udif("UDIF XML plist length is zero".into()));
    }
    if xml_length > MAX_DMG_XML_BYTES {
        return Err(DmgError::Udif(format!(
            "UDIF XML plist length ({xml_length} bytes) exceeds limit ({MAX_DMG_XML_BYTES} bytes)"
        )));
    }
    let xml_end = xml_offset
        .checked_add(xml_length)
        .ok_or_else(|| DmgError::Udif("UDIF XML offset overflow".into()))?;
    if xml_end > file_size - KOLY_SIZE {
        return Err(DmgError::Udif(format!(
            "UDIF XML plist ({xml_offset}..{xml_end}) extends past koly trailer"
        )));
    }

    Ok(KolyTrailer {
        file_size,
        data_fork_offset,
        xml_offset,
        xml_length,
        sector_count,
    })
}

fn read_and_decode_run(
    file: &mut File,
    file_size: u64,
    run_type: u32,
    physical_offset: u64,
    compressed_length: u64,
    sectors: u64,
    blkx_index: usize,
    run_index: usize,
) -> Result<Vec<u8>> {
    if compressed_length > MAX_DMG_CHUNK_BYTES {
        return Err(DmgError::Udif(format!(
            "DMG chunk {blkx_index}/{run_index} compressed_length ({compressed_length} bytes) exceeds limit ({MAX_DMG_CHUNK_BYTES} bytes)"
        )));
    }
    let end_offset = physical_offset
        .checked_add(compressed_length)
        .ok_or_else(|| {
            DmgError::Udif(format!(
                "DMG chunk {blkx_index}/{run_index} physical_offset + compressed_length overflow"
            ))
        })?;
    if end_offset > file_size {
        return Err(DmgError::Udif(format!(
            "DMG chunk {blkx_index}/{run_index} ({physical_offset}..{end_offset}) extends past file size ({file_size})"
        )));
    }

    let expected_u64 = sectors.checked_mul(512).ok_or_else(|| {
        DmgError::Udif(format!(
            "DMG chunk {blkx_index}/{run_index} sector byte count overflow"
        ))
    })?;
    if expected_u64 > MAX_DMG_CHUNK_BYTES {
        return Err(DmgError::Udif(format!(
            "DMG chunk {blkx_index}/{run_index} uncompressed size ({expected_u64} bytes) exceeds limit ({MAX_DMG_CHUNK_BYTES} bytes)"
        )));
    }

    let comp_len_usize = usize::try_from(compressed_length)
        .map_err(|_| DmgError::Udif("compressed_length exceeds usize".into()))?;
    let expected = usize::try_from(expected_u64)
        .map_err(|_| DmgError::Udif("expected sector bytes exceeds usize".into()))?;

    file.seek(SeekFrom::Start(physical_offset))?;
    let mut stored = vec![0u8; comp_len_usize];
    file.read_exact(&mut stored)?;

    let decoded = if run_type == UDRW {
        stored
    } else if run_type == UDZO {
        let mut decoder = ZlibDecoder::new(&stored[..]).take(expected_u64 + 1);
        let mut out = Vec::with_capacity(expected);
        decoder.read_to_end(&mut out)?;
        out
    } else {
        return Err(DmgError::Udif(format!(
            "unsupported run type {run_type:#x}"
        )));
    };

    if decoded.len() != expected {
        return Err(DmgError::Udif(format!(
            "DMG chunk {blkx_index}/{run_index} expands to {} bytes, expected {expected}",
            decoded.len()
        )));
    }

    Ok(decoded)
}

fn compress_udzo_to_fit(patched: &[u8], max_len: usize, key: ChunkKey) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(patched)?;
    let mut compressed = encoder.finish()?;

    if compressed.len() > max_len {
        debug!(
            blkx = key.0,
            run = key.1,
            flate2_len = compressed.len(),
            max_len,
            "flate2 output exceeded slot; falling back to zopfli zlib compression"
        );
        let mut zopfli_out = Vec::with_capacity(max_len);
        zopfli::compress(
            zopfli::Options::default(),
            zopfli::Format::Zlib,
            patched,
            &mut zopfli_out,
        )?;
        compressed = zopfli_out;
    }

    if compressed.len() > max_len {
        return Err(DmgError::Udif(format!(
            "patched DMG chunk {}/{} grew from {max_len} to {} compressed bytes (even after zopfli)",
            key.0,
            key.1,
            compressed.len()
        )));
    }
    compressed.resize(max_len, 0u8);
    Ok(compressed)
}

/// Patches `BaseSystem.dmg` in-place so macOS Recovery mounts `virtio-9p` tag `anymacfs`
/// and runs `/Volumes/anymacfs/launch.sh` instead of `/usr/libexec/recoveryosd`.
pub fn patch_recovery_dmg(
    path: &Path,
    board_id: &str,
    source_sha256: &str,
) -> Result<PatchMeta> {
    if RECOVERY_REPLACEMENT.len() != RECOVERY_ORIGINAL.len() {
        return Err(DmgError::Udif(
            "RECOVERY_REPLACEMENT length mismatch".into(),
        ));
    }

    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let trailer = verify_koly_trailer(&mut file)?;

    let xml_len_usize = usize::try_from(trailer.xml_length)
        .map_err(|_| DmgError::Udif("xml_length exceeds usize".into()))?;
    file.seek(SeekFrom::Start(trailer.xml_offset))?;
    let mut xml_bytes = vec![0u8; xml_len_usize];
    file.read_exact(&mut xml_bytes)?;

    let plist_val = plist::Value::from_reader_xml(Cursor::new(&xml_bytes))?;
    let blkx_array = plist_val
        .as_dictionary()
        .and_then(|d| d.get("resource-fork"))
        .and_then(|v| v.as_dictionary())
        .and_then(|d| d.get("blkx"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| DmgError::Udif("UDIF plist missing resource-fork.blkx array".into()))?;

    let mut exact_script_matches: Vec<(ChunkKey, usize)> = Vec::new();
    let mut anchor_matches: Vec<(ChunkKey, usize)> = Vec::new();
    let mut sequoia_matches: Vec<(ChunkKey, usize, usize)> = Vec::new();
    let mut recovery_matches: Vec<(ChunkKey, usize)> = Vec::new();
    let mut candidate_chunks: BTreeMap<ChunkKey, LoadedChunk> = BTreeMap::new();

    for (blkx_index, blkx) in blkx_array.iter().enumerate() {
        let Some(mish) = blkx
            .as_dictionary()
            .and_then(|d| d.get("Data"))
            .and_then(|v| v.as_data())
        else {
            continue;
        };

        if mish.len() < MISH_HEADER_SIZE || &mish[0..4] != MISH_MAGIC {
            continue;
        }

        let first_sector = be64(mish, 8);
        let mish_data_offset = be64(mish, 24);
        let run_count = (mish.len() - MISH_HEADER_SIZE) / MISH_RUN_SIZE;

        for run_index in 0..run_count {
            let entry = MISH_HEADER_SIZE + run_index * MISH_RUN_SIZE;
            let run_type = be32(mish, entry);
            if run_type != UDRW && run_type != UDZO {
                continue;
            }

            let sector = first_sector
                .checked_add(be64(mish, entry + 8))
                .ok_or_else(|| {
                    DmgError::Udif(format!(
                        "DMG chunk {blkx_index}/{run_index} sector addition overflow"
                    ))
                })?;
            let sectors = be64(mish, entry + 16);
            let compressed_offset = be64(mish, entry + 24);
            let compressed_length = be64(mish, entry + 32);
            let physical_offset = trailer
                .data_fork_offset
                .checked_add(mish_data_offset)
                .and_then(|v| v.checked_add(compressed_offset))
                .ok_or_else(|| {
                    DmgError::Udif(format!(
                        "DMG chunk {blkx_index}/{run_index} physical_offset addition overflow"
                    ))
                })?;

            let decoded = read_and_decode_run(
                &mut file,
                trailer.file_size,
                run_type,
                physical_offset,
                compressed_length,
                sectors,
                blkx_index,
                run_index,
            )?;

            let key = (blkx_index, run_index);
            let mut keep = false;

            for off in find_all(&decoded, SCRIPT_ORIGINAL) {
                exact_script_matches.push((key, off));
                keep = true;
            }
            for off in find_all(&decoded, SCRIPT_ANCHOR) {
                anchor_matches.push((key, off));
                keep = true;
            }
            for (s_start, s_end) in find_sequoia_rc_cdrom_spans(&decoded) {
                sequoia_matches.push((key, s_start, s_end));
                keep = true;
            }
            for off in find_all(&decoded, RECOVERY_ORIGINAL) {
                recovery_matches.push((key, off));
                keep = true;
            }

            if keep {
                candidate_chunks.insert(
                    key,
                    LoadedChunk {
                        location: PatchedChunkLocation {
                            blkx_index,
                            run_index,
                            run_type,
                            sector,
                            sectors,
                            physical_offset,
                            compressed_length,
                        },
                        decoded,
                    },
                );
            }
        }
    }

    if recovery_matches.len() != 1 {
        return Err(DmgError::Udif(format!(
            "expected exactly one recoveryosd launch path, found {}",
            recovery_matches.len()
        )));
    }
    let (rec_key, rec_offset) = recovery_matches[0];

    let (script_key, script_offset, script_original_bytes, script_replacement) =
        if exact_script_matches.len() == 1 {
            let (k, off) = exact_script_matches[0];
            let repl = build_padded_script_replacement(SCRIPT_ORIGINAL.len())?;
            (k, off, SCRIPT_ORIGINAL.to_vec(), repl)
        } else if exact_script_matches.len() > 1 {
            return Err(DmgError::Udif(format!(
                "expected exactly one rc.cdrom.sh bootstrap block, found {}",
                exact_script_matches.len()
            )));
        } else if anchor_matches.len() == 1 {
            let (k, anchor_off) = anchor_matches[0];
            let chunk = &candidate_chunks[&k];
            let (b_start, b_end) = extract_comment_block(&chunk.decoded, anchor_off)?;
            let block = chunk.decoded[b_start..b_end].to_vec();
            let repl = build_padded_script_replacement(block.len())?;
            (k, b_start, block, repl)
        } else if sequoia_matches.len() == 1 {
            let (k, s_start, s_end) = sequoia_matches[0];
            let chunk = &candidate_chunks[&k];
            let block = chunk.decoded[s_start..s_end].to_vec();
            let repl = build_padded_replacement(SEQUOIA_BOOTSTRAP_PREFIX, block.len())?;
            (k, s_start, block, repl)
        } else {
            return Err(DmgError::Udif(format!(
                "rc.cdrom.sh bootstrap block not found (exact=0, anchor={}, sequoia={})",
                anchor_matches.len(),
                sequoia_matches.len()
            )));
        };

    // Only keep chunks that actually receive a patch.
    let mut chunks_to_patch: BTreeMap<ChunkKey, LoadedChunk> = BTreeMap::new();
    if let Some(c) = candidate_chunks.remove(&script_key) {
        chunks_to_patch.insert(script_key, c);
    }
    if let Some(c) = candidate_chunks.remove(&rec_key) {
        chunks_to_patch.insert(rec_key, c);
    }

    let mut applied: HashMap<ChunkKey, Vec<(&str, usize, Vec<u8>, Vec<u8>)>> = HashMap::new();
    applied.entry(script_key).or_default().push((
        "rc.cdrom.sh bootstrap",
        script_offset,
        script_original_bytes,
        script_replacement,
    ));
    applied.entry(rec_key).or_default().push((
        "recoveryosd launch path",
        rec_offset,
        RECOVERY_ORIGINAL.to_vec(),
        RECOVERY_REPLACEMENT.to_vec(),
    ));

    let mut patched_locations = Vec::with_capacity(chunks_to_patch.len());

    for (key, chunk) in &chunks_to_patch {
        let mut patched = chunk.decoded.clone();
        for (name, offset, orig, repl) in &applied[key] {
            let end = offset + orig.len();
            if end > patched.len() || &patched[*offset..end] != orig.as_slice() {
                return Err(DmgError::Udif(format!(
                    "{name} moved or mismatched before patching"
                )));
            }
            patched[*offset..end].copy_from_slice(repl);
        }

        if patched.len() != chunk.decoded.len() {
            return Err(DmgError::Udif(
                "patched DMG chunk changed logical size".into(),
            ));
        }

        let stored = if chunk.location.run_type == UDRW {
            if patched.len() as u64 != chunk.location.compressed_length {
                return Err(DmgError::Udif(
                    "patched raw DMG chunk changed physical size".into(),
                ));
            }
            patched
        } else {
            let max_len = usize::try_from(chunk.location.compressed_length)
                .map_err(|_| DmgError::Udif("compressed_length exceeds usize".into()))?;
            compress_udzo_to_fit(&patched, max_len, *key)?
        };

        file.seek(SeekFrom::Start(chunk.location.physical_offset))?;
        file.write_all(&stored)?;
        patched_locations.push(chunk.location.clone());
    }

    file.flush()?;
    file.sync_all()?;

    // Re-read modified chunks from disk and verify exact patched bytes + absence of originals.
    for (key, chunk) in &chunks_to_patch {
        let verified = read_and_decode_run(
            &mut file,
            trailer.file_size,
            chunk.location.run_type,
            chunk.location.physical_offset,
            chunk.location.compressed_length,
            chunk.location.sectors,
            key.0,
            key.1,
        )?;

        for (name, offset, orig, repl) in &applied[key] {
            let end = offset + repl.len();
            if end > verified.len() || &verified[*offset..end] != repl.as_slice() {
                return Err(DmgError::Udif(format!(
                    "patched {name} failed byte verification after write"
                )));
            }
            if !find_all(&verified, orig).is_empty() {
                return Err(DmgError::Udif(format!(
                    "original {name} remains after patching"
                )));
            }
        }
    }

    info!(
        path = %path.display(),
        chunks = patched_locations.len(),
        "patched Recovery DMG in-place"
    );

    Ok(PatchMeta {
        patch_version: PATCH_VERSION,
        board_id: board_id.to_string(),
        source_sha256: source_sha256.to_string(),
        dmg_size: trailer.file_size,
        patched_chunks: patched_locations,
    })
}

/// Fast verification of a cached patched DMG using `.patch-meta.json`.
/// Verifies `koly` trailer, file size, and re-reads only the recorded patched chunk(s) to confirm
/// `SCRIPT_BOOTSTRAP` and `RECOVERY_REPLACEMENT` are present and `RECOVERY_ORIGINAL` is absent.
pub fn verify_cached_patched_dmg(path: &Path, meta: &PatchMeta) -> Result<()> {
    if meta.patch_version != PATCH_VERSION {
        return Err(DmgError::Udif(format!(
            "patch version mismatch: cached={}, current={PATCH_VERSION}",
            meta.patch_version
        )));
    }
    if meta.patched_chunks.is_empty() {
        return Err(DmgError::Udif("patch meta contains no patched chunks".into()));
    }

    let mut file = File::open(path)?;
    let trailer = verify_koly_trailer(&mut file)?;
    if trailer.file_size != meta.dmg_size {
        return Err(DmgError::Udif(format!(
            "cached DMG size mismatch: actual={}, meta={}",
            trailer.file_size, meta.dmg_size
        )));
    }

    let mut found_bootstrap = false;
    let mut found_recovery_repl = false;

    for loc in &meta.patched_chunks {
        let decoded = read_and_decode_run(
            &mut file,
            trailer.file_size,
            loc.run_type,
            loc.physical_offset,
            loc.compressed_length,
            loc.sectors,
            loc.blkx_index,
            loc.run_index,
        )?;
        if !find_all(&decoded, SCRIPT_BOOTSTRAP).is_empty() {
            found_bootstrap = true;
        }
        if !find_all(&decoded, RECOVERY_REPLACEMENT).is_empty() {
            found_recovery_repl = true;
        }
        if !find_all(&decoded, SCRIPT_ORIGINAL).is_empty()
            || !find_all(&decoded, SEQUOIA_RC_MARKER).is_empty()
            || !find_all(&decoded, RECOVERY_ORIGINAL).is_empty()
        {
            return Err(DmgError::Udif(
                "cached DMG still contains unpatched original strings".into(),
            ));
        }
    }

    if !found_bootstrap || !found_recovery_repl {
        return Err(DmgError::Udif(
            "cached DMG missing expected patched bootstrap markers".into(),
        ));
    }

    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct ExtractWorkRun {
    blkx_index: usize,
    run_index: usize,
    run_type: u32,
    physical_offset: u64,
    compressed_length: usize,
    out_offset: u64,
    expected_len: usize,
}

#[inline]
fn is_all_zero(slice: &[u8]) -> bool {
    let chunks = slice.chunks_exact(16);
    let rem = chunks.remainder();
    for c in chunks {
        if u128::from_ne_bytes(c.try_into().unwrap()) != 0 {
            return false;
        }
    }
    rem.iter().all(|&b| b == 0)
}

fn decode_zlib_into(
    decompressor: &mut Decompress,
    compressed: &[u8],
    out: &mut Vec<u8>,
    expected: usize,
    blkx_index: usize,
    run_index: usize,
) -> Result<()> {
    decompressor.reset(true);
    out.clear();
    if out.capacity() < expected {
        out.reserve(expected - out.len());
    }

    let mut in_pos = 0usize;
    loop {
        let before_in = decompressor.total_in();
        let before_out = decompressor.total_out();
        let status = decompressor
            .decompress_vec(
                &compressed[in_pos..],
                out,
                FlushDecompress::Sync,
            )
            .map_err(|e| {
                DmgError::Udif(format!(
                    "zlib decompress error on DMG chunk {blkx_index}/{run_index}: {e}"
                ))
            })?;
        let consumed = (decompressor.total_in() - before_in) as usize;
        let produced = (decompressor.total_out() - before_out) as usize;
        in_pos += consumed;

        if out.len() > expected {
            return Err(DmgError::Udif(format!(
                "DMG chunk {blkx_index}/{run_index} expands beyond expected {expected} bytes"
            )));
        }

        match status {
            Status::StreamEnd => break,
            Status::Ok | Status::BufError => {
                if out.len() == out.capacity() {
                    if out.len() < expected {
                        out.reserve(expected - out.len());
                    } else {
                        out.reserve(1);
                    }
                    continue;
                }
                if consumed == 0 && produced == 0 {
                    return Err(DmgError::Udif(format!(
                        "DMG chunk {blkx_index}/{run_index} truncated or stalled zlib stream ({} / {expected} bytes)",
                        out.len()
                    )));
                }
            }
        }
    }

    if out.len() != expected {
        return Err(DmgError::Udif(format!(
            "DMG chunk {blkx_index}/{run_index} expands to {} bytes, expected {expected}",
            out.len()
        )));
    }

    Ok(())
}

/// Writes `data` at `out_offset` into a freshly truncated sparse file, skipping aligned
/// all-zero blocks so the host filesystem preserves sparse holes.
/// Returns `(written_bytes, sparse_skipped_bytes)`.
fn write_sparse_chunks<F>(out_offset: u64, data: &[u8], mut write_at: F) -> Result<(u64, u64)>
where
    F: FnMut(u64, &[u8]) -> std::io::Result<()>,
{
    if data.is_empty() {
        return Ok((0, 0));
    }

    let mut written = 0u64;
    let mut skipped = 0u64;

    let mut pos = 0usize;
    let mut span_start: Option<usize> = None;

    let flush_span = |start: usize,
                      end: usize,
                      written: &mut u64,
                      write_at: &mut F|
     -> Result<()> {
        if end > start {
            write_at(out_offset + start as u64, &data[start..end])?;
            *written += (end - start) as u64;
        }
        Ok(())
    };

    while pos < data.len() {
        let abs_off = out_offset + pos as u64;
        let rem_to_align = SPARSE_BLOCK_SIZE - (abs_off as usize % SPARSE_BLOCK_SIZE);
        let step = rem_to_align.min(data.len() - pos);
        let block = &data[pos..pos + step];

        if is_all_zero(block) {
            if let Some(start) = span_start.take() {
                flush_span(start, pos, &mut written, &mut write_at)?;
            }
            skipped += step as u64;
        } else if span_start.is_none() {
            span_start = Some(pos);
        }

        pos += step;
    }

    if let Some(start) = span_start {
        flush_span(start, data.len(), &mut written, &mut write_at)?;
    }

    Ok((written, skipped))
}

fn runs_are_disjoint(runs: &[ExtractWorkRun]) -> bool {
    if runs.len() <= 1 {
        return true;
    }
    let mut spans: Vec<(u64, u64)> = runs
        .iter()
        .map(|r| (r.out_offset, r.out_offset + r.expected_len as u64))
        .collect();
    spans.sort_unstable_by_key(|&(start, _)| start);
    for pair in spans.windows(2) {
        if pair[1].0 < pair[0].1 {
            return false;
        }
    }
    true
}

#[cfg(unix)]
fn read_exact_at_file(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn read_exact_at_file(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn try_mark_sparse_file(file: &File) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    // CTL_CODE(FILE_DEVICE_FILE_SYSTEM=9, 49, METHOD_BUFFERED=0, FILE_ANY_ACCESS=0)
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            h_device: *mut c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *const c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
    }

    let mut bytes_returned: u32 = 0;
    // SAFETY: `file.as_raw_handle()` is a valid open Win32 handle for the duration of this call.
    // `FSCTL_SET_SPARSE` accepts a null input buffer (equivalent to `SetSparse = TRUE`) and
    // null output/overlapped pointers, writing only to `bytes_returned`.
    let rc = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if rc == 0 {
        debug!(
            error = %std::io::Error::last_os_error(),
            "FSCTL_SET_SPARSE failed (non-NTFS filesystem); continuing without sparse attribute"
        );
    }
}

/// Streams a UDIF DMG (`koly` + XML `blkx` Mish tables) into a sparse raw disk image.
///
/// - `UDRW` (`0x00000001`): copies raw bytes at exact output sector offset.
/// - `UDZO` (`0x80000005`): decompresses zlib chunks via `flate2` (multi-threaded on Unix and Windows when runs are disjoint).
/// - `UDIF_ZERO` (`0x00000000`), `UDIF_IGNORE` (`0x00000002`), `UDIF_COMMENT` (`0x7FFFFFFE`),
///   `UDIF_LAST` (`0xFFFFFFFF`): skipped without writing zeroes so the output stays sparse.
/// - Any unsupported compression run type (e.g. `UDIF_BZ2`, `UDIF_ADC`, `UDIF_LZFSE`, `UDIF_LZMA`)
///   returns `Err(DmgError::UnsupportedCompression(run_type))` before creating the output file,
///   allowing callers to log a warning and safely fall back to mounting the compressed DMG.
pub fn extract_dmg_to_sparse_raw(
    dmg_path: &Path,
    raw_out_path: &Path,
) -> Result<RawExtractionMeta> {
    let started = Instant::now();
    let mut in_file = File::open(dmg_path)?;
    let trailer = verify_koly_trailer(&mut in_file)?;

    let xml_len_usize = usize::try_from(trailer.xml_length)
        .map_err(|_| DmgError::Udif("xml_length exceeds usize".into()))?;
    in_file.seek(SeekFrom::Start(trailer.xml_offset))?;
    let mut xml_bytes = vec![0u8; xml_len_usize];
    in_file.read_exact(&mut xml_bytes)?;

    let plist_val = plist::Value::from_reader_xml(Cursor::new(&xml_bytes))?;
    let blkx_array = plist_val
        .as_dictionary()
        .and_then(|d| d.get("resource-fork"))
        .and_then(|v| v.as_dictionary())
        .and_then(|d| d.get("blkx"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| DmgError::Udif("UDIF plist missing resource-fork.blkx array".into()))?;

    let mut work_runs: Vec<ExtractWorkRun> = Vec::new();
    let mut max_end_sector: u64 = 0;
    let mut raw_runs: u64 = 0;
    let mut zlib_runs: u64 = 0;
    let mut skipped_runs: u64 = 0;
    let mut hole_skipped_bytes: u64 = 0;
    let mut valid_mish_count: usize = 0;

    for (blkx_index, blkx) in blkx_array.iter().enumerate() {
        let Some(mish) = blkx
            .as_dictionary()
            .and_then(|d| d.get("Data"))
            .and_then(|v| v.as_data())
        else {
            continue;
        };

        if mish.len() < MISH_HEADER_SIZE || &mish[0..4] != MISH_MAGIC {
            continue;
        }
        valid_mish_count += 1;

        let first_sector = be64(mish, 8);
        let mish_data_offset = be64(mish, 24);
        let run_count = (mish.len() - MISH_HEADER_SIZE) / MISH_RUN_SIZE;

        for run_index in 0..run_count {
            let entry = MISH_HEADER_SIZE + run_index * MISH_RUN_SIZE;
            let run_type = be32(mish, entry);

            match run_type {
                UDIF_COMMENT | UDIF_LAST => {
                    skipped_runs += 1;
                    continue;
                }
                UDIF_ZERO | UDIF_IGNORE => {
                    let rel_sector = be64(mish, entry + 8);
                    let sectors = be64(mish, entry + 16);
                    let end_sector = first_sector
                        .checked_add(rel_sector)
                        .and_then(|s| s.checked_add(sectors))
                        .ok_or_else(|| {
                            DmgError::Udif(format!(
                                "DMG chunk {blkx_index}/{run_index} sector addition overflow"
                            ))
                        })?;
                    let skip_bytes = sectors.checked_mul(512).ok_or_else(|| {
                        DmgError::Udif(format!(
                            "DMG chunk {blkx_index}/{run_index} zero/ignore byte count overflow"
                        ))
                    })?;
                    max_end_sector = max_end_sector.max(end_sector);
                    skipped_runs += 1;
                    hole_skipped_bytes = hole_skipped_bytes.saturating_add(skip_bytes);
                    continue;
                }
                UDRW | UDZO => {
                    let rel_sector = be64(mish, entry + 8);
                    let sectors = be64(mish, entry + 16);
                    let compressed_offset = be64(mish, entry + 24);
                    let compressed_length = be64(mish, entry + 32);

                    let start_sector = first_sector.checked_add(rel_sector).ok_or_else(|| {
                        DmgError::Udif(format!(
                            "DMG chunk {blkx_index}/{run_index} sector addition overflow"
                        ))
                    })?;
                    let end_sector = start_sector.checked_add(sectors).ok_or_else(|| {
                        DmgError::Udif(format!(
                            "DMG chunk {blkx_index}/{run_index} end sector overflow"
                        ))
                    })?;
                    max_end_sector = max_end_sector.max(end_sector);

                    if sectors == 0 {
                        skipped_runs += 1;
                        continue;
                    }

                    if compressed_length > MAX_DMG_CHUNK_BYTES {
                        return Err(DmgError::Udif(format!(
                            "DMG chunk {blkx_index}/{run_index} compressed_length ({compressed_length} bytes) exceeds limit ({MAX_DMG_CHUNK_BYTES} bytes)"
                        )));
                    }

                    let physical_offset = trailer
                        .data_fork_offset
                        .checked_add(mish_data_offset)
                        .and_then(|v| v.checked_add(compressed_offset))
                        .ok_or_else(|| {
                            DmgError::Udif(format!(
                                "DMG chunk {blkx_index}/{run_index} physical_offset overflow"
                            ))
                        })?;
                    let physical_end =
                        physical_offset
                            .checked_add(compressed_length)
                            .ok_or_else(|| {
                                DmgError::Udif(format!(
                                    "DMG chunk {blkx_index}/{run_index} physical end overflow"
                                ))
                            })?;
                    if physical_end > trailer.file_size {
                        return Err(DmgError::Udif(format!(
                            "DMG chunk {blkx_index}/{run_index} ({physical_offset}..{physical_end}) extends past file size ({})",
                            trailer.file_size
                        )));
                    }

                    let expected_u64 = sectors.checked_mul(512).ok_or_else(|| {
                        DmgError::Udif(format!(
                            "DMG chunk {blkx_index}/{run_index} sector byte count overflow"
                        ))
                    })?;
                    if expected_u64 > MAX_DMG_CHUNK_BYTES {
                        return Err(DmgError::Udif(format!(
                            "DMG chunk {blkx_index}/{run_index} uncompressed size ({expected_u64} bytes) exceeds limit ({MAX_DMG_CHUNK_BYTES} bytes)"
                        )));
                    }
                    if run_type == UDRW && compressed_length != expected_u64 {
                        return Err(DmgError::Udif(format!(
                            "DMG raw chunk {blkx_index}/{run_index} length ({compressed_length}) != expected ({expected_u64})"
                        )));
                    }

                    let out_offset = start_sector.checked_mul(512).ok_or_else(|| {
                        DmgError::Udif(format!(
                            "DMG chunk {blkx_index}/{run_index} output offset overflow"
                        ))
                    })?;
                    let comp_len_usize = usize::try_from(compressed_length)
                        .map_err(|_| DmgError::Udif("compressed_length exceeds usize".into()))?;
                    let expected_len = usize::try_from(expected_u64)
                        .map_err(|_| DmgError::Udif("expected sector bytes exceeds usize".into()))?;

                    if run_type == UDRW {
                        raw_runs += 1;
                    } else {
                        zlib_runs += 1;
                    }

                    work_runs.push(ExtractWorkRun {
                        blkx_index,
                        run_index,
                        run_type,
                        physical_offset,
                        compressed_length: comp_len_usize,
                        out_offset,
                        expected_len,
                    });
                }
                other => {
                    return Err(DmgError::UnsupportedCompression(other));
                }
            }
        }
    }

    if valid_mish_count == 0 {
        return Err(DmgError::Udif("UDIF plist contains no valid mish tables".into()));
    }

    let total_sectors = max_end_sector.max(trailer.sector_count);
    if total_sectors == 0 {
        return Err(DmgError::Udif("UDIF DMG contains zero sectors".into()));
    }
    let apparent_bytes = total_sectors
        .checked_mul(512)
        .ok_or_else(|| DmgError::Udif("UDIF total raw size overflow".into()))?;
    if apparent_bytes > MAX_RAW_IMAGE_BYTES {
        return Err(DmgError::Udif(format!(
            "UDIF total raw size ({apparent_bytes} bytes) exceeds limit ({MAX_RAW_IMAGE_BYTES} bytes)"
        )));
    }

    let disjoint = runs_are_disjoint(&work_runs);
    if disjoint {
        work_runs.sort_unstable_by_key(|r| r.out_offset);
    }

    let mut out_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(raw_out_path)?;
    #[cfg(windows)]
    try_mark_sparse_file(&out_file);

    let extract_res: Result<(u64, u64)> = (|| {
        #[cfg(any(unix, windows))]
        if disjoint && work_runs.len() > 1 {
            struct DispatchState {
                next_dispatch: usize,
                next_write: usize,
                failed: bool,
            }

            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 8)
                .min(work_runs.len());
            let window = workers * 2;
            let total_runs = work_runs.len();

            let dispatch = (
                Mutex::new(DispatchState {
                    next_dispatch: 0,
                    next_write: 0,
                    failed: false,
                }),
                Condvar::new(),
            );
            let first_err: Mutex<Option<DmgError>> = Mutex::new(None);
            let (done_tx, done_rx) = mpsc::channel::<(usize, Vec<u8>)>();
            let free_pool: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::with_capacity(window));

            let in_ref = &in_file;
            let runs_ref = &work_runs;
            let dispatch_ref = &dispatch;
            let first_err_ref = &first_err;
            let free_pool_ref = &free_pool;

            let mut written_total = 0u64;
            let mut zero_skipped_total = 0u64;

            std::thread::scope(|s| {
                for _ in 0..workers {
                    let tx = done_tx.clone();
                    s.spawn(move || {
                        // On Windows, give each worker its own read-only handle so concurrent
                        // `seek_read` calls avoid serializing on a single `FILE_OBJECT->Lock`.
                        #[cfg(windows)]
                        let worker_file = File::open(dmg_path).ok();
                        #[cfg(windows)]
                        let worker_in: &File = worker_file.as_ref().unwrap_or(in_ref);
                        #[cfg(unix)]
                        let worker_in: &File = in_ref;

                        let mut comp_buf: Vec<u8> = Vec::new();
                        let mut decompressor = Decompress::new(true);

                        loop {
                            let idx = {
                                let (lock, cvar) = dispatch_ref;
                                let mut st = lock.lock().unwrap();
                                while !st.failed
                                    && st.next_dispatch < total_runs
                                    && st.next_dispatch >= st.next_write + window
                                {
                                    st = cvar.wait(st).unwrap();
                                }
                                if st.failed || st.next_dispatch >= total_runs {
                                    break;
                                }
                                let idx = st.next_dispatch;
                                st.next_dispatch += 1;
                                idx
                            };

                            let run = runs_ref[idx];
                            let mut out_buf = free_pool_ref
                                .lock()
                                .unwrap()
                                .pop()
                                .unwrap_or_default();

                            let step_res: Result<()> = (|| {
                                if run.run_type == UDRW {
                                    out_buf.resize(run.compressed_length, 0);
                                    read_exact_at_file(
                                        worker_in,
                                        &mut out_buf,
                                        run.physical_offset,
                                    )?;
                                } else {
                                    comp_buf.resize(run.compressed_length, 0);
                                    read_exact_at_file(
                                        worker_in,
                                        &mut comp_buf,
                                        run.physical_offset,
                                    )?;
                                    decode_zlib_into(
                                        &mut decompressor,
                                        &comp_buf,
                                        &mut out_buf,
                                        run.expected_len,
                                        run.blkx_index,
                                        run.run_index,
                                    )?;
                                }
                                Ok(())
                            })();

                            match step_res {
                                Ok(()) => {
                                    if tx.send((idx, out_buf)).is_err() {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    {
                                        let mut guard = first_err_ref.lock().unwrap();
                                        if guard.is_none() {
                                            *guard = Some(e);
                                        }
                                    }
                                    let (lock, cvar) = dispatch_ref;
                                    lock.lock().unwrap().failed = true;
                                    cvar.notify_all();
                                    break;
                                }
                            }
                        }
                    });
                }
                drop(done_tx);

                // Ordered sequential writer on the calling thread: writes strictly ascending
                // offsets so host NVMe/btrfs allocates contiguous extents with zero lock contention.
                let mut pending: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
                let mut next_write = 0usize;
                let mut cur_pos = 0u64;

                while next_write < total_runs {
                    let Ok((idx, buf)) = done_rx.recv() else {
                        break;
                    };
                    pending.insert(idx, buf);

                    while let Some(buf) = pending.remove(&next_write) {
                        let run = runs_ref[next_write];
                        let write_res =
                            write_sparse_chunks(run.out_offset, &buf, |off, slice| {
                                if cur_pos != off {
                                    out_file.seek(SeekFrom::Start(off))?;
                                    cur_pos = off;
                                }
                                out_file.write_all(slice)?;
                                cur_pos += slice.len() as u64;
                                Ok(())
                            });

                        {
                            let mut pool = free_pool_ref.lock().unwrap();
                            if pool.len() < window {
                                pool.push(buf);
                            }
                        }

                        match write_res {
                            Ok((w, sk)) => {
                                written_total += w;
                                zero_skipped_total += sk;
                            }
                            Err(e) => {
                                {
                                    let mut guard = first_err_ref.lock().unwrap();
                                    if guard.is_none() {
                                        *guard = Some(e);
                                    }
                                }
                                let (lock, cvar) = dispatch_ref;
                                lock.lock().unwrap().failed = true;
                                cvar.notify_all();
                                break;
                            }
                        }

                        next_write += 1;
                        let (lock, cvar) = dispatch_ref;
                        lock.lock().unwrap().next_write = next_write;
                        cvar.notify_all();
                    }

                    if dispatch_ref.0.lock().unwrap().failed {
                        break;
                    }
                }
            });

            if let Some(err) = first_err.into_inner().unwrap() {
                return Err(err);
            }

            return Ok((written_total, zero_skipped_total));
        }

        // Sequential streaming fallback (single run, overlapping runs, or non-Unix platforms)
        let mut comp_buf: Vec<u8> = Vec::new();
        let mut dec_buf: Vec<u8> = Vec::new();
        let mut decompressor = Decompress::new(true);
        let mut written = 0u64;
        let mut zero_skipped = 0u64;
        let mut cur_pos = 0u64;

        for run in &work_runs {
            comp_buf.resize(run.compressed_length, 0);
            in_file.seek(SeekFrom::Start(run.physical_offset))?;
            in_file.read_exact(&mut comp_buf)?;

            let payload: &[u8] = if run.run_type == UDRW {
                &comp_buf
            } else {
                decode_zlib_into(
                    &mut decompressor,
                    &comp_buf,
                    &mut dec_buf,
                    run.expected_len,
                    run.blkx_index,
                    run.run_index,
                )?;
                &dec_buf
            };

            if disjoint {
                let (w, sk) = write_sparse_chunks(run.out_offset, payload, |off, slice| {
                    if cur_pos != off {
                        out_file.seek(SeekFrom::Start(off))?;
                        cur_pos = off;
                    }
                    out_file.write_all(slice)?;
                    cur_pos += slice.len() as u64;
                    Ok(())
                })?;
                written += w;
                zero_skipped += sk;
            } else {
                if cur_pos != run.out_offset {
                    out_file.seek(SeekFrom::Start(run.out_offset))?;
                    cur_pos = run.out_offset;
                }
                out_file.write_all(payload)?;
                cur_pos += payload.len() as u64;
                written += payload.len() as u64;
            }
        }

        Ok((written, zero_skipped))
    })();

    let (written_bytes, data_zero_skipped) = match extract_res {
        Ok(counts) => counts,
        Err(e) => {
            drop(out_file);
            let _ = std::fs::remove_file(raw_out_path);
            return Err(e);
        }
    };

    if let Err(e) = out_file.set_len(apparent_bytes).and_then(|()| out_file.flush()) {
        drop(out_file);
        let _ = std::fs::remove_file(raw_out_path);
        return Err(e.into());
    }
    drop(out_file);

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let sparse_skipped_bytes = hole_skipped_bytes.saturating_add(data_zero_skipped);

    info!(
        dmg = %dmg_path.display(),
        raw = %raw_out_path.display(),
        apparent_mb = apparent_bytes / (1024 * 1024),
        written_mb = written_bytes / (1024 * 1024),
        sparse_skipped_mb = sparse_skipped_bytes / (1024 * 1024),
        raw_runs,
        zlib_runs,
        skipped_runs,
        elapsed_ms,
        "extracted UDIF DMG to sparse raw image"
    );

    Ok(RawExtractionMeta {
        total_sectors,
        apparent_bytes,
        written_bytes,
        sparse_skipped_bytes,
        raw_runs,
        zlib_runs,
        skipped_runs,
        elapsed_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn build_synthetic_dmg(script_chunk_udzo: bool, use_fallback_comment: bool) -> Vec<u8> {
        let mut rc_cdrom = vec![0u8; 4096];
        let header = b"#!/bin/sh\n";
        rc_cdrom[..header.len()].copy_from_slice(header);
        let mut cursor = header.len();

        let script_block: &[u8] = if use_fallback_comment {
            b"#\n# launchd passes the \"boot mode\" to us, in a newer macOS release\n# with extra lines so the exact needle differs but still >= bootstrap\n# padding line 1\n# padding line 2\n# padding line 3\n# padding line 4\n"
        } else {
            SCRIPT_ORIGINAL
        };
        rc_cdrom[cursor..cursor + script_block.len()].copy_from_slice(script_block);
        cursor += script_block.len();
        let after = b"boot_mode=\"\"\n";
        rc_cdrom[cursor..cursor + after.len()].copy_from_slice(after);

        let mut launchd_plist = vec![0u8; 4096];
        let plist_prefix = b"<string>";
        launchd_plist[0..plist_prefix.len()].copy_from_slice(plist_prefix);
        launchd_plist[plist_prefix.len()..plist_prefix.len() + RECOVERY_ORIGINAL.len()]
            .copy_from_slice(RECOVERY_ORIGINAL);
        let plist_suffix = b"</string>";
        launchd_plist[plist_prefix.len() + RECOVERY_ORIGINAL.len()
            ..plist_prefix.len() + RECOVERY_ORIGINAL.len() + plist_suffix.len()]
            .copy_from_slice(plist_suffix);

        // Chunk 1: rc.cdrom.sh (UDZO or UDRW)
        let (chunk1_type, chunk1_stored) = if script_chunk_udzo {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
            enc.write_all(&rc_cdrom).unwrap();
            (UDZO, enc.finish().unwrap())
        } else {
            (UDRW, rc_cdrom.clone())
        };

        // Chunk 2: launchd plist (UDZO)
        let mut enc2 = ZlibEncoder::new(Vec::new(), Compression::best());
        enc2.write_all(&launchd_plist).unwrap();
        let chunk2_stored = enc2.finish().unwrap();

        let data_fork_offset = 0u64;
        let mish_data_offset = 0u64;
        let chunk1_off = 0u64;
        let chunk1_len = chunk1_stored.len() as u64;
        let chunk2_off = chunk1_len;
        let chunk2_len = chunk2_stored.len() as u64;

        let mut image = Vec::new();
        image.extend_from_slice(&chunk1_stored);
        image.extend_from_slice(&chunk2_stored);

        // Build mish table (204 header + 2 * 40 runs)
        let mut mish = vec![0u8; MISH_HEADER_SIZE + 2 * MISH_RUN_SIZE];
        mish[0..4].copy_from_slice(MISH_MAGIC);
        mish[8..16].copy_from_slice(&0u64.to_be_bytes()); // first_sector
        mish[24..32].copy_from_slice(&mish_data_offset.to_be_bytes());

        // Run 0
        let r0 = MISH_HEADER_SIZE;
        mish[r0..r0 + 4].copy_from_slice(&chunk1_type.to_be_bytes());
        mish[r0 + 8..r0 + 16].copy_from_slice(&0u64.to_be_bytes());
        mish[r0 + 16..r0 + 24].copy_from_slice(&8u64.to_be_bytes()); // 8 * 512 = 4096
        mish[r0 + 24..r0 + 32].copy_from_slice(&chunk1_off.to_be_bytes());
        mish[r0 + 32..r0 + 40].copy_from_slice(&chunk1_len.to_be_bytes());

        // Run 1
        let r1 = MISH_HEADER_SIZE + MISH_RUN_SIZE;
        mish[r1..r1 + 4].copy_from_slice(&UDZO.to_be_bytes());
        mish[r1 + 8..r1 + 16].copy_from_slice(&8u64.to_be_bytes());
        mish[r1 + 16..r1 + 24].copy_from_slice(&8u64.to_be_bytes());
        mish[r1 + 24..r1 + 32].copy_from_slice(&chunk2_off.to_be_bytes());
        mish[r1 + 32..r1 + 40].copy_from_slice(&chunk2_len.to_be_bytes());

        let mish_b64 = base64::engine::general_purpose::STANDARD.encode(&mish);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>resource-fork</key>
  <dict>
    <key>blkx</key>
    <array>
      <dict>
        <key>Data</key>
        <data>{mish_b64}</data>
      </dict>
    </array>
  </dict>
</dict>
</plist>"#
        );

        let xml_offset = image.len() as u64;
        let xml_bytes = xml.as_bytes();
        let xml_length = xml_bytes.len() as u64;
        image.extend_from_slice(xml_bytes);

        let mut koly = [0u8; 512];
        koly[0..4].copy_from_slice(KOLY_MAGIC);
        koly[24..32].copy_from_slice(&data_fork_offset.to_be_bytes());
        koly[216..224].copy_from_slice(&xml_offset.to_be_bytes());
        koly[224..232].copy_from_slice(&xml_length.to_be_bytes());
        image.extend_from_slice(&koly);

        image
    }

    #[test]
    fn patch_synthetic_udif_exact_and_verify_cache() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-udif-exact")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dmg_path = dir.join("BaseSystem.dmg");

        let dmg = build_synthetic_dmg(true, false);
        std::fs::write(&dmg_path, &dmg).unwrap();

        let meta = patch_recovery_dmg(&dmg_path, "Mac-937A206F2EE63C01", "deadbeef")
            .expect("exact UDIF patch succeeds");
        assert_eq!(meta.patch_version, PATCH_VERSION);
        assert_eq!(meta.patched_chunks.len(), 2);

        let repl = build_padded_script_replacement(SCRIPT_ORIGINAL.len()).unwrap();
        assert_eq!(repl.len(), SCRIPT_ORIGINAL.len());
        let repl_str = std::str::from_utf8(&repl).unwrap();
        assert!(!repl_str.contains("/tmp/m"));
        #[cfg(not(target_os = "windows"))]
        {
            assert!(repl_str.contains("/sbin/mount_9p anymacfs"));
            assert!(repl_str.contains("exec /Volumes/anymacfs/launch.sh"));
        }
        #[cfg(target_os = "windows")]
        {
            assert!(repl_str.contains("tar -xf $d -C /tmp"));
            assert!(repl_str.contains("exec /tmp/anymacfs/launch.sh"));
        }

        verify_cached_patched_dmg(&dmg_path, &meta).expect("cached verification succeeds");

        // Re-patching an already patched DMG must fail cleanly (originals removed)
        let err = patch_recovery_dmg(&dmg_path, "Mac-937A206F2EE63C01", "deadbeef")
            .expect_err("re-patching already patched DMG should fail");
        assert!(err.to_string().contains("found 0") || err.to_string().contains("not found"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_synthetic_udif_fallback_comment_block() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-udif-fallback")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dmg_path = dir.join("BaseSystem.dmg");

        let dmg = build_synthetic_dmg(false, true);
        std::fs::write(&dmg_path, &dmg).unwrap();

        let meta = patch_recovery_dmg(&dmg_path, "Mac-827FAC58A8FDFA22", "cafebabe")
            .expect("fallback UDIF patch succeeds");
        assert_eq!(meta.patched_chunks.len(), 2);

        verify_cached_patched_dmg(&dmg_path, &meta).expect("cached verification succeeds");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_synthetic_udif_sequoia_15_rc_cdrom_shared_chunk() {
        let sequoia_rc: &[u8] = b"#!/bin/sh\n# Copyright 2000-2019, Apple Inc.\n\n#\n#\n# NOTICE! \n# Most of rc.cdrom is in rc.install temporarily while portions are migrated to launchd\n#\n#\n\necho \"rc.cdrom -- Arguments:[$@]\"\n\n#\n# mount root_device to update vnode information\n#\nmount -u -o ro /\n\n#\n# Sanity check date & time. Pin to 4/1/1976.\n#\nif [ `date +%s` -lt 197193600 ]; then\n  date 040100001976\nfi\n\n#\n# Prepare PreLogin storage for use.\n#\n/usr/libexec/rc.prelogindata\n\n#\n# Run BaseSystem Early Boot Tasks\n#\n/usr/libexec/bs-early-tasks \"$1\"\n";
        assert_eq!(sequoia_rc.len(), 509);

        // Place both Sequoia rc.cdrom.sh and com.apple.recoveryosd.plist in the SAME UDZO chunk
        let mut combined = vec![0u8; 4096];
        combined[128..128 + sequoia_rc.len()].copy_from_slice(sequoia_rc);
        let plist_str = b"<plist><dict><key>Program</key><string>/usr/libexec/recoveryosd</string></dict></plist>";
        combined[2048..2048 + plist_str.len()].copy_from_slice(plist_str);

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&combined).unwrap();
        let chunk_stored = enc.finish().unwrap();
        let chunk_len = chunk_stored.len() as u64;

        let mut image = Vec::new();
        image.extend_from_slice(&chunk_stored);

        let mut mish = vec![0u8; MISH_HEADER_SIZE + MISH_RUN_SIZE];
        mish[0..4].copy_from_slice(MISH_MAGIC);
        let r0 = MISH_HEADER_SIZE;
        mish[r0..r0 + 4].copy_from_slice(&UDZO.to_be_bytes());
        mish[r0 + 16..r0 + 24].copy_from_slice(&8u64.to_be_bytes());
        mish[r0 + 32..r0 + 40].copy_from_slice(&chunk_len.to_be_bytes());

        let mish_b64 = base64::engine::general_purpose::STANDARD.encode(&mish);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>resource-fork</key>
  <dict>
    <key>blkx</key>
    <array>
      <dict>
        <key>Data</key>
        <data>{mish_b64}</data>
      </dict>
    </array>
  </dict>
</dict>
</plist>"#
        );

        let xml_offset = image.len() as u64;
        let xml_bytes = xml.as_bytes();
        let xml_length = xml_bytes.len() as u64;
        image.extend_from_slice(xml_bytes);

        let mut koly = [0u8; 512];
        koly[0..4].copy_from_slice(KOLY_MAGIC);
        koly[216..224].copy_from_slice(&xml_offset.to_be_bytes());
        koly[224..232].copy_from_slice(&xml_length.to_be_bytes());
        image.extend_from_slice(&koly);

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-udif-sequoia")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dmg_path = dir.join("BaseSystem.dmg");
        std::fs::write(&dmg_path, &image).unwrap();

        let meta = patch_recovery_dmg(&dmg_path, "Mac-937A206F2EE63C01", "seqsha256")
            .expect("Sequoia UDIF patch succeeds");
        assert_eq!(meta.patched_chunks.len(), 1);
        verify_cached_patched_dmg(&dmg_path, &meta).expect("Sequoia cached verify succeeds");

        // Verify exact 509-byte replacement script inside recompressed chunk
        let mut f = File::open(&dmg_path).unwrap();
        let file_size = f.metadata().unwrap().len();
        let loc = &meta.patched_chunks[0];
        let decoded = read_and_decode_run(
            &mut f,
            file_size,
            loc.run_type,
            loc.physical_offset,
            loc.compressed_length,
            loc.sectors,
            loc.blkx_index,
            loc.run_index,
        )
        .unwrap();
        let patched_script = std::str::from_utf8(&decoded[128..128 + 509]).unwrap();
        assert!(patched_script.starts_with("#!/bin/sh\nif [ ! -e /tmp/.rc_cdrom_done ];then : >/tmp/.rc_cdrom_done;mount -u -o ro /;/usr/libexec/rc.prelogindata;exec /usr/libexec/bs-early-tasks \"$1\";fi\n"));
        #[cfg(not(target_os = "windows"))]
        assert!(patched_script.contains("exec /Volumes/anymacfs/launch.sh"));
        #[cfg(target_os = "windows")]
        assert!(patched_script.contains("exec /tmp/anymacfs/launch.sh"));
        assert!(patched_script.ends_with('\n'));
        assert!(!decoded.windows(SEQUOIA_RC_MARKER.len()).any(|w| w == SEQUOIA_RC_MARKER));
        assert!(decoded.windows(RECOVERY_REPLACEMENT.len()).any(|w| w == RECOVERY_REPLACEMENT));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zopfli_fallback_fits_tight_udzo_slot() {
        // Build semi-structured payload where zopfli compresses tighter than flate2::best()
        let mut payload = Vec::with_capacity(64 * 1024);
        for i in 0..2048u32 {
            let line = format!(
                "key_{:04}=val_{:04}_{:08x}\n",
                i % 97,
                i,
                i.wrapping_mul(2654435761)
            );
            payload.extend_from_slice(line.as_bytes());
        }

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&payload).unwrap();
        let flate_bytes = enc.finish().unwrap();

        let mut zopfli_bytes = Vec::new();
        zopfli::compress(
            zopfli::Options::default(),
            zopfli::Format::Zlib,
            &payload[..],
            &mut zopfli_bytes,
        )
        .unwrap();

        assert!(
            zopfli_bytes.len() < flate_bytes.len(),
            "expected zopfli ({}) < flate2 ({})",
            zopfli_bytes.len(),
            flate_bytes.len()
        );

        // Set slot budget strictly smaller than flate2 output, equal to zopfli output
        let fitted = compress_udzo_to_fit(&payload, zopfli_bytes.len(), (4, 1188))
            .expect("zopfli fallback fits tight slot");
        assert_eq!(fitted.len(), zopfli_bytes.len());

        let mut dec = ZlibDecoder::new(&fitted[..]);
        let mut roundtrip = Vec::new();
        dec.read_to_end(&mut roundtrip).unwrap();
        assert_eq!(roundtrip, payload);
    }

    #[test]
    fn adversarial_udif_truncated_koly_and_xml_overflow_return_err() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-udif-adv")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Truncated file (< 512 bytes)
        let small = dir.join("tiny.dmg");
        std::fs::write(&small, b"koly123").unwrap();
        assert!(patch_recovery_dmg(&small, "Mac-TEST", "sha").is_err());

        // 2. 512-byte file with wrong magic
        let bad_magic = dir.join("bad_magic.dmg");
        std::fs::write(&bad_magic, vec![0u8; 512]).unwrap();
        assert!(patch_recovery_dmg(&bad_magic, "Mac-TEST", "sha").is_err());

        // 3. Valid koly magic with xml_offset + xml_length overflowing u64
        let xml_ovf = dir.join("xml_ovf.dmg");
        let mut koly = [0u8; 512];
        koly[0..4].copy_from_slice(KOLY_MAGIC);
        koly[216..224].copy_from_slice(&(u64::MAX - 10).to_be_bytes());
        koly[224..232].copy_from_slice(&100u64.to_be_bytes());
        std::fs::write(&xml_ovf, koly).unwrap();
        assert!(patch_recovery_dmg(&xml_ovf, "Mac-TEST", "sha").is_err());

        // 4. Valid koly trailer with truncated/corrupt plist XML
        let bad_xml = dir.join("bad_xml.dmg");
        let mut img = b"<plist><not-closed".to_vec();
        let xml_len = img.len() as u64;
        let mut koly2 = [0u8; 512];
        koly2[0..4].copy_from_slice(KOLY_MAGIC);
        koly2[216..224].copy_from_slice(&0u64.to_be_bytes());
        koly2[224..232].copy_from_slice(&xml_len.to_be_bytes());
        img.extend_from_slice(&koly2);
        std::fs::write(&bad_xml, img).unwrap();
        assert!(patch_recovery_dmg(&bad_xml, "Mac-TEST", "sha").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bug_repro_udif_mish_offset_addition_overflow_panics() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-udif-bug-ovf")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dmg_path = dir.join("mish_ovf.dmg");

        let mut mish = vec![0u8; MISH_HEADER_SIZE + MISH_RUN_SIZE];
        mish[0..4].copy_from_slice(MISH_MAGIC);
        mish[8..16].copy_from_slice(&u64::MAX.to_be_bytes()); // first_sector = u64::MAX
        let r0 = MISH_HEADER_SIZE;
        mish[r0..r0 + 4].copy_from_slice(&UDZO.to_be_bytes());
        mish[r0 + 8..r0 + 16].copy_from_slice(&1u64.to_be_bytes()); // sector_offset = 1 -> overflows!

        let mish_b64 = base64::engine::general_purpose::STANDARD.encode(&mish);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>resource-fork</key><dict><key>blkx</key><array>
<dict><key>Data</key><data>{mish_b64}</data></dict>
</array></dict></dict></plist>"#
        );
        let mut image = xml.as_bytes().to_vec();
        let mut koly = [0u8; 512];
        koly[0..4].copy_from_slice(KOLY_MAGIC);
        koly[216..224].copy_from_slice(&0u64.to_be_bytes());
        koly[224..232].copy_from_slice(&(image.len() as u64).to_be_bytes());
        image.extend_from_slice(&koly);
        std::fs::write(&dmg_path, image).unwrap();

        let res = patch_recovery_dmg(&dmg_path, "Mac-TEST", "sha");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err());
    }

    #[test]
    fn bug_repro_udif_mish_huge_compressed_length_oom() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-udif-bug-oom")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dmg_path = dir.join("mish_oom.dmg");

        let mut mish = vec![0u8; MISH_HEADER_SIZE + MISH_RUN_SIZE];
        mish[0..4].copy_from_slice(MISH_MAGIC);
        let r0 = MISH_HEADER_SIZE;
        mish[r0..r0 + 4].copy_from_slice(&UDZO.to_be_bytes());
        mish[r0 + 16..r0 + 24].copy_from_slice(&1u64.to_be_bytes());
        // 1 EiB compressed_length inside a < 1 KiB file -> should return Err, not OOM abort!
        mish[r0 + 32..r0 + 40].copy_from_slice(&(1u64 << 60).to_be_bytes());

        let mish_b64 = base64::engine::general_purpose::STANDARD.encode(&mish);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>resource-fork</key><dict><key>blkx</key><array>
<dict><key>Data</key><data>{mish_b64}</data></dict>
</array></dict></dict></plist>"#
        );
        let mut image = xml.as_bytes().to_vec();
        let mut koly = [0u8; 512];
        koly[0..4].copy_from_slice(KOLY_MAGIC);
        koly[216..224].copy_from_slice(&0u64.to_be_bytes());
        koly[224..232].copy_from_slice(&(image.len() as u64).to_be_bytes());
        image.extend_from_slice(&koly);
        std::fs::write(&dmg_path, image).unwrap();

        let res = patch_recovery_dmg(&dmg_path, "Mac-TEST", "sha");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err());
    }

    #[test]
    fn adversarial_udif_physical_offset_overflow_and_huge_sectors_return_err() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-udif-adv2")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. data_fork_offset + compressed_offset overflow
        let phys_ovf = dir.join("phys_ovf.dmg");
        let mut mish = vec![0u8; MISH_HEADER_SIZE + MISH_RUN_SIZE];
        mish[0..4].copy_from_slice(MISH_MAGIC);
        let r0 = MISH_HEADER_SIZE;
        mish[r0..r0 + 4].copy_from_slice(&UDRW.to_be_bytes());
        mish[r0 + 16..r0 + 24].copy_from_slice(&1u64.to_be_bytes());
        mish[r0 + 24..r0 + 32].copy_from_slice(&(u64::MAX - 4).to_be_bytes());
        let mish_b64 = base64::engine::general_purpose::STANDARD.encode(&mish);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>resource-fork</key><dict><key>blkx</key><array>
<dict><key>Data</key><data>{mish_b64}</data></dict>
</array></dict></dict></plist>"#
        );
        let mut image = xml.as_bytes().to_vec();
        let mut koly = [0u8; 512];
        koly[0..4].copy_from_slice(KOLY_MAGIC);
        koly[24..32].copy_from_slice(&16u64.to_be_bytes()); // data_fork_offset = 16
        koly[216..224].copy_from_slice(&0u64.to_be_bytes());
        koly[224..232].copy_from_slice(&(image.len() as u64).to_be_bytes());
        image.extend_from_slice(&koly);
        std::fs::write(&phys_ovf, image).unwrap();
        assert!(patch_recovery_dmg(&phys_ovf, "Mac-TEST", "sha").is_err());

        // 2. Huge sectors value (claims 1 TiB uncompressed) -> Err, no OOM
        let huge_sec = dir.join("huge_sec.dmg");
        let mut mish2 = vec![0u8; MISH_HEADER_SIZE + MISH_RUN_SIZE];
        mish2[0..4].copy_from_slice(MISH_MAGIC);
        let r0 = MISH_HEADER_SIZE;
        mish2[r0..r0 + 4].copy_from_slice(&UDZO.to_be_bytes());
        mish2[r0 + 16..r0 + 24].copy_from_slice(&(1u64 << 31).to_be_bytes());
        mish2[r0 + 32..r0 + 40].copy_from_slice(&4u64.to_be_bytes());
        let mish_b64_2 = base64::engine::general_purpose::STANDARD.encode(&mish2);
        let xml2 = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>resource-fork</key><dict><key>blkx</key><array>
<dict><key>Data</key><data>{mish_b64_2}</data></dict>
</array></dict></dict></plist>"#
        );
        let mut image2 = vec![0u8; 4];
        image2.extend_from_slice(xml2.as_bytes());
        let mut koly2 = [0u8; 512];
        koly2[0..4].copy_from_slice(KOLY_MAGIC);
        koly2[216..224].copy_from_slice(&4u64.to_be_bytes());
        koly2[224..232].copy_from_slice(&(xml2.len() as u64).to_be_bytes());
        image2.extend_from_slice(&koly2);
        std::fs::write(&huge_sec, image2).unwrap();
        assert!(patch_recovery_dmg(&huge_sec, "Mac-TEST", "sha").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn build_custom_udif_dmg(
        runs: &[(u32, u64, u64, Vec<u8>)],
        koly_sector_count: u64,
    ) -> Vec<u8> {
        let mut image = Vec::new();
        let mut mish = vec![0u8; MISH_HEADER_SIZE + runs.len() * MISH_RUN_SIZE];
        mish[0..4].copy_from_slice(MISH_MAGIC);
        mish[8..16].copy_from_slice(&0u64.to_be_bytes()); // first_sector
        mish[24..32].copy_from_slice(&0u64.to_be_bytes()); // mish_data_offset

        for (i, (run_type, sector, sectors, stored)) in runs.iter().enumerate() {
            let off = image.len() as u64;
            let len = stored.len() as u64;
            image.extend_from_slice(stored);

            let r = MISH_HEADER_SIZE + i * MISH_RUN_SIZE;
            mish[r..r + 4].copy_from_slice(&run_type.to_be_bytes());
            mish[r + 8..r + 16].copy_from_slice(&sector.to_be_bytes());
            mish[r + 16..r + 24].copy_from_slice(&sectors.to_be_bytes());
            mish[r + 24..r + 32].copy_from_slice(&off.to_be_bytes());
            mish[r + 32..r + 40].copy_from_slice(&len.to_be_bytes());
        }

        let mish_b64 = base64::engine::general_purpose::STANDARD.encode(&mish);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>resource-fork</key>
  <dict>
    <key>blkx</key>
    <array>
      <dict>
        <key>Data</key>
        <data>{mish_b64}</data>
      </dict>
    </array>
  </dict>
</dict>
</plist>"#
        );

        let xml_offset = image.len() as u64;
        let xml_bytes = xml.as_bytes();
        let xml_length = xml_bytes.len() as u64;
        image.extend_from_slice(xml_bytes);

        let mut koly = [0u8; 512];
        koly[0..4].copy_from_slice(KOLY_MAGIC);
        koly[24..32].copy_from_slice(&0u64.to_be_bytes());
        koly[216..224].copy_from_slice(&xml_offset.to_be_bytes());
        koly[224..232].copy_from_slice(&xml_length.to_be_bytes());
        koly[492..500].copy_from_slice(&koly_sector_count.to_be_bytes());
        image.extend_from_slice(&koly);
        image
    }

    #[test]
    fn extract_sparse_raw_mixed_runs_zero_holes_and_trailing_padding() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-udif-extract-mixed")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dmg_path = dir.join("mixed.dmg");
        let raw_path = dir.join("mixed.raw");

        // Run 0: UDRW at sector 0, 8 sectors (4 KiB)
        let raw_chunk: Vec<u8> = (0..4096usize).map(|i| ((i * 13 + 7) % 251) as u8).collect();

        // Run 2: UDZO at sector 264, 32 sectors (16 KiB): 4 KiB data + 8 KiB zeroes + 4 KiB data
        let mut zlib_plain = vec![0u8; 16 * 1024];
        for (i, b) in zlib_plain[0..4096].iter_mut().enumerate() {
            *b = ((i * 5 + 1) % 253) as u8;
        }
        for (i, b) in zlib_plain[12 * 1024..16 * 1024].iter_mut().enumerate() {
            *b = ((i * 11 + 3) % 241) as u8;
        }
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&zlib_plain).unwrap();
        let mut zlib_stored = enc.finish().unwrap();
        // Append trailing zero padding (simulating in-place patched UDZO slot)
        zlib_stored.extend_from_slice(&[0u8; 64]);

        // Run 5: UDZO at sector 808, 8 sectors (4 KiB)
        let tail_plain: Vec<u8> = (0..4096usize).map(|i| ((i * 17 + 9) % 239) as u8).collect();
        let mut enc_tail = ZlibEncoder::new(Vec::new(), Compression::default());
        enc_tail.write_all(&tail_plain).unwrap();
        let tail_stored = enc_tail.finish().unwrap();

        let runs = vec![
            (UDRW, 0, 8, raw_chunk.clone()),
            (UDIF_ZERO, 8, 256, Vec::new()),
            (UDZO, 264, 32, zlib_stored),
            (UDIF_IGNORE, 296, 512, Vec::new()),
            (UDIF_COMMENT, 0, 0, Vec::new()),
            (UDZO, 808, 8, tail_stored),
            (UDIF_LAST, 0, 0, Vec::new()),
        ];

        // koly_sector_count = 832 (trailing 16 sectors = 8 KiB implicit sparse zeroes)
        let dmg = build_custom_udif_dmg(&runs, 832);
        std::fs::write(&dmg_path, &dmg).unwrap();

        let meta = extract_dmg_to_sparse_raw(&dmg_path, &raw_path)
            .expect("sparse raw extraction succeeds");
        assert_eq!(meta.total_sectors, 832);
        assert_eq!(meta.apparent_bytes, 832 * 512);
        assert_eq!(meta.raw_runs, 1);
        assert_eq!(meta.zlib_runs, 2);
        assert_eq!(meta.skipped_runs, 4);
        assert_eq!(meta.written_bytes, 16 * 1024); // 4K raw + 8K non-zero zlib + 4K tail
        assert_eq!(
            meta.sparse_skipped_bytes,
            (256 + 512) * 512 + 8 * 1024
        );

        // Verify byte-for-byte output
        let mut expected = vec![0u8; 832 * 512];
        expected[0..4096].copy_from_slice(&raw_chunk);
        expected[264 * 512..264 * 512 + 16 * 1024].copy_from_slice(&zlib_plain);
        expected[808 * 512..808 * 512 + 4096].copy_from_slice(&tail_plain);

        let actual = std::fs::read(&raw_path).unwrap();
        assert_eq!(actual.len(), expected.len());
        assert_eq!(actual, expected);

        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let st = std::fs::metadata(&raw_path).unwrap();
            let allocated = st.blocks() * 512;
            assert!(
                allocated < meta.apparent_bytes,
                "expected sparse allocation ({allocated}) < apparent ({})",
                meta.apparent_bytes
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_sparse_raw_unsupported_compression_returns_typed_err_cleanly() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-udif-extract-unsup")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        for &unsupported_type in &[UDIF_BZ2, UDIF_LZFSE, UDIF_ADC, UDIF_LZMA] {
            let dmg_path = dir.join(format!("unsup_{unsupported_type:x}.dmg"));
            let raw_path = dir.join(format!("unsup_{unsupported_type:x}.raw"));
            let runs = vec![
                (unsupported_type, 0, 8, vec![0x42, 0x5a, 0x68, 0x39]),
                (UDIF_LAST, 0, 0, Vec::new()),
            ];
            let dmg = build_custom_udif_dmg(&runs, 8);
            std::fs::write(&dmg_path, &dmg).unwrap();

            let err = extract_dmg_to_sparse_raw(&dmg_path, &raw_path)
                .expect_err("unsupported compression must return error");
            assert!(
                matches!(err, DmgError::UnsupportedCompression(t) if t == unsupported_type),
                "expected UnsupportedCompression({unsupported_type:#x}), got {err:?}"
            );
            assert!(
                !raw_path.exists(),
                "raw output file should not be created on unsupported chunk"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_sparse_raw_patched_dmg_preserves_patched_bytes_and_cleans_corrupt_zlib() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-udif-extract-patched")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dmg_path = dir.join("BaseSystem.dmg");
        let raw_path = dir.join("BaseSystem.raw");

        let dmg = build_synthetic_dmg(true, false);
        std::fs::write(&dmg_path, &dmg).unwrap();

        patch_recovery_dmg(&dmg_path, "Mac-937A206F2EE63C01", "sha-test").unwrap();
        let meta = extract_dmg_to_sparse_raw(&dmg_path, &raw_path).unwrap();
        assert_eq!(meta.apparent_bytes, 8192);

        let raw_bytes = std::fs::read(&raw_path).unwrap();
        assert!(!find_all(&raw_bytes, SCRIPT_BOOTSTRAP).is_empty());
        assert!(!find_all(&raw_bytes, RECOVERY_REPLACEMENT).is_empty());
        assert!(find_all(&raw_bytes, SCRIPT_ORIGINAL).is_empty());
        assert!(find_all(&raw_bytes, RECOVERY_ORIGINAL).is_empty());

        // Corrupt zlib chunk -> must return Err and clean up output file
        let corrupt_dmg = dir.join("corrupt.dmg");
        let corrupt_raw = dir.join("corrupt.raw");
        let bad_runs = vec![
            (UDZO, 0, 8, vec![0x78, 0x9c, 0xff, 0xff, 0x00, 0x01]),
            (UDIF_LAST, 0, 0, Vec::new()),
        ];
        std::fs::write(&corrupt_dmg, build_custom_udif_dmg(&bad_runs, 8)).unwrap();
        assert!(extract_dmg_to_sparse_raw(&corrupt_dmg, &corrupt_raw).is_err());
        assert!(!corrupt_raw.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
