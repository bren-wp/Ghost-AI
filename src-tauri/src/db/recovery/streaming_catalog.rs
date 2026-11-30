// Ghost AI by Brendigo
//! Streaming database-pair catalog. V1 artifacts and their anchor remain
//! intact; the streaming lane has its own independently persisted head.
//! The existing restore intent refers to V1 only. Automatic capture and
//! active database replacement are deliberately not enabled here.

use super::{
    RecoveryAnchor, RecoveryLock, StagedRestore, TempArtifact, check_directory,
    check_sqlite_image, create_private_file, load_authority, new_private_stage,
    save_authority, stream::{self, StreamRole}, sync_directory,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

const MANIFEST_LIMIT: usize = 4096;
const MAC_CONTEXT: &str = "Ghost AI recovery streaming manifest authentication v1";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StreamObject {
    pub(super) length: u64,
    pub(super) ciphertext_digest: [u8; 32],
    pub(super) plaintext_digest: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    sequence: u64,
    parent: Option<RecoveryAnchor>,
    canonical: StreamObject,
    device_local: StreamObject,
}

fn validate_manifest(manifest: &Manifest, expected: RecoveryAnchor) -> Result<()> {
    ensure!(manifest.version == 1 && manifest.sequence == expected.sequence
        && manifest.sequence > 0, "Invalid streaming manifest sequence or version");
    match manifest.parent {
        None => ensure!(manifest.sequence == 1, "Missing streaming predecessor"),
        Some(parent) => ensure!(parent.sequence > 0
            && parent.sequence.checked_add(1) == Some(manifest.sequence),
            "Invalid streaming predecessor"),
    }
    ensure!(manifest.canonical.length >= 100 && manifest.device_local.length >= 100,
        "Streaming manifest contains invalid SQLite image size");
    Ok(())
}

fn seal_manifest(key: &[u8; 32], manifest: &Manifest) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(manifest)?;
    let mac_key = Zeroizing::new(blake3::derive_key(MAC_CONTEXT, key));
    let mac = blake3::keyed_hash(&mac_key, &payload);
    let mut bytes = mac.as_bytes().to_vec();
    bytes.extend_from_slice(&payload);
    ensure!(bytes.len() <= MANIFEST_LIMIT, "Streaming manifest too large");
    Ok(bytes)
}

fn open_manifest(key: &[u8; 32], anchor: RecoveryAnchor, bytes: &[u8]) -> Result<Manifest> {
    ensure!(bytes.len() > 32 && bytes.len() <= MANIFEST_LIMIT, "Invalid streaming manifest size");
    ensure!(blake3::hash(bytes).as_bytes() == &anchor.digest, "Streaming manifest anchor mismatch");
    let mac_key = Zeroizing::new(blake3::derive_key(MAC_CONTEXT, key));
    let stored = blake3::Hash::from_bytes(bytes[..32].try_into()?);
    ensure!(blake3::keyed_hash(&mac_key, &bytes[32..]) == stored, "Streaming manifest authentication failed");
    let manifest = serde_json::from_slice(&bytes[32..])?;
    validate_manifest(&manifest, anchor)?;
    Ok(manifest)
}

fn object_path(root: &Path, digest: [u8; 32]) -> PathBuf {
    root.join(format!("{}.gais", blake3::Hash::from_bytes(digest).to_hex()))
}

fn manifest_path(root: &Path, digest: [u8; 32]) -> PathBuf {
    root.join(format!("{}.gaim", blake3::Hash::from_bytes(digest).to_hex()))
}

pub(super) fn open_regular(path: &Path) -> Result<File> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_file() && !meta.file_type().is_symlink(), "Invalid streaming catalog file");
    Ok(File::open(path)?)
}

