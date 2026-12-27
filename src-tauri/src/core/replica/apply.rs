//! Carries out a plan, one skill at a time, so that a stop at any point loses
//! nothing and the next apply finishes the job.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use super::files::{file_entry, same_files, FileMap};
use super::package::{Package, PresetEntry, SkillEntry};
use super::plan::{
    self, as_received, collides, exists, holds_reason, inside, occupant, places, read_records,
    scanned, skills_below, skills_by_path, Action, ItemStep, Places, Plan, ReplaceChoice,
};
use super::state::{self, ReceivedPreset, ReceivedSkill, ReplicaState};
use crate::core::audit_log::AuditDraft;
use crate::core::skill_store::{ScenarioRecord, SkillRecord, SkillStore};
use crate::core::sync_metadata::{self, path_key, relative_skill_path, SkillMetaFile};
use crate::core::{central_repo, content_hash, skill_metadata};

#[derive(Serialize)]
pub struct Failure {
    pub name: String,
    pub message: String,
}

#[derive(Serialize)]
pub struct ApplyReport {
    pub dry_run: bool,
    #[serde(flatten)]
    pub plan: Plan,
    pub saved_to: Option<PathBuf>,
    pub git_paused: bool,
    pub failed: Vec<Failure>,
}

/// Which skill's folder is in `.replica-work/old`.
#[derive(Serialize, Deserialize)]
struct Journal {
    old: String,
    new: Option<String>, // None when no folder takes its place
    local_id: String,
}

pub fn apply(
    store: &SkillStore,
    package: &Path,
    replace: &ReplaceChoice,
    dry_run: bool,
) -> Result<ApplyReport> {
    let package = Package::open(package)?;
    check_source(store, &package)?;
    if dry_run {
        return Ok(ApplyReport {
            dry_run,
            plan: plan::build(store, &package, replace)?,
            saved_to: None,
            git_paused: state::is_replica(),
            failed: Vec::new(),
        });
    }
    sync_metadata::with_repo_lock("apply replica package", || {
        // Another apply may have finished while this one waited.
        check_source(store, &package)?;
        apply_locked(store, &package, replace)
    })
}

/// A replica has one source, and is never its own.
fn check_source(store: &SkillStore, package: &Package) -> Result<()> {
    let source = &package.manifest.source;
    if let Some(state) = state::current()?.filter(|state| state.source.id != source.id) {
        bail!(
            "this library is a replica of {}, not of {}; run `replica leave` first",
            state.source.name,
            source.name
        );
    }
    ensure!(
        store.get_setting("replica_source_id")?.as_ref() != Some(&source.id),
        "this package was made on this machine; apply it on another one"
    );
    Ok(())
}

fn apply_locked(
    store: &SkillStore,
    package: &Package,
    replace: &ReplaceChoice,
) -> Result<ApplyReport> {
    let now = chrono::Local::now().format("%Y-%m-%d-%H%M%S").to_string();
    let saved = unused(&central_repo::base_dir().join("replica-saved").join(now))?;
    let interrupted = exists(&work_dir())?;
    if interrupted {
        recover(&saved)?;
        // The launch dropped the row of a skill whose folder was missing.
        sync_metadata::reindex_from_metadata_unlocked(store)?;
    }
    let plan = plan::build(store, package, replace)?;

    // Written first, so that even an interrupted first apply pauses Git.
    let state_file = state::dir().join("state.json");
    let mut state = ReplicaState {
        source: plan.source.clone(),
        last_applied_at: state::current()?.map_or(0, |state| state.last_applied_at),
    };
    state::write_json(&state_file, &state)?;
    // One skill's file alone would make a launch drop every other skill.
    if !sync_metadata::has_complete_skill_snapshot() {
        write_metadata(store)?;
    }

    let run = Run {
        store,
        package,
        root: central_repo::skills_dir(),
        saved,
    };
    let failed = run.all(&plan)?;

    let changed = |step: &ItemStep| step.action == Action::Delete || step.action.syncs();
    if interrupted
        || state.last_applied_at == 0
        || plan
            .skills
            .iter()
            .chain(&plan.presets)
            .any(|step| changed(step) && step.action != Action::Unchanged)
    {
        state.last_applied_at = chrono::Utc::now().timestamp_millis();
        state::write_json(&state_file, &state)?;
    }
    Ok(ApplyReport {
        dry_run: false,
        plan,
        saved_to: exists(&run.saved)?.then_some(run.saved),
        git_paused: state::is_replica(),
        failed,
    })
}

struct Run<'a> {
    store: &'a SkillStore,
    package: &'a Package,
    root: PathBuf,
    saved: PathBuf,
}

