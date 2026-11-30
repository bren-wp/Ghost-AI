// Ghost AI by Brendigo
//! Bounded-memory authenticated recovery stream codec.
//!
//! This is a new, separate format; existing GAIRECV1 generations are
//! unchanged. Output from open_stream MUST go into an isolated temporary
//! file, never a live database. The caller must discard that file on any
//! error, and verify the external catalog digest before publication.
//! Source files must be immutable, verified snapshots while being read.

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use anyhow::{Context, Result, anyhow, ensure};
use rand::{RngCore, rngs::OsRng};
use std::io::{Read, Write};
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"GAISTR01";
pub const CHUNK_BYTES: usize = 256 * 1024;
const SALT_BYTES: usize = 32;
const HEADER_BYTES: usize = 8 + 1 + SALT_BYTES + 8;
const TAG_BYTES: usize = 16;
const KEY_CONTEXT: &str = "Ghost AI recovery streaming file encryption v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum StreamRole {
    Canonical = 1,
    DeviceLocal = 2,
    Attachment = 3,
    Configuration = 4,
}

/// A fresh random salt creates a distinct AES key for every stream.
/// Counters are unique under that derived key; no random per-chunk nonce
/// collision or unbounded nonce table is needed.
fn cipher(key: &[u8; 32], salt: &[u8]) -> Result<Aes256Gcm> {
    let mut material = Zeroizing::new([0u8; 64]);
    material[..32].copy_from_slice(key);
    material[32..].copy_from_slice(salt);
    let derived = Zeroizing::new(blake3::derive_key(KEY_CONTEXT, material.as_ref()));
    Aes256Gcm::new_from_slice(derived.as_ref()).map_err(|_| anyhow!("Invalid recovery stream key"))
}

fn nonce(index: u64) -> [u8; 12] {
    let mut result = [0u8; 12];
    result[4..].copy_from_slice(&index.to_be_bytes());
    result
}

fn aad(header: &[u8; HEADER_BYTES], index: u64, final_frame: bool) -> Vec<u8> {
    let mut value = Vec::with_capacity(HEADER_BYTES + 9);
    value.extend_from_slice(header);
    value.extend_from_slice(&index.to_be_bytes());
    value.push(u8::from(final_frame));
    value
}

/// Encrypt exactly the declared number of bytes, followed by an
/// authenticated empty terminal frame. No allocation depends on file size.
/// The caller controls the output file, durability, and final publication.
pub fn seal_stream<R: Read, W: Write>(
    key: &[u8; 32],
    role: StreamRole,
    length: u64,
    mut input: R,
    mut output: W,
) -> Result<()> {
    let mut header = [0u8; HEADER_BYTES];
    header[..8].copy_from_slice(MAGIC);
    header[8] = role as u8;
    OsRng.try_fill_bytes(&mut header[9..9 + SALT_BYTES])
        .map_err(|_| anyhow!("Recovery stream randomness unavailable"))?;
    header[9 + SALT_BYTES..].copy_from_slice(&length.to_be_bytes());
    let cipher = cipher(key, &header[9..9 + SALT_BYTES])?;
    output.write_all(&header)?;
    let mut buffer = Zeroizing::new(vec![0u8; CHUNK_BYTES]);
    let mut remaining = length;
    let mut index = 0u64;
    while remaining > 0 {
        let n = remaining.min(CHUNK_BYTES as u64) as usize;
        input.read_exact(&mut buffer[..n]).context("Recovery source truncated")?;
        let encrypted = cipher.encrypt(
            Nonce::from_slice(&nonce(index)),
            Payload { msg: &buffer[..n], aad: &aad(&header, index, false) },
        ).map_err(|_| anyhow!("Recovery stream encryption failed"))?;
        output.write_all(&encrypted)?;
        remaining -= n as u64;
        index = index.checked_add(1).context("Recovery stream counter exhausted")?;
    }
    ensure!(input.read(&mut buffer[..1])? == 0, "Recovery source grew during capture");
    let end = cipher.encrypt(
        Nonce::from_slice(&nonce(index)),
        Payload { msg: &[], aad: &aad(&header, index, true) },
    ).map_err(|_| anyhow!("Recovery terminal frame encryption failed"))?;
    output.write_all(&end)?;
    output.flush()?;
    Ok(())
}

