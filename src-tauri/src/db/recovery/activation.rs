// Ghost AI by Brendigo
//! Offline activation planning and restart classification. An exact raw
//! rollback copy of each closed active SQLite file is encrypted separately
//! from the historical VACUUM snapshots. No active database replacement is
//! enabled until the startup reconciliation and native swap protocol pass
//! physical acceptance. Never operate on a running application's lease.

use super::{
    ApplicationWriterLease, RecoveryLock, RestoreIntent, TempArtifact, check_sqlite_image,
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

const PLAN_LIMIT: usize = 4096;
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
    ensure!(lease.data_root() != lock.root.as_path(), "Catalog must be separate from active database root");
    let entry = lock.entry()?;
    let mut authority = load_authority(&entry)?.context("Recovery authority unavailable")?;
    ensure!(authority.activation.is_none(), "An activation plan already exists");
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::recovery::RecoveryAnchor;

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
