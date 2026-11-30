// Ghost AI by Brendigo
//! Streaming database-pair catalog. V1 artifacts and their anchor remain
//! intact; the streaming lane has its own independently persisted head.
//! The existing restore intent refers to V1 only. Automatic capture and
//! active database replacement are deliberately not enabled here.

use super::{
    ApplicationWriterLease, RecoveryAnchor, RecoveryLock, StagedRestore, TempArtifact, check_directory,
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

mod auxiliary;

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
    #[serde(default)]
    created_unix_secs: Option<u64>,
    parent: Option<RecoveryAnchor>,
    canonical: StreamObject,
    device_local: StreamObject,
    #[serde(default)]
    auxiliary: Option<StreamObject>,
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
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(meta.file_attributes() & 0x400 == 0, "Streaming catalog refuses reparse points");
    }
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
    publish_reader(root, key, role, source_file, length, max_output)
}

fn publish_reader(
    root: &Path, key: &[u8; 32], role: StreamRole, source: impl Read,
    length: u64, max_output: u64,
) -> Result<StreamObject> {
    ensure!(length <= max_output, "Streaming source exceeds size policy");
    if matches!(role, StreamRole::Canonical | StreamRole::DeviceLocal) {
        ensure!(length >= 100, "Invalid SQLite streaming source size");
    }
    let mut reader = HashReader { inner: source, hash: blake3::Hasher::new() };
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
    append_pair_with_auxiliary(root, key, parent, canonical, local, max_each, None)
}

fn append_pair_with_auxiliary(
    root: &Path, key: &[u8; 32], parent: Option<RecoveryAnchor>,
    canonical: &Path, local: &Path, max_each: u64, auxiliary: Option<StreamObject>,
) -> Result<RecoveryAnchor> {
    let sequence = if let Some(head) = parent {
        let previous = read_manifest(root, key, head)?;
        verify_object(root, key, StreamRole::Canonical, &previous.canonical, u64::MAX, io::sink())?;
        verify_object(root, key, StreamRole::DeviceLocal, &previous.device_local, u64::MAX, io::sink())?;
        if let Some(aux) = &previous.auxiliary {
            auxiliary::verify(root, key, aux, u64::MAX)?;
        }
        head.sequence.checked_add(1).context("Streaming sequence exhausted")?
    } else { 1 };
    let canonical = publish_object(root, key, StreamRole::Canonical, canonical, max_each)?;
    let device_local = publish_object(root, key, StreamRole::DeviceLocal, local, max_each)?;
    let created_unix_secs = unix_now()?;
    if let Some(aux) = &auxiliary {
        auxiliary::verify(root, key, aux, max_each)?;
    }
    publish_manifest(root, key, &Manifest { version: 1, sequence, created_unix_secs: Some(created_unix_secs), parent, canonical, device_local, auxiliary })
}

fn unix_now() -> Result<u64> {
    Ok(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs())
}

const STARTUP_INTERVAL_SECS: u64 = 24 * 60 * 60;
const STARTUP_MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024 * 1024;

fn backup_due(last: Option<u64>, now: u64) -> Result<bool> {
    let Some(last) = last else { return Ok(true); };
    ensure!(now >= last, "System clock precedes authenticated backup timestamp");
    Ok(now - last >= STARTUP_INTERVAL_SECS)
}

async fn capture_closed_database(source: &Path, destination: &Path, max_each: u64) -> Result<()> {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    // Never open with create_if_missing or run application schema migrations.
    drop(open_regular(source)?);
    let pool = SqlitePoolOptions::new().max_connections(1).connect_with(
        SqliteConnectOptions::new().filename(source).read_only(true).create_if_missing(false)
    ).await?;
    let result = capture_image(&pool, destination, max_each).await;
    pool.close().await;
    result
}

