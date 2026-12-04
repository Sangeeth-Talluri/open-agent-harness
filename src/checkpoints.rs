//! File checkpoints and rewind.
//!
//! Before a run (or a chat turn) starts, the harness opens a
//! checkpoint. The first time a file-mutating tool (`write` /
//! `edit`) touches a path inside that checkpoint, the tool layer
//! snapshots the file's pre-edit bytes into the checkpoint store.
//! `oah rewind` (or `/rewind` in chat) restores every snapshotted
//! file to its pre-checkpoint state and deletes files the run
//! created.
//!
//! Honest limits, matching the field's reference behaviour:
//! only changes made through the harness's own file tools are
//! tracked. A shell command that rewrites a file (`sed -i`, `rm`,
//! a build that emits artifacts) is NOT captured — git remains the
//! real undo for those. Files larger than [`MAX_BLOB_BYTES`] are
//! recorded as unrestorable rather than silently skipped, and a
//! checkpoint holds at most [`MAX_FILES`] files; both facts land
//! in the restore report, never in fine print.
//!
//! Safety: a manifest is data, and data can be tampered with. A
//! restore refuses the whole checkpoint if any recorded path —
//! after lexical normalization — escapes the root the checkpoint
//! was opened under. Restoring never writes outside that root.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Files larger than this are recorded but not snapshotted.
pub const MAX_BLOB_BYTES: u64 = 5_000_000;
/// Most files one checkpoint will snapshot.
pub const MAX_FILES: usize = 200;
/// Checkpoints kept per store; older ones are pruned at `begin`.
pub const MAX_KEPT: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    /// Absolute path as recorded at snapshot time.
    path: String,
    existed: bool,
    /// Blob file name inside the checkpoint dir, when snapshotted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob: Option<String>,
    /// Why no blob exists for an existing file (e.g. too large).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skipped: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    id: String,
    label: String,
    created_at: f64,
    /// Absolute working directory the checkpoint was opened under.
    root: String,
    /// Conversation length when the checkpoint opened (chat rewind
    /// truncates back to this).
    message_count: usize,
    #[serde(default)]
    entries: Vec<Entry>,
}

/// Public summary of one checkpoint (for listings).
#[derive(Debug, Clone)]
pub struct CheckpointMeta {
    pub id: String,
    pub label: String,
    pub created_at: f64,
    pub message_count: usize,
    pub files: usize,
}

/// What a restore did — including what it could not do.
#[derive(Debug, Default)]
pub struct RestoreReport {
    pub restored: Vec<String>,
    pub deleted: Vec<String>,
    /// Files that existed but could not be restored (no blob).
    pub unrestored: Vec<String>,
}

/// Lexically normalize a path: resolve `.` and `..` components
/// without touching the filesystem (the target may not exist).
/// `..` at the root of an absolute path is dropped, matching the
/// OS's own resolution.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// One session's checkpoint store: a directory of checkpoint
/// subdirectories, each with a `manifest.json` and `blobs/`.
#[derive(Debug)]
pub struct CheckpointStore {
    dir: PathBuf,
    current: Option<Manifest>,
}

impl CheckpointStore {
    /// The default store root: `<data dir>/oah/checkpoints`.
    pub fn stores_root() -> Result<PathBuf> {
        Ok(crate::paths::data_dir()
            .ok_or_else(|| anyhow::anyhow!("no data directory"))?
            .join("oah")
            .join("checkpoints"))
    }

    /// Open (creating if needed) the store for `key` — typically a
    /// session file stem, so a session's checkpoints live together.
    pub fn open(key: &str) -> Result<Self> {
        let dir = Self::stores_root()?.join(sanitize_key(key));
        std::fs::create_dir_all(&dir)?;
        Ok(CheckpointStore { dir, current: None })
    }

