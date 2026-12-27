//! The package a source hands to a replica: a ZIP of `manifest.json` and
//! `files/<sha256>`, so it cannot hold a link or an escaping name.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;

use super::files::{scan, FileMap, IgnoreRules};
use super::state::{self, SourceInfo};
use crate::core::git_backup::default_device_name;
use crate::core::git_fetcher::validate_git_url;
use crate::core::scenario_service::deployed_records;
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::sync_metadata::{relative_skill_path, with_repo_lock};

pub const PROTOCOL: u32 = 1;

#[derive(Serialize, Deserialize)]
pub struct Manifest {
    pub protocol: u32,
    pub source: SourceInfo,
    pub skills: Vec<SkillEntry>,
    pub presets: Vec<PresetEntry>,
}

#[derive(Serialize, Deserialize)]
pub struct SkillEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub enabled: bool,
    pub tags: Vec<String>,
    pub agents: Vec<String>,
    pub files: FileMap,
    pub source_type: String,
    pub source_ref: Option<String>,
    pub source_subpath: Option<String>,
    pub source_branch: Option<String>,
    pub source_revision: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetEntry {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub sort_order: i32,
    pub skills: Vec<String>,
}

#[derive(Serialize)]
pub struct PackReport {
    pub path: PathBuf,
    pub skills: usize,
    pub presets: usize,
    pub skipped_links: Vec<String>, // "<skill path>/<link>"
}

/// Writes the whole library to `out`, or nothing at all.
pub fn pack(store: &SkillStore, out: &Path) -> Result<PackReport> {
    with_repo_lock("pack replica", || pack_locked(store, out))
}