pub(super) fn hash_reader(mut reader: impl Read) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = Zeroizing::new(vec![0u8; 64 * 1024]);
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 { break; }
        hasher.update(&buffer[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

struct HashReader<R> {
    inner: R,
    hash: blake3::Hasher,
}

impl<R: Read> Read for HashReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

struct HashWriter<W> {
    inner: W,
    hash: blake3::Hasher,
}

impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(super) fn verify_object(
    root: &Path, key: &[u8; 32], role: StreamRole, object: &StreamObject,
    max_output: u64, output: impl Write,
) -> Result<()> {
    ensure!(object.length <= max_output, "Streaming image exceeds restore policy");
    let mut reader = HashReader {
        inner: open_regular(&object_path(root, object.ciphertext_digest))?,
        hash: blake3::Hasher::new(),
    };
    let mut writer = HashWriter { inner: output, hash: blake3::Hasher::new() };
    let length = stream::open_stream(key, role, max_output, &mut reader, &mut writer)?;
    ensure!(length == object.length
        && reader.hash.finalize().as_bytes() == &object.ciphertext_digest
        && writer.hash.finalize().as_bytes() == &object.plaintext_digest,
        "Streaming object differs from authenticated manifest");
    Ok(())
}

pub(super) fn publish_object(
    root: &Path, key: &[u8; 32], role: StreamRole, source: &Path,
    max_output: u64,
) -> Result<StreamObject> {
    let source_file = open_regular(source)?;
    let length = source_file.metadata()?.len();
    ensure!(length >= 100 && length <= max_output, "Invalid SQLite streaming source size");
    let mut reader = HashReader { inner: source_file, hash: blake3::Hasher::new() };
    let pending = root.join(format!(".stream-pending-{}", uuid::Uuid::now_v7()));
    let mut output = create_private_file(&pending)?;
    let temp = TempArtifact(pending);
    stream::seal_stream(key, role, length, &mut reader, &mut output)?;
    output.sync_all()?;
    drop(output);
    let object = StreamObject {
        length,
        ciphertext_digest: hash_reader(open_regular(&temp.0)?)?,
        plaintext_digest: *reader.hash.finalize().as_bytes(),
    };
    let target = object_path(root, object.ciphertext_digest);
    match fs::hard_link(&temp.0, &target) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).context("Publish immutable streaming object"),
    }
    verify_object(root, key, role, &object, max_output, io::sink())?;
    sync_directory(root)?;
    Ok(object)
}

