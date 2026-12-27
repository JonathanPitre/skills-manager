//! A replica's role and received records, under `base_dir()/replica/`.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::files::FileMap;
use super::package::PresetEntry;
use crate::core::central_repo;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceInfo {
    pub id: String,
    pub name: String,
}

/// `state.json`
#[derive(Serialize, Deserialize)]
pub struct ReplicaState {
    pub source: SourceInfo,
    pub last_applied_at: i64,
}

/// `skills/<source_id>.json`
#[derive(Serialize, Deserialize)]
pub struct ReceivedSkill {
    pub source_id: String,
    pub local_id: String,
    pub path: String,
    pub files: FileMap,
    pub links: Vec<String>,
}

/// `presets/<source_id>.json`
#[derive(Serialize, Deserialize)]
pub struct ReceivedPreset {
    pub local_id: String,
    pub preset: PresetEntry,
}

pub fn dir() -> PathBuf {
    central_repo::base_dir().join("replica")
}

/// This library's replica state. An unreadable file is an error.
pub fn current() -> Result<Option<ReplicaState>> {
    let path = dir().join("state.json");
    let body = match fs::read(&path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        body => body.with_context(|| format!("cannot read {}", path.display()))?,
    };
    serde_json::from_slice(&body).with_context(|| format!("cannot read {}", path.display()))
}

/// An unreadable state file counts as true, so nothing is written over it.
pub fn is_replica() -> bool {
    !matches!(current(), Ok(None))
}

/// Writes beside `path` and renames, so a record is never half written.
/// Leaves a file that already says this alone.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let body = serde_json::to_vec_pretty(value)?;
    if fs::read(path).is_ok_and(|current| current == body) {
        return Ok(());
    }
    let parent = path.parent().context("record path has no folder")?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&body)?;
    file.as_file().sync_all()?;
    file.persist(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::replica::test_support::{write, Pair};

    #[test]
    fn an_unreadable_state_file_is_an_error_and_counts_as_a_replica() {
        let pair = Pair::new();
        pair.on("replica", |_| {
            assert!(current().unwrap().is_none());
            assert!(!is_replica());
            write(&dir(), "state.json", "{");
            assert!(current().is_err());
            assert!(is_replica());
        });
    }

    #[test]
    fn a_written_state_is_read_back() {
        let pair = Pair::new();
        let source = SourceInfo {
            id: "i".into(),
            name: "desk".into(),
        };
        pair.on("replica", |_| {
            let state = ReplicaState {
                source: source.clone(),
                last_applied_at: 7,
            };
            write_json(&dir().join("state.json"), &state).unwrap();
        });
        pair.on("replica", |_| {
            let state = current().unwrap().unwrap();
            assert_eq!((state.source, state.last_applied_at), (source, 7));
            assert!(is_replica());
        });
    }
}
