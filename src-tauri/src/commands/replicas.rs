use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

use crate::core::error::AppError;
use crate::core::file_manager;
use crate::core::replica::plan::ReplaceChoice;
use crate::core::replica::remote::{self, NoAnswer, Replica, SyncReport, UnknownHost};
use crate::core::replica::state::{self, ReplicaStatus};
use crate::core::replica::tailscale::{self, Machine};
use crate::core::repo_lock::RepoLock;
use crate::core::skill_store::SkillStore;

/// The names of the machines this app is syncing now.
static SYNCING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn syncing() -> MutexGuard<'static, BTreeSet<String>> {
    SYNCING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks a machine as syncing until it is dropped, and tells the window.
struct Syncing(AppHandle, String);

impl Syncing {
    fn start(app: AppHandle, name: String) -> Result<Self, AppError> {
        if !syncing().insert(name.clone()) {
            return Err(AppError::invalid_input(format!(
                "{name} is already syncing"
            )));
        }
        let _ = app.emit("replicas-changed", ());
        Ok(Self(app, name))
    }
}

impl Drop for Syncing {
    fn drop(&mut self) {
        syncing().remove(&self.1);
        let _ = self.0.emit("replicas-changed", ());
    }
}

const POLL_INTERVAL: Duration = Duration::from_secs(4);
/// A change is sent when nothing else has changed for this long.
const SETTLED_MS: i64 = 8_000;
/// The wait when this side cannot read its list or note a sync.
const AFTER_PROBLEM: Duration = Duration::from_secs(60);

/// Keeps the machines that were synced before the same as this library.
pub fn start_auto_sync(app: AppHandle, store: Arc<SkillStore>) {
    tauri::async_runtime::spawn(async move {
        let mut seen = (String::new(), 0);
        loop {
            tokio::time::sleep(POLL_INTERVAL).await;
            let (app, store, last) = (app.clone(), store.clone(), seen.clone());
            let round = tauri::async_runtime::spawn_blocking(move || auto_sync(&app, &store, last));
            let problem = match round.await {
                Ok(Ok(now)) => {
                    seen = now;
                    continue;
                }
                Ok(Err(err)) => format!("{err:#}"),
                Err(err) => err.to_string(),
            };
            log::warn!("automatic sync: {problem}");
            tokio::time::sleep(AFTER_PROBLEM).await;
        }
    });
}

/// `seen` is the library at the last look, and since when it is like that.
fn auto_sync(
    app: &AppHandle,
    store: &SkillStore,
    seen: (String, i64),
) -> anyhow::Result<(String, i64)> {
    let now = chrono::Utc::now().timestamp_millis();
    let Some(library) = remote::library_to_sync(store)? else {
        return Ok(seen);
    };
    if library != seen.0 {
        return Ok((library, now));
    }
    let due = || -> anyhow::Result<Vec<Replica>> {
        let now = chrono::Utc::now().timestamp_millis();
        let mut replicas = remote::list(store)?;
        replicas.retain(|replica| replica.is_due(&library, now));
        Ok(replicas)
    };
    let is_still_due = |name: &str, target: &str| -> anyhow::Result<bool> {
        Ok(due()?.iter().any(|r| r.name == name && r.target == target))
    };
    let machines = due()?;
    if machines.is_empty()
        || (0..SETTLED_MS).contains(&(now - seen.1))
        // Something is changing the library now, and a sync could fail on it.
        || RepoLock::acquire("automatic sync").is_err()
    {
        return Ok(seen);
    }
    for Replica { name, target, .. } in machines {
        // The one before can take long. This one may have been synced, or
        // removed and added again, since.
        if !is_still_due(&name, &target)? {
            continue;
        }
        let Ok(_syncing) = Syncing::start(app.clone(), name.clone()) else {
            continue;
        };
        match remote::sync(store, &name, Some(&target), ReplaceChoice::default(), false) {
            Ok(done) => {
                if let Some(warning) = done.warning {
                    anyhow::bail!("{name}: {warning}");
                }
            }
            Err(err) => {
                log::info!("automatic sync: {name}: {err:#}");
                // After a failure that was noted, it has to wait.
                anyhow::ensure!(
                    !is_still_due(&name, &target)?,
                    "{name}: cannot note this sync"
                );
            }
        }
    }
    Ok(seen)
}

/// `not_found` means that the machine answers, but has no Skills Manager.
fn failed(err: anyhow::Error) -> AppError {
    let message = format!("{err:#}");
    match err.is::<NoAnswer>() {
        true => AppError::not_found(message),
        false => AppError::internal(message),
    }
}

