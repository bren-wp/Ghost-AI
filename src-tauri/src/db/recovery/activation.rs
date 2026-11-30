// Ghost AI by Brendigo
//! Offline activation planning, Unix replacement and restart rollback.
//! Windows stays fail-closed until native directory durability and file
//! identity acceptance. Never operate on a running application's lease.

use super::{
    ApplicationWriterLease, AuthorityRecord, RecoveryLock, RestoreIntent, TempArtifact, check_sqlite_image,
    create_private_file, sync_directory,
    load_authority, open_intent, read_journal, revalidate_restore_stage,
    save_authority, stream::StreamRole, streaming_catalog::{
        StreamObject, hash_reader, open_regular, publish_object, verify_object,
    },
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{fs, io::{self, Read, Write}, path::{Path, PathBuf}};
use zeroize::Zeroizing;

#[cfg(windows)]
mod windows_native;

const PLAN_LIMIT: usize = 4096;
pub(super) const CATALOG_DIR: &str = "recovery-catalog";
const REQUIRED_MARKER: &str = ".recovery-catalog-required";
const MARKER_BYTES: &[u8] = b"Ghost AI recovery catalog required v1\n";
const MAC_CONTEXT: &str = "Ghost AI recovery offline activation plan authentication v1";

/// The immutable plan is authenticated under a domain-separated key.
/// Only its digest is stored in the independent OS recovery authority,
/// avoiding platform credential size limits. Original ciphertext objects
/// are immutable and can never be overwritten by preparing a new plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivationPlan {
    version: u8,
    intent_digest: [u8; 32],
    data_root_digest: [u8; 32],
    original_canonical: StreamObject,
    original_local: StreamObject,
    target_canonical_digest: [u8; 32],
    target_local_digest: [u8; 32],
}

fn plan_path(root: &Path, digest: [u8; 32]) -> PathBuf {
    root.join(format!("activation-{}.plan", blake3::Hash::from_bytes(digest).to_hex()))
}

fn seal_plan(key: &[u8; 32], plan: &ActivationPlan) -> Result<Vec<u8>> {
    ensure!(plan.version == 1, "Unsupported activation plan version");
    let payload = serde_json::to_vec(plan)?;
    let mac_key = Zeroizing::new(blake3::derive_key(MAC_CONTEXT, key));
    let mut bytes = blake3::keyed_hash(&mac_key, &payload).as_bytes().to_vec();
    bytes.extend_from_slice(&payload);
    ensure!(bytes.len() <= PLAN_LIMIT, "Activation plan exceeds size policy");
    Ok(bytes)
}

fn open_plan(key: &[u8; 32], digest: [u8; 32], bytes: &[u8]) -> Result<ActivationPlan> {
    ensure!(bytes.len() > 32 && bytes.len() <= PLAN_LIMIT, "Invalid activation plan size");
    ensure!(blake3::hash(bytes).as_bytes() == &digest, "Activation plan anchor mismatch");
    let mac_key = Zeroizing::new(blake3::derive_key(MAC_CONTEXT, key));
    let stored = blake3::Hash::from_bytes(bytes[..32].try_into()?);
    ensure!(blake3::keyed_hash(&mac_key, &bytes[32..]) == stored, "Activation plan authentication failed");
    let plan: ActivationPlan = serde_json::from_slice(&bytes[32..])?;
    ensure!(plan.version == 1, "Unsupported activation plan version");
    Ok(plan)
}

