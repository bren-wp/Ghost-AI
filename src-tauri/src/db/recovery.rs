// Ghost AI by Brendigo
//! Device-local recovery catalog foundation. Not a cloud sync artifact.
//!
//! The authority must be provisioned explicitly. Authority operations hold
//! an OS file lock per private catalog, including snapshot capture. This
//! coordinates recovery participants, not arbitrary database writers.
//! Automatic startup remains disabled until application-wide quiescence,
//! crash reconciliation and portable key recovery are verified.

pub mod stream;
pub mod streaming_catalog;
pub mod activation;

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use zeroize::{Zeroize, Zeroizing};

const MAGIC: &[u8; 8] = b"GAIRECV1";
const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const METADATA_BYTES: usize = 8 + 32 + 8 + 8;
/// Explicit interim memory budget, not the final streaming backup format.
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_ARTIFACT_BYTES: usize =
    MAGIC.len() + NONCE_BYTES + TAG_BYTES + METADATA_BYTES + MAX_IMAGE_BYTES;
const SERVICE: &str = "app.ghost_ai.desktop.recovery.v1";
const LEGACY_ACCOUNT: &str = "device-recovery-authority";
const LOCK_NAME: &str = ".recovery.lock";

/// The persistent filename is never removed or truncated. The OS releases
/// the exclusive lock when the owning handle closes, including process exit.
/// A catalog must reside in a trusted, app-private local directory; this
/// cooperative lock does not defend against an actor replacing that directory.
struct RecoveryLock {
    root: PathBuf,
    _file: File,
}

impl RecoveryLock {
    fn acquire(root: &Path) -> Result<Self> {
        Self::acquire_named(root, LOCK_NAME)
    }

    fn acquire_named(root: &Path, name: &'static str) -> Result<Self> {
        check_directory(root)?;
        let root = fs::canonicalize(root)?;
        let path = root.join(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&path)?;
                ensure!(meta.is_file() && !meta.file_type().is_symlink(), "Invalid recovery lock path");
                OpenOptions::new().read(true).write(true).open(&path)?
            }
            Err(e) => return Err(e).context("Open recovery lock"),
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => bail!("Another recovery operation is active"),
            Err(std::fs::TryLockError::Error(e)) => return Err(e).context("Lock recovery catalog"),
        }
        let named = fs::symlink_metadata(&path)?;
        ensure!(named.is_file() && !named.file_type().is_symlink(), "Invalid locked recovery path");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let opened = file.metadata()?;
            ensure!(opened.dev() == named.dev() && opened.ino() == named.ino()
                && opened.nlink() == 1, "Recovery lock identity changed");
        }
        Ok(Self { root, _file: file })
    }

    fn entry(&self) -> Result<keyring::Entry> {
        // A separate authority per canonical catalog location prevents two
        // disjoint locks from protecting the same mutable keychain entry.
        // Moving a catalog requires explicit key recovery, never new minting.
        let digest = blake3::hash(self.root.as_os_str().as_encoded_bytes());
        Ok(keyring::Entry::new(SERVICE, &format!("catalog-{}", digest.to_hex()))?)
    }
}

/// Lifetime lease for all desktop application writers (SQLx, sync side
/// connection and background tasks). Acquired before desktop initialization,
/// retained by Tauri managed state until shutdown. Offline recovery must
/// acquire this exact lease before inspecting or switching active DBs.
/// This coordinates updated desktop instances, not older binaries or
/// arbitrary external SQLite clients.
pub struct ApplicationWriterLease {
    lock: RecoveryLock,
}

impl ApplicationWriterLease {
    pub fn acquire(app_data_dir: &Path) -> Result<Self> {
        Ok(Self {
            lock: RecoveryLock::acquire_named(app_data_dir, ".application-writers.lock")?,
        })
    }

    pub fn data_root(&self) -> &Path {
        &self.lock.root
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryAnchor {
    pub sequence: u64,
    pub digest: [u8; 32],
}

/// A sealed generation carries two distinct database images. Its predecessor,
/// sequence and image lengths are authenticated by AEAD, as are both images.
/// The external anchor additionally binds the exact ciphertext.
pub struct PreparedGeneration {
    anchor: RecoveryAnchor,
    sealed: Vec<u8>,
}

impl PreparedGeneration {
    pub fn anchor(&self) -> RecoveryAnchor {
        self.anchor
    }
}

pub struct VerifiedGeneration {
    parent: Option<RecoveryAnchor>,
    plaintext: Zeroizing<Vec<u8>>,
    split: usize,
}

impl VerifiedGeneration {
    pub fn parent(&self) -> Option<RecoveryAnchor> {
        self.parent
    }

    pub fn canonical(&self) -> &[u8] {
        &self.plaintext[METADATA_BYTES..self.split]
    }

    pub fn device_local(&self) -> &[u8] {
        &self.plaintext[self.split..]
    }
}

fn validate_images(canonical: &[u8], local: &[u8]) -> Result<()> {
    for image in [canonical, local] {
        ensure!(
            image.len() >= 100 && image.starts_with(b"SQLite format 3\0"),
            "Recovery input is not a SQLite image"
        );
    }
    ensure!(
        canonical.len().checked_add(local.len()).is_some_and(|n| n <= MAX_IMAGE_BYTES),
        "Recovery generation exceeds the interim size budget"
    );
    Ok(())
}

pub fn seal_generation(
    key: &[u8; 32],
    previous: Option<RecoveryAnchor>,
    canonical: &[u8],
    local: &[u8],
) -> Result<PreparedGeneration> {
    validate_images(canonical, local)?;
    let sequence = match previous {
        Some(p) => {
            ensure!(p.sequence > 0, "Invalid predecessor sequence");
            p.sequence.checked_add(1).context("Recovery sequence exhausted")?
        }
        None => 1,
    };
    let mut plain = Zeroizing::new(Vec::with_capacity(
        METADATA_BYTES + canonical.len() + local.len(),
    ));
    plain.extend_from_slice(&sequence.to_le_bytes());
    plain.extend_from_slice(&previous.map_or([0; 32], |p| p.digest));
    plain.extend_from_slice(&(canonical.len() as u64).to_le_bytes());
    plain.extend_from_slice(&(local.len() as u64).to_le_bytes());
    plain.extend_from_slice(canonical);
    plain.extend_from_slice(local);
    let mut nonce = [0u8; NONCE_BYTES];
    OsRng.try_fill_bytes(&mut nonce).map_err(|_| anyhow!("Recovery randomness unavailable"))?;
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("Invalid recovery key"))?;
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: plain.as_slice(), aad: MAGIC })
        .map_err(|_| anyhow!("Recovery encryption failed"))?;
    let mut sealed = Vec::with_capacity(MAGIC.len() + nonce.len() + ciphertext.len());
    sealed.extend_from_slice(MAGIC);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    let anchor = RecoveryAnchor { sequence, digest: *blake3::hash(&sealed).as_bytes() };
    Ok(PreparedGeneration { anchor, sealed })
}