/// Authenticate header, role, each chunk and the terminal frame. The
/// explicit maximum is an output-size policy, not a memory allocation.
/// On failure, the destination may contain an authenticated prefix; the
/// caller must discard the entire staging file and never publish it.
pub fn open_stream<R: Read, W: Write>(
    key: &[u8; 32],
    expected_role: StreamRole,
    max_output: u64,
    mut input: R,
    mut output: W,
) -> Result<u64> {
    let mut header = [0u8; HEADER_BYTES];
    input.read_exact(&mut header)?;
    ensure!(&header[..8] == MAGIC, "Invalid recovery stream version");
    ensure!(header[8] == expected_role as u8, "Unexpected recovery stream role");
    let length = u64::from_be_bytes(header[9 + SALT_BYTES..].try_into()?);
    ensure!(length <= max_output, "Recovery stream exceeds output policy");
    let cipher = cipher(key, &header[9..9 + SALT_BYTES])?;
    let mut encrypted = vec![0u8; CHUNK_BYTES + TAG_BYTES];
    let mut remaining = length;
    let mut index = 0u64;
    while remaining > 0 {
        let n = remaining.min(CHUNK_BYTES as u64) as usize;
        input.read_exact(&mut encrypted[..n + TAG_BYTES])?;
        let plain = Zeroizing::new(cipher.decrypt(
            Nonce::from_slice(&nonce(index)),
            Payload { msg: &encrypted[..n + TAG_BYTES], aad: &aad(&header, index, false) },
        ).map_err(|_| anyhow!("Recovery stream authentication failed"))?);
        ensure!(plain.len() == n, "Unexpected recovery frame length");
        output.write_all(&plain)?;
        remaining -= n as u64;
        index = index.checked_add(1).context("Recovery stream counter exhausted")?;
    }
    input.read_exact(&mut encrypted[..TAG_BYTES])?;
    let end = cipher.decrypt(
        Nonce::from_slice(&nonce(index)),
        Payload { msg: &encrypted[..TAG_BYTES], aad: &aad(&header, index, true) },
    ).map_err(|_| anyhow!("Recovery terminal frame authentication failed"))?;
    ensure!(end.is_empty(), "Invalid recovery terminal frame");
    ensure!(input.read(&mut encrypted[..1])? == 0, "Unexpected trailing recovery stream data");
    output.flush()?;
    Ok(length)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};

    #[test]
    fn streaming_roundtrip_empty_boundary_and_multichunk() {
        for size in [0, 1, CHUNK_BYTES, CHUNK_BYTES + 1, CHUNK_BYTES * 3 + 17] {
            let input: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let mut sealed = Vec::new();
            seal_stream(&[7; 32], StreamRole::DeviceLocal, size as u64, input.as_slice(), &mut sealed).unwrap();
            let mut restored = Vec::new();
            let n = open_stream(&[7; 32], StreamRole::DeviceLocal, size as u64, sealed.as_slice(), &mut restored).unwrap();
            assert_eq!(n, size as u64);
            assert_eq!(input, restored);
        }
    }

    #[test]
    fn streaming_rejects_truncation_reordering_wrong_role_key_and_trailing_data() {
        let key = [9; 32];
        let input = vec![3; CHUNK_BYTES * 2];
        let mut sealed = Vec::new();
        seal_stream(&key, StreamRole::Canonical, input.len() as u64, input.as_slice(), &mut sealed).unwrap();
        let verify = |bytes: &[u8]| open_stream(&key, StreamRole::Canonical, input.len() as u64, bytes, io::sink());
        assert!(verify(&sealed).is_ok());
        assert!(verify(&sealed[..sealed.len() - 1]).is_err());
        assert!(open_stream(&[8; 32], StreamRole::Canonical, u64::MAX, sealed.as_slice(), io::sink()).is_err());
        assert!(open_stream(&key, StreamRole::DeviceLocal, u64::MAX, sealed.as_slice(), io::sink()).is_err());
        assert!(open_stream(&key, StreamRole::Canonical, 1, sealed.as_slice(), io::sink()).is_err());
        let mut swapped = sealed.clone();
        let frame = CHUNK_BYTES + TAG_BYTES;
        swapped[HEADER_BYTES..HEADER_BYTES + frame].copy_from_slice(&sealed[HEADER_BYTES + frame..HEADER_BYTES + frame * 2]);
        swapped[HEADER_BYTES + frame..HEADER_BYTES + frame * 2].copy_from_slice(&sealed[HEADER_BYTES..HEADER_BYTES + frame]);
        assert!(verify(&swapped).is_err());
        let mut modified = sealed.clone();
        modified[HEADER_BYTES + 12] ^= 1;
        assert!(verify(&modified).is_err());
        let mut trailing = sealed.clone();
        trailing.push(0);
        assert!(verify(&trailing).is_err());
    }

    #[test]
    fn streaming_source_length_mismatch_is_rejected() {
        assert!(seal_stream(&[1; 32], StreamRole::Attachment, 4, Cursor::new(b"abc"), io::sink()).is_err());
        assert!(seal_stream(&[1; 32], StreamRole::Attachment, 2, Cursor::new(b"abc"), io::sink()).is_err());
    }

    #[test]
    fn streaming_more_than_legacy_limit_uses_bounded_buffers() {
        // A generated source and sink avoid allocating the 65 MiB payload.
        let size = 65 * 1024 * 1024u64;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stream.enc");
        let file = std::fs::File::create(&path).unwrap();
        seal_stream(&[4; 32], StreamRole::Canonical, size, io::repeat(0x5a).take(size), file).unwrap();
        let file = std::fs::File::open(path).unwrap();
        assert_eq!(open_stream(&[4; 32], StreamRole::Canonical, size, file, io::sink()).unwrap(), size);
    }
}