fn read_plan(root: &Path, key: &[u8; 32], digest: [u8; 32]) -> Result<ActivationPlan> {
    let mut bytes = Vec::new();
    open_regular(&plan_path(root, digest))?
        .take((PLAN_LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    open_plan(key, digest, &bytes)
}

fn publish_plan(root: &Path, key: &[u8; 32], plan: &ActivationPlan) -> Result<[u8; 32]> {
    let bytes = seal_plan(key, plan)?;
    let digest = *blake3::hash(&bytes).as_bytes();
    let pending = root.join(format!(".activation-pending-{}", uuid::Uuid::now_v7()));
    let mut output = create_private_file(&pending)?;
    let temp = TempArtifact(pending);
    output.write_all(&bytes)?;
    output.sync_all()?;
    drop(output);
    match fs::hard_link(&temp.0, plan_path(root, digest)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).context("Publish immutable activation plan"),
    }
    ensure!(&read_plan(root, key, digest)? == plan, "Activation plan read-back mismatch");
    sync_directory(root)?;
    Ok(digest)
}

/// Observed on-disk state, derived from content hashes rather than a
/// mutable phase flag. Identical original/target images are valid no-ops.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActivationState {
    OriginalPair,
    CanonicalInstalled,
    TargetPair,
    Unexpected,
}

fn classify(
    original_canonical: [u8; 32], original_local: [u8; 32],
    target_canonical: [u8; 32], target_local: [u8; 32],
    actual_canonical: [u8; 32], actual_local: [u8; 32],
) -> ActivationState {
    if actual_canonical == original_canonical && actual_local == original_local {
        ActivationState::OriginalPair
    } else if actual_canonical == target_canonical && actual_local == target_local {
        ActivationState::TargetPair
    } else if actual_canonical == target_canonical && actual_local == original_local {
        ActivationState::CanonicalInstalled
    } else {
        ActivationState::Unexpected
    }
}

fn root_digest(root: &Path) -> [u8; 32] {
    *blake3::hash(root.as_os_str().as_encoded_bytes()).as_bytes()
}