pub fn open_generation(
    key: &[u8; 32],
    expected: RecoveryAnchor,
    sealed: &[u8],
) -> Result<VerifiedGeneration> {
    ensure!(expected.sequence > 0, "Invalid recovery anchor");
    ensure!(
        sealed.len() >= MAGIC.len() + NONCE_BYTES + TAG_BYTES + METADATA_BYTES
            && sealed.len() <= MAX_ARTIFACT_BYTES
            && sealed.starts_with(MAGIC),
        "Invalid recovery artifact envelope"
    );
    ensure!(
        blake3::hash(sealed).as_bytes() == &expected.digest,
        "Recovery generation differs from trusted anchor"
    );
    let offset = MAGIC.len() + NONCE_BYTES;
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("Invalid recovery key"))?;
    let plaintext = Zeroizing::new(
        cipher.decrypt(
            Nonce::from_slice(&sealed[MAGIC.len()..offset]),
            Payload { msg: &sealed[offset..], aad: MAGIC },
        ).map_err(|_| anyhow!("Recovery authentication failed"))?,
    );
    ensure!(plaintext.len() >= METADATA_BYTES, "Invalid recovery metadata");
    let sequence = u64::from_le_bytes(plaintext[..8].try_into()?);
    ensure!(sequence == expected.sequence, "Recovery sequence mismatch");
    let previous_digest: [u8; 32] = plaintext[8..40].try_into()?;
    let parent = if sequence == 1 {
        ensure!(previous_digest == [0; 32], "Invalid genesis predecessor");
        None
    } else {
        Some(RecoveryAnchor { sequence: sequence - 1, digest: previous_digest })
    };
    let canonical_len = usize::try_from(u64::from_le_bytes(plaintext[40..48].try_into()?))?;
    let local_len = usize::try_from(u64::from_le_bytes(plaintext[48..56].try_into()?))?;
    let split = METADATA_BYTES.checked_add(canonical_len).context("Invalid canonical size")?;
    ensure!(
        split.checked_add(local_len) == Some(plaintext.len()),
        "Recovery image lengths do not match payload"
    );
    validate_images(&plaintext[METADATA_BYTES..split], &plaintext[split..])?;
    Ok(VerifiedGeneration { parent, plaintext, split })
}

fn check_directory(root: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(root)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "Recovery root must be a pre-existing private directory"
    );
    Ok(())
}

fn generation_path(root: &Path, anchor: RecoveryAnchor) -> PathBuf {
    root.join(format!("{}.gair", blake3::Hash::from_bytes(anchor.digest).to_hex()))
}

fn read_artifact(root: &Path, anchor: RecoveryAnchor) -> Result<Vec<u8>> {
    check_directory(root)?;
    let path = generation_path(root, anchor);
    let metadata = fs::symlink_metadata(&path)?;
    ensure!(metadata.is_file() && !metadata.file_type().is_symlink(), "Invalid recovery file");
    let mut sealed = Vec::new();
    File::open(path)?.take((MAX_ARTIFACT_BYTES + 1) as u64).read_to_end(&mut sealed)?;
    ensure!(sealed.len() <= MAX_ARTIFACT_BYTES, "Recovery artifact exceeds size budget");
    ensure!(blake3::hash(&sealed).as_bytes() == &anchor.digest, "Recovery file digest mismatch");
    Ok(sealed)
}

fn create_private_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

struct TempArtifact(PathBuf);
impl Drop for TempArtifact {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    // Windows directory durability needs separate native acceptance.
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Publish an immutable generation before advancing the separate authority.
/// Hard-link publication never overwrites a previous generation. A failed
/// authority write can leave an orphan, but must never delete that artifact.
pub fn persist_generation(root: &Path, generation: &PreparedGeneration) -> Result<()> {
    check_directory(root)?;
    let target = generation_path(root, generation.anchor);
    let temp_path = root.join(format!(".pending-{}", uuid::Uuid::now_v7()));
    let mut file = create_private_file(&temp_path)?;
    let temp = TempArtifact(temp_path);
    file.write_all(&generation.sealed)?;
    file.sync_all()?;
    drop(file);
    match fs::hard_link(&temp.0, &target) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).context("Publish immutable recovery generation"),
    }
    ensure!(
        read_artifact(root, generation.anchor)? == generation.sealed,
        "Persisted recovery generation does not match prepared bytes"
    );
    sync_directory(root)?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthorityRecord {
    version: u8,
    key: [u8; 32],
    anchor: Option<RecoveryAnchor>,
    #[serde(default)]
    pending_restore: Option<[u8; 32]>,
    #[serde(default)]
    streaming_anchor: Option<RecoveryAnchor>,
    #[serde(default)]
    activation: Option<[u8; 32]>,
    #[serde(default)]
    last_activation_receipt: Option<[u8; 32]>,
}