impl Run<'_> {
    /// Failing items are skipped and returned. An error means that a folder
    /// could not be put back, so nothing more may be touched.
    fn all(&self, plan: &Plan) -> Result<Vec<Failure>> {
        let manifest = &self.package.manifest;
        let mut failed = Vec::new();
        let mut note = |step: &ItemStep, err: anyhow::Error| {
            failed.push(Failure {
                name: step.name.clone(),
                message: format!("{err:#}"),
            })
        };

        // Before the skills: deleting one takes it out of its presets.
        for step in plan.presets.iter().filter(|step| step.save_copy) {
            self.save_presets(step)?;
        }
        reached("presets saved");

        // `plan.skills` is the manifest's skills in order, then the deleted ones.
        let entries = manifest.skills.iter().map(Some);
        for (entry, step) in entries.chain(std::iter::repeat(None)).zip(&plan.skills) {
            // Deployments of a deleted, renamed or replaced skill have to be
            // removed here: its folder and its rows are still in place.
            let done = match (&step.action, entry) {
                (Action::Conflict | Action::Unsupported, _) => continue,
                (Action::Delete, _) => self.delete_skill(step),
                (_, Some(entry)) => self.sync_skill(entry, step),
                (_, None) => continue,
            };
            if let Err(err) = done {
                note(step, err);
            }
            recover(&self.saved).with_context(|| format!("cannot put back '{}'", step.name))?;
        }

        let mut records = Vec::new();
        let entries = manifest.presets.iter().map(Some);
        for (entry, step) in entries.chain(std::iter::repeat(None)).zip(&plan.presets) {
            let done = match (&step.action, entry) {
                (Action::Conflict | Action::Unsupported, _) => continue,
                (Action::Delete, _) => self.delete_preset(&step.local_id).map(|_| None),
                (_, Some(entry)) => self.sync_preset(entry, step, plan).map(Some),
                (_, None) => continue,
            };
            match done {
                Ok(record) => records.push((step, record)),
                Err(err) => note(step, err),
            }
        }
        reached("preset rows");
        write_metadata(self.store)?;
        reached("preset metadata");
        for (step, record) in records {
            self.write_record("presets", &step.source_id, &step.local_id, record.as_ref())?;
        }
        Ok(failed)
    }

    fn sync_skill(&self, entry: &SkillEntry, step: &ItemStep) -> Result<()> {
        // A launch refuses a library that has skill folders but no skill in its
        // metadata, which a stop during the first swap would leave.
        let first = self.store.get_all_skills()?.is_empty();
        let had_metadata = sync_metadata::metadata_exists();
        if first {
            self.write_skill_rows(entry, step)?;
        }
        let done = self.sync_folder_and_rows(entry, step);
        let synced = || {
            let disk = scanned(&self.root.join(&entry.path)).ok().flatten();
            disk.is_some_and(|disk| same_files(&disk.files, &entry.files))
        };
        if first && done.is_err() && !synced() {
            self.store.delete_skill(&step.local_id)?;
            if had_metadata {
                write_metadata(self.store)?;
            } else {
                fs::remove_dir_all(sync_metadata::metadata_dir())?;
            }
        }
        done
    }

    fn sync_folder_and_rows(&self, entry: &SkillEntry, step: &ItemStep) -> Result<()> {
        let records: Vec<ReceivedSkill> = read_records("skills")?;
        let record = records
            .iter()
            .find(|r| r.source_id == entry.id)
            .or_else(|| records.iter().find(|r| r.local_id == step.local_id));

        // What gives way at the new path, and the skill's own folder if it is
        // elsewhere. Both are found now: on a disk that ignores case, the new
        // folder can look like either.
        let rows = skills_by_path(self.store)?;
        let there = occupant(&self.root, &entry.path)?;
        let Places { home, left } = places(&self.root, &rows, &step.local_id, record, entry)?;
        let below = |inner: &str, outer: &str| inside(&path_key(inner), &path_key(outer));
        let (old, left) = match (there.clone(), home.clone()) {
            (None, home) => (home, None),
            (Some(there), Some(home)) if there == home => (Some(there), left),
            (Some(there), Some(home)) if below(&there, &home) => (Some(home), None),
            (Some(there), Some(home)) if below(&home, &there) => (Some(there), None),
            both => both,
        };

        let in_place = matches!(step.action, Action::Unchanged | Action::Adopt)
            && old.as_ref() == Some(&entry.path)
            && home.as_ref().map_or(true, |home| *home == entry.path);
        if !in_place {
            self.check_parent(&entry.path)?;
            // Ignored files of another skill inside its folder are not its own.
            let key = path_key(&entry.path);
            let other = rows
                .iter()
                .any(|(at, skill)| *at == key && skill.id != step.local_id)
                && home.as_ref().is_some_and(|h| below(&entry.path, h));
            let kept_from = home.as_ref().or(there.as_ref());
            self.build(entry, kept_from.map(String::as_str), other)?;
            reached("built");
            if let Some(old) = &old {
                self.take_out(old, Some(&entry.path), &step.local_id)?;
            }
            reached("first rename");
            let place = self.root.join(&entry.path);
            fs::create_dir_all(place.parent().context("skill path has no folder")?)?;
            fs::rename(work_dir().join("new"), &place)
                .with_context(|| format!("cannot write {}", place.display()))?;
            reached("second rename");
            if let Some(old) = &old {
                self.dispose(old, step.save_copy, record, Some(entry))?;
            }
            reached("old folder");
        }

        self.write_skill_rows(entry, step)?;
        // Only now: until the row has its new path, a launch needs this folder.
        if let Some(left) = &left {
            self.take_out(left, None, &step.local_id)?;
            reached("received folder");
            self.dispose(left, step.save_copy, record, None)?;
        }
        let received = ReceivedSkill {
            source_id: entry.id.clone(),
            local_id: step.local_id.clone(),
            path: entry.path.clone(),
            files: entry.files.clone(),
            links: Vec::new(), // no package sends any
        };
        self.write_record("skills", &entry.id, &step.local_id, Some(&received))?;
        reached("record");
        match step.action {
            Action::Add => self.audit("install", step),
            Action::Update | Action::Replace => self.audit("update", step),
            _ => {}
        }
        Ok(())
    }

    /// Puts the incoming files in `.replica-work/new`, then the ignored paths
    /// of `from` that do not collide with one. `other` tells that the new
    /// path is inside `from`, and that a different skill is there.
    fn build(&self, entry: &SkillEntry, from: Option<&str>, other: bool) -> Result<()> {
        let new = work_dir().join("new");
        fs::create_dir_all(&new)?;
        for (relative, file) in &entry.files {
            let to = new.join(relative);
            fs::create_dir_all(to.parent().context("file has no folder")?)?;
            fs::copy(self.package.file(&file.sha256), &to)
                .with_context(|| format!("cannot write {relative}"))?;
            #[cfg(unix)]
            set_executable(&to, file.executable)?;
        }
        let Some(from) = from else {
            return Ok(());
        };
        let folder = self.root.join(from);
        let Some(disk) = scanned(&folder)? else {
            return Ok(());
        };
        let place = path_key(&entry.path);
        for path in disk.kept {
            let at = path_key(&format!("{from}/{path}"));
            let others = other && (at == place || inside(&at, &place) || inside(&place, &at));
            if others || collides(std::slice::from_ref(&path), &entry.files) {
                continue;
            }
            let parents: Vec<&Path> = Path::new(&path).ancestors().skip(1).collect();
            for parent in parents.iter().rev() {
                copy_dir(&folder.join(parent), &new.join(parent))?;
            }
            copy_tree(&folder.join(&path), &new.join(&path))
                .with_context(|| format!("cannot keep {path}"))?;
        }
        Ok(())
    }

    /// Moves a skill's folder to `.replica-work/old`, after noting where it was.
    /// Refuses a folder that holds another skill, unless that one gives way.
    fn take_out(&self, old: &str, new: Option<&str>, local_id: &str) -> Result<()> {
        let rows = skills_by_path(self.store)?;
        let replaced = new.map(path_key);
        for (at, skill) in skills_below(&rows, old, local_id) {
            ensure!(replaced.as_ref() == Some(at), holds_reason(skill));
        }
        let folder = self.root.join(old);
        let real = fs::canonicalize(&folder)
            .with_context(|| format!("cannot read {}", folder.display()))?;
        let root = fs::canonicalize(&self.root)?;
        ensure!(
            !fs::symlink_metadata(&folder)?.is_symlink() && real != root && real.starts_with(&root),
            "{} is a link, or leads out of the library; it was left alone",
            folder.display()
        );
        let journal = Journal {
            old: old.to_string(),
            new: new.map(str::to_string),
            local_id: local_id.to_string(),
        };
        state::write_json(&work_dir().join("journal.json"), &journal)?;
        fs::rename(&folder, work_dir().join("old"))
            .with_context(|| format!("cannot move {}", folder.display()))?;
        // Lets a renamed parent folder take its new spelling.
        remove_empty_parents(&self.root, &folder);
        Ok(())
    }

    /// Refuses a path whose folders lead out of the library.
    fn check_parent(&self, path: &str) -> Result<()> {
        let place = self.root.join(path);
        for parent in place.ancestors().skip(1) {
            if exists(parent)? {
                ensure!(
                    fs::canonicalize(parent)?.starts_with(fs::canonicalize(&self.root)?),
                    "{} leads out of the library",
                    parent.display()
                );
                break;
            }
        }
        Ok(())
    }

    /// Deletes `.replica-work/old`, or saves it if it holds anything that was
    /// not received and is not in the new folder either. It is read again, for
    /// what changed since the plan.
    fn dispose(
        &self,
        path: &str,
        save_copy: bool,
        record: Option<&ReceivedSkill>,
        new: Option<&SkillEntry>,
    ) -> Result<()> {
        let old = work_dir().join("old");
        let incoming = |files: &FileMap| new.is_some_and(|new| same_files(files, &new.files));
        // A folder that cannot be read is saved as well.
        let known = !save_copy
            && scanned(&old).ok().flatten().is_some_and(|disk| {
                (record.is_some_and(|r| as_received(&disk, r))
                    || (incoming(&disk.files) && disk.links.is_empty()))
                    && disk.kept.iter().all(|kept| {
                        new.is_some_and(|new| {
                            same_tree(&old.join(kept), &self.root.join(&new.path).join(kept))
                        })
                    })
            });
        if known && fs::remove_dir_all(&old).is_ok() {
            return Ok(());
        }
        save(&old, &self.saved.join("skills").join(path))
    }

    fn delete_skill(&self, step: &ItemStep) -> Result<()> {
        let records: Vec<ReceivedSkill> = read_records("skills")?;
        let record = records
            .iter()
            .find(|r| r.source_id == step.source_id)
            .context("its record is gone")?;
        let key = path_key(&record.path);
        let folder = exists(&self.root.join(&record.path))?;
        let mut foreign = false;
        let mut own = false;
        for skill in self.store.get_all_skills()? {
            let here = relative_skill_path(&skill.central_path).is_ok_and(|p| path_key(&p) == key);
            if skill.id == record.local_id {
                // A row that moved on to another folder is no longer the source's.
                own = here || !exists(Path::new(&skill.central_path))?;
            } else {
                foreign |= here;
            }
        }
        if folder && !foreign {
            self.take_out(&record.path, None, &record.local_id)?;
            reached("first rename");
            self.dispose(&record.path, step.save_copy, Some(record), None)?;
            reached("old folder");
        }
        if own {
            self.store.delete_skill(&record.local_id)?;
        }
        reached("skill row");
        write_metadata(self.store)?;
        reached("metadata");
        self.write_record::<ReceivedSkill>("skills", &step.source_id, &step.local_id, None)?;
        reached("record");
        self.audit("remove", step);
        Ok(())
    }

    /// The row, then the tags, then the metadata. Writes only what differs.
    fn write_skill_rows(&self, entry: &SkillEntry, step: &ItemStep) -> Result<()> {
        let id = &step.local_id;
        let folder = self.root.join(&entry.path);
        // Two metadata files with one path stop the next launch, so the skill
        // this one replaces leaves the metadata first.
        let key = path_key(&entry.path);
        let mut replaced = false;
        for skill in self.store.get_all_skills()? {
            let here = relative_skill_path(&skill.central_path).is_ok_and(|p| path_key(&p) == key);
            if here && skill.id != *id {
                self.store.delete_skill(&skill.id)?;
                replaced = true;
            }
        }
        if replaced {
            write_metadata(self.store)?;
            reached("replaced row");
        }

        let previous = self.store.get_skill_by_id(id)?;
        let checked = previous.as_ref().filter(|p| {
            p.source_type == entry.source_type
                && p.source_ref == entry.source_ref
                && p.source_subpath == entry.source_subpath
                && p.source_branch == entry.source_branch
                && p.source_revision == entry.source_revision
        });
        let now = chrono::Utc::now().timestamp_millis();
        let mut row = SkillRecord {
            id: id.clone(),
            name: entry.name.clone(),
            description: skill_metadata::parse_skill_md(&folder).description,
            source_type: entry.source_type.clone(),
            source_ref: entry.source_ref.clone(),
            source_ref_resolved: checked.and_then(|p| p.source_ref_resolved.clone()),
            source_subpath: entry.source_subpath.clone(),
            source_branch: entry.source_branch.clone(),
            source_revision: entry.source_revision.clone(),
            remote_revision: checked.and_then(|p| p.remote_revision.clone()),
            central_path: folder.to_string_lossy().into_owned(),
            content_hash: Some(content_hash::hash_directory(&folder)?),
            enabled: entry.enabled,
            created_at: previous.as_ref().map_or(now, |p| p.created_at),
            updated_at: previous.as_ref().map_or(now, |p| p.updated_at),
            status: "ok".to_string(),
            update_status: checked.map_or("unknown".to_string(), |p| p.update_status.clone()),
            last_checked_at: checked.and_then(|p| p.last_checked_at),
            last_check_error: checked.and_then(|p| p.last_check_error.clone()),
        };
        if serde_json::to_value(&previous)? != serde_json::to_value(&row)? {
            row.updated_at = now;
            self.store.upsert_skill(&row)?;
        }
        reached("skill row");

        let mut tags = self.store.get_tags_map()?.remove(id).unwrap_or_default();
        tags.sort();
        if tags != entry.tags {
            self.store.set_tags_for_skill(id, &entry.tags)?;
        }
        reached("tags");
        sync_metadata::ensure_skill_metadata_unlocked(self.store, id)?;
        reached("metadata");
        Ok(())
    }

    /// Writes `replica/<kind>/<source_id>.json`, or removes it for None. Other
    /// records of the same local item go first: one that outlived the new one
    /// would tell the next apply to delete the item.
    fn write_record<T: Serialize>(
        &self,
        kind: &str,
        source_id: &str,
        local_id: &str,
        record: Option<&T>,
    ) -> Result<()> {
        let file = |id: &str| state::dir().join(kind).join(format!("{id}.json"));
        if record.is_some() {
            let others: Vec<String> = match kind {
                "skills" => read_records::<ReceivedSkill>(kind)?
                    .into_iter()
                    .filter(|r| r.local_id == local_id)
                    .map(|r| r.source_id)
                    .collect(),
                _ => read_records::<ReceivedPreset>(kind)?
                    .into_iter()
                    .filter(|r| r.local_id == local_id)
                    .map(|r| r.preset.id)
                    .collect(),
            };
            for other in others.iter().filter(|other| *other != source_id) {
                fs::remove_file(file(other))?;
                reached("old record");
            }
        }
        match record {
            Some(record) => state::write_json(&file(source_id), record),
            None if exists(&file(source_id))? => Ok(fs::remove_file(file(source_id))?),
            None => Ok(()),
        }
    }

    /// Saves every local preset that `step` changes or deletes.
    fn save_presets(&self, step: &ItemStep) -> Result<()> {
        let touched = |preset: &ScenarioRecord| {
            preset.id == step.local_id
                || (step.action != Action::Delete && preset.name == step.name)
        };
        for preset in self.store.get_all_scenarios()?.into_iter().filter(touched) {
            // By name: a member may be deleted by this very apply.
            let skills = self.store.get_skills_for_scenario(&preset.id)?;
            let copy = PresetEntry {
                skills: skills.into_iter().map(|skill| skill.name).collect(),
                id: preset.id,
                name: preset.name,
                description: preset.description,
                icon: preset.icon,
                sort_order: preset.sort_order,
            };
            let name = skill_metadata::sanitize_skill_name(&copy.name.replace(['/', '\\'], "_"))
                .unwrap_or_else(|| "preset".to_string());
            let file = self.saved.join("presets").join(format!("{name}.json"));
            state::write_json(&unused(&file)?, &copy)?;
        }
        Ok(())
    }

    /// Returns what was written, to be recorded once the metadata has it.
    fn sync_preset(
        &self,
        entry: &PresetEntry,
        step: &ItemStep,
        plan: &Plan,
    ) -> Result<ReceivedPreset> {
        let id = &step.local_id;
        let presets = self.store.get_all_scenarios()?;
        for other in presets
            .iter()
            .filter(|p| p.name == entry.name && p.id != *id)
        {
            self.delete_preset(&other.id)?;
        }
        match presets.iter().find(|p| p.id == *id) {
            Some(p) if same_details(p, entry) => {}
            Some(_) => self.store.update_scenario(
                id,
                &entry.name,
                entry.description.as_deref(),
                entry.icon.as_deref(),
            )?,
            None => {
                let now = chrono::Utc::now().timestamp_millis();
                self.store.insert_scenario(&ScenarioRecord {
                    id: id.clone(),
                    name: entry.name.clone(),
                    description: entry.description.clone(),
                    icon: entry.icon.clone(),
                    sort_order: entry.sort_order,
                    created_at: now,
                    updated_at: now,
                })?
            }
        }

        let mut skills = Vec::new();
        for member in entry.skills.iter().filter_map(|id| plan.members.get(id)) {
            // A skill that failed to sync may have no row.
            if self.store.get_skill_by_id(member)?.is_some() {
                skills.push(member.clone());
            }
        }
        let current = self.store.get_skill_ids_for_scenario(id)?;
        if current != skills {
            for gone in current.iter().filter(|skill| !skills.contains(skill)) {
                self.store.remove_skill_from_scenario(id, gone)?;
            }
            for skill in &skills {
                self.store.add_skill_to_scenario(id, skill)?;
            }
            self.store.reorder_scenario_skills(id, &skills)?;
        }
        Ok(ReceivedPreset {
            local_id: id.clone(),
            preset: PresetEntry {
                skills,
                ..entry.clone()
            },
        })
    }

    fn delete_preset(&self, id: &str) -> Result<Option<ReceivedPreset>> {
        if self.store.get_active_scenario_id()?.as_deref() == Some(id) {
            self.store.clear_active_scenario()?;
        }
        self.store.delete_scenario(id)?;
        Ok(None)
    }

    fn audit(&self, action: &str, step: &ItemStep) {
        let source = &self.package.manifest.source.name;
        self.store.log_audit(
            AuditDraft::new(action)
                .skill(&step.local_id, &step.name)
                .detail(format!("synced from {source}"))
                .ok(),
        );
    }
}