fn pack_locked(store: &SkillStore, out: &Path) -> Result<PackReport> {
    if state::is_replica() {
        match state::current() {
            Ok(Some(state)) => bail!(
                "this library is a replica of {}; pack on that machine",
                state.source.name
            ),
            _ => bail!("this library's replica state cannot be read, so it cannot pack"),
        }
    }
    let records = store.get_all_skills()?;
    // A replica would take an empty package as "delete everything".
    ensure!(!records.is_empty(), "the library is empty; nothing to pack");

    let mut tags = store.get_tags_map()?;
    let deployed =
        deployed_records(store, store.get_all_targets()?).map_err(|e| anyhow!(e.to_string()))?;
    let mut skills = Vec::new();
    let mut sources = BTreeMap::new();
    let mut skipped_links = Vec::new();
    for record in records {
        let mut tags = tags.remove(&record.id).unwrap_or_default();
        tags.sort();
        let mut agents: Vec<String> = deployed
            .iter()
            .filter(|target| target.skill_id == record.id)
            .map(|target| target.tool.clone())
            .collect();
        agents.sort();
        agents.dedup();
        let name = record.name.clone();
        let (skill, links) = skill_entry(record, tags, agents, &mut sources)
            .with_context(|| format!("cannot pack skill '{name}'"))?;
        skipped_links.extend(links.iter().map(|link| format!("{}/{link}", skill.path)));
        skills.push(skill);
    }

    let presets = store
        .get_all_scenarios()?
        .into_iter()
        .map(|preset| {
            Ok(PresetEntry {
                skills: store.get_skill_ids_for_scenario(&preset.id)?,
                id: preset.id,
                name: preset.name,
                description: preset.description,
                icon: preset.icon,
                sort_order: preset.sort_order,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let manifest = Manifest {
        protocol: PROTOCOL,
        source: SourceInfo {
            id: source_id(store)?,
            name: default_device_name(),
        },
        skills,
        presets,
    };
    write_package(&manifest, &sources, out)?;
    Ok(PackReport {
        path: out.to_path_buf(),
        skills: manifest.skills.len(),
        presets: manifest.presets.len(),
        skipped_links,
    })
}

/// The manifest entry and the links that are not sent. Adds where to read each
/// hash from to `sources`.
fn skill_entry(
    record: SkillRecord,
    tags: Vec<String>,
    agents: Vec<String>,
    sources: &mut BTreeMap<String, PathBuf>,
) -> Result<(SkillEntry, Vec<String>)> {
    let dir = PathBuf::from(&record.central_path);
    let found = scan(&dir, &IgnoreRules::from_dir(&dir)?)?;
    ensure!(
        !found.files.is_empty(),
        "{} has no files to send",
        dir.display()
    );
    for (relative, file) in &found.files {
        // `open` refuses a backslash, which is a separator on Windows.
        ensure!(
            !relative.contains('\\'),
            "file name has a backslash: {relative}"
        );
        sources
            .entry(file.sha256.clone())
            .or_insert_with(|| dir.join(relative));
    }
    let path = relative_skill_path(&record.central_path)?;
    ensure!(!path.contains('\\'), "folder name has a backslash: {path}");
    let remote = matches!(record.source_type.as_str(), "git" | "skillssh");
    let source_ref = record
        .source_ref
        .as_deref()
        .and_then(|source_ref| public_source_ref(&record.source_type, source_ref));
    let entry = SkillEntry {
        path,
        id: record.id,
        name: record.name,
        enabled: record.enabled,
        tags,
        agents,
        files: found.files,
        source_ref,
        source_subpath: record.source_subpath.filter(|_| remote),
        source_branch: record.source_branch.filter(|_| remote),
        source_revision: record.source_revision.filter(|_| remote),
        source_type: record.source_type,
    };
    Ok((entry, found.links))
}

/// This library's id as a source, made on first use.
fn source_id(store: &SkillStore) -> Result<String> {
    const KEY: &str = "replica_source_id";
    if let Some(id) = store.get_setting(KEY)? {
        return Ok(id);
    }
    let id = uuid::Uuid::new_v4().to_string();
    store.set_setting(KEY, &id)?;
    Ok(id)
}

/// The origin to send: a remote one, without credentials.
fn public_source_ref(source_type: &str, source_ref: &str) -> Option<String> {
    let source_ref = source_ref.trim();
    if !matches!(source_type, "git" | "skillssh") || validate_git_url(source_ref).is_err() {
        return None;
    }
    let Some((scheme, rest)) = source_ref.split_once("://") else {
        // `git@host:path` carries no password; any other `@` might.
        let safe = source_ref.starts_with("git@") || !source_ref.contains('@');
        return safe.then(|| source_ref.to_string());
    };
    // A query or fragment can carry a token too.
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    Some(format!("{scheme}://{host}{path}"))
}

fn write_package(
    manifest: &Manifest,
    sources: &BTreeMap<String, PathBuf>,
    out: &Path,
) -> Result<()> {
    let folder = out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp = tempfile::NamedTempFile::new_in(folder)
        .with_context(|| format!("cannot write in {}", folder.display()))?;
    let mut zip = zip::ZipWriter::new(temp.as_file());
    for (sha256, path) in sources {
        add_file(&mut zip, sha256, path)?;
    }
    zip.start_file("manifest.json", entry_options())?;
    zip.write_all(&serde_json::to_vec(manifest)?)?;
    zip.finish()?;
    temp.as_file().sync_all()?;
    temp.persist(out)
        .with_context(|| format!("cannot write {}", out.display()))?;
    Ok(())
}

fn entry_options() -> SimpleFileOptions {
    SimpleFileOptions::default().large_file(true)
}

/// Adds `path` as `files/<sha256>`, unless it changed since the scan.
fn add_file(zip: &mut zip::ZipWriter<&fs::File>, sha256: &str, path: &Path) -> Result<()> {
    let changed = || format!("{} changed while packing; run it again", path.display());
    let mut file = fs::File::open(path).with_context(changed)?;
    zip.start_file(format!("files/{sha256}"), entry_options())?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).with_context(changed)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        zip.write_all(&buffer[..read])?;
    }
    ensure!(hex::encode(hasher.finalize()) == sha256, changed());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::replica::test_support::{write, Pair};
    use crate::core::skill_store::{ScenarioRecord, SkillTargetRecord};
    use crate::core::sync_metadata;

    fn entry_names(package: &Path) -> Vec<String> {
        let zip = zip::ZipArchive::new(fs::File::open(package).unwrap()).unwrap();
        zip.file_names().map(str::to_string).collect()
    }

    fn manifest(package: &Path) -> Manifest {
        let mut zip = zip::ZipArchive::new(fs::File::open(package).unwrap()).unwrap();
        let manifest = zip.by_name("manifest.json").unwrap();
        serde_json::from_reader(manifest).unwrap()
    }

    /// Why packing "source" is refused. Nothing may be left behind.
    fn refusal(store: &SkillStore, pair: &Pair) -> String {
        let folder = pair.library("source").join("../out");
        fs::create_dir_all(&folder).unwrap();
        let error = pack(store, &folder.join("p.zip")).err().expect("packed");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
        format!("{error:#}")
    }

    #[test]
    fn a_package_holds_each_file_once_and_no_paths() {
        let pair = Pair::new();
        pair.skill(
            "source",
            "one",
            &[("SKILL.md", "one"), ("sub/same.md", "same")],
        );
        pair.skill("source", "two", &[("SKILL.md", "two"), ("same.md", "same")]);
        let package = pair.package();
        let names = entry_names(&package);
        assert!(names
            .iter()
            .all(|n| n == "manifest.json" || n.starts_with("files/")));
        assert_eq!(names.len(), 1 + 3);
        let mut zip = zip::ZipArchive::new(fs::File::open(&package).unwrap()).unwrap();
        for name in names.iter().filter_map(|n| n.strip_prefix("files/")) {
            let mut body = Vec::new();
            let mut file = zip.by_name(&format!("files/{name}")).unwrap();
            file.read_to_end(&mut body).unwrap();
            assert_eq!(hex::encode(Sha256::digest(&body)), name);
        }
    }

    #[test]
    fn the_manifest_lists_tags_presets_and_deployed_agents() {
        let pair = Pair::new();
        let id = pair.skill("source", "one", &[("SKILL.md", "one")]);
        let deployed = pair.agent("source", "alpha").join("one");
        write(&deployed, "SKILL.md", "one");
        pair.on("source", |store| {
            store
                .set_tags_for_skill(&id, &["b".into(), "a".into()])
                .unwrap();
            store
                .insert_scenario(&ScenarioRecord {
                    id: "p".into(),
                    name: "Writing".into(),
                    description: Some("d".into()),
                    icon: Some("i".into()),
                    sort_order: 3,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            store.add_skill_to_scenario("p", &id).unwrap();
            let gone = pair.agent("source", "beta").join("one");
            for (tool, path) in [("alpha", &deployed), ("beta", &gone)] {
                store
                    .insert_target(&SkillTargetRecord {
                        id: tool.into(),
                        skill_id: id.clone(),
                        tool: tool.into(),
                        target_path: path.to_string_lossy().into_owned(),
                        mode: "copy".into(),
                        status: "ok".into(),
                        synced_at: None,
                        last_error: None,
                        source_hash: None,
                    })
                    .unwrap();
            }
            sync_metadata::write_all_from_db(store).unwrap();
        });
        let manifest = manifest(&pair.package());
        assert_eq!(manifest.protocol, PROTOCOL);
        let entry = &manifest.skills[0];
        assert_eq!((&entry.id, entry.path.as_str()), (&id, "one"));
        assert_eq!(entry.tags, ["a", "b"]);
        assert_eq!(entry.agents, ["alpha"]);
        let preset = manifest.presets.iter().find(|p| p.id == "p").unwrap();
        assert_eq!(preset.name, "Writing");
        assert_eq!(preset.description.as_deref(), Some("d"));
        assert_eq!(preset.icon.as_deref(), Some("i"));
        assert_eq!(preset.sort_order, 3);
        assert_eq!(preset.skills, [id]);
    }

    #[test]
    fn excluded_files_stay_on_the_source() {
        let pair = Pair::new();
        pair.skill(
            "source",
            "one",
            &[
                ("SKILL.md", "s"),
                (".gitignore", ".env\n"),
                (".env", "secret"),
            ],
        );
        let package = pair.package();
        let files = &manifest(&package).skills[0].files;
        assert!(files.contains_key("SKILL.md") && !files.contains_key(".env"));
        let secret = format!("files/{}", hex::encode(Sha256::digest("secret")));
        assert!(!entry_names(&package).contains(&secret));
    }

    #[test]
    fn a_local_skill_does_not_reveal_its_source_folder() {
        let pair = Pair::new();
        pair.skill("source", "one", &[("SKILL.md", "s")]);
        let entry = &manifest(&pair.package()).skills[0];
        assert_eq!(entry.source_type, "import");
        assert_eq!(entry.source_ref, None);
    }

    #[test]
    fn only_a_public_origin_is_sent_and_without_credentials() {
        let cases = [
            (
                "git",
                "https://u:tok@host.test/o/r.git?token=x",
                Some("https://host.test/o/r.git"),
            ),
            (
                "git",
                "ssh://git@host.test/o/r",
                Some("ssh://host.test/o/r"),
            ),
            (
                "git",
                "git@host.test:o/r.git",
                Some("git@host.test:o/r.git"),
            ),
            ("git", "u:tok@host.test/o/r", None),
            ("git", "/home/me/repo", None),
            ("git", "file:///home/me/repo", None),
            ("skillssh", "o/r/skill", Some("o/r/skill")),
            ("local", "o/r/skill", None),
        ];
        for (source_type, source_ref, sent) in cases {
            assert_eq!(
                public_source_ref(source_type, source_ref).as_deref(),
                sent,
                "{source_type} {source_ref}"
            );
        }
    }

    #[test]
    fn an_empty_library_is_refused() {
        let pair = Pair::new();
        pair.on("source", |store| {
            assert!(refusal(store, &pair).contains("empty"));
        });
    }

    #[test]
    fn a_skill_whose_folder_is_gone_is_refused() {
        let pair = Pair::new();
        pair.skill("source", "kept", &[("SKILL.md", "k")]);
        pair.skill("source", "lost", &[("SKILL.md", "l")]);
        pair.on("source", |store| {
            fs::remove_dir_all(pair.library("source").join("lost")).unwrap();
            assert!(refusal(store, &pair).contains("lost"));
        });
    }

    #[test]
    fn a_skill_with_no_files_to_send_is_refused() {
        let pair = Pair::new();
        pair.skill("source", "kept", &[("SKILL.md", "k")]);
        pair.skill("source", "hollow", &[("SKILL.md", "h")]);
        pair.on("source", |store| {
            fs::remove_file(pair.library("source").join("hollow/SKILL.md")).unwrap();
            assert!(refusal(store, &pair).contains("hollow"));
        });
    }

    #[test]
    fn a_replica_cannot_pack() {
        let pair = Pair::new();
        pair.skill("source", "one", &[("SKILL.md", "s")]);
        pair.on("source", |store| {
            let state = state::ReplicaState {
                source: SourceInfo {
                    id: "i".into(),
                    name: "office-desk".into(),
                },
                last_applied_at: 1,
            };
            state::write_json(&state::dir().join("state.json"), &state).unwrap();
            assert!(refusal(store, &pair).contains("office-desk"));
            write(&state::dir(), "state.json", "{");
            assert!(refusal(store, &pair).contains("replica"));
        });
    }

    #[test]
    fn the_source_id_is_stable() {
        let pair = Pair::new();
        pair.skill("source", "one", &[("SKILL.md", "s")]);
        let first = manifest(&pair.package()).source;
        let second = manifest(&pair.package()).source;
        assert_eq!(first, second);
        assert_eq!(
            uuid::Uuid::parse_str(&first.id).unwrap().get_version_num(),
            4
        );
        assert!(!first.name.is_empty());
    }

    #[test]
    fn a_file_changed_since_the_scan_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        write(folder.path(), "a", "new");
        let out = tempfile::tempfile().unwrap();
        let mut zip = zip::ZipWriter::new(&out);
        let old = hex::encode(Sha256::digest("old"));
        let error = add_file(&mut zip, &old, &folder.path().join("a")).unwrap_err();
        assert!(format!("{error:#}").contains("run it again"));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_name_with_a_backslash_is_refused() {
        let pair = Pair::new();
        pair.skill("source", "one", &[("SKILL.md", "s"), ("a\\b.md", "x")]);
        pair.on("source", |store| {
            assert!(refusal(store, &pair).contains("a\\b.md"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_skill_folder_with_a_backslash_is_refused() {
        let pair = Pair::new();
        pair.skill("source", "c\\d", &[("SKILL.md", "s")]);
        pair.on("source", |store| {
            assert!(refusal(store, &pair).contains("backslash"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn unsent_links_are_reported() {
        let pair = Pair::new();
        pair.skill("source", "one", &[("SKILL.md", "s")]);
        let link = pair.library("source").join("one/out");
        std::os::unix::fs::symlink("/etc/hostname", link).unwrap();
        pair.on("source", |store| {
            let out = pair.library("source").join("../p.zip");
            let report = pack(store, &out).unwrap();
            assert_eq!(report.skipped_links, ["one/out"]);
            assert_eq!((report.skills, report.path), (1, out));
        });
    }
}