/// Automatic daily-at-startup database backup for an explicitly provisioned
/// managed catalog. It runs before application initialization, so all updated
/// desktop writers are excluded by the existing lifetime lease. Existing
/// WAL content is included through read-only SQLite VACUUM INTO.
/// An unavailable authority is never silently minted. Failed due backups
/// prevent schema initialization rather than claiming success. No timer
/// operates on live writers; this is not yet a full application scheduler.
pub async fn backup_before_startup(lease: &ApplicationWriterLease) -> Result<Option<RecoveryAnchor>> {
    let data = lease.data_root();
    let catalog = data.join(super::activation::CATALOG_DIR);
    match fs::symlink_metadata(&catalog) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("Inspect startup backup catalog"),
        Ok(_) => {}
    }
    let lock = RecoveryLock::acquire(&catalog)?;
    ensure!(lock.root == catalog, "Startup backup catalog identity changed");
    let entry = lock.entry()?;
    let Some(mut authority) = load_authority(&entry)? else {
        for item in fs::read_dir(&lock.root)? {
            ensure!(item?.file_name() == super::LOCK_NAME, "Existing catalog requires original authority");
        }
        return Ok(None);
    };
    ensure!(authority.pending_restore.is_none() && authority.activation.is_none(),
        "Unresolved recovery operation blocks startup backup");
    super::activation::mark_catalog_required(lease)?;
    let previous = authority.streaming_anchor
        .map(|head| read_manifest(&lock.root, &authority.key, head)).transpose()?;
    let due = backup_due(previous.as_ref().and_then(|m| m.created_unix_secs), unix_now()?)?;
    if !due && previous.as_ref().is_some_and(|m| m.auxiliary.is_some()) {
        return Ok(None);
    }
    let canonical_source = data.join("data.db");
    let local_source = data.join("data.local.db");
    // A genuinely fresh installation has nothing to back up.
    let exists = |path: &Path| -> Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                ensure!(meta.is_file() && !meta.file_type().is_symlink(), "Invalid active database path");
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    };
    match (exists(&canonical_source)?, exists(&local_source)?) {
        (false, false) => return Ok(None),
        (true, true) => {}
        _ => anyhow::bail!("Incomplete active database pair requires explicit recovery"),
    }
    let stage_root = data.join("recovery-staging");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(&stage_root) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).context("Create recovery staging directory"),
    }
    check_directory(&stage_root)?;
    let guard = new_private_stage(&stage_root, "capture")?;
    let canonical = guard.directory.join("data.db");
    let local = guard.directory.join("data.local.db");
    capture_closed_database(&canonical_source, &canonical, STARTUP_MAX_IMAGE_BYTES).await?;
    capture_closed_database(&local_source, &local, STARTUP_MAX_IMAGE_BYTES).await?;
    // Deliberately keep both locks across this synchronous publication;
    // cancellation cannot detach an uncoordinated backup worker.
    let auxiliary = auxiliary::capture(&lock.root, &authority.key, data,
        &guard.directory, STARTUP_MAX_IMAGE_BYTES).await?;
    let anchor = append_pair_with_auxiliary(&lock.root, &authority.key, authority.streaming_anchor,
        &canonical, &local, STARTUP_MAX_IMAGE_BYTES, Some(auxiliary))?;
    authority.streaming_anchor = Some(anchor);
    save_authority(&entry, &authority)?;
    Ok(Some(anchor))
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
        if let Some(aux) = &manifest.auxiliary {
            auxiliary::verify(&lock.root, &authority.key, aux, max_each)?;
        }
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
    if let Some(aux) = &manifest.auxiliary {
        auxiliary::verify(&lock.root, &authority.key, aux, max_each)?;
    }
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

    #[test]
    fn startup_backup_interval_is_anchored_and_clock_rollback_is_rejected() {
        assert!(backup_due(None, 100).unwrap());
        assert!(!backup_due(Some(100), 100).unwrap());
        assert!(!backup_due(Some(100), 100 + STARTUP_INTERVAL_SECS - 1).unwrap());
        assert!(backup_due(Some(100), 100 + STARTUP_INTERVAL_SECS).unwrap());
        assert!(backup_due(Some(101), 100).is_err());
    }

    #[tokio::test]
    async fn closed_database_capture_reads_committed_wal_without_schema_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.db");
        let target = dir.path().join("snapshot.db");
        let connection = rusqlite::Connection::open(&source).unwrap();
        connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE evidence(value TEXT); INSERT INTO evidence VALUES ('committed'); PRAGMA user_version=9;").unwrap();
        capture_closed_database(&source, &target, u64::MAX).await.unwrap();
        let restored = rusqlite::Connection::open(&target).unwrap();
        let value: String = restored.query_row("SELECT value FROM evidence", [], |row| row.get(0)).unwrap();
        let version: i32 = restored.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(value, "committed");
        assert_eq!(version, 9);
        let source_version: i32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(source_version, 9);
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