fn require_no_sidecars(root: &Path) -> Result<()> {
    for name in ["data.db-wal", "data.db-shm", "data.db-journal",
        "data.local.db-wal", "data.local.db-shm", "data.local.db-journal"] {
        match fs::symlink_metadata(root.join(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("Inspect active SQLite sidecar"),
            Ok(_) => bail!("Active database has an unresolved sidecar: {name}"),
        }
    }
    Ok(())
}

fn observe(root: &Path, plan: &ActivationPlan) -> Result<ActivationState> {
    ensure!(plan.version == 1 && root_digest(root) == plan.data_root_digest,
        "Activation plan belongs to a different application data root");
    require_no_sidecars(root)?;
    let canonical = hash_reader(open_regular(&root.join("data.db"))?)?;
    let local = hash_reader(open_regular(&root.join("data.local.db"))?)?;
    Ok(classify(
        plan.original_canonical.plaintext_digest, plan.original_local.plaintext_digest,
        plan.target_canonical_digest, plan.target_local_digest, canonical, local,
    ))
}

fn verify_rollback_objects(root: &Path, key: &[u8; 32], plan: &ActivationPlan) -> Result<()> {
    verify_object(root, key, StreamRole::Canonical, &plan.original_canonical, u64::MAX, io::sink())?;
    verify_object(root, key, StreamRole::DeviceLocal, &plan.original_local, u64::MAX, io::sink())
}

fn plan_from_originals(
    catalog: &Path, data: &Path, key: &[u8; 32], intent_digest: [u8; 32],
    intent: &RestoreIntent, max_each: u64,
) -> Result<ActivationPlan> {
    require_no_sidecars(data)?;
    let original_canonical = publish_object(catalog, key, StreamRole::Canonical, &data.join("data.db"), max_each)?;
    let original_local = publish_object(catalog, key, StreamRole::DeviceLocal, &data.join("data.local.db"), max_each)?;
    let plan = ActivationPlan {
        version: 1, intent_digest, data_root_digest: root_digest(data),
        original_canonical, original_local,
        target_canonical_digest: intent.canonical_digest,
        target_local_digest: intent.local_digest,
    };
    verify_rollback_objects(catalog, key, &plan)?;
    ensure!(observe(data, &plan)? == ActivationState::OriginalPair,
        "Active database pair changed during exact rollback capture");
    Ok(plan)
}

/// Prepare an offline plan. Acquiring the same writer lease used at desktop
/// startup rejects a concurrent updated app. The lease is held until the
/// exact rollback copies and the plan have been verified and persisted.
/// Older versions/external SQLite tools must be stopped by the operator.
/// No live file is moved, overwritten or deleted.
pub async fn prepare_offline_activation(
    app_data_dir: &Path, catalog: &Path, staging_parent: &Path, history_budget: usize, max_each: u64,
) -> Result<()> {
    let lease = ApplicationWriterLease::acquire(app_data_dir)?;
    let lock = RecoveryLock::acquire(catalog)?;
    require_managed_catalog(&lease, &lock)?;
    let entry = lock.entry()?;
    let mut authority = load_authority(&entry)?.context("Recovery authority unavailable")?;
    ensure!(authority.activation.is_none(), "An activation plan already exists");
    mark_catalog_required(&lease)?;
    let digest = authority.pending_restore.context("No authenticated restore intent")?;
    let intent = open_intent(&authority.key, digest, &read_journal(&lock.root, digest)?)?;
    ensure!(authority.anchor == Some(intent.rollback), "Restore rollback anchor changed");
    revalidate_restore_stage(&lock.root, &authority.key, &intent, staging_parent, history_budget)?;
    let data = lease.data_root();
    require_no_sidecars(data)?;
    for name in ["data.db", "data.local.db"] {
        let path = data.join(name);
        let file = open_regular(&path)?;
        ensure!(file.metadata()?.len() <= max_each, "Active image exceeds rollback policy");
        drop(file);
        check_sqlite_image(&path).await?;
    }
    require_no_sidecars(data)?;
    let plan = plan_from_originals(&lock.root, data, &authority.key, digest, &intent, max_each)?;
    let plan_digest = publish_plan(&lock.root, &authority.key, &plan)?;
    authority.activation = Some(plan_digest);
    save_authority(&entry, &authority)?;
    Ok(())
}

/// Read-only restart classification. Always verify the exact encrypted
/// original pair before reporting a recognized on-disk state. Neither a
/// mixed pair nor a missing file is automatically repaired here.
pub fn inspect_offline_activation(
    app_data_dir: &Path, catalog: &Path,
) -> Result<Option<ActivationState>> {
    let lease = ApplicationWriterLease::acquire(app_data_dir)?;
    let lock = RecoveryLock::acquire(catalog)?;
    let authority = load_authority(&lock.entry()?)?.context("Recovery authority unavailable")?;
    let Some(plan_digest) = authority.activation else { return Ok(None); };
    let plan = read_plan(&lock.root, &authority.key, plan_digest)?;
    let digest = authority.pending_restore.context("Activation has no pending intent")?;
    ensure!(plan.intent_digest == digest, "Activation intent anchor mismatch");
    let intent = open_intent(&authority.key, digest, &read_journal(&lock.root, digest)?)?;
    ensure!(authority.anchor == Some(intent.rollback)
        && intent.canonical_digest == plan.target_canonical_digest
        && intent.local_digest == plan.target_local_digest,
        "Activation plan differs from authenticated restore intent");
    verify_rollback_objects(&lock.root, &authority.key, &plan)?;
    Ok(Some(observe(lease.data_root(), &plan)?))
}

// Production activation is restricted to the catalog that desktop
// startup actually checks. Arbitrary external catalogs remain read-only.
fn require_managed_catalog(lease: &ApplicationWriterLease, lock: &RecoveryLock) -> Result<()> {
    ensure!(lease.data_root().join(CATALOG_DIR) == lock.root,
        "Activation requires the application-managed recovery catalog");
    Ok(())
}

// A persistent marker outside the catalog distinguishes a previously
// provisioned managed root from a fresh installation if the catalog is
// accidentally lost. This is not a hardware anti-rollback witness and
// cannot defend against an actor deleting both marker and catalog.
fn catalog_required(lease: &ApplicationWriterLease) -> Result<bool> {
    let path = lease.data_root().join(REQUIRED_MARKER);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
        Ok(meta) => {
            ensure!(meta.is_file() && !meta.file_type().is_symlink(), "Invalid recovery requirement marker");
            let mut bytes = Vec::new();
            open_regular(&path)?.take((MARKER_BYTES.len() + 1) as u64).read_to_end(&mut bytes)?;
            ensure!(bytes == MARKER_BYTES, "Invalid recovery requirement marker contents");
            Ok(true)
        }
    }
}