fn read_manifest(root: &Path, key: &[u8; 32], anchor: RecoveryAnchor) -> Result<Manifest> {
    let mut bytes = Vec::new();
    open_regular(&manifest_path(root, anchor.digest))?
        .take((MANIFEST_LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    open_manifest(key, anchor, &bytes)
}

fn publish_manifest(root: &Path, key: &[u8; 32], manifest: &Manifest) -> Result<RecoveryAnchor> {
    let bytes = seal_manifest(key, manifest)?;
    let anchor = RecoveryAnchor { sequence: manifest.sequence, digest: *blake3::hash(&bytes).as_bytes() };
    validate_manifest(manifest, anchor)?;
    let pending = root.join(format!(".manifest-pending-{}", uuid::Uuid::now_v7()));
    let mut output = create_private_file(&pending)?;
    let temp = TempArtifact(pending);
    output.write_all(&bytes)?;
    output.sync_all()?;
    drop(output);
    match fs::hard_link(&temp.0, manifest_path(root, anchor.digest)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).context("Publish immutable streaming manifest"),
    }
    ensure!(&read_manifest(root, key, anchor)? == manifest, "Streaming manifest read-back failed");
    sync_directory(root)?;
    Ok(anchor)
}

fn append_pair(
    root: &Path, key: &[u8; 32], parent: Option<RecoveryAnchor>,
    canonical: &Path, local: &Path, max_each: u64,
) -> Result<RecoveryAnchor> {
    let sequence = if let Some(head) = parent {
        let previous = read_manifest(root, key, head)?;
        verify_object(root, key, StreamRole::Canonical, &previous.canonical, u64::MAX, io::sink())?;
        verify_object(root, key, StreamRole::DeviceLocal, &previous.device_local, u64::MAX, io::sink())?;
        head.sequence.checked_add(1).context("Streaming sequence exhausted")?
    } else { 1 };
    let canonical = publish_object(root, key, StreamRole::Canonical, canonical, max_each)?;
    let device_local = publish_object(root, key, StreamRole::DeviceLocal, local, max_each)?;
    publish_manifest(root, key, &Manifest { version: 1, sequence, parent, canonical, device_local })
}

async fn capture_image(pool: &sqlx::SqlitePool, path: &Path, max_each: u64) -> Result<()> {
    drop(create_private_file(path)?);
    let name = path.to_str().context("Non-UTF8 streaming snapshot path")?;
    sqlx::query("VACUUM INTO ?").bind(name).execute(pool).await?;
    ensure!(fs::metadata(path)?.len() <= max_each, "SQLite snapshot exceeds streaming size policy");
    check_sqlite_image(path).await
}

/// Capture the actual desktop pools into verified private files and stream
/// both into an independent catalog. No database-size-sized allocation.
/// Caller must quiesce application writers across both VACUUM operations.
/// Explicit provisioning is required. Neither V1 anchor nor V1 files change.
pub async fn capture_streaming_backup(
    database: &super::super::Database, root: &Path, staging_parent: &Path, max_each: u64,
) -> Result<RecoveryAnchor> {
    check_directory(staging_parent)?;
    let lock = RecoveryLock::acquire(root)?;
    ensure!(lock.root != fs::canonicalize(staging_parent)?, "Catalog and staging must be separate");
    let guard = new_private_stage(staging_parent, "capture")?;
    let canonical = guard.directory.join("data.db");
    let local = guard.directory.join("data.local.db");
    capture_image(database.pool(), &canonical, max_each).await?;
    capture_image(database.local_pool(), &local, max_each).await?;
    tokio::task::spawn_blocking(move || {
        // Keep both the exclusive lock and temporary-file owner alive
        // inside this worker even if its async caller is cancelled.
        let _guard = guard;
        let entry = lock.entry()?;
        let mut authority = load_authority(&entry)?.context("Recovery authority unavailable")?;
        ensure!(authority.pending_restore.is_none(), "Unresolved restore blocks streaming backup");
        let anchor = append_pair(&lock.root, &authority.key, authority.streaming_anchor, &canonical, &local, max_each)?;
        authority.streaming_anchor = Some(anchor);
        save_authority(&entry, &authority)?;
        Ok(anchor)
    }).await?
}

/// Verify every manifest and both ciphertext objects in the anchored lane.
/// The explicit budget must cover the entire chain or verification fails.
pub fn verify_streaming_history(root: &Path, budget: usize, max_each: u64) -> Result<usize> {
    let lock = RecoveryLock::acquire(root)?;
    let authority = load_authority(&lock.entry()?)?.context("Recovery authority unavailable")?;
    let mut next = authority.streaming_anchor;
    let mut count = 0;
    while let Some(anchor) = next {
        ensure!(count < budget, "Streaming history verification budget exceeded");
        let manifest = read_manifest(&lock.root, &authority.key, anchor)?;
        verify_object(&lock.root, &authority.key, StreamRole::Canonical, &manifest.canonical, max_each, io::sink())?;
        verify_object(&lock.root, &authority.key, StreamRole::DeviceLocal, &manifest.device_local, max_each, io::sink())?;
        next = manifest.parent;
        count += 1;
    }
    Ok(count)
}

async fn stage_pair(
    root: &Path, key: &[u8; 32], manifest: &Manifest, staging_parent: &Path, max_each: u64,
) -> Result<StagedRestore> {
    let mut guard = new_private_stage(staging_parent, "restore")?;
    for (name, role, object) in [
        ("data.db", StreamRole::Canonical, &manifest.canonical),
        ("data.local.db", StreamRole::DeviceLocal, &manifest.device_local),
    ] {
        let path = guard.directory.join(name);
        let mut output = create_private_file(&path)?;
        verify_object(root, key, role, object, max_each, &mut output)?;
        output.sync_all()?;
        drop(output);
        ensure!(hash_reader(open_regular(&path)?)? == object.plaintext_digest, "Staged stream read-back mismatch");
        check_sqlite_image(&path).await?;
    }
    sync_directory(&guard.directory)?;
    sync_directory(staging_parent)?;
    guard.keep = true;
    Ok(StagedRestore { directory: guard.directory.clone() })
}

/// A staged latest streaming generation is not an active restore and is
/// not compatible with the legacy V1 intent journal. No live files change.
pub async fn stage_latest_streaming_restore(root: &Path, staging_parent: &Path, max_each: u64) -> Result<StagedRestore> {
    let lock = RecoveryLock::acquire(root)?;
    check_directory(staging_parent)?;
    ensure!(lock.root != fs::canonicalize(staging_parent)?, "Catalog and staging must be separate");
    let authority = load_authority(&lock.entry()?)?.context("Recovery authority unavailable")?;
    let head = authority.streaming_anchor.context("No committed streaming generation")?;
    let manifest = read_manifest(&lock.root, &authority.key, head)?;
    let staged = stage_pair(&lock.root, &authority.key, &manifest, staging_parent, max_each).await?;
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(path: &Path, marker: &str) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch("CREATE TABLE evidence (value TEXT NOT NULL)").unwrap();
        conn.execute("INSERT INTO evidence VALUES (?1)", [marker]).unwrap();
    }

    #[tokio::test]
    async fn streaming_manifest_roundtrip_and_predecessor_integrity() {
        let catalog = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let canonical = data.path().join("canonical.db");
        let local = data.path().join("local.db");
        image(&canonical, "canonical");
        image(&local, "private local");
        let key = [39; 32];
        let first = append_pair(catalog.path(), &key, None, &canonical, &local, u64::MAX).unwrap();
        let second = append_pair(catalog.path(), &key, Some(first), &canonical, &local, u64::MAX).unwrap();
        let manifest = read_manifest(catalog.path(), &key, second).unwrap();
        assert_eq!(manifest.parent, Some(first));
        assert!(read_manifest(catalog.path(), &[40; 32], second).is_err());
        let staged = stage_pair(catalog.path(), &key, &manifest, staging.path(), u64::MAX).await.unwrap();
        assert_eq!(fs::read(staged.canonical_path()).unwrap(), fs::read(&canonical).unwrap());
        assert_eq!(fs::read(staged.device_local_path()).unwrap(), fs::read(&local).unwrap());
        let previous = read_manifest(catalog.path(), &key, first).unwrap();
        fs::remove_file(object_path(catalog.path(), previous.canonical.ciphertext_digest)).unwrap();
        assert!(append_pair(catalog.path(), &key, Some(first), &canonical, &local, u64::MAX).is_err());
        assert_eq!(read_manifest(catalog.path(), &key, second).unwrap(), manifest);
    }

    #[tokio::test]
    async fn substituted_ciphertext_never_returns_a_restore_stage() {
        let catalog = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let canonical = data.path().join("canonical.db");
        let local = data.path().join("local.db");
        image(&canonical, "canonical");
        image(&local, "local");
        let key = [41; 32];
        let head = append_pair(catalog.path(), &key, None, &canonical, &local, u64::MAX).unwrap();
        let manifest = read_manifest(catalog.path(), &key, head).unwrap();
        let local_object = object_path(catalog.path(), manifest.device_local.ciphertext_digest);
        fs::copy(object_path(catalog.path(), manifest.canonical.ciphertext_digest), local_object).unwrap();
        assert!(stage_pair(catalog.path(), &key, &manifest, staging.path(), u64::MAX).await.is_err());
        assert_eq!(fs::read_dir(staging.path()).unwrap().count(), 0);
    }
}