impl Drop for AuthorityRecord {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

fn load_authority(entry: &keyring::Entry) -> Result<Option<AuthorityRecord>> {
    let encoded = match entry.get_password() {
        Ok(value) => Zeroizing::new(value),
        Err(keyring::Error::NoEntry) => return Ok(None),
        Err(_) => bail!("Device recovery authority is unavailable"),
    };
    let record: AuthorityRecord = serde_json::from_str(encoded.as_str())
        .map_err(|_| anyhow!("Invalid device recovery authority"))?;
    ensure!(
        record.version == 1 && record.anchor.is_none_or(|a| a.sequence > 0)
            && record.streaming_anchor.is_none_or(|a| a.sequence > 0)
            && (record.activation.is_none() || record.pending_restore.is_some()),
        "Unsupported recovery authority state"
    );
    Ok(Some(record))
}

fn save_authority(entry: &keyring::Entry, record: &AuthorityRecord) -> Result<()> {
    let encoded = Zeroizing::new(serde_json::to_string(record)?);
    entry.set_password(encoded.as_str()).map_err(|_| anyhow!("Cannot persist recovery authority"))?;
    let actual = load_authority(entry)?.context("Recovery authority missing after write")?;
    ensure!(
        actual.key == record.key && actual.anchor == record.anchor
            && actual.pending_restore == record.pending_restore
            && actual.streaming_anchor == record.streaming_anchor
            && actual.activation == record.activation
            && actual.last_activation_receipt == record.last_activation_receipt,
        "Recovery authority read-back mismatch"
    );
    Ok(())
}

/// Explicit provisioning only. An absent authority is never silently
/// regenerated over an existing catalog, even if its files are corrupt.
pub fn provision_device_authority(root: &Path) -> Result<()> {
    let lock = RecoveryLock::acquire(root)?;
    let entry = lock.entry()?;
    ensure!(load_authority(&entry)?.is_none(), "Recovery authority already exists");
    // Preserve the unreleased v1 global authority if a developer used it.
    // It must be migrated explicitly rather than overwritten or ignored.
    let legacy = keyring::Entry::new(SERVICE, LEGACY_ACCOUNT)?;
    ensure!(load_authority(&legacy)?.is_none(), "Legacy recovery authority requires migration");
    for item in fs::read_dir(&lock.root)? {
        ensure!(item?.file_name() == LOCK_NAME, "Existing catalog requires original authority");
    }
    let mut record = AuthorityRecord { version: 1, key: [0; 32], anchor: None, pending_restore: None, streaming_anchor: None, activation: None, last_activation_receipt: None };
    OsRng.try_fill_bytes(&mut record.key).map_err(|_| anyhow!("Recovery randomness unavailable"))?;
    save_authority(&entry, &record)
}

/// Input images must already be consistent standalone snapshots, never raw
/// copies of an active WAL database. Caller owns quiescing both databases.
/// This is a local-only operation and must not use the cloud sync directory.
fn append_device_generation(
    lock: &RecoveryLock,
    canonical: &[u8],
    local: &[u8],
) -> Result<RecoveryAnchor> {
    let root = &lock.root;
    let entry = lock.entry()?;
    let mut record = load_authority(&entry)?.context("Device recovery authority not provisioned")?;
    ensure!(record.pending_restore.is_none(), "Unresolved restore journal blocks new backup generations");
    if let Some(previous) = record.anchor {
        open_generation(&record.key, previous, &read_artifact(root, previous)?)?;
    }
    let prepared = seal_generation(&record.key, record.anchor, canonical, local)?;
    persist_generation(root, &prepared)?;
    open_generation(&record.key, prepared.anchor, &read_artifact(root, prepared.anchor)?)?;
    record.anchor = Some(prepared.anchor);
    save_authority(&entry, &record)?;
    Ok(prepared.anchor)
}

pub fn open_latest_device_generation(root: &Path) -> Result<VerifiedGeneration> {
    let lock = RecoveryLock::acquire(root)?;
    let record = load_authority(&lock.entry()?)?.context("Device recovery authority unavailable")?;
    let anchor = record.anchor.context("No committed recovery generation")?;
    open_generation(&record.key, anchor, &read_artifact(&lock.root, anchor)?)
}

/// Verify the complete predecessor chain up to the supplied bound. Never
/// silently accept a truncated chain or select a generation by filename.
pub fn verify_chain(
    root: &Path,
    key: &[u8; 32],
    head: RecoveryAnchor,
    max_generations: usize,
) -> Result<usize> {
    let mut next = Some(head);
    let mut count = 0;
    while let Some(anchor) = next {
        ensure!(count < max_generations, "Recovery history verification budget exceeded");
        let verified = open_generation(key, anchor, &read_artifact(root, anchor)?)?;
        next = verified.parent();
        count += 1;
    }
    Ok(count)
}

/// A verified restore candidate is deliberately separate from the active
/// database pair. It does not grant permission to replace either live file.
pub struct StagedRestore {
    directory: PathBuf,
}

impl StagedRestore {
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    pub fn canonical_path(&self) -> PathBuf {
        self.directory.join("data.db")
    }
    pub fn device_local_path(&self) -> PathBuf {
        self.directory.join("data.local.db")
    }
}

struct RestoreStage {
    directory: PathBuf,
    keep: bool,
}

impl Drop for RestoreStage {
    fn drop(&mut self) {
        if !self.keep {
            for name in ["data.db", "data.local.db", "data.db-journal", "data.local.db-journal",
                "data.db-wal", "data.local.db-wal", "data.db-shm", "data.local.db-shm"] {
                let _ = fs::remove_file(self.directory.join(name));
            }
            let _ = fs::remove_dir(&self.directory);
        }
    }
}

fn new_private_stage(parent: &Path, prefix: &str) -> Result<RestoreStage> {
    check_directory(parent)?;
    let directory = fs::canonicalize(parent)?.join(format!("{prefix}-{}", uuid::Uuid::now_v7()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&directory)?;
    Ok(RestoreStage { directory, keep: false })
}

struct CapturedImages {
    canonical: Zeroizing<Vec<u8>>,
    local: Zeroizing<Vec<u8>>,
}

async fn capture_image(pool: &sqlx::SqlitePool, path: &Path, remaining: usize) -> Result<Zeroizing<Vec<u8>>> {
    // Pre-create an empty, private file in the exclusive staging directory.
    // VACUUM INTO includes committed WAL data without copying the live DB.
    drop(create_private_file(path)?);
    let name = path.to_str().context("Non-UTF8 recovery staging path")?;
    sqlx::query("VACUUM INTO ?").bind(name).execute(pool).await?;
    ensure!(fs::metadata(path)?.len() <= remaining as u64, "Recovery image exceeds size budget");
    check_sqlite_image(path).await?;
    let mut bytes = Zeroizing::new(Vec::new());
    File::open(path)?.take((remaining + 1) as u64).read_to_end(&mut *bytes)?;
    ensure!(bytes.len() <= remaining, "Recovery image exceeds size budget");
    Ok(bytes)
}

async fn capture_pair(
    canonical_pool: &sqlx::SqlitePool,
    local_pool: &sqlx::SqlitePool,
    staging_parent: &Path,
) -> Result<CapturedImages> {
    let guard = new_private_stage(staging_parent, "capture")?;
    let canonical = capture_image(canonical_pool, &guard.directory.join("data.db"), MAX_IMAGE_BYTES).await?;
    let local = capture_image(
        local_pool, &guard.directory.join("data.local.db"), MAX_IMAGE_BYTES - canonical.len(),
    ).await?;
    validate_images(&canonical, &local)?;
    Ok(CapturedImages { canonical, local })
}

/// Candidate production integration point: snapshot the actual desktop
/// database pools, verify both copies, then commit a local encrypted
/// generation. Caller MUST quiesce mutations to both databases. The
/// interprocess lock is held internally across capture and publication.
/// No automatic scheduler or startup caller is enabled yet.
pub async fn capture_device_backup(
    database: &super::Database,
    root: &Path,
    staging_parent: &Path,
) -> Result<RecoveryAnchor> {
    check_directory(root)?;
    check_directory(staging_parent)?;
    ensure!(
        fs::canonicalize(root)? != fs::canonicalize(staging_parent)?,
        "Recovery staging must be separate from the catalog"
    );
    let lock = RecoveryLock::acquire(root)?;
    let images = capture_pair(database.pool(), database.local_pool(), staging_parent).await?;
    // Move the owning file handle into the worker: dropping the awaiting
    // future cannot release its lock while publication is still running.
    tokio::task::spawn_blocking(move || {
        append_device_generation(&lock, &images.canonical, &images.local)
    }).await?
}

async fn check_sqlite_image(path: &Path) -> Result<()> {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false);
    let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await?;
    let result = sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
        .fetch_all(&pool)
        .await;
    pool.close().await;
    let rows = result?;
    ensure!(
        rows.len() == 1 && rows[0] == "ok",
        "Staged SQLite recovery image failed integrity_check"
    );
    Ok(())
}

/// Restore staging must live in an application-private directory outside
/// cloud sync. No active database paths are accepted. Both authenticated
/// images are persisted and independently checked before returning.
/// A killed process may leave plaintext staging behind: startup
/// reconciliation and OS ACL acceptance are required before production use.
pub async fn stage_verified_restore(
    verified: &VerifiedGeneration,
    staging_parent: &Path,
) -> Result<StagedRestore> {
    let mut guard = new_private_stage(staging_parent, "restore")?;
    for (name, image) in [
        ("data.db", verified.canonical()),
        ("data.local.db", verified.device_local()),
    ] {
        let path = guard.directory.join(name);
        let mut file = create_private_file(&path)?;
        file.write_all(image)?;
        file.sync_all()?;
        drop(file);
        // Verify bytes that were actually persisted, before SQLite parses
        // them. Avoid reading arbitrarily large or extended staging files.
        let mut file = File::open(&path)?;
        let mut buffer = [0u8; 64 * 1024];
        for expected in image.chunks(buffer.len()) {
            file.read_exact(&mut buffer[..expected.len()])?;
            ensure!(&buffer[..expected.len()] == expected, "Restore read-back mismatch");
        }
        ensure!(file.read(&mut buffer[..1])? == 0, "Restore file has trailing bytes");
        drop(file);
        check_sqlite_image(&path).await?;
    }
    sync_directory(&guard.directory)?;
    sync_directory(staging_parent)?;
    guard.keep = true;
    Ok(StagedRestore { directory: guard.directory.clone() })
}

// The journal is independently authenticated and anchored in the OS
// authority. It is an intent record only: no code below changes active DBs.
const MAX_JOURNAL_BYTES: usize = 4096;
const JOURNAL_MAC_CONTEXT: &str = "Ghost AI recovery restore intent authentication v1";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreIntent {
    version: u8,
    pub source: RecoveryAnchor,
    pub rollback: RecoveryAnchor,
    stage_name: String,
    stage_parent_digest: [u8; 32],
    canonical_digest: [u8; 32],
    local_digest: [u8; 32],
}

fn journal_path(root: &Path, digest: [u8; 32]) -> PathBuf {
    root.join(format!("restore-{}.journal", blake3::Hash::from_bytes(digest).to_hex()))
}

fn validate_intent(intent: &RestoreIntent) -> Result<()> {
    ensure!(intent.version == 1, "Unsupported restore intent version");
    ensure!(
        intent.source.sequence > 0 && intent.source.sequence < intent.rollback.sequence,
        "Restore requires a newer independent rollback generation"
    );
    let id = intent.stage_name.strip_prefix("restore-").context("Invalid restore stage name")?;
    let parsed = uuid::Uuid::parse_str(id)?;
    ensure!(parsed.to_string() == id, "Noncanonical restore stage name");
    Ok(())
}

fn seal_intent(key: &[u8; 32], intent: &RestoreIntent) -> Result<Vec<u8>> {
    validate_intent(intent)?;
    let data = serde_json::to_vec(intent)?;
    let mac_key = Zeroizing::new(blake3::derive_key(JOURNAL_MAC_CONTEXT, key));
    let mac = blake3::keyed_hash(&mac_key, &data);
    let mut bytes = mac.as_bytes().to_vec();
    bytes.extend_from_slice(&data);
    ensure!(bytes.len() <= MAX_JOURNAL_BYTES, "Restore journal too large");
    Ok(bytes)
}

fn open_intent(key: &[u8; 32], expected: [u8; 32], bytes: &[u8]) -> Result<RestoreIntent> {
    ensure!(bytes.len() > 32 && bytes.len() <= MAX_JOURNAL_BYTES, "Invalid restore journal size");
    ensure!(blake3::hash(bytes).as_bytes() == &expected, "Restore journal anchor mismatch");
    let mac_key = Zeroizing::new(blake3::derive_key(JOURNAL_MAC_CONTEXT, key));
    let mac = blake3::keyed_hash(&mac_key, &bytes[32..]);
    let stored = blake3::Hash::from_bytes(bytes[..32].try_into()?);
    ensure!(mac == stored, "Restore journal authentication failed");
    let intent = serde_json::from_slice(&bytes[32..])?;
    validate_intent(&intent)?;
    Ok(intent)
}

fn read_journal(root: &Path, digest: [u8; 32]) -> Result<Vec<u8>> {
    let path = journal_path(root, digest);
    let meta = fs::symlink_metadata(&path)?;
    ensure!(meta.is_file() && !meta.file_type().is_symlink(), "Invalid journal path");
    let mut bytes = Vec::new();
    File::open(path)?.take((MAX_JOURNAL_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_JOURNAL_BYTES, "Restore journal exceeds size bound");
    Ok(bytes)
}

fn persist_intent(root: &Path, key: &[u8; 32], intent: &RestoreIntent) -> Result<[u8; 32]> {
    let bytes = seal_intent(key, intent)?;
    let digest = *blake3::hash(&bytes).as_bytes();
    let temp_path = root.join(format!(".journal-pending-{}", uuid::Uuid::now_v7()));
    let mut file = create_private_file(&temp_path)?;
    let temp = TempArtifact(temp_path);
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    match fs::hard_link(&temp.0, journal_path(root, digest)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).context("Publish restore journal"),
    }
    let stored = read_journal(root, digest)?;
    ensure!(open_intent(key, digest, &stored)? == *intent, "Restore journal read-back mismatch");
    sync_directory(root)?;
    Ok(digest)
}

fn stage_binding(staged: &StagedRestore) -> Result<(String, [u8; 32])> {
    check_directory(&staged.directory)?;
    let path = fs::canonicalize(&staged.directory)?;
    let name = path.file_name().and_then(|v| v.to_str()).context("Invalid stage name")?;
    let parent = path.parent().context("Restore stage has no parent")?;
    Ok((name.to_owned(), *blake3::hash(parent.as_os_str().as_encoded_bytes()).as_bytes()))
}

fn verify_stage_file(path: &Path, expected: &[u8]) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_file() && !meta.file_type().is_symlink(), "Invalid staged database file");
    ensure!(meta.len() == expected.len() as u64, "Staged database size mismatch");
    let mut input = File::open(path)?;
    let mut buffer = [0u8; 64 * 1024];
    for chunk in expected.chunks(buffer.len()) {
        input.read_exact(&mut buffer[..chunk.len()])?;
        ensure!(&buffer[..chunk.len()] == chunk, "Staged database differs from authenticated source");
    }
    ensure!(input.read(&mut buffer[..1])? == 0, "Staged database has trailing bytes");
    Ok(())
}