pub(super) fn mark_catalog_required(lease: &ApplicationWriterLease) -> Result<()> {
    if catalog_required(lease)? { return Ok(()); }
    let path = lease.data_root().join(REQUIRED_MARKER);
    // Never unlink the marker: even an interrupted creation must fail
    // closed at subsequent startup rather than silently permitting writes.
    let mut file = create_private_file(&path)?;
    file.write_all(MARKER_BYTES)?;
    file.sync_all()?;
    drop(file);
    sync_directory(lease.data_root())?;
    ensure!(catalog_required(lease)?, "Recovery marker read-back failed");
    Ok(())
}

fn checked_plan(lock: &RecoveryLock, authority: &AuthorityRecord) -> Result<([u8; 32], ActivationPlan, RestoreIntent)> {
    let digest = authority.pending_restore.context("Activation has no pending intent")?;
    let plan_digest = authority.activation.context("No prepared activation plan")?;
    let plan = read_plan(&lock.root, &authority.key, plan_digest)?;
    let intent = open_intent(&authority.key, digest, &read_journal(&lock.root, digest)?)?;
    ensure!(plan.intent_digest == digest && authority.anchor == Some(intent.rollback)
        && intent.canonical_digest == plan.target_canonical_digest
        && intent.local_digest == plan.target_local_digest,
        "Activation plan differs from authenticated restore intent");
    verify_rollback_objects(&lock.root, &authority.key, &plan)?;
    Ok((plan_digest, plan, intent))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum Outcome { Committed, RolledBack }

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u8,
    plan: [u8; 32],
    outcome: Outcome,
}

fn publish_receipt(root: &Path, key: &[u8; 32], plan: [u8; 32], outcome: Outcome) -> Result<[u8; 32]> {
    let payload = serde_json::to_vec(&Receipt { version: 1, plan, outcome })?;
    let mac_key = Zeroizing::new(blake3::derive_key("Ghost AI recovery activation receipt v1", key));
    let mut bytes = blake3::keyed_hash(&mac_key, &payload).as_bytes().to_vec();
    bytes.extend_from_slice(&payload);
    let digest = *blake3::hash(&bytes).as_bytes();
    let target = root.join(format!("receipt-{}.receipt", blake3::Hash::from_bytes(digest).to_hex()));
    let path = root.join(format!(".receipt-pending-{}", uuid::Uuid::now_v7()));
    let mut output = create_private_file(&path)?;
    let temp = TempArtifact(path);
    output.write_all(&bytes)?;
    output.sync_all()?;
    drop(output);
    match fs::hard_link(&temp.0, &target) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).context("Publish activation receipt"),
    }
    let mut readback = Vec::new();
    open_regular(&target)?.take((PLAN_LIMIT + 1) as u64).read_to_end(&mut readback)?;
    ensure!(readback == bytes, "Activation receipt read-back mismatch");
    sync_directory(root)?;
    Ok(digest)
}

fn finish(lock: &RecoveryLock, entry: &keyring::Entry, authority: &mut AuthorityRecord,
    plan: [u8; 32], outcome: Outcome) -> Result<()> {
    // All active-file writes and their directory flushes must precede this
    // single keychain update. Until it commits, startup rolls back.
    authority.last_activation_receipt = Some(publish_receipt(&lock.root, &authority.key, plan, outcome)?);
    authority.pending_restore = None;
    authority.activation = None;
    save_authority(entry, authority)
}