    /// Open a store rooted at an explicit directory (tests, and
    /// callers that already chose a location).
    pub fn open_at(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir)?;
        Ok(CheckpointStore { dir, current: None })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Begin a new checkpoint under `root` (the run's working
    /// directory). Returns its id. Prunes old checkpoints beyond
    /// [`MAX_KEPT`].
    pub fn begin(&mut self, label: &str, root: &Path, message_count: usize) -> Result<String> {
        let secs = now_secs() as u64;
        let mut n = 0u32;
        let id = loop {
            let candidate = if n == 0 {
                format!("cp-{secs}")
            } else {
                format!("cp-{secs}-{n}")
            };
            if !self.dir.join(&candidate).exists() {
                break candidate;
            }
            n += 1;
        };
        let manifest = Manifest {
            id: id.clone(),
            label: label.chars().take(120).collect(),
            created_at: now_secs(),
            root: normalize_lexical(root).to_string_lossy().to_string(),
            message_count,
            entries: Vec::new(),
        };
        std::fs::create_dir_all(self.dir.join(&id).join("blobs"))?;
        self.current = Some(manifest);
        self.persist()?;
        self.prune()?;
        Ok(id)
    }

    fn checkpoint_dir(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    fn persist(&self) -> Result<()> {
        let Some(m) = &self.current else { return Ok(()) };
        let path = self.checkpoint_dir(&m.id).join("manifest.json");
        std::fs::write(&path, serde_json::to_string_pretty(m)?)
            .with_context(|| format!("writing checkpoint manifest {}", path.display()))?;
        Ok(())
    }

    fn prune(&self) -> Result<()> {
        let mut metas = self.list()?;
        if metas.len() <= MAX_KEPT {
            return Ok(());
        }
        metas.sort_by(|a, b| a.created_at.partial_cmp(&b.created_at).unwrap_or(std::cmp::Ordering::Equal));
        let current_id = self.current.as_ref().map(|m| m.id.clone());
        let excess = metas.len() - MAX_KEPT;
        let mut removed = 0;
        for meta in metas {
            if removed >= excess {
                break;
            }
            if Some(&meta.id) == current_id.as_ref() {
                continue;
            }
            std::fs::remove_dir_all(self.checkpoint_dir(&meta.id)).ok();
            removed += 1;
        }
        Ok(())
    }

    /// Snapshot `path`'s current bytes into the open checkpoint.
    /// First touch wins: a path already recorded is left alone, so
    /// the snapshot is always the state *before the checkpoint's
    /// first edit*. No open checkpoint = no-op. Errors are returned
    /// for the caller to note; the tool layer treats snapshotting
    /// as best-effort and never fails an edit over it.
    pub fn snapshot(&mut self, path: &Path) -> Result<()> {
        let abs = normalize_lexical(path);
        let abs_str = abs.to_string_lossy().to_string();
        let (id, entry_index) = match &self.current {
            None => return Ok(()),
            Some(manifest) => {
                if manifest.entries.iter().any(|e| e.path == abs_str) {
                    return Ok(());
                }
                if manifest.entries.len() >= MAX_FILES {
                    return Ok(());
                }
                (manifest.id.clone(), manifest.entries.len())
            }
        };
        let entry = match std::fs::metadata(&abs) {
            Err(_) => Entry {
                path: abs_str,
                existed: false,
                blob: None,
                skipped: None,
            },
            Ok(md) if !md.is_file() => Entry {
                path: abs_str,
                existed: true,
                blob: None,
                skipped: Some("not a regular file".to_string()),
            },
            Ok(md) if md.len() > MAX_BLOB_BYTES => Entry {
                path: abs_str,
                existed: true,
                blob: None,
                skipped: Some(format!(
                    "file is {} bytes, over the {MAX_BLOB_BYTES}-byte snapshot limit",
                    md.len()
                )),
            },
            Ok(_) => {
                let bytes = std::fs::read(&abs)?;
                let blob = format!("blob-{entry_index}");
                let blob_path = self.checkpoint_dir(&id).join("blobs").join(&blob);
                std::fs::write(&blob_path, &bytes)
                    .with_context(|| format!("writing snapshot blob {}", blob_path.display()))?;
                Entry {
                    path: abs_str,
                    existed: true,
                    blob: Some(blob),
                    skipped: None,
                }
            }
        };
        if let Some(manifest) = &mut self.current {
            manifest.entries.push(entry);
        }
        self.persist()
    }

    /// All checkpoints in this store, oldest first.
    pub fn list(&self) -> Result<Vec<CheckpointMeta>> {
        let mut out = Vec::new();
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(r) => r,
            Err(_) => return Ok(out),
        };
        for e in rd.flatten() {
            let p = e.path().join("manifest.json");
            if let Ok(text) = std::fs::read_to_string(&p) {
                if let Ok(m) = serde_json::from_str::<Manifest>(&text) {
                    out.push(CheckpointMeta {
                        id: m.id,
                        label: m.label,
                        created_at: m.created_at,
                        message_count: m.message_count,
                        files: m.entries.len(),
                    });
                }
            }
        }
        out.sort_by(|a, b| a.created_at.partial_cmp(&b.created_at).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }

    /// The message count a checkpoint recorded (for chat rewind).
    pub fn message_count(&self, id: &str) -> Result<Option<usize>> {
        Ok(self.load_manifest(id)?.map(|m| m.message_count))
    }

    fn load_manifest(&self, id: &str) -> Result<Option<Manifest>> {
        let path = self.checkpoint_dir(id).join("manifest.json");
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Some(serde_json::from_str(&text)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Restore checkpoint `id`: every snapshotted file goes back to
    /// its pre-checkpoint bytes; files created after the checkpoint
    /// are deleted. Refuses the whole restore if any recorded path
    /// escapes the checkpoint's root (a tampered manifest must not
    /// become a write-anywhere primitive).
    pub fn restore(&self, id: &str) -> Result<RestoreReport> {
        let manifest = self
            .load_manifest(id)?
            .ok_or_else(|| anyhow::anyhow!("no checkpoint '{id}' in this store"))?;
        let root = normalize_lexical(Path::new(&manifest.root));
        for e in &manifest.entries {
            let p = normalize_lexical(Path::new(&e.path));
            if !p.starts_with(&root) {
                anyhow::bail!(
                    "checkpoint '{id}' records a path outside its root ({}): {} — refusing to restore anything",
                    root.display(),
                    e.path
                );
            }
        }
        let mut report = RestoreReport::default();
        for e in manifest.entries.iter().rev() {
            let p = PathBuf::from(&e.path);
            match (&e.blob, e.existed) {
                (Some(blob), _) => {
                    let bytes = std::fs::read(self.checkpoint_dir(id).join("blobs").join(blob))?;
                    if let Some(parent) = p.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&p, &bytes)
                        .with_context(|| format!("restoring {}", p.display()))?;
                    report.restored.push(e.path.clone());
                }
                (None, true) => {
                    report.unrestored.push(match &e.skipped {
                        Some(why) => format!("{} ({why})", e.path),
                        None => e.path.clone(),
                    });
                }
                (None, false) => {
                    if p.exists() {
                        std::fs::remove_file(&p)
                            .with_context(|| format!("deleting created file {}", p.display()))?;
                    }
                    report.deleted.push(e.path.clone());
                }
            }
        }
        Ok(report)
    }
}

fn sanitize_key(key: &str) -> String {
    let cleaned: String = key
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    if cleaned.is_empty() {
        "session".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_in(dir: &Path) -> CheckpointStore {
        CheckpointStore::open_at(dir.join("store")).unwrap()
    }

    #[test]
    fn rewind_restores_edits_and_deletes_created_files() {
        let dir = std::env::temp_dir().join(format!("oah-cp-{}", uuid::Uuid::new_v4()));
        let root = dir.join("work");
        std::fs::create_dir_all(&root).unwrap();
        let existing = root.join("a.txt");
        std::fs::write(&existing, "before").unwrap();
        let mut store = store_in(&dir);
        let id = store.begin("task", &root, 3).unwrap();
        store.snapshot(&existing).unwrap();
        std::fs::write(&existing, "after").unwrap();
        let created = root.join("b.txt");
        store.snapshot(&created).unwrap();
        std::fs::write(&created, "new file").unwrap();
        let report = store.restore(&id).unwrap();
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "before");
        assert!(!created.exists(), "created file deleted by rewind");
        assert_eq!(report.restored.len(), 1);
        assert_eq!(report.deleted.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn first_touch_wins() {
        let dir = std::env::temp_dir().join(format!("oah-cp-{}", uuid::Uuid::new_v4()));
        let root = dir.join("work");
        std::fs::create_dir_all(&root).unwrap();
        let f = root.join("a.txt");
        std::fs::write(&f, "v1").unwrap();
        let mut store = store_in(&dir);
        let id = store.begin("task", &root, 0).unwrap();
        store.snapshot(&f).unwrap();
        std::fs::write(&f, "v2").unwrap();
        store.snapshot(&f).unwrap(); // second touch must not overwrite v1
        std::fs::write(&f, "v3").unwrap();
        store.restore(&id).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_refuses_a_tampered_manifest() {
        // Adversarial: a manifest edited to point outside its root
        // must refuse the whole restore, not write there.
        let dir = std::env::temp_dir().join(format!("oah-cp-{}", uuid::Uuid::new_v4()));
        let root = dir.join("work");
        std::fs::create_dir_all(&root).unwrap();
        let f = root.join("a.txt");
        std::fs::write(&f, "safe").unwrap();
        let mut store = store_in(&dir);
        let id = store.begin("task", &root, 0).unwrap();
        store.snapshot(&f).unwrap();
        drop(store);
        let manifest_path = dir.join("store").join(&id).join("manifest.json");
        let mut m: Manifest =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        m.entries[0].path = "/etc/oah-should-never-write".to_string();
        std::fs::write(&manifest_path, serde_json::to_string(&m).unwrap()).unwrap();
        let store = store_in(&dir);
        let err = store.restore(&id).unwrap_err();
        assert!(err.to_string().contains("outside its root"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn oversized_files_are_recorded_as_unrestorable() {
        let dir = std::env::temp_dir().join(format!("oah-cp-{}", uuid::Uuid::new_v4()));
        let root = dir.join("work");
        std::fs::create_dir_all(&root).unwrap();
        let f = root.join("big.bin");
        std::fs::write(&f, vec![7u8; (MAX_BLOB_BYTES + 1) as usize]).unwrap();
        let mut store = store_in(&dir);
        let id = store.begin("task", &root, 0).unwrap();
        store.snapshot(&f).unwrap();
        let report = store.restore(&id).unwrap();
        assert_eq!(report.unrestored.len(), 1);
        assert!(report.unrestored[0].contains("snapshot limit"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn normalize_lexical_resolves_dotdot() {
        assert_eq!(
            normalize_lexical(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(
            normalize_lexical(Path::new("/../a")),
            PathBuf::from("/a")
        );
    }
}