/// Verify ancestry from the independent latest rollback anchor. An unrelated
/// but correctly encrypted orphan is not eligible as a restore source.
fn source_from_history(
    root: &Path,
    key: &[u8; 32],
    head: RecoveryAnchor,
    source: RecoveryAnchor,
    budget: usize,
) -> Result<VerifiedGeneration> {
    ensure!(source.sequence < head.sequence, "Restore source must precede rollback generation");
    let mut next = Some(head);
    for _ in 0..budget {
        let anchor = next.context("Restore source is not in recovery history")?;
        let verified = open_generation(key, anchor, &read_artifact(root, anchor)?)?;
        if anchor == source {
            return Ok(verified);
        }
        next = verified.parent();
    }
    bail!("Restore ancestry verification budget exceeded")
}

/// Open only a historical source reachable from the independent keychain
/// anchor; a digest-addressed orphan is never a user-selectable backup.
pub fn open_device_restore_source(
    root: &Path,
    source: RecoveryAnchor,
    history_budget: usize,
) -> Result<VerifiedGeneration> {
    let lock = RecoveryLock::acquire(root)?;
    let record = load_authority(&lock.entry()?)?.context("Device recovery authority unavailable")?;
    let head = record.anchor.context("No committed recovery generation")?;
    if head == source {
        return open_generation(&record.key, head, &read_artifact(&lock.root, head)?);
    }
    source_from_history(&lock.root, &record.key, head, source, history_budget)
}