#[cfg(unix)]
fn replace_one(
    data: &Path, name: &str, from: [u8; 32], to: [u8; 32],
    write_candidate: impl FnOnce(&mut std::fs::File) -> Result<()>,
) -> Result<()> {
    require_no_sidecars(data)?;
    let active = data.join(name);
    let actual = hash_reader(open_regular(&active)?)?;
    if actual == to { return Ok(()); }
    ensure!(actual == from, "Active database changed before replacement");
    let path = data.join(format!(".replacement-{}", uuid::Uuid::now_v7()));
    let mut output = create_private_file(&path)?;
    let temp = TempArtifact(path);
    write_candidate(&mut output)?;
    output.sync_all()?;
    drop(output);
    ensure!(hash_reader(open_regular(&temp.0)?)? == to, "Replacement candidate digest mismatch");
    require_no_sidecars(data)?;
    ensure!(hash_reader(open_regular(&active)?)? == from, "Active database changed during staging");
    // Same-directory rename replaces one file atomically on Unix. The
    // authenticated plan is retained across the two-file partial state.
    fs::rename(&temp.0, &active)?;
    sync_directory(data)?;
    ensure!(hash_reader(open_regular(&active)?)? == to, "Installed database digest mismatch");
    Ok(())
}

#[cfg(unix)]
fn rollback_pair(catalog: &Path, data: &Path, key: &[u8; 32], plan: &ActivationPlan) -> Result<()> {
    verify_rollback_objects(catalog, key, plan)?;
    ensure!(observe(data, plan)? != ActivationState::Unexpected, "Unexpected active pair; refusing rollback");
    // Reverse installation order. Every intermediate state is either
    // target pair, canonical-installed or original pair.
    for (name, role, original, target) in [
        ("data.local.db", StreamRole::DeviceLocal, &plan.original_local, plan.target_local_digest),
        ("data.db", StreamRole::Canonical, &plan.original_canonical, plan.target_canonical_digest),
    ] {
        replace_one(data, name, target, original.plaintext_digest,
            |output| verify_object(catalog, key, role, original, original.length, output))?;
    }
    ensure!(observe(data, plan)? == ActivationState::OriginalPair, "Rollback pair verification failed");
    sync_directory(data)
}

/// Explicit offline execution only. No UI/CLI caller is enabled yet.
/// The application lease and catalog lock span preflight, both renames,
/// verification and final authority publication. On error the journal
/// remains anchored and startup reconciles the known partial state.
#[cfg(unix)]
pub fn execute_offline_activation(app_data_dir: &Path, catalog: &Path,
    staging_parent: &Path, history_budget: usize) -> Result<()> {
    let lease = ApplicationWriterLease::acquire(app_data_dir)?;
    let lock = RecoveryLock::acquire(catalog)?;
    require_managed_catalog(&lease, &lock)?;
    let entry = lock.entry()?;
    let mut authority = load_authority(&entry)?.context("Recovery authority unavailable")?;
    let (digest, plan, intent) = checked_plan(&lock, &authority)?;
    mark_catalog_required(&lease)?;
    let staged = revalidate_restore_stage(&lock.root, &authority.key, &intent, staging_parent, history_budget)?;
    let data = lease.data_root();
    ensure!(observe(data, &plan)? == ActivationState::OriginalPair,
        "Activation requires the verified original pair");
    for (name, source, from, to) in [
        ("data.db", staged.canonical_path(), plan.original_canonical.plaintext_digest, plan.target_canonical_digest),
        ("data.local.db", staged.device_local_path(), plan.original_local.plaintext_digest, plan.target_local_digest),
    ] {
        replace_one(data, name, from, to, |output| {
            io::copy(&mut open_regular(&source)?, output)?;
            Ok(())
        })?;
    }
    require_no_sidecars(data)?;
    ensure!(hash_reader(open_regular(&data.join("data.db"))?)? == plan.target_canonical_digest
        && hash_reader(open_regular(&data.join("data.local.db"))?)? == plan.target_local_digest,
        "Installed pair differs from authenticated target");
    sync_directory(data)?;
    finish(&lock, &entry, &mut authority, digest, Outcome::Committed)
}