#[derive(Serialize)]
pub struct ReplicaRow {
    #[serde(flatten)]
    replica: Replica,
    syncing: bool,
}

#[tauri::command]
pub async fn list_replicas(store: State<'_, Arc<SkillStore>>) -> Result<Vec<ReplicaRow>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let replicas = remote::list(&store).map_err(failed)?;
        let syncing = syncing();
        let rows = replicas.into_iter().map(|replica| ReplicaRow {
            syncing: syncing.contains(&replica.name),
            replica,
        });
        Ok(rows.collect())
    })
    .await?
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AddAnswer {
    /// Nothing was added. Ask the user, and call again with the fingerprint.
    UnknownHost {
        fingerprint: String,
    },
    Added {
        preview: Box<SyncReport>,
    },
}

#[tauri::command]
pub async fn add_replica(
    target: String,
    name: Option<String>,
    trusted: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<AddAnswer, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(fingerprint) = &trusted {
            remote::trust(&target, fingerprint).map_err(failed)?;
        }
        match remote::add(&store, &target, name.as_deref(), None, false) {
            Ok(preview) => Ok(AddAnswer::Added {
                preview: Box::new(preview),
            }),
            // Asking the same again would not help.
            Err(err) if trusted.is_none() && err.is::<UnknownHost>() => {
                let UnknownHost { fingerprint, .. } = err.downcast().map_err(failed)?;
                Ok(AddAnswer::UnknownHost { fingerprint })
            }
            Err(err) => Err(failed(err)),
        }
    })
    .await?
}

/// `replace` has the names of what the replica's own version gives way for.
#[tauri::command]
pub async fn sync_replica(
    name: String,
    target: String,
    mut replace: Vec<String>,
    dry_run: bool,
    app: AppHandle,
    store: State<'_, Arc<SkillStore>>,
) -> Result<SyncReport, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _syncing = match dry_run {
            true => None,
            false => Some(Syncing::start(app, name.clone())?),
        };
        if !replace.is_empty() {
            // One that is gone from this library since would refuse the others.
            let skills = store
                .get_all_skills()
                .map_err(failed)?
                .into_iter()
                .map(|s| s.name);
            let presets = store
                .get_all_scenarios()
                .map_err(failed)?
                .into_iter()
                .map(|s| s.name);
            let known: BTreeSet<String> = skills.chain(presets).collect();
            replace.retain(|name| known.contains(name));
        }
        let replace = ReplaceChoice {
            all: false,
            names: replace,
        };
        remote::sync(&store, &name, Some(&target), replace, dry_run).map_err(failed)
    })
    .await?
}

#[tauri::command]
pub async fn remove_replica(
    name: String,
    target: String,
    app: AppHandle,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let removed = remote::remove(&store, &name, Some(&target)).map_err(failed);
        // A refusal means the list on screen is old.
        let _ = app.emit("replicas-changed", ());
        removed.map(drop)
    })
    .await?
}

/// Whether this library is itself a replica, and of what.
#[tauri::command]
pub async fn get_replica_status(
    store: State<'_, Arc<SkillStore>>,
) -> Result<ReplicaStatus, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || state::status(&store, false).map_err(failed))
        .await?
}

/// Makes this library its own again. Returns what could not be finished.
#[tauri::command]
pub async fn leave_source(
    source: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Option<String>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        // Empty when the page could not read the source.
        let source = source.unwrap_or_default();
        let lost = state::leave(&store, Some(&source)).map_err(failed)?;
        Ok(lost.map(|lost| format!("{}: {}", lost.name, lost.message)))
    })
    .await?
}

#[tauri::command]
pub async fn open_saved_copies(store: State<'_, Arc<SkillStore>>) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let saved = state::status(&store, false).map_err(failed)?.saved_copies;
        let saved = saved.ok_or_else(|| AppError::not_found("there are no saved copies"))?;
        let status = file_manager::open_dir(&saved)?;
        match file_manager::exit_is_failure(status.success()) {
            true => Err(AppError::io(format!(
                "File manager exited with status: {status}"
            ))),
            false => Ok(()),
        }
    })
    .await?
}

#[tauri::command]
pub async fn list_tailscale_machines() -> Result<Vec<Machine>, AppError> {
    Ok(tauri::async_runtime::spawn_blocking(tailscale::machines).await?)
}

/// `address` with the user name `ssh` would use.
#[tauri::command]
pub async fn get_ssh_address(address: String) -> Result<String, AppError> {
    tauri::async_runtime::spawn_blocking(move || remote::with_user(&address).map_err(failed))
        .await?
}