/// Prepare and anchor an immutable restore intent. The caller must first
/// capture the current active databases as a distinct, newer rollback
/// generation while application writers are quiesced. This function checks
/// ancestry and the stage bytes; it does not attest that quiescence occurred.
/// No active database paths are accepted, and no active files are replaced.
pub fn prepare_restore_intent(
    root: &Path,
    source: RecoveryAnchor,
    staged: &StagedRestore,
    history_budget: usize,
) -> Result<RestoreIntent> {
    let lock = RecoveryLock::acquire(root)?;
    let entry = lock.entry()?;
    let mut record = load_authority(&entry)?.context("Device recovery authority unavailable")?;
    ensure!(record.pending_restore.is_none(), "An unresolved restore intent already exists");
    let rollback = record.anchor.context("No independent rollback generation")?;
    let verified = source_from_history(&lock.root, &record.key, rollback, source, history_budget)?;
    let (stage_name, stage_parent_digest) = stage_binding(staged)?;
    verify_stage_file(&staged.canonical_path(), verified.canonical())?;
    verify_stage_file(&staged.device_local_path(), verified.device_local())?;
    let intent = RestoreIntent {
        version: 1,
        source,
        rollback,
        stage_name,
        stage_parent_digest,
        canonical_digest: *blake3::hash(verified.canonical()).as_bytes(),
        local_digest: *blake3::hash(verified.device_local()).as_bytes(),
    };
    let digest = persist_intent(&lock.root, &record.key, &intent)?;
    record.pending_restore = Some(digest);
    save_authority(&entry, &record)?;
    Ok(intent)
}