/// Puts back or saves the folder a stopped apply left in `.replica-work`.
/// Never deletes it.
pub(super) fn recover(saved: &Path) -> Result<()> {
    let work = work_dir();
    let old = work.join("old");
    let note = work.join("journal.json");
    // Without a readable journal, saving `old` is all that is left to do.
    let journal: Option<Journal> = fs::read(&note)
        .ok()
        .and_then(|body| serde_json::from_slice(&body).ok());
    match &journal {
        Some(journal) => recover_folder(&work, journal, saved)?,
        None if exists(&old)? => save(&old, &saved.join("skills").join("unknown"))?,
        None => {}
    }
    if exists(&work)? {
        // First, as it says nothing true once `new` is gone.
        if exists(&note)? {
            fs::remove_file(&note)?;
        }
        fs::remove_dir_all(&work).with_context(|| format!("cannot remove {}", work.display()))?;
    }
    Ok(())
}

fn recover_folder(work: &Path, journal: &Journal, saved: &Path) -> Result<()> {
    let root = central_repo::skills_dir();
    let old = work.join("old");
    let was = root.join(&journal.old);
    let place = root.join(journal.new.as_ref().unwrap_or(&journal.old));
    let placed = exists(&place)?;
    if let Some(new) = &journal.new {
        // The skill is at its new path, so its metadata must not say the old
        // one: a launch would drop its row, and with it its own presets.
        if placed && !exists(&work.join("new"))? {
            move_metadata(journal, new)?;
        }
    }
    if !exists(&old)? {
        return Ok(());
    }
    if !placed {
        // The new path may be inside the old one.
        remove_empty_parents(&root, &place);
        if !exists(&was)? {
            fs::create_dir_all(was.parent().context("skill path has no folder")?)?;
            return fs::rename(&old, &was)
                .with_context(|| format!("cannot put back {}", was.display()));
        }
    }
    save(&old, &saved.join("skills").join(&journal.old))
}

/// Tells the metadata that the skill moved from the old folder to `new`.
fn move_metadata(journal: &Journal, new: &str) -> Result<()> {
    let folder = sync_metadata::metadata_dir().join("skills");
    let read = |file: &Path| -> Option<SkillMetaFile> {
        serde_json::from_slice(&fs::read(file).ok()?).ok()
    };
    let own = folder.join(format!("{}.json", journal.local_id));
    let (was, key) = (path_key(&journal.old), path_key(new));
    let Some(mut meta) = read(&own).filter(|meta| {
        let at = path_key(&meta.path);
        meta.path != new && (at == was || inside(&at, &was))
    }) else {
        return Ok(());
    };
    // Two files with one path stop the next launch, so the skill that gave way
    // goes first.
    for file in fs::read_dir(&folder)? {
        let file = file?.path();
        if file != own && read(&file).is_some_and(|other| path_key(&other.path) == key) {
            fs::remove_file(&file)?;
        }
    }
    meta.path_key = key;
    meta.path = new.to_string();
    state::write_json(&own, &meta)
}

fn work_dir() -> PathBuf {
    central_repo::skills_dir().join(".replica-work")
}

/// An empty library without metadata stays without: the next launch refuses
/// metadata that lists no skill beside folders it does not know.
fn write_metadata(store: &SkillStore) -> Result<()> {
    if sync_metadata::metadata_exists() || !store.get_all_skills()?.is_empty() {
        sync_metadata::write_all_from_db_unlocked(store)?;
    }
    Ok(())
}

fn same_details(local: &ScenarioRecord, entry: &PresetEntry) -> bool {
    local.name == entry.name && local.description == entry.description && local.icon == entry.icon
}

fn lossy(part: Option<&OsStr>) -> Cow<'_, str> {
    part.unwrap_or_default().to_string_lossy()
}

/// `path`, or the first of `path-2`, `path-3`... that does not exist.
fn unused(path: &Path) -> Result<PathBuf> {
    let is_json = path.extension().is_some_and(|e| e == "json");
    let mut free = path.to_path_buf();
    let mut count = 1;
    while exists(&free)? {
        count += 1;
        free.set_file_name(match is_json {
            true => format!("{}-{count}.json", lossy(path.file_stem())),
            false => format!("{}-{count}", lossy(path.file_name())),
        });
    }
    Ok(free)
}

/// Moves `from` to `to`, or beside it if something is there.
fn save(from: &Path, to: &Path) -> Result<()> {
    let to = unused(to)?;
    let parent = to.parent().context("saved copy has no folder")?;
    fs::create_dir_all(parent).with_context(|| format!("cannot write {}", parent.display()))?;
    if fs::rename(from, &to).is_ok() {
        return Ok(());
    }
    move_across_disks(from, &to).with_context(|| format!("cannot save {}", to.display()))
}

/// `to` appears only once the copy is whole.
fn move_across_disks(from: &Path, to: &Path) -> Result<()> {
    let partial = unused(&to.with_extension("partial"))?;
    copy_tree(from, &partial)?;
    fs::rename(&partial, to)?;
    if fs::symlink_metadata(from)?.is_dir() {
        fs::remove_dir_all(from)?;
    } else {
        fs::remove_file(from)?;
    }
    Ok(())
}

/// Creates `to` with the permissions of `from`, before anything private goes in.
/// The owner can always write, or the folder could not be filled or removed.
fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(from)?.permissions().mode();
        fs::set_permissions(to, fs::Permissions::from_mode(mode | 0o700))?;
    }
    #[cfg(not(unix))]
    let _ = from;
    Ok(())
}