/// Called before opening either active database. No catalog means no
/// recovery operation was activated by this build. A prepared intent
/// without an activation plan must be resolved explicitly. Windows
/// deliberately blocks rather than claiming unverified power-loss safety.
pub fn reconcile_startup(lease: &ApplicationWriterLease) -> Result<()> {
    let catalog = lease.data_root().join(CATALOG_DIR);
    let required = catalog_required(lease)?;
    match fs::symlink_metadata(&catalog) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            ensure!(!required, "Required recovery catalog is missing");
            return Ok(());
        }
        Err(e) => return Err(e).context("Inspect managed recovery catalog"),
        Ok(_) => {}
    }
    let lock = RecoveryLock::acquire(&catalog)?;
    require_managed_catalog(lease, &lock)?;
    let entry = lock.entry()?;
    let Some(mut authority) = load_authority(&entry)? else {
        ensure!(!required, "Required recovery authority is missing");
        for item in fs::read_dir(&lock.root)? {
            ensure!(item?.file_name() == super::LOCK_NAME, "Recovery catalog exists without its authority");
        }
        return Ok(());
    };
    mark_catalog_required(lease)?;
    if authority.activation.is_none() {
        ensure!(authority.pending_restore.is_none(), "Unresolved restore intent requires explicit resolution");
        return Ok(());
    }
    let (digest, plan, _) = checked_plan(&lock, &authority)?;
    #[cfg(unix)]
    {
        rollback_pair(&lock.root, lease.data_root(), &authority.key, &plan)?;
        finish(&lock, &entry, &mut authority, digest, Outcome::RolledBack)
    }
    #[cfg(not(unix))]
    {
        let _ = (digest, plan, &mut authority);
        bail!("Pending activation requires verified native offline recovery")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::recovery::RecoveryAnchor;

    #[test]
    fn missing_managed_catalog_is_not_treated_as_fresh_after_marking() {
        let data = tempfile::tempdir().unwrap();
        let lease = ApplicationWriterLease::acquire(data.path()).unwrap();
        assert!(reconcile_startup(&lease).is_ok());
        mark_catalog_required(&lease).unwrap();
        mark_catalog_required(&lease).unwrap();
        assert!(reconcile_startup(&lease).is_err());
        let marker = lease.data_root().join(REQUIRED_MARKER);
        assert_eq!(fs::read(&marker).unwrap(), MARKER_BYTES);
        fs::write(&marker, b"tampered").unwrap();
        assert!(reconcile_startup(&lease).is_err());
        assert_eq!(fs::read(marker).unwrap(), b"tampered");
    }

    #[test]
    fn classifies_original_partial_target_and_unexpected_pairs() {
        let state = |a, b| classify([1; 32], [2; 32], [3; 32], [4; 32], [a; 32], [b; 32]);
        assert_eq!(state(1, 2), ActivationState::OriginalPair);
        assert_eq!(state(3, 2), ActivationState::CanonicalInstalled);
        assert_eq!(state(3, 4), ActivationState::TargetPair);
        assert_eq!(state(1, 4), ActivationState::Unexpected);
        assert_eq!(state(9, 2), ActivationState::Unexpected);
        assert_eq!(classify([1; 32], [2; 32], [1; 32], [2; 32], [1; 32], [2; 32]), ActivationState::OriginalPair);
    }

    fn image(path: &Path, value: &str) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch("CREATE TABLE evidence (value TEXT NOT NULL)").unwrap();
        conn.execute("INSERT INTO evidence VALUES (?1)", [value]).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn partial_install_rolls_back_idempotently_and_unknown_data_is_preserved() {
        let catalog = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(data.path()).unwrap();
        image(&root.join("data.db"), "original");
        image(&root.join("data.local.db"), "private");
        image(&source.path().join("target.db"), "recovered");
        image(&source.path().join("target.local.db"), "recovered local");
        let target = fs::read(source.path().join("target.db")).unwrap();
        let target_local = fs::read(source.path().join("target.local.db")).unwrap();
        let original = fs::read(root.join("data.db")).unwrap();
        let original_local = fs::read(root.join("data.local.db")).unwrap();
        let intent = RestoreIntent {
            version: 1, source: RecoveryAnchor { sequence: 1, digest: [1; 32] },
            rollback: RecoveryAnchor { sequence: 2, digest: [2; 32] },
            stage_name: format!("restore-{}", uuid::Uuid::now_v7()),
            stage_parent_digest: [3; 32],
            canonical_digest: *blake3::hash(&target).as_bytes(),
            local_digest: *blake3::hash(&target_local).as_bytes(),
        };
        let key = [61; 32];
        let plan = plan_from_originals(catalog.path(), &root, &key, [6; 32], &intent, u64::MAX).unwrap();
        let install = |name, from, to, bytes: &[u8]| {
            replace_one(&root, name, from, to, |out| { out.write_all(bytes)?; Ok(()) })
        };
        assert!(install("data.db", plan.original_canonical.plaintext_digest, intent.canonical_digest, b"wrong").is_err());
        assert_eq!(fs::read(root.join("data.db")).unwrap(), original);
        install("data.db", plan.original_canonical.plaintext_digest, intent.canonical_digest, &target).unwrap();
        assert_eq!(observe(&root, &plan).unwrap(), ActivationState::CanonicalInstalled);
        rollback_pair(catalog.path(), &root, &key, &plan).unwrap();
        rollback_pair(catalog.path(), &root, &key, &plan).unwrap();
        assert_eq!(fs::read(root.join("data.db")).unwrap(), original);
        install("data.db", plan.original_canonical.plaintext_digest, intent.canonical_digest, &target).unwrap();
        install("data.local.db", plan.original_local.plaintext_digest, intent.local_digest, &target_local).unwrap();
        assert_eq!(observe(&root, &plan).unwrap(), ActivationState::TargetPair);
        rollback_pair(catalog.path(), &root, &key, &plan).unwrap();
        assert_eq!(fs::read(root.join("data.local.db")).unwrap(), original_local);
        fs::write(root.join("data.db"), b"unexpected").unwrap();
        assert!(rollback_pair(catalog.path(), &root, &key, &plan).is_err());
        assert_eq!(fs::read(root.join("data.db")).unwrap(), b"unexpected");
    }

    #[test]
    fn exact_originals_are_encrypted_and_unexpected_sidecars_are_rejected() {
        let catalog = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let canonical = data.path().join("data.db");
        let local = data.path().join("data.local.db");
        image(&canonical, "current canonical");
        image(&local, "current local");
        let root = fs::canonicalize(data.path()).unwrap();
        let intent = RestoreIntent {
            version: 1, source: RecoveryAnchor { sequence: 1, digest: [1; 32] },
            rollback: RecoveryAnchor { sequence: 2, digest: [2; 32] },
            stage_name: format!("restore-{}", uuid::Uuid::now_v7()),
            stage_parent_digest: [3; 32], canonical_digest: [4; 32], local_digest: [5; 32],
        };
        let key = [55; 32];
        let before = fs::read(&canonical).unwrap();
        let before_local = fs::read(&local).unwrap();
        let plan = plan_from_originals(catalog.path(), &root, &key, [6; 32], &intent, u64::MAX).unwrap();
        assert_eq!(observe(&root, &plan).unwrap(), ActivationState::OriginalPair);
        verify_rollback_objects(catalog.path(), &key, &plan).unwrap();
        let digest = publish_plan(catalog.path(), &key, &plan).unwrap();
        assert_eq!(read_plan(catalog.path(), &key, digest).unwrap(), plan);
        assert!(read_plan(catalog.path(), &[56; 32], digest).is_err());
        let plan_file = plan_path(catalog.path(), digest);
        let mut tampered = fs::read(&plan_file).unwrap();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert!(open_plan(&key, digest, &tampered).is_err());
        assert!(open_plan(&key, *blake3::hash(&tampered).as_bytes(), &tampered).is_err());
        assert_eq!(fs::read(&canonical).unwrap(), before);
        assert_eq!(fs::read(&local).unwrap(), before_local);
        let wal = data.path().join("data.db-wal");
        fs::write(&wal, b"unresolved").unwrap();
        assert!(observe(&root, &plan).is_err());
        assert_eq!(fs::read(&wal).unwrap(), b"unresolved");
        fs::remove_file(wal).unwrap();
        fs::write(&canonical, b"unexpected").unwrap();
        assert_eq!(observe(&root, &plan).unwrap(), ActivationState::Unexpected);
        verify_rollback_objects(catalog.path(), &key, &plan).unwrap();
    }
}