/// Read-only startup/reconciliation building block. A missing, tampered or
/// replayed journal fails closed; no automatic cleanup or commit is allowed.
pub fn inspect_pending_restore(root: &Path) -> Result<Option<RestoreIntent>> {
    let lock = RecoveryLock::acquire(root)?;
    let record = load_authority(&lock.entry()?)?.context("Device recovery authority unavailable")?;
    let Some(digest) = record.pending_restore else { return Ok(None); };
    let intent = open_intent(&record.key, digest, &read_journal(&lock.root, digest)?)?;
    ensure!(record.anchor == Some(intent.rollback), "Restore rollback anchor changed");
    Ok(Some(intent))
}

fn revalidate_restore_stage(
    root: &Path,
    key: &[u8; 32],
    intent: &RestoreIntent,
    staging_parent: &Path,
    history_budget: usize,
) -> Result<StagedRestore> {
    validate_intent(intent)?;
    check_directory(staging_parent)?;
    let parent = fs::canonicalize(staging_parent)?;
    ensure!(
        blake3::hash(parent.as_os_str().as_encoded_bytes()).as_bytes()
            == &intent.stage_parent_digest,
        "Restore staging parent differs from anchored location"
    );
    let staged = StagedRestore { directory: parent.join(&intent.stage_name) };
    let (name, parent_digest) = stage_binding(&staged)?;
    ensure!(name == intent.stage_name && parent_digest == intent.stage_parent_digest,
        "Restore stage identity differs from journal");
    // source_from_history authenticates the rollback image first, then
    // verifies each predecessor up to the exact selected source.
    let verified = source_from_history(root, key, intent.rollback, intent.source, history_budget)?;
    ensure!(blake3::hash(verified.canonical()).as_bytes() == &intent.canonical_digest
        && blake3::hash(verified.device_local()).as_bytes() == &intent.local_digest,
        "Restore journal image digests differ from authenticated generation");
    verify_stage_file(&staged.canonical_path(), verified.canonical())?;
    verify_stage_file(&staged.device_local_path(), verified.device_local())?;
    for name in ["data.db-wal", "data.db-shm", "data.db-journal",
        "data.local.db-wal", "data.local.db-shm", "data.local.db-journal"] {
        match fs::symlink_metadata(staged.directory.join(name)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("Inspect restore sidecar"),
            Ok(_) => bail!("Unexpected restore database sidecar: {name}"),
        }
    }
    Ok(staged)
}