/// Copies links as links. Skips sockets and pipes: reading one would hang.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    let kind = fs::symlink_metadata(from)?.file_type();
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    if kind.is_symlink() {
        central_repo::copy_symlink(from, to)?;
    } else if kind.is_dir() {
        copy_dir(from, to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else if kind.is_file() {
        fs::copy(from, to)?;
    }
    Ok(())
}

/// Whether everything in `a` is the same in `b`. False if either is unreadable.
fn same_tree(a: &Path, b: &Path) -> bool {
    let compare = || -> Result<bool> {
        let kind = fs::symlink_metadata(a)?.file_type();
        let other = fs::symlink_metadata(b)?.file_type();
        if kind.is_symlink() {
            return Ok(other.is_symlink() && fs::read_link(a)? == fs::read_link(b)?);
        }
        if kind.is_dir() && other.is_dir() {
            for entry in fs::read_dir(a)? {
                let entry = entry?;
                if !same_tree(&entry.path(), &b.join(entry.file_name())) {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        Ok(kind.is_file() && other.is_file() && file_entry(a)? == file_entry(b)?)
    };
    compare().unwrap_or(false)
}

/// Removes the folders above `path` that are empty, up to `root`.
fn remove_empty_parents(root: &Path, path: &Path) {
    for parent in path.ancestors().skip(1) {
        if parent == root || !parent.starts_with(root) || fs::remove_dir(parent).is_err() {
            break;
        }
    }
}

/// Windows does not say whether a file is executable, so a script counts as one.
#[cfg(unix)]
fn set_executable(file: &Path, executable: Option<bool>) -> Result<()> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let executable = match executable {
        Some(executable) => executable,
        None => {
            let mut start = Vec::new();
            fs::File::open(file)?.take(2).read_to_end(&mut start)?;
            start == b"#!"
        }
    };
    if executable {
        let mode = fs::metadata(file)?.permissions().mode();
        fs::set_permissions(file, fs::Permissions::from_mode(mode | 0o111))?;
    }
    Ok(())
}

#[cfg(test)]
type Hook = Box<dyn FnMut(&str)>;

#[cfg(test)]
thread_local! {
    /// Called at each point where a test can stop an apply or step in.
    static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn reached(point: &str) {
    HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(point)
        }
    });
}

#[cfg(not(test))]
fn reached(_: &str) {}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::rc::Rc;

    use super::*;
    use crate::core::replica::test_support::{write, Pair};

    const V1: &[(&str, &str)] = &[("SKILL.md", "v1"), (".gitignore", ".env\n")];

    /// Clears the hook even when a test fails, as threads can be reused.
    struct Hooked;

    impl Drop for Hooked {
        fn drop(&mut self) {
            HOOK.with(|hook| hook.borrow_mut().take());
        }
    }

    fn hook(f: impl FnMut(&str) + 'static) -> Hooked {
        HOOK.with(|hook| *hook.borrow_mut() = Some(Box::new(f)));
        Hooked
    }

    fn all() -> ReplaceChoice {
        ReplaceChoice {
            all: true,
            names: Vec::new(),
        }
    }

    fn run(pair: &Pair, package: &Path, replace: &ReplaceChoice, dry_run: bool) -> ApplyReport {
        pair.on("replica", |store| {
            apply(store, package, replace, dry_run).unwrap()
        })
    }

    /// Packs the source and applies it, expecting no failure.
    fn sync(pair: &Pair) -> ApplyReport {
        sync_with(pair, &ReplaceChoice::default())
    }

    fn sync_with(pair: &Pair, replace: &ReplaceChoice) -> ApplyReport {
        let report = run(pair, &pair.package(), replace, false);
        assert_eq!(messages(&report), [""; 0]);
        report
    }

    fn messages(report: &ApplyReport) -> Vec<String> {
        let failed = report.failed.iter();
        failed
            .map(|f| format!("{}: {}", f.name, f.message))
            .collect()
    }

    /// Applies the source's package, and stops dead at `point`.
    fn stop_at(pair: &Pair, package: &Path, point: &'static str) {
        let _hooked = hook(move |at| {
            if at == point {
                panic!("stopped at {at}")
            }
        });
        let stopped = catch_unwind(AssertUnwindSafe(|| {
            pair.on("replica", |store| {
                drop(apply(store, package, &all(), false))
            })
        }));
        assert!(stopped.is_err(), "never reached '{point}'");
    }

    fn base(pair: &Pair) -> PathBuf {
        pair.library("replica").parent().unwrap().to_path_buf()
    }

    /// Every file and link below `root` with its contents, without what a
    /// launch or a lock writes.
    fn tree(root: &Path) -> Vec<(String, String)> {
        let mut found = Vec::new();
        for entry in walkdir::WalkDir::new(root).sort_by_file_name() {
            let Ok(entry) = entry else { continue };
            let name = entry.path().strip_prefix(root).unwrap();
            let name = name.to_string_lossy().replace('\\', "/");
            if entry.file_type().is_dir() || name.contains(".db") || name.contains("lock") {
                continue;
            }
            let body = fs::read(entry.path()).unwrap_or_default();
            found.push((name, String::from_utf8_lossy(&body).into_owned()));
        }
        found
    }

    fn files(pair: &Pair, name: &str) -> Vec<(String, String)> {
        tree(&pair.library("replica").join(name))
    }

    /// Saved files of every apply, below their dated folder.
    fn saved(pair: &Pair) -> Vec<(String, String)> {
        tree(&base(pair).join("replica-saved"))
            .into_iter()
            .map(|(name, body)| (name.split_once('/').unwrap().1.to_string(), body))
            .collect()
    }

    fn owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut files: Vec<_> = files
            .iter()
            .map(|(name, body)| (name.to_string(), body.to_string()))
            .collect();
        files.sort();
        files
    }

    /// Path and id of every skill row.
    fn rows(pair: &Pair) -> Vec<(String, String)> {
        pair.on("replica", |store| {
            let mut rows: Vec<_> = store
                .get_all_skills()
                .unwrap()
                .into_iter()
                .map(|s| (relative_skill_path(&s.central_path).unwrap(), s.id))
                .collect();
            rows.sort();
            rows
        })
    }

    fn row_paths(pair: &Pair) -> Vec<String> {
        rows(pair).into_iter().map(|(path, _)| path).collect()
    }

    fn edit(pair: &Pair, machine: &str, name: &str, file: &str, body: &str) {
        write(&pair.library(machine).join(name), file, body);
    }

    fn remove_on_source(pair: &Pair, id: &str) {
        pair.on("source", |store| {
            let skill = store.get_skill_by_id(id).unwrap().unwrap();
            fs::remove_dir_all(&skill.central_path).unwrap();
            store.delete_skill(id).unwrap();
            sync_metadata::write_all_from_db(store).unwrap();
        });
    }

    fn move_skill(pair: &Pair, machine: &str, id: &str, to: &str) {
        pair.on(machine, |store| {
            let mut skill = store.get_skill_by_id(id).unwrap().unwrap();
            let place = pair.library(machine).join(to);
            fs::create_dir_all(place.parent().unwrap()).unwrap();
            fs::rename(&skill.central_path, &place).unwrap();
            skill.central_path = place.to_string_lossy().into_owned();
            store.upsert_skill(&skill).unwrap();
            sync_metadata::write_all_from_db(store).unwrap();
        });
    }

    fn preset(pair: &Pair, machine: &str, id: &str, name: &str, skills: &[&str]) {
        pair.on(machine, |store| {
            store
                .insert_scenario(&ScenarioRecord {
                    id: id.to_string(),
                    name: name.to_string(),
                    description: None,
                    icon: None,
                    sort_order: 5,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            for skill in skills {
                store.add_skill_to_scenario(id, skill).unwrap();
            }
            store
                .reorder_scenario_skills(
                    id,
                    &skills.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                )
                .unwrap();
            sync_metadata::write_all_from_db(store).unwrap();
        });
    }

    /// Name, id and members of every preset but "Default".
    fn presets(pair: &Pair) -> Vec<(String, String, Vec<String>)> {
        pair.on("replica", |store| {
            let mut found: Vec<_> = store
                .get_all_scenarios()
                .unwrap()
                .into_iter()
                .filter(|p| p.name != "Default")
                .map(|p| {
                    let skills = store.get_skill_ids_for_scenario(&p.id).unwrap();
                    (p.name, p.id, skills)
                })
                .collect();
            found.sort();
            found
        })
    }

    fn records(pair: &Pair) -> Vec<ReceivedSkill> {
        pair.on("replica", |_| read_records("skills").unwrap())
    }

    fn actions(report: &ApplyReport) -> Vec<Action> {
        report
            .plan
            .skills
            .iter()
            .map(|s| s.action.clone())
            .collect()
    }

    #[test]
    fn each_row_of_the_sync_table_on_disk() {
        type Setup = fn(&Pair);
        struct Case {
            name: &'static str,
            setup: Setup,
            replace: bool,
            on_disk: &'static [(&'static str, &'static str)],
            saved: &'static [(&'static str, &'static str)],
        }
        fn synced(p: &Pair) -> String {
            let id = p.skill("source", "s", V1);
            sync(p);
            id
        }
        fn differing(p: &Pair) {
            p.skill("source", "s", V1);
            p.skill("replica", "s", &[("SKILL.md", "mine")]);
        }
        const CHANGED: &[(&str, &str)] = &[("SKILL.md", "v2"), (".gitignore", ".env\n")];
        const EDITED: &[(&str, &str)] = &[
            ("skills/s/SKILL.md", "mine"),
            ("skills/s/.gitignore", ".env\n"),
        ];
        let case = |name, setup, replace, on_disk, saved| Case {
            name,
            setup,
            replace,
            on_disk,
            saved,
        };
        let cases = [
            case(
                "missing",
                |p| drop(p.skill("source", "s", V1)),
                false,
                V1,
                &[],
            ),
            case(
                "source changed",
                |p| {
                    synced(p);
                    edit(p, "source", "s", "SKILL.md", "v2");
                },
                false,
                CHANGED,
                &[],
            ),
            case(
                "both changed",
                |p| {
                    synced(p);
                    edit(p, "source", "s", "SKILL.md", "v2");
                    edit(p, "replica", "s", "SKILL.md", "mine");
                },
                false,
                CHANGED,
                EDITED,
            ),
            case(
                "edited",
                |p| {
                    synced(p);
                    edit(p, "replica", "s", "SKILL.md", "mine");
                },
                false,
                V1,
                EDITED,
            ),
            case(
                "identical",
                |p| {
                    p.skill("source", "s", V1);
                    p.skill("replica", "s", V1);
                },
                false,
                V1,
                &[],
            ),
            case("different", differing, false, &[("SKILL.md", "mine")], &[]),
            case(
                "chosen",
                differing,
                true,
                V1,
                &[("skills/s/SKILL.md", "mine")],
            ),
            case(
                "deleted",
                |p| {
                    let id = synced(p);
                    remove_on_source(p, &id);
                },
                false,
                &[],
                &[],
            ),
            case(
                "deleted, edited",
                |p| {
                    let id = synced(p);
                    remove_on_source(p, &id);
                    edit(p, "replica", "s", "SKILL.md", "mine");
                },
                false,
                &[],
                EDITED,
            ),
            case(
                "deleted, with .env",
                |p| {
                    let id = synced(p);
                    remove_on_source(p, &id);
                    edit(p, "replica", "s", ".env", "secret");
                },
                false,
                &[],
                &[
                    ("skills/s/SKILL.md", "v1"),
                    ("skills/s/.gitignore", ".env\n"),
                    ("skills/s/.env", "secret"),
                ],
            ),
            case(
                "folder removed here",
                |p| {
                    synced(p);
                    fs::remove_dir_all(p.library("replica").join("s")).unwrap();
                },
                false,
                V1,
                &[],
            ),
        ];
        for case in cases {
            let pair = Pair::new();
            pair.skill("source", "other", &[("SKILL.md", "o")]);
            (case.setup)(&pair);
            let replace = ReplaceChoice {
                all: case.replace,
                names: Vec::new(),
            };
            let report = sync_with(&pair, &replace);
            let paths: &[&str] = match case.on_disk {
                [] => &["other"],
                _ => &["other", "s"],
            };
            assert_eq!(row_paths(&pair), paths, "{}", case.name);
            assert_eq!(files(&pair, "s"), owned(case.on_disk), "{}", case.name);
            assert_eq!(saved(&pair), owned(case.saved), "{}", case.name);
            let copies = !case.saved.is_empty();
            assert_eq!(report.saved_to.is_some(), copies, "{}", case.name);
            assert!(report.git_paused);
            assert!(!pair.library("replica").join(".replica-work").exists());
        }
    }

    #[test]
    fn a_skill_never_received_is_left_alone() {
        let pair = Pair::new();
        pair.skill("source", "s", V1);
        let mine = pair.skill("replica", "mine", &[("SKILL.md", "m")]);
        sync(&pair);
        assert!(rows(&pair).contains(&("mine".into(), mine)));
        assert_eq!(files(&pair, "mine"), owned(&[("SKILL.md", "m")]));
    }

    #[test]
    fn an_env_file_survives_an_update() {
        let pair = Pair::new();
        pair.skill(
            "source",
            "s",
            &[("SKILL.md", "v1"), (".gitignore", ".env\nlogs/\n")],
        );
        sync(&pair);
        edit(&pair, "replica", "s", ".env", "secret");
        edit(&pair, "replica", "s", "logs/deep/a.log", "log");
        edit(&pair, "source", "s", "SKILL.md", "v2");
        assert!(sync(&pair).saved_to.is_none());
        let disk = files(&pair, "s");
        assert!(disk.contains(&(".env".into(), "secret".into())));
        assert!(disk.contains(&("logs/deep/a.log".into(), "log".into())));
        assert!(disk.contains(&("SKILL.md".into(), "v2".into())));
    }

    #[test]
    fn an_ignored_file_the_source_now_sends_is_saved() {
        let pair = Pair::new();
        pair.skill("source", "s", V1);
        sync(&pair);
        edit(&pair, "replica", "s", ".env", "secret");
        edit(&pair, "source", "s", ".gitignore", "");
        edit(&pair, "source", "s", ".env", "sent");
        sync(&pair);
        assert!(files(&pair, "s").contains(&(".env".into(), "sent".into())));
        assert!(saved(&pair).contains(&("skills/s/.env".into(), "secret".into())));
    }

    #[test]
    fn tags_and_presets_match_after_a_restart() {
        let pair = Pair::new();
        let a = pair.skill("source", "a", V1);
        let b = pair.skill("source", "b", V1);
        pair.on("source", |store| {
            store
                .set_tags_for_skill(&a, &["one".into(), "two".into()])
                .unwrap();
            sync_metadata::write_all_from_db(store).unwrap();
        });
        preset(&pair, "source", "p", "work", &[&b, &a]);
        sync(&pair);
        let tags = |id: &str| {
            pair.on("replica", |store| {
                store.get_tags_map().unwrap().remove(id).unwrap_or_default()
            })
        };
        assert_eq!(tags(&a), ["one", "two"]);
        let work = |skills: &[&String]| {
            let skills = skills.iter().map(|s| s.to_string()).collect();
            vec![("work".to_string(), "p".to_string(), skills)]
        };
        assert_eq!(presets(&pair), work(&[&b, &a]));

        pair.on("source", |store| {
            store.set_tags_for_skill(&a, &["three".into()]).unwrap();
            store
                .reorder_scenario_skills("p", &[a.clone(), b.clone()])
                .unwrap();
            sync_metadata::write_all_from_db(store).unwrap();
        });
        assert!(sync(&pair).saved_to.is_none());
        assert_eq!(tags(&a), ["three"]);
        assert_eq!(presets(&pair), work(&[&a, &b]));

        pair.on("source", |store| {
            store.delete_scenario("p").unwrap();
            sync_metadata::write_all_from_db(store).unwrap();
        });
        assert!(sync(&pair).saved_to.is_none());
        assert_eq!(presets(&pair), []);
    }

    #[test]
    fn an_edited_preset_is_saved_before_it_changes() {
        let pair = Pair::new();
        let a = pair.skill("source", "a", V1);
        let b = pair.skill("source", "b", V1);
        preset(&pair, "source", "p", "a/b", &[&a, &b]);
        sync(&pair);
        pair.on("replica", |store| {
            store.remove_skill_from_scenario("p", &a).unwrap();
            sync_metadata::write_all_from_db(store).unwrap();
        });
        // Its last member is deleted by the same apply.
        remove_on_source(&pair, &b);
        sync(&pair);
        assert_eq!(presets(&pair)[0].2, [a]);
        let copies = saved(&pair);
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].0, "presets/a_b.json");
        let copy: PresetEntry = serde_json::from_str(&copies[0].1).unwrap();
        assert_eq!(
            (copy.name.as_str(), copy.skills),
            ("a/b", vec!["b".to_string()])
        );
    }

    #[test]
    fn a_replaced_preset_keeps_its_id_and_leaves_a_copy() {
        let pair = Pair::new();
        let s = pair.skill("source", "s", V1);
        let mine = pair.skill("replica", "mine", V1);
        preset(&pair, "source", "p", "work", &[&s]);
        preset(&pair, "replica", "q", "work", &[&mine]);
        sync(&pair);
        assert_eq!(presets(&pair), [("work".into(), "q".into(), vec![mine])]);
        assert_eq!(saved(&pair), []);
        sync_with(&pair, &all());
        assert_eq!(presets(&pair), [("work".into(), "q".into(), vec![s])]);
        assert_eq!(saved(&pair)[0].0, "presets/work.json");
        pair.on("replica", |_| {
            let records: Vec<ReceivedPreset> = read_records("presets").unwrap();
            let record = records.iter().find(|r| r.preset.id == "p").unwrap();
            assert_eq!(record.local_id, "q");
        });
    }

    #[test]
    fn a_received_preset_takes_the_place_of_another() {
        let pair = Pair::new();
        let s = pair.skill("source", "s", V1);
        let mine = pair.skill("replica", "mine", V1);
        preset(&pair, "source", "p", "old", &[&s]);
        sync(&pair);
        preset(&pair, "replica", "q", "new", &[&mine]);
        pair.on("source", |store| {
            store.update_scenario("p", "new", None, None).unwrap();
            sync_metadata::write_all_from_db(store).unwrap();
        });
        sync_with(&pair, &all());
        assert_eq!(presets(&pair), [("new".into(), "p".into(), vec![s])]);
        let names: Vec<_> = saved(&pair).into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["presets/new.json", "presets/old.json"]);
    }

    #[test]
    fn a_second_apply_changes_nothing() {
        let pair = Pair::new();
        let s = pair.skill("source", "s", V1);
        pair.skill("replica", "s", V1);
        pair.skill(
            "source",
            "t",
            &[("SKILL.md", "---\nname: Other\ndescription: d\n---\n")],
        );
        preset(&pair, "source", "p", "work", &[&s]);
        let package = pair.package();
        run(&pair, &package, &all(), false);
        let modified = || {
            let files = walkdir::WalkDir::new(base(&pair)).into_iter().flatten();
            files
                .filter(|e| e.file_type().is_file())
                .filter(|e| {
                    let name = e.file_name().to_string_lossy();
                    !name.contains(".db") && !name.contains("lock")
                })
                .map(|e| {
                    (
                        e.path().to_path_buf(),
                        e.metadata().unwrap().modified().unwrap(),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let rows = || {
            pair.on("replica", |store| {
                serde_json::to_value((
                    store.get_all_skills().unwrap(),
                    store.list_audit(None).unwrap(),
                ))
                .unwrap()
            })
        };
        let before = (rows(), modified());
        std::thread::sleep(std::time::Duration::from_millis(20));
        let report = run(&pair, &package, &all(), false);
        for step in report.plan.skills.iter().chain(&report.plan.presets) {
            assert_eq!(step.action, Action::Unchanged, "{}", step.name);
        }
        assert!(report.saved_to.is_none());
        assert_eq!((rows(), modified()), before);
    }

    #[test]
    fn a_dry_run_changes_nothing() {
        let pair = Pair::new();
        pair.skill("source", "s", V1);
        pair.skill("replica", "s", &[("SKILL.md", "mine")]);
        let package = pair.package();
        let before = tree(&base(&pair));
        let report = run(&pair, &package, &all(), true);
        assert!(report.dry_run && !report.git_paused);
        assert_eq!(actions(&report), [Action::Replace]);
        assert_eq!(tree(&base(&pair)), before);
        assert!(!base(&pair).join("replica").exists());
        assert!(!base(&pair).join("replica-saved").exists());
    }

    #[test]
    fn a_preview_and_the_apply_after_it_have_the_same_plan() {
        let pair = Pair::new();
        for name in ["add", "change", "gone", "same"] {
            pair.skill("source", name, V1);
        }
        pair.skill("replica", "change", &[("SKILL.md", "mine")]);
        let gone = pair.on("source", |store| {
            let skills = store.get_all_skills().unwrap();
            skills.into_iter().find(|s| s.name == "gone").unwrap().id
        });
        sync(&pair);
        remove_on_source(&pair, &gone);
        edit(&pair, "source", "add", "SKILL.md", "v2");
        let package = pair.package();
        let plan =
            |dry_run| serde_json::to_value(run(&pair, &package, &all(), dry_run).plan).unwrap();
        assert_eq!(plan(true), plan(false));
    }

    /// Stops at each point of `points`, restarts, applies again and checks.
    fn stopped(points: &[&'static str], setup: impl Fn(&Pair), check: impl Fn(&Pair, &str)) {
        for point in points {
            let pair = Pair::new();
            pair.skill("source", "other", &[("SKILL.md", "o")]);
            setup(&pair);
            let package = pair.package();
            stop_at(&pair, &package, point);
            assert!(base(&pair).join("replica/state.json").exists(), "{point}");
            let report = run(&pair, &package, &all(), false);
            assert_eq!(messages(&report), [""; 0], "{point}");
            check(&pair, point);
            assert!(!pair.library("replica").join(".replica-work").exists());
            let copies = saved(&pair);
            let again = run(&pair, &package, &all(), false);
            assert!(
                actions(&again).iter().all(|a| *a == Action::Unchanged),
                "{point}"
            );
            assert_eq!(saved(&pair), copies, "{point}");
        }
    }

    const SWAP: &[&str] = &[
        "built",
        "first rename",
        "second rename",
        "old folder",
        "skill row",
        "tags",
        "metadata",
        "record",
    ];

    /// A synced skill with a local edit, a local `.env` and a local preset.
    fn edited(pair: &Pair) -> String {
        let id = pair.skill("source", "s", V1);
        sync(pair);
        edit(pair, "replica", "s", "SKILL.md", "mine");
        edit(pair, "replica", "s", ".env", "secret");
        preset(pair, "replica", "own", "own", &[&id]);
        id
    }

    fn check_updated(pair: &Pair, path: &str, point: &str) {
        let (id, body) = {
            let found = rows(pair).into_iter().find(|(at, _)| at == path);
            (found.expect(point).1, files(pair, path))
        };
        assert!(body.contains(&("SKILL.md".into(), "v2".into())), "{point}");
        assert!(body.contains(&(".env".into(), "secret".into())), "{point}");
        assert!(
            saved(pair).contains(&("skills/s/SKILL.md".into(), "mine".into())),
            "{point}"
        );
        let own = presets(pair).into_iter().find(|p| p.0 == "own");
        assert_eq!(own.expect(point).2, [id], "{point}");
    }

    #[test]
    fn an_interrupted_apply_finishes_on_the_next_run() {
        stopped(
            SWAP,
            |pair| {
                edited(pair);
                edit(pair, "source", "s", "SKILL.md", "v2");
            },
            |pair, point| check_updated(pair, "s", point),
        );
    }

    #[test]
    fn an_interrupted_move_finishes_on_the_next_run() {
        // Beside the old folder, inside it, and with a parent that is new.
        for to in ["t", "s/t", "new/t"] {
            stopped(
                SWAP,
                |pair| {
                    let id = edited(pair);
                    move_skill(pair, "source", &id, "moving");
                    move_skill(pair, "source", &id, to);
                    edit(pair, "source", to, "SKILL.md", "v2");
                },
                |pair, point| {
                    check_updated(pair, to, point);
                    assert_eq!(row_paths(pair).len(), 2, "{point}");
                    assert!(!pair.library("replica").join("s/SKILL.md").exists());
                },
            );
        }
    }

    #[test]
    fn an_interrupted_delete_finishes_on_the_next_run() {
        stopped(
            &[
                "first rename",
                "old folder",
                "skill row",
                "metadata",
                "record",
            ],
            |pair| {
                let id = edited(pair);
                remove_on_source(pair, &id);
            },
            |pair, point| {
                assert_eq!(row_paths(pair), ["other"], "{point}");
                assert_eq!(files(pair, "s"), [], "{point}");
                let copies = saved(pair);
                for file in [("SKILL.md", "mine"), (".env", "secret")] {
                    let file = (format!("skills/s/{}", file.0), file.1.to_string());
                    assert!(copies.contains(&file), "{point}");
                }
            },
        );
    }

    #[test]
    fn an_interrupted_replace_of_two_folders_finishes_on_the_next_run() {
        let mut points = SWAP.to_vec();
        points.extend(["replaced row", "received folder"]);
        stopped(
            &points,
            |pair| {
                let id = edited(pair);
                let theirs = &[("SKILL.md", "theirs"), V1[1], (".env", "theirs")];
                pair.skill("replica", "t", theirs);
                move_skill(pair, "source", &id, "t");
                edit(pair, "source", "t", "SKILL.md", "v2");
            },
            |pair, point| {
                assert_eq!(row_paths(pair), ["other", "t"], "{point}");
                assert_eq!(files(pair, "s"), [], "{point}");
                let copies = saved(pair);
                for (file, body) in [
                    ("skills/s/SKILL.md", "mine"),
                    ("skills/s/.env", "secret"),
                    ("skills/t/SKILL.md", "theirs"),
                    ("skills/t/.env", "theirs"),
                ] {
                    assert!(copies.contains(&(file.into(), body.into())), "{point}");
                }
                let env = (".env".to_string(), "secret".to_string());
                assert!(files(pair, "t").contains(&env), "{point}");
                let own = presets(pair).into_iter().find(|p| p.0 == "own");
                assert_eq!(own.unwrap().2, [rows(pair)[1].1.clone()], "{point}");
            },
        );
    }

    /// Moves a skill on the replica as if it had been received there.
    fn received_at(pair: &Pair, id: &str, to: &str) {
        move_skill(pair, "replica", id, to);
        pair.on("replica", |_| {
            let records: Vec<ReceivedSkill> = read_records("skills").unwrap();
            let mut record = records.into_iter().find(|r| r.local_id == id).unwrap();
            record.path = to.to_string();
            let file = format!("skills/{}.json", record.source_id);
            state::write_json(&state::dir().join(file), &record).unwrap();
        });
    }

    #[test]
    fn an_interrupted_replace_around_or_inside_the_skill_finishes() {
        for (from, to) in [("s/t", "s"), ("s", "s/t")] {
            stopped(
                &[SWAP, &["replaced row"]].concat(),
                |pair| {
                    let id = pair.skill("source", "s", V1);
                    sync(pair);
                    if from != "s" {
                        received_at(pair, &id, "moving");
                        received_at(pair, &id, from);
                    }
                    edit(pair, "replica", from, "SKILL.md", "mine");
                    edit(pair, "replica", from, ".env", "secret");
                    preset(pair, "replica", "own", "own", &[&id]);
                    let theirs = &[("SKILL.md", "theirs"), V1[1], (".env", "theirs")];
                    pair.skill("replica", to, theirs);
                    move_skill(pair, "source", &id, "moving");
                    move_skill(pair, "source", &id, to);
                    edit(pair, "source", to, "SKILL.md", "v2");
                },
                |pair, point| {
                    assert_eq!(row_paths(pair), ["other", to], "{point}");
                    let expected = owned(&[("SKILL.md", "v2"), V1[1], (".env", "secret")]);
                    assert_eq!(files(pair, to), expected, "{point}");
                    let copies = saved(pair);
                    for (at, body) in [(from, "mine"), (to, "theirs")] {
                        let file = (format!("skills/{at}/SKILL.md"), body.to_string());
                        assert!(copies.contains(&file), "{point}: {copies:?}");
                    }
                    let own = presets(pair).into_iter().find(|p| p.0 == "own");
                    assert_eq!(own.unwrap().2, [rows(pair)[1].1.clone()], "{point}");
                },
            );
        }
    }

    #[test]
    fn an_adopted_folder_gets_the_received_skills_ignored_files() {
        let pair = Pair::new();
        let id = pair.skill("source", "s", V1);
        sync(&pair);
        edit(&pair, "replica", "s", ".env", "secret");
        pair.skill("replica", "t", &[V1[0], V1[1], (".env", "theirs")]);
        move_skill(&pair, "source", &id, "t");
        let report = sync(&pair);
        assert_eq!(actions(&report), [Action::Adopt]);
        assert!(report.plan.skills[0].save_copy);
        assert!(files(&pair, "t").contains(&(".env".into(), "secret".into())));
        assert!(saved(&pair).contains(&("skills/t/.env".into(), "theirs".into())));
        assert_eq!(rows(&pair), [("t".to_string(), id)]);
    }

    #[test]
    fn a_replaced_local_skill_keeps_its_ignored_files() {
        let pair = Pair::new();
        pair.skill("source", "s", V1);
        let mine = &[("SKILL.md", "mine"), V1[1], (".env", "secret")];
        pair.skill("replica", "s", mine);
        sync_with(&pair, &all());
        assert!(files(&pair, "s").contains(&(".env".into(), "secret".into())));
    }

    #[test]
    fn a_replaced_folder_without_a_row_keeps_its_ignored_files() {
        let pair = Pair::new();
        pair.skill("source", "s", V1);
        pair.skill("replica", "other", &[("SKILL.md", "o")]);
        edit(&pair, "replica", "s", "SKILL.md", "mine");
        edit(&pair, "replica", "s", ".gitignore", ".env\n");
        edit(&pair, "replica", "s", ".env", "secret");
        sync_with(&pair, &all());
        assert!(files(&pair, "s").contains(&(".env".into(), "secret".into())));
    }

    #[test]
    fn a_local_skill_made_at_a_received_path_does_not_move() {
        let pair = Pair::new();
        pair.skill("source", "other", &[("SKILL.md", "o")]);
        let id = pair.skill("source", "s", V1);
        sync(&pair);
        pair.on("replica", |store| {
            fs::remove_dir_all(pair.library("replica").join("s")).unwrap();
            store.delete_skill(&id).unwrap();
            sync_metadata::write_all_from_db(store).unwrap();
        });
        let mine = pair.skill("replica", "s", &[("SKILL.md", "mine")]);
        move_skill(&pair, "source", &id, "t");
        sync(&pair);
        assert_eq!(files(&pair, "s"), owned(&[("SKILL.md", "mine")]));
        assert_eq!(files(&pair, "t"), owned(V1));
        assert!(rows(&pair).contains(&("s".to_string(), mine)));
        assert!(rows(&pair).contains(&("t".to_string(), id)));
    }

    #[test]
    fn a_folder_that_holds_another_skill_is_not_deleted_or_moved() {
        for deleted in [true, false] {
            let pair = Pair::new();
            pair.skill("source", "other", &[("SKILL.md", "o")]);
            let id = pair.skill("source", "s", V1);
            sync(&pair);
            let inner = pair.skill("replica", "s/mine", &[("SKILL.md", "inner")]);
            let before = files(&pair, "s");
            if deleted {
                remove_on_source(&pair, &id);
            } else {
                move_skill(&pair, "source", &id, "t");
            }
            let package = pair.package();
            for dry_run in [true, false] {
                let report = run(&pair, &package, &all(), dry_run);
                assert_eq!(messages(&report), [""; 0]);
                let mut steps = report.plan.skills.iter();
                let step = steps.find(|step| step.source_id == id).unwrap();
                assert_eq!(step.action, Action::Conflict);
                let reason = step.reason.as_deref().unwrap();
                assert!(reason.contains("mine"), "{reason}");
            }
            assert_eq!(files(&pair, "s"), before);
            assert!(rows(&pair).contains(&("s/mine".to_string(), inner)));
            assert!(rows(&pair).contains(&("s".to_string(), id)));
        }
    }

    #[test]
    fn a_skill_added_inside_after_the_plan_stops_the_delete() {
        let pair = Pair::new();
        pair.skill("source", "other", &[("SKILL.md", "o")]);
        let id = pair.skill("source", "s", V1);
        sync(&pair);
        remove_on_source(&pair, &id);
        let path = pair.package();
        let package = Package::open(&path).unwrap();
        let plan = pair.on("replica", |store| {
            plan::build(store, &package, &all()).unwrap()
        });
        pair.skill("replica", "s/mine", &[("SKILL.md", "inner")]);
        pair.on("replica", |store| {
            let run = Run {
                store,
                package: &package,
                root: central_repo::skills_dir(),
                saved: base(&pair).join("replica-saved/now"),
            };
            let failed = run.all(&plan).unwrap();
            assert_eq!(failed.len(), 1);
            assert!(failed[0].message.contains("mine"), "{}", failed[0].message);
        });
        assert_eq!(row_paths(&pair), ["other", "s", "s/mine"]);
        assert!(files(&pair, "s").contains(&("mine/SKILL.md".into(), "inner".into())));
    }

    #[test]
    fn a_deleted_skill_moved_into_another_one_stays_with_it() {
        let pair = Pair::new();
        pair.skill("source", "other", &[("SKILL.md", "o")]);
        let outer = pair.skill("source", "s", V1);
        let inner = pair.skill("source", "unrelated", &[("SKILL.md", "inner")]);
        sync(&pair);
        move_skill(&pair, "replica", &inner, "s/inner");
        remove_on_source(&pair, &outer);
        remove_on_source(&pair, &inner);
        let report = sync(&pair);
        let step = report.plan.skills.iter().find(|s| s.source_id == outer);
        assert_eq!(step.unwrap().action, Action::Conflict);
        assert_eq!(messages(&report), [""; 0]);
        assert_eq!(row_paths(&pair), ["other", "s", "s/inner"]);
    }

    #[test]
    fn a_folder_is_deleted_once_the_skills_inside_it_leave() {
        // The inner one is deleted too, or moves out.
        for inner_deleted in [true, false] {
            let pair = Pair::new();
            pair.skill("source", "other", &[("SKILL.md", "o")]);
            let outer = pair.skill("source", "s", V1);
            let inner = pair.skill("source", "u", &[("SKILL.md", "inner")]);
            sync(&pair);
            received_at(&pair, &inner, "s/inner");
            remove_on_source(&pair, &outer);
            if inner_deleted {
                remove_on_source(&pair, &inner);
            }
            sync(&pair);
            let left: &[&str] = match inner_deleted {
                true => &["other"],
                false => &["other", "u"],
            };
            assert_eq!(row_paths(&pair), left);
            assert_eq!(files(&pair, "s"), []);
            assert_eq!(records(&pair).len(), left.len());
        }
    }

    #[test]
    fn a_received_skill_moved_here_is_brought_back() {
        // Its old place is empty, or holds a new skill.
        for occupied in [false, true] {
            let pair = Pair::new();
            let id = pair.skill("source", "s", V1);
            sync(&pair);
            move_skill(&pair, "replica", &id, "u");
            edit(&pair, "replica", "u", "SKILL.md", "mine");
            edit(&pair, "replica", "u", ".env", "secret");
            if occupied {
                pair.skill("replica", "s", &[("SKILL.md", "new")]);
            }
            let report = sync_with(&pair, &all());
            let action = if occupied {
                Action::Replace
            } else {
                Action::Update
            };
            assert_eq!(actions(&report), [action]);
            assert!(report.plan.skills[0].save_copy);
            assert_eq!(rows(&pair), [("s".to_string(), id)]);
            assert_eq!(files(&pair, "u"), []);
            let expected = owned(&[V1[0], V1[1], (".env", "secret")]);
            assert_eq!(files(&pair, "s"), expected);
            let copies = saved(&pair);
            assert!(copies.contains(&("skills/u/SKILL.md".into(), "mine".into())));
            let new = ("skills/s/SKILL.md".to_string(), "new".to_string());
            assert_eq!(copies.contains(&new), occupied);
        }
    }

    #[test]
    fn an_interrupted_first_apply_does_not_block_the_next_launch() {
        for point in SWAP {
            let pair = Pair::new();
            pair.skill("source", "s", V1);
            pair.on("replica", |store| {
                sync_metadata::write_all_from_db(store).unwrap()
            });
            let package = pair.package();
            stop_at(&pair, &package, point);
            run(&pair, &package, &ReplaceChoice::default(), false);
            assert_eq!(row_paths(&pair), ["s"], "{point}");
            assert_eq!(files(&pair, "s"), owned(V1), "{point}");
        }
    }

    #[test]
    fn an_interrupted_preset_finishes_on_the_next_run() {
        for point in ["presets saved", "preset rows", "preset metadata"] {
            let pair = Pair::new();
            let a = pair.skill("source", "a", V1);
            let b = pair.skill("source", "b", V1);
            preset(&pair, "source", "p", "work", &[&a]);
            preset(&pair, "source", "gone", "gone", &[&a]);
            sync(&pair);
            pair.on("source", |store| {
                store.add_skill_to_scenario("p", &b).unwrap();
                store
                    .reorder_scenario_skills("p", &[a.clone(), b.clone()])
                    .unwrap();
                store.delete_scenario("gone").unwrap();
                sync_metadata::write_all_from_db(store).unwrap();
            });
            let package = pair.package();
            stop_at(&pair, &package, point);
            run(&pair, &package, &ReplaceChoice::default(), false);
            let work = ("work".to_string(), "p".to_string(), vec![a, b]);
            assert_eq!(presets(&pair), [work], "{point}");
            assert_eq!(saved(&pair), [], "{point}");
        }
    }

    #[test]
    fn an_edit_made_after_the_plan_is_saved() {
        // Edits to a sent file, an ignored file, and a new file.
        for (file, body) in [("SKILL.md", "late"), (".env", "late"), ("notes.md", "late")] {
            let pair = Pair::new();
            pair.skill("source", "s", V1);
            sync(&pair);
            edit(&pair, "replica", "s", ".env", "secret");
            edit(&pair, "source", "s", "SKILL.md", "v2");
            let folder = pair.library("replica").join("s");
            let _hooked = hook(move |at| {
                if at == "built" {
                    write(&folder, file, body);
                }
            });
            let report = sync(&pair);
            assert!(!report.plan.skills[0].save_copy);
            assert!(report.saved_to.is_some());
            let copy = (format!("skills/s/{file}"), body.to_string());
            assert!(saved(&pair).contains(&copy), "{file}");
        }
    }

    #[test]
    fn one_failing_skill_does_not_stop_the_others() {
        let pair = Pair::new();
        for name in ["a", "b", "c"] {
            pair.skill("source", name, V1);
        }
        sync(&pair);
        let before = serde_json::to_value(records(&pair)).unwrap();
        for name in ["a", "b", "c"] {
            edit(&pair, "source", name, "SKILL.md", "v2");
        }
        edit(&pair, "replica", "a", ".env", "secret");
        edit(&pair, "replica", "a", "SKILL.md", "mine");
        let package = pair.package();
        // The first skill's new folder vanishes, so its second rename fails.
        let new = pair.library("replica").join(".replica-work/new");
        let failed = Rc::new(RefCell::new(false));
        let _hooked = hook(move |at| {
            if at == "first rename" && !failed.replace(true) {
                fs::remove_dir_all(&new).unwrap();
            }
        });
        let report = run(&pair, &package, &ReplaceChoice::default(), false);
        let name = report.plan.skills[0].name.clone();
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].name, name);
        for skill in ["a", "b", "c"] {
            let body = files(&pair, skill)
                .into_iter()
                .find(|(file, _)| file == "SKILL.md")
                .unwrap()
                .1;
            let old = if name == "a" { "mine" } else { "v1" };
            assert_eq!(body, if skill == name { old } else { "v2" });
        }
        assert_eq!(row_paths(&pair), ["a", "b", "c"]);
        assert!(files(&pair, "a").contains(&(".env".into(), "secret".into())));
        let after = serde_json::to_value(records(&pair)).unwrap();
        let of = |records: &serde_json::Value| {
            let records = records.as_array().unwrap().iter();
            let mut found = records.filter(|r| r["path"] == name.as_str());
            found.next().unwrap().clone()
        };
        assert_eq!(of(&before), of(&after));
        // Nothing is left that keeps the next one from succeeding.
        run(&pair, &package, &ReplaceChoice::default(), false);
        assert!(files(&pair, &name).contains(&("SKILL.md".into(), "v2".into())));
    }

    #[test]
    fn a_first_skill_that_fails_leaves_no_row_and_no_blocked_launch() {
        // With metadata from an earlier launch, and without any.
        for metadata in [true, false] {
            let pair = Pair::new();
            pair.skill("source", "s", V1);
            if metadata {
                pair.on("replica", |store| {
                    sync_metadata::write_all_from_db(store).unwrap()
                });
            } else {
                edit(&pair, "replica", "s", "SKILL.md", "mine");
            }
            let new = pair.library("replica").join(".replica-work/new");
            let hooked = hook(move |at| {
                if at == "first rename" {
                    fs::remove_dir_all(&new).unwrap();
                }
            });
            let report = run(&pair, &pair.package(), &all(), false);
            assert_eq!(report.failed.len(), 1);
            drop(hooked);
            assert_eq!(rows(&pair), []);
            sync_with(&pair, &all());
            assert_eq!(files(&pair, "s"), owned(V1));
        }
    }

    #[test]
    fn a_skill_with_another_local_id_keeps_its_id_notes_and_presets() {
        for (body, replace) in [("v1", false), ("mine", true)] {
            let pair = Pair::new();
            pair.skill("source", "s", V1);
            let id = pair.skill("replica", "s", &[("SKILL.md", body), V1[1]]);
            preset(&pair, "replica", "own", "own", &[&id]);
            pair.on("replica", |store| {
                store.set_note_for_skill(&id, "note").unwrap()
            });
            let replace = ReplaceChoice {
                all: replace,
                names: Vec::new(),
            };
            sync_with(&pair, &replace);
            assert_eq!(rows(&pair), [("s".to_string(), id.clone())]);
            assert_eq!(files(&pair, "s"), owned(V1));
            let note = pair.on("replica", |store| store.get_note_for_skill(&id).unwrap());
            assert_eq!(note.as_deref(), Some("note"));
            assert_eq!(presets(&pair), [("own".into(), "own".into(), vec![id])]);
        }
    }

    #[test]
    fn a_missing_folder_is_added_to_its_own_row() {
        let pair = Pair::new();
        let id = pair.skill("source", "s", V1);
        sync(&pair);
        let package = pair.package();
        let row = pair.on("replica", |store| {
            preset_row(store, "own", &id);
            fs::remove_dir_all(pair.library("replica").join("s")).unwrap();
            let report = apply(store, &package, &ReplaceChoice::default(), false).unwrap();
            assert_eq!(actions(&report), [Action::Add]);
            store.get_skill_by_id(&id).unwrap().unwrap()
        });
        assert_eq!(rows(&pair), [("s".to_string(), row.id.clone())]);
        assert_eq!(presets(&pair), [("own".into(), "own".into(), vec![row.id])]);
    }

    fn preset_row(store: &SkillStore, id: &str, skill: &str) {
        store
            .insert_scenario(&ScenarioRecord {
                id: id.to_string(),
                name: id.to_string(),
                description: None,
                icon: None,
                sort_order: 5,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store.add_skill_to_scenario(id, skill).unwrap();
    }

    #[test]
    fn another_source_is_refused() {
        let pair = Pair::new();
        pair.skill("source", "s", V1);
        sync(&pair);
        let before = tree(&base(&pair));
        pair.on("source", |store| {
            store
                .set_setting("replica_source_id", "someone-else")
                .unwrap()
        });
        let package = pair.package();
        for dry_run in [true, false] {
            let refused = pair.on("replica", |store| {
                let current = state::current().unwrap().unwrap().source.name;
                let refused = apply(store, &package, &all(), dry_run).err().unwrap();
                (current, refused.to_string())
            });
            assert!(refused.1.contains(&refused.0), "{}", refused.1);
            assert!(refused.1.contains("replica leave"), "{}", refused.1);
        }
        assert_eq!(tree(&base(&pair)), before);
    }

    #[test]
    fn a_machine_cannot_be_its_own_replica() {
        let pair = Pair::new();
        pair.skill("source", "s", V1);
        let package = pair.package();
        for dry_run in [true, false] {
            pair.on("source", |store| {
                let refused = apply(store, &package, &all(), dry_run).err().unwrap();
                assert!(refused.to_string().contains("this machine"));
                assert!(!state::is_replica());
            });
        }
    }

    #[test]
    fn records_stay_out_of_the_git_repository() {
        let pair = Pair::new();
        pair.skill("source", "s", V1);
        pair.skill("replica", "s", &[("SKILL.md", "mine")]);
        sync_with(&pair, &all());
        let names: Vec<_> = fs::read_dir(pair.library("replica"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| !name.contains("lock"))
            .collect();
        assert!(
            names
                .iter()
                .all(|name| ["s", ".skills-manager"].contains(&name.as_str())),
            "{names:?}"
        );
        assert!(base(&pair).join("replica/state.json").exists());
    }

    #[test]
    fn a_conflict_changes_nothing() {
        let pair = Pair::new();
        let id = pair.skill("source", "s", V1);
        sync(&pair);
        pair.skill("replica", "t", &[("SKILL.md", "mine")]);
        move_skill(&pair, "source", &id, "t");
        let before = (rows(&pair), serde_json::to_value(records(&pair)).unwrap());
        let report = sync(&pair);
        assert_eq!(actions(&report), [Action::Conflict]);
        let after = (rows(&pair), serde_json::to_value(records(&pair)).unwrap());
        assert_eq!(after, before);
        assert_eq!(files(&pair, "t"), owned(&[("SKILL.md", "mine")]));
        assert_eq!(files(&pair, "s"), owned(V1));
    }

    #[test]
    fn an_adopted_folder_takes_the_source_spelling() {
        let pair = Pair::new();
        pair.skill("source", "tools/skill", V1);
        let id = pair.skill("replica", "Tools/Skill", V1);
        edit(&pair, "replica", "Tools/Skill", ".env", "secret");
        let report = sync(&pair);
        assert_eq!(actions(&report), [Action::Adopt]);
        assert!(report.saved_to.is_none());
        assert_eq!(rows(&pair), [("tools/skill".to_string(), id)]);
        // As spelled on disk, which a disk that ignores case would hide.
        let found = pair.on("replica", |_| {
            occupant(&pair.library("replica"), "TOOLS/SKILL")
        });
        assert_eq!(found.unwrap().as_deref(), Some("tools/skill"));
        assert!(files(&pair, "tools/skill").contains(&(".env".into(), "secret".into())));
    }

    #[test]
    fn a_reinstalled_skill_takes_over_the_old_record() {
        for point in ["", "old record"] {
            let pair = Pair::new();
            pair.skill("source", "other", &[("SKILL.md", "o")]);
            let first = pair.skill("source", "s", V1);
            sync(&pair);
            remove_on_source(&pair, &first);
            let second = pair.skill("source", "s", V1);
            let package = pair.package();
            if !point.is_empty() {
                stop_at(&pair, &package, point);
            }
            run(&pair, &package, &ReplaceChoice::default(), false);
            assert!(rows(&pair).contains(&("s".to_string(), first.clone())));
            let records = records(&pair);
            let record = records.iter().find(|r| r.path == "s").unwrap();
            assert_eq!(records.len(), 2);
            assert_eq!((&record.source_id, &record.local_id), (&second, &first));
        }
    }

    #[test]
    fn a_replica_without_metadata_keeps_its_other_skills() {
        let pair = Pair::new();
        pair.skill("source", "s", V1);
        pair.skill("replica", "mine", V1);
        let package = pair.package();
        pair.on("replica", |store| {
            fs::remove_dir_all(sync_metadata::metadata_dir()).unwrap();
            let _hooked = hook(|at| assert_ne!(at, "metadata"));
            let stopped = catch_unwind(AssertUnwindSafe(|| {
                drop(apply(store, &package, &ReplaceChoice::default(), false))
            }));
            assert!(stopped.is_err());
        });
        assert_eq!(row_paths(&pair), ["mine", "s"]);
    }

    #[test]
    fn added_replaced_and_deleted_skills_are_in_the_audit_log() {
        let pair = Pair::new();
        let gone = pair.skill("source", "gone", V1);
        pair.skill("source", "s", V1);
        sync(&pair);
        remove_on_source(&pair, &gone);
        edit(&pair, "source", "s", "SKILL.md", "v2");
        sync(&pair);
        let mut log = pair.on("replica", |store| {
            let entries = store.list_audit(None).unwrap().into_iter();
            entries
                .map(|e| (e.action, e.skill_name.unwrap_or_default()))
                .collect::<Vec<_>>()
        });
        log.sort();
        let expected = [
            ("install", "gone"),
            ("install", "s"),
            ("remove", "gone"),
            ("update", "s"),
        ];
        assert_eq!(log, expected.map(|(a, s)| (a.to_string(), s.to_string())));
    }

    #[test]
    fn saved_copies_never_overwrite_each_other() {
        let dir = tempfile::tempdir().unwrap();
        for body in ["one", "two", "three"] {
            write(dir.path(), "from/SKILL.md", body);
            save(&dir.path().join("from"), &dir.path().join("saved/s")).unwrap();
        }
        let saved = tree(&dir.path().join("saved"));
        let expected = [
            ("s/SKILL.md", "one"),
            ("s-2/SKILL.md", "two"),
            ("s-3/SKILL.md", "three"),
        ];
        assert_eq!(saved.len(), 3);
        assert!(owned(&expected).iter().all(|file| saved.contains(file)));
    }

    #[test]
    fn a_move_to_another_disk_copies_then_deletes() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "from/a/b.md", "b");
        write(dir.path(), "from/SKILL.md", "s");
        move_across_disks(&dir.path().join("from"), &dir.path().join("to")).unwrap();
        assert_eq!(
            tree(dir.path()),
            owned(&[("to/SKILL.md", "s"), ("to/a/b.md", "b")])
        );
    }

    #[test]
    fn a_folder_without_a_readable_journal_is_saved() {
        let pair = Pair::new();
        pair.on("replica", |_| {
            write(&work_dir(), "old/SKILL.md", "mine");
            write(&work_dir(), "journal.json", "{");
            let saved = base(&pair).join("replica-saved/now");
            recover(&saved).unwrap();
            assert!(!work_dir().exists());
            assert_eq!(tree(&saved), owned(&[("skills/unknown/SKILL.md", "mine")]));
        });
    }

    #[test]
    fn a_record_that_leads_out_of_the_library_deletes_nothing() {
        let pair = Pair::new();
        pair.skill("source", "s", V1);
        sync(&pair);
        write(&base(&pair), "outside/SKILL.md", "v1");
        pair.on("replica", |_| {
            let record = ReceivedSkill {
                source_id: "gone".into(),
                local_id: "gone".into(),
                path: "../outside".into(),
                files: FileMap::new(),
                links: Vec::new(),
            };
            state::write_json(&state::dir().join("skills/gone.json"), &record).unwrap();
        });
        let report = run(&pair, &pair.package(), &all(), false);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(
            tree(&base(&pair).join("outside")),
            owned(&[("SKILL.md", "v1")])
        );
    }

    #[cfg(unix)]
    mod unix {
        use std::os::unix::fs::{symlink, PermissionsExt};

        use super::*;

        #[test]
        fn a_linked_skill_folder_is_left_alone() {
            let pair = Pair::new();
            pair.skill("source", "s", V1);
            let own = pair.skill("source", "gone", V1);
            sync(&pair);
            remove_on_source(&pair, &own);
            edit(&pair, "source", "s", "SKILL.md", "v2");
            for name in ["s", "gone"] {
                let outside = base(&pair).join("outside").join(name);
                fs::create_dir_all(outside.parent().unwrap()).unwrap();
                fs::rename(pair.library("replica").join(name), &outside).unwrap();
                symlink(&outside, pair.library("replica").join(name)).unwrap();
            }
            let before = tree(&base(&pair).join("outside"));
            let report = run(&pair, &pair.package(), &all(), false);
            assert_eq!(report.failed.len(), 2);
            assert_eq!(tree(&base(&pair).join("outside")), before);
            assert_eq!(row_paths(&pair), ["gone", "s"]);
        }

        #[test]
        fn a_new_skill_is_not_written_through_a_link() {
            let pair = Pair::new();
            pair.skill("source", "a/s", V1);
            let outside = base(&pair).join("outside");
            fs::create_dir_all(&outside).unwrap();
            pair.on("replica", |_| {
                symlink(&outside, pair.library("replica").join("a")).unwrap()
            });
            let report = run(&pair, &pair.package(), &all(), false);
            assert_eq!(report.failed.len(), 1);
            assert_eq!(tree(&outside), []);
        }

        #[test]
        fn a_local_link_is_never_recorded_as_received() {
            let pair = Pair::new();
            pair.skill("source", "s", V1);
            pair.skill("replica", "s", V1);
            let link = pair.library("replica").join("s/notes");
            symlink("/dev/null", &link).unwrap();
            sync(&pair);
            assert!(records(&pair)[0].links.is_empty());
            edit(&pair, "source", "s", "SKILL.md", "v2");
            sync(&pair);
            assert!(!link.exists());
            assert!(saved(&pair)
                .iter()
                .any(|(name, _)| name == "skills/s/notes"));
        }

        #[test]
        fn a_kept_link_stays_a_link_and_a_pipe_does_not_hang() {
            let pair = Pair::new();
            pair.skill("source", "s", V1);
            sync(&pair);
            let folder = pair.library("replica").join("s");
            symlink("/dev/null", folder.join(".env")).unwrap();
            let pipe = std::process::Command::new("mkfifo")
                .arg(folder.join("pipe"))
                .status();
            assert!(pipe.unwrap().success());
            edit(&pair, "source", "s", "SKILL.md", "v2");
            sync(&pair);
            assert_eq!(
                fs::read_link(folder.join(".env")).unwrap(),
                Path::new("/dev/null")
            );
            assert!(fs::symlink_metadata(folder.join("SKILL.md")).is_ok());
        }

        #[test]
        fn private_folders_stay_private() {
            let pair = Pair::new();
            let ignore = (".gitignore", ".env\nkeys/\n");
            pair.skill("source", "s", &[("SKILL.md", "v1"), ignore]);
            sync(&pair);
            edit(&pair, "replica", "s", "keys/id", "secret");
            edit(&pair, "replica", "s", "sub/.env", "secret");
            let folder = pair.library("replica").join("s");
            for name in ["keys", "sub", ""] {
                let private = fs::Permissions::from_mode(0o700);
                fs::set_permissions(folder.join(name), private).unwrap();
            }
            edit(&pair, "source", "s", "SKILL.md", "v2");
            sync(&pair);
            for name in ["keys", "sub", ""] {
                let mode = fs::metadata(folder.join(name))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o700, "{name}");
            }
        }

        #[test]
        fn a_kept_read_only_folder_is_carried() {
            let pair = Pair::new();
            let ignore = (".gitignore", "keys/\n");
            pair.skill("source", "s", &[("SKILL.md", "v1"), ignore]);
            sync(&pair);
            edit(&pair, "replica", "s", "keys/id", "secret");
            let keys = pair.library("replica").join("s/keys");
            fs::set_permissions(&keys, fs::Permissions::from_mode(0o500)).unwrap();
            edit(&pair, "source", "s", "SKILL.md", "v2");
            let report = sync(&pair);
            assert_eq!(messages(&report), [""; 0]);
            assert!(files(&pair, "s").contains(&("keys/id".into(), "secret".into())));
            let mode = fs::metadata(&keys).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
            // The old folder could not be deleted, so it was saved. Let the
            // temporary folder go.
            let old = report.saved_to.unwrap().join("skills/s/keys");
            if old.exists() {
                fs::set_permissions(&old, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }

        #[test]
        fn the_execute_bit_is_set() {
            let dir = tempfile::tempdir().unwrap();
            let is_executable = |body: &str, executable| {
                write(dir.path(), "file", body);
                let file = dir.path().join("file");
                fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
                set_executable(&file, executable).unwrap();
                fs::metadata(&file).unwrap().permissions().mode() & 0o111 != 0
            };
            assert!(is_executable("x", Some(true)));
            assert!(!is_executable("#!/bin/sh", Some(false)));
            assert!(is_executable("#!/bin/sh", None));
            assert!(!is_executable("text", None));
        }
    }
}
