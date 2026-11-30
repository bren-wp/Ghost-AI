// Ghost AI by Brendigo
//! Encrypted inventory of known persistent application-owned data roots.
//! Captured only before desktop writers start. Not an arbitrary filesystem
//! backup, and not a restore executor for skills or permission grants.
//! Names are encrypted inside the auxiliary catalog object.

use super::{StreamObject, StreamRole, capture_closed_database, hash_reader,
    open_regular, publish_object, publish_reader, verify_object};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::{Path, PathBuf}};
use zeroize::Zeroizing;

const ROOTS: &[&str] = &["attachments", "file-history", "skills", "skills-trash"];
const CONFIG: &[&str] = &["bash_environment.json", "models_dev.json", "permission_grants.db"];
const MAX_ENTRIES: usize = 10_000;
const MAX_DEPTH: usize = 64;
const MAX_INVENTORY: u64 = 8 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    object: Option<StreamObject>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    version: u8,
    entries: Vec<Entry>,
}

fn valid_component(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && s.len() <= 255
        && !s.chars().any(|c| matches!(c, '/' | '\\' | ':' | '\0') || c.is_control())
}

fn validate_path(path: &str) -> Result<StreamRole> {
    ensure!(path.len() <= 4096, "Auxiliary path exceeds policy");
    let mut parts = path.split('/');
    let first = parts.next().context("Empty auxiliary path")?;
    ensure!(valid_component(first), "Invalid auxiliary path");
    let tail: Vec<_> = parts.collect();
    ensure!(tail.len() <= MAX_DEPTH && tail.iter().all(|p| valid_component(p)),
        "Invalid auxiliary path components");
    if ROOTS.contains(&first) {
        Ok(StreamRole::Attachment)
    } else {
        ensure!(tail.is_empty() && CONFIG.contains(&first), "Unknown auxiliary data root");
        Ok(StreamRole::Configuration)
    }
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(!meta.file_type().is_symlink(), "Auxiliary capture refuses symbolic links");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(meta.file_attributes() & 0x400 == 0, "Auxiliary capture refuses reparse points");
    }
    ensure!(meta.is_file() || meta.is_dir(), "Auxiliary capture refuses special files");
    Ok(Some(meta))
}

fn push(entries: &mut Vec<Entry>, path: String, object: Option<StreamObject>) -> Result<()> {
    ensure!(entries.len() < MAX_ENTRIES, "Auxiliary entry budget exceeded");
    entries.push(Entry { path, object });
    Ok(())
}

fn capture_file(catalog: &Path, key: &[u8; 32], role: StreamRole, path: &Path,
    max_each: u64) -> Result<StreamObject> {
    let object = publish_object(catalog, key, role, path, max_each)?;
    ensure!(hash_reader(open_regular(path)?)? == object.plaintext_digest,
        "Auxiliary source changed during capture");
    Ok(object)
}