/// Read-only restart preflight. A valid result is NOT permission to switch
/// active files: the future activation transaction must hold the same
/// recovery lock across revalidation, application-wide quiescence and commit.
/// In particular, do not call this and later assume the returned paths
/// cannot change. No journal or generation is deleted on failure.
pub fn verify_pending_restore_stage(
    root: &Path,
    staging_parent: &Path,
    history_budget: usize,
) -> Result<Option<StagedRestore>> {
    let lock = RecoveryLock::acquire(root)?;
    let record = load_authority(&lock.entry()?)?.context("Device recovery authority unavailable")?;
    let Some(digest) = record.pending_restore else { return Ok(None); };
    let intent = open_intent(&record.key, digest, &read_journal(&lock.root, digest)?)?;
    ensure!(record.anchor == Some(intent.rollback), "Restore rollback anchor changed");
    Ok(Some(revalidate_restore_stage(&lock.root, &record.key, &intent, staging_parent, history_budget)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(marker: &str) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TABLE evidence (value TEXT NOT NULL)").unwrap();
        connection.execute("INSERT INTO evidence VALUES (?1)", [marker]).unwrap();
        drop(connection);
        fs::read(path).unwrap()
    }

    #[test]
    fn application_writer_lease_blocks_second_instance_but_not_catalog_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lease = ApplicationWriterLease::acquire(dir.path()).unwrap();
        assert_eq!(lease.data_root(), fs::canonicalize(dir.path()).unwrap());
        assert!(ApplicationWriterLease::acquire(dir.path()).is_err());
        let catalog_lock = RecoveryLock::acquire(dir.path()).unwrap();
        drop(catalog_lock);
        drop(lease);
        assert!(ApplicationWriterLease::acquire(dir.path()).is_ok());
        assert!(dir.path().join(".application-writers.lock").is_file());
    }

    #[test]
    fn recovery_lock_excludes_other_handles_and_releases_without_unlink() {
        let dir = tempfile::tempdir().unwrap();
        let lock = RecoveryLock::acquire(dir.path()).unwrap();
        assert!(RecoveryLock::acquire(dir.path()).is_err());
        let path = dir.path().join(LOCK_NAME);
        assert!(path.is_file());
        drop(lock);
        let second = RecoveryLock::acquire(dir.path()).unwrap();
        assert!(path.is_file());
        drop(second);
        assert!(path.is_file());
    }

    // Invoked in a separate libtest process by the parent test below.
    #[test]
    fn recovery_lock_child() {
        let Some(root) = std::env::var_os("GHOST_AI_TEST_RECOVERY_LOCK_ROOT") else {
            return;
        };
        let acquired = RecoveryLock::acquire(Path::new(&root));
        assert_eq!(acquired.is_ok(), std::env::var_os("GHOST_AI_TEST_LOCK_EXPECT_FREE").is_some());
    }

    #[test]
    fn recovery_lock_blocks_a_separate_process_and_allows_retry() {
        let dir = tempfile::tempdir().unwrap();
        let lock = RecoveryLock::acquire(dir.path()).unwrap();
        let run = |free: bool| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "db::recovery::tests::recovery_lock_child", "--nocapture"])
                .env("GHOST_AI_TEST_RECOVERY_LOCK_ROOT", dir.path())
                .env_remove("GHOST_AI_TEST_LOCK_EXPECT_FREE");
            if free {
                command.env("GHOST_AI_TEST_LOCK_EXPECT_FREE", "1");
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "child lock test failed: {}", String::from_utf8_lossy(&output.stdout));
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"), "child test was not executed");
        };
        run(false);
        drop(lock);
        run(true);
    }

    #[cfg(unix)]
    #[test]
    fn recovery_lock_refuses_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing");
        fs::write(&existing, b"preserve").unwrap();
        std::os::unix::fs::symlink(&existing, dir.path().join(LOCK_NAME)).unwrap();
        assert!(RecoveryLock::acquire(dir.path()).is_err());
        assert_eq!(fs::read(existing).unwrap(), b"preserve");
    }

    #[test]
    fn encrypted_generation_keeps_database_roles_and_rejects_tampering() {
        let canonical = image("canonical evidence");
        let local = image("device-local evidence");
        let key = [42; 32];
        let first = seal_generation(&key, None, &canonical, &local).unwrap();
        let opened = open_generation(&key, first.anchor(), &first.sealed).unwrap();
        assert_eq!(opened.canonical(), canonical.as_slice());
        assert_eq!(opened.device_local(), local.as_slice());
        assert_eq!(opened.parent(), None);
        assert!(open_generation(&[43; 32], first.anchor(), &first.sealed).is_err());
        let mut tampered = first.sealed.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert!(open_generation(&key, first.anchor(), &tampered).is_err());
        // Recomputing a public digest cannot forge AEAD authentication.
        let forged = RecoveryAnchor { sequence: 1, digest: *blake3::hash(&tampered).as_bytes() };
        assert!(open_generation(&key, forged, &tampered).is_err());
        assert!(open_generation(&key, first.anchor(), &first.sealed[..first.sealed.len() - 1]).is_err());
    }

    #[test]
    fn catalog_rejects_rollback_missing_predecessor_and_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let key = [11; 32];
        let canonical = image("canonical");
        let local = image("local");
        let first = seal_generation(&key, None, &canonical, &local).unwrap();
        persist_generation(dir.path(), &first).unwrap();
        let second = seal_generation(&key, Some(first.anchor()), &canonical, &local).unwrap();
        persist_generation(dir.path(), &second).unwrap();
        persist_generation(dir.path(), &second).unwrap(); // idempotent retry
        assert_eq!(verify_chain(dir.path(), &key, second.anchor(), 2).unwrap(), 2);
        assert!(verify_chain(dir.path(), &key, second.anchor(), 1).is_err());
        assert!(open_generation(&key, second.anchor(), &first.sealed).is_err());
        let first_path = generation_path(dir.path(), first.anchor());
        fs::remove_file(&first_path).unwrap();
        assert!(verify_chain(dir.path(), &key, second.anchor(), 2).is_err());
        fs::write(&first_path, b"unexpected existing bytes").unwrap();
        assert!(persist_generation(dir.path(), &first).is_err());
        assert_eq!(fs::read(first_path).unwrap(), b"unexpected existing bytes");
        assert_eq!(read_artifact(dir.path(), second.anchor()).unwrap(), second.sealed);
    }

    #[tokio::test]
    async fn capture_pair_includes_committed_wal_and_keeps_device_local_separate() {
        use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        fs::create_dir(&staging).unwrap();
        let canonical_path = dir.path().join("live.db");
        let local_path = dir.path().join("local.db");
        let open = |path: &Path| {
            SqlitePoolOptions::new().max_connections(1).connect_with(
                SqliteConnectOptions::new().filename(path).create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
            )
        };
        let canonical = open(&canonical_path).await.unwrap();
        let local = open(&local_path).await.unwrap();
        for (pool, marker) in [(&canonical, "canonical"), (&local, "private local")] {
            sqlx::query("PRAGMA wal_autocheckpoint = 0").execute(pool).await.unwrap();
            sqlx::query("CREATE TABLE evidence (value TEXT NOT NULL)").execute(pool).await.unwrap();
            sqlx::query("INSERT INTO evidence VALUES (?)").bind(marker).execute(pool).await.unwrap();
        }
        let images = capture_pair(&canonical, &local, &staging).await.unwrap();
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
        let prepared = seal_generation(&[9; 32], None, &images.canonical, &images.local).unwrap();
        let verified = open_generation(&[9; 32], prepared.anchor(), &prepared.sealed).unwrap();
        let restored = stage_verified_restore(&verified, &staging).await.unwrap();
        for (path, expected) in [(restored.canonical_path(), "canonical"),
            (restored.device_local_path(), "private local")] {
            let conn = rusqlite::Connection::open(path).unwrap();
            let value: String = conn.query_row("SELECT value FROM evidence", [], |row| row.get(0)).unwrap();
            assert_eq!(value, expected);
        }
        canonical.close().await;
        local.close().await;
    }

    #[tokio::test]
    async fn staged_restore_checks_both_databases_and_leaves_active_files_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = image("canonical");
        let local = image("private local");
        let active = dir.path().join("data.db");
        let active_local = dir.path().join("data.local.db");
        fs::write(&active, image("active canonical")).unwrap();
        fs::write(&active_local, image("active local")).unwrap();
        let before = fs::read(&active).unwrap();
        let before_local = fs::read(&active_local).unwrap();

        let prepared = seal_generation(&[7; 32], None, &canonical, &local).unwrap();
        let verified = open_generation(&[7; 32], prepared.anchor(), &prepared.sealed).unwrap();
        let staged = stage_verified_restore(&verified, dir.path()).await.unwrap();
        assert_eq!(fs::read(staged.canonical_path()).unwrap(), canonical);
        assert_eq!(fs::read(staged.device_local_path()).unwrap(), local);
        assert_eq!(fs::read(&active).unwrap(), before);
        assert_eq!(fs::read(&active_local).unwrap(), before_local);
        let conn = rusqlite::Connection::open(staged.device_local_path()).unwrap();
        let value: String = conn.query_row("SELECT value FROM evidence", [], |row| row.get(0)).unwrap();
        assert_eq!(value, "private local");
    }

    #[tokio::test]
    async fn staged_restore_rejects_authenticated_but_corrupt_sqlite_image() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = image("canonical");
        let mut broken = vec![0u8; 100];
        broken[..16].copy_from_slice(b"SQLite format 3\0");
        let prepared = seal_generation(&[7; 32], None, &canonical, &broken).unwrap();
        let verified = open_generation(&[7; 32], prepared.anchor(), &prepared.sealed).unwrap();
        assert!(stage_verified_restore(&verified, dir.path()).await.is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn restore_intent_rejects_replay_tampering_and_unrelated_generation() {
        let dir = tempfile::tempdir().unwrap();
        let key = [19; 32];
        let canonical = image("previous");
        let local = image("local");
        let source = seal_generation(&key, None, &canonical, &local).unwrap();
        persist_generation(dir.path(), &source).unwrap();
        let rollback = seal_generation(&key, Some(source.anchor()), &image("current"), &local).unwrap();
        persist_generation(dir.path(), &rollback).unwrap();
        let verified = source_from_history(dir.path(), &key, rollback.anchor(), source.anchor(), 2).unwrap();
        assert_eq!(verified.canonical(), canonical);
        assert!(source_from_history(dir.path(), &key, rollback.anchor(), source.anchor(), 1).is_err());
        let orphan = seal_generation(&key, None, &image("orphan"), &local).unwrap();
        persist_generation(dir.path(), &orphan).unwrap();
        assert!(source_from_history(dir.path(), &key, rollback.anchor(), orphan.anchor(), 3).is_err());

        let intent = RestoreIntent {
            version: 1, source: source.anchor(), rollback: rollback.anchor(),
            stage_name: format!("restore-{}", uuid::Uuid::now_v7()),
            stage_parent_digest: [1; 32], canonical_digest: [2; 32], local_digest: [3; 32],
        };
        let digest = persist_intent(dir.path(), &key, &intent).unwrap();
        let bytes = read_journal(dir.path(), digest).unwrap();
        assert_eq!(open_intent(&key, digest, &bytes).unwrap(), intent);
        assert!(open_intent(&[20; 32], digest, &bytes).is_err());
        let mut tampered = bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert!(open_intent(&key, digest, &tampered).is_err());
        assert!(open_intent(&key, *blake3::hash(&tampered).as_bytes(), &tampered).is_err());
        let mut other = intent.clone();
        other.stage_name = format!("restore-{}", uuid::Uuid::now_v7());
        let other_bytes = seal_intent(&key, &other).unwrap();
        assert!(open_intent(&key, digest, &other_bytes).is_err());
        fs::remove_file(journal_path(dir.path(), digest)).unwrap();
        assert!(read_journal(dir.path(), digest).is_err());
    }

    #[tokio::test]
    async fn restore_restart_preflight_refuses_missing_rollback_changed_stage_and_sidecars() {
        let catalog = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let key = [29; 32];
        let old = image("previous");
        let local = image("local");
        let source = seal_generation(&key, None, &old, &local).unwrap();
        persist_generation(catalog.path(), &source).unwrap();
        let rollback = seal_generation(&key, Some(source.anchor()), &image("current"), &local).unwrap();
        persist_generation(catalog.path(), &rollback).unwrap();
        let verified = open_generation(&key, source.anchor(), &source.sealed).unwrap();
        let stage = stage_verified_restore(&verified, staging.path()).await.unwrap();
        let (stage_name, stage_parent_digest) = stage_binding(&stage).unwrap();
        let intent = RestoreIntent {
            version: 1, source: source.anchor(), rollback: rollback.anchor(),
            stage_name, stage_parent_digest,
            canonical_digest: *blake3::hash(&old).as_bytes(),
            local_digest: *blake3::hash(&local).as_bytes(),
        };
        let preflight = || revalidate_restore_stage(catalog.path(), &key, &intent, staging.path(), 2);
        assert!(preflight().is_ok());
        let sidecar = stage.directory().join("data.db-wal");
        fs::write(&sidecar, b"unexpected WAL").unwrap();
        assert!(preflight().is_err());
        fs::remove_file(sidecar).unwrap();
        fs::write(stage.canonical_path(), image("modified")).unwrap();
        assert!(preflight().is_err());
        fs::write(stage.canonical_path(), &old).unwrap();
        assert!(preflight().is_ok());
        let rollback_path = generation_path(catalog.path(), rollback.anchor());
        fs::remove_file(rollback_path).unwrap();
        assert!(preflight().is_err());
        assert_eq!(fs::read(stage.canonical_path()).unwrap(), old);
        assert_eq!(fs::read(stage.device_local_path()).unwrap(), local);
    }

    #[test]
    fn staged_file_verification_rejects_substitution_and_trailing_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.db");
        fs::write(&path, b"expected").unwrap();
        verify_stage_file(&path, b"expected").unwrap();
        fs::write(&path, b"replaced").unwrap();
        assert!(verify_stage_file(&path, b"expected").is_err());
        fs::write(&path, b"expected extra").unwrap();
        assert!(verify_stage_file(&path, b"expected").is_err());
    }

    #[test]
    fn invalid_inputs_and_sequence_exhaustion_fail_closed() {
        let local = image("local");
        assert!(seal_generation(&[1; 32], None, b"not SQLite", &local).is_err());
        let max = RecoveryAnchor { sequence: u64::MAX, digest: [3; 32] };
        assert!(seal_generation(&[1; 32], Some(max), &local, &local).is_err());
        let invalid = RecoveryAnchor { sequence: 0, digest: [3; 32] };
        assert!(seal_generation(&[1; 32], Some(invalid), &local, &local).is_err());
    }
}