fn walk(catalog: &Path, key: &[u8; 32], source: &Path, relative: String,
    depth: usize, max_each: u64, entries: &mut Vec<Entry>) -> Result<()> {
    ensure!(depth <= MAX_DEPTH, "Auxiliary directory depth exceeded");
    let role = validate_path(&relative)?;
    let meta = metadata(source)?.context("Auxiliary source disappeared during capture")?;
    if meta.is_file() {
        let object = capture_file(catalog, key, role, source, max_each)?;
        return push(entries, relative, Some(object));
    }
    // Preserve empty directories as authenticated entries.
    push(entries, relative.clone(), None)?;
    // Bound the directory listing itself before allocating an arbitrary list.
    let mut children = Vec::new();
    for child in fs::read_dir(source)? {
        ensure!(children.len() < MAX_ENTRIES, "Auxiliary directory entry budget exceeded");
        let child = child?;
        let name = child.file_name().into_string().map_err(|_| anyhow::anyhow!("Non-UTF8 auxiliary name"))?;
        ensure!(valid_component(&name), "Unsupported auxiliary filename");
        children.push((name, child.path()));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in children {
        walk(catalog, key, &path, format!("{relative}/{name}"), depth + 1, max_each, entries)?;
    }
    Ok(())
}

pub(super) async fn capture(catalog: &Path, key: &[u8; 32], data: &Path,
    staging: &Path, max_each: u64) -> Result<StreamObject> {
    let mut entries = Vec::new();
    for root in ROOTS {
        let path = data.join(root);
        if let Some(meta) = metadata(&path)? {
            ensure!(meta.is_dir(), "Expected an application data directory");
            walk(catalog, key, &path, (*root).to_owned(), 0, max_each, &mut entries)?;
        }
    }
    for name in CONFIG {
        let path = data.join(name);
        let Some(meta) = metadata(&path)? else { continue; };
        ensure!(meta.is_file(), "Expected a configuration file");
        let object = if *name == "permission_grants.db" {
            // Capture SQLite grants with its WAL, not a raw live copy.
            // Use an independently owned private substage so all known
            // SQLite sidecars are removed on ordinary failure.
            let stage = super::super::new_private_stage(staging, "grants")?;
            let snapshot = stage.directory.join("data.db");
            capture_closed_database(&path, &snapshot, max_each).await?;
            capture_file(catalog, key, StreamRole::Configuration, &snapshot, max_each)?
        } else {
            capture_file(catalog, key, StreamRole::Configuration, &path, max_each)?
        };
        push(&mut entries, (*name).to_owned(), Some(object))?;
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let bytes = Zeroizing::new(serde_json::to_vec(&Inventory { version: 1, entries })?);
    ensure!(bytes.len() as u64 <= MAX_INVENTORY, "Auxiliary inventory exceeds size policy");
    let object = publish_reader(catalog, key, StreamRole::Configuration,
        bytes.as_slice(), bytes.len() as u64, MAX_INVENTORY)?;
    verify(catalog, key, &object, max_each)?;
    Ok(object)
}

pub(super) fn verify(catalog: &Path, key: &[u8; 32], object: &StreamObject, max_each: u64) -> Result<()> {
    let mut bytes = Zeroizing::new(Vec::new());
    verify_object(catalog, key, StreamRole::Configuration, object, MAX_INVENTORY, &mut *bytes)?;
    let inventory: Inventory = serde_json::from_slice(&bytes)?;
    ensure!(inventory.version == 1 && inventory.entries.len() <= MAX_ENTRIES,
        "Invalid auxiliary inventory");
    let mut previous: Option<&str> = None;
    for entry in &inventory.entries {
        let role = validate_path(&entry.path)?;
        ensure!(previous.is_none_or(|p| p < entry.path.as_str()), "Duplicate or unordered auxiliary path");
        previous = Some(entry.path.as_str());
        if let Some(object) = &entry.object {
            verify_object(catalog, key, role, object, max_each, io::sink())?;
        } else {
            ensure!(role == StreamRole::Attachment, "Configuration entry cannot be a directory");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn encrypted_auxiliary_inventory_covers_known_files_and_detects_missing_object() {
        let catalog = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        fs::create_dir_all(data.path().join("attachments/files/empty")).unwrap();
        fs::write(data.path().join("attachments/files/private.txt"), b"private attachment").unwrap();
        fs::write(data.path().join("bash_environment.json"), b"{}").unwrap();
        fs::write(data.path().join("unrelated.log"), b"not in scope").unwrap();
        let key = [87; 32];
        let head = capture(catalog.path(), &key, data.path(), stage.path(), u64::MAX).await.unwrap();
        verify(catalog.path(), &key, &head, u64::MAX).unwrap();
        let mut bytes = Vec::new();
        verify_object(catalog.path(), &key, StreamRole::Configuration, &head, MAX_INVENTORY, &mut bytes).unwrap();
        let inventory: Inventory = serde_json::from_slice(&bytes).unwrap();
        assert!(inventory.entries.iter().any(|e| e.path == "attachments/files/empty" && e.object.is_none()));
        assert!(inventory.entries.iter().any(|e| e.path == "bash_environment.json" && e.object.is_some()));
        assert!(!inventory.entries.iter().any(|e| e.path == "unrelated.log"));
        let file = inventory.entries.iter().find(|e| e.path == "attachments/files/private.txt").unwrap().object.as_ref().unwrap();
        let path: PathBuf = super::super::object_path(catalog.path(), file.ciphertext_digest);
        fs::remove_file(path).unwrap();
        assert!(verify(catalog.path(), &key, &head, u64::MAX).is_err());
        assert_eq!(fs::read(data.path().join("attachments/files/private.txt")).unwrap(), b"private attachment");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auxiliary_symlink_is_rejected_without_following_external_content() {
        let catalog = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        fs::create_dir(data.path().join("attachments")).unwrap();
        let secret = stage.path().join("external");
        fs::write(&secret, b"outside").unwrap();
        std::os::unix::fs::symlink(&secret, data.path().join("attachments/alias")).unwrap();
        assert!(capture(catalog.path(), &[88; 32], data.path(), stage.path(), u64::MAX).await.is_err());
        assert_eq!(fs::read(secret).unwrap(), b"outside");
    }
}
