//! The source's side of a sync over SSH: its list of replicas, and the two
//! commands it runs on one. Everything the replica decides, it decides itself.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use anyhow::{bail, ensure, Context, Result};
use fs2::FileExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::apply::ApplyReport;
use super::package::{fingerprint, pack_for, PROTOCOL};
use super::plan::{Action, AgentAction, ReplaceChoice};
use super::state::{self, ReplicaStatus};
use crate::core::skill_store::SkillStore;
use crate::core::sync_metadata::with_repo_lock;
use crate::core::{central_repo, host_process};

/// In the database, so it stays out of Git.
const SETTING: &str = "replicas";
/// Where the CLI is looked for: on the PATH, where the README installs it, and
/// where the app puts its own copy. `cmd.exe` does not know `~`.
const PLACES: [&str; 4] = [
    "skills-manager-cli",
    "~/.local/bin/skills-manager-cli",
    "~/.skills-manager/bin/skills-manager-cli",
    r#""%USERPROFILE%\.skills-manager\bin\skills-manager-cli""#,
];
const INSTALL: &str = "https://github.com/xingkongliang/skills-manager#cli";

#[derive(Clone, Serialize, Deserialize)]
pub struct Replica {
    pub name: String,
    /// What `ssh` gets: `user@host`, or a name from its configuration.
    pub target: String,
    /// How that machine's shell starts the CLI.
    pub cli: String,
    pub last_synced_at: Option<i64>,
    pub last_error: Option<String>,
    /// Skills and presets left alone at the last sync, which can be replaced.
    pub differing: Vec<String>,
    /// What else that sync left out: `<skill>`, or `<skill> (<agent>)`.
    #[serde(default)]
    pub left_out: Vec<String>,
    /// The library's [`fingerprint`] at the last sync, if that reached the machine.
    #[serde(default)]
    pub sent: Option<String>,
    #[serde(default)]
    pub tried_at: Option<i64>,
    /// Syncs that failed since the last good one.
    #[serde(default)]
    pub failures: u32,
}

#[derive(Serialize)]
pub struct SyncReport {
    pub name: String,
    pub target: String,
    pub skipped_links: Vec<String>, // "<skill path>/<link>"
    /// Skills and presets left alone, which can be replaced.
    pub differing: Vec<String>,
    pub left_out: Vec<String>,
    /// The sync was done, but the list of replicas does not tell.
    pub warning: Option<String>,
    #[serde(flatten)]
    pub report: ApplyReport,
}

pub fn list(store: &SkillStore) -> Result<Vec<Replica>> {
    match store.get_setting(SETTING)? {
        Some(body) => serde_json::from_str(&body).context("cannot read the list of replicas"),
        None => Ok(Vec::new()),
    }
}

fn update<T>(store: &SkillStore, f: impl FnOnce(&mut Vec<Replica>) -> Result<T>) -> Result<T> {
    with_repo_lock("update replicas", || {
        let mut replicas = list(store)?;
        let done = f(&mut replicas)?;
        store.set_setting(SETTING, &serde_json::to_string(&replicas)?)?;
        Ok(done)
    })
}

/// Checks the connection and adds the replica. The report is a preview:
/// nothing is synced yet. With `ask`, `ssh` may ask its questions in the terminal.
pub fn add(
    store: &SkillStore,
    target: &str,
    name: Option<&str>,
    cli: Option<&str>,
    ask: bool,
) -> Result<SyncReport> {
    check_word("address", target)?;
    let host = target.trim_start_matches("ssh://");
    let host = host.rsplit('@').next().unwrap_or(host);
    let name = name.unwrap_or(host).trim();
    ensure!(!name.is_empty(), "the name is empty");
    let free = |replicas: &[Replica]| {
        let taken = replicas
            .iter()
            .find(|r| r.name == name || r.target == target);
        match taken {
            Some(other) => bail!("{} is already added, as '{}'", other.target, other.name),
            None => Ok(()),
        }
    };
    free(&list(store)?)?;

    let mut replica = Replica {
        name: name.to_string(),
        target: target.to_string(),
        cli: String::new(),
        last_synced_at: None,
        last_error: None,
        differing: Vec::new(),
        left_out: Vec::new(),
        sent: None,
        tried_at: None,
        failures: 0,
    };
    connect(target, ask)?;
    let status = match cli {
        Some(cli) => {
            check_command(cli)?;
            replica.cli = cli.to_string();
            ask_status(&replica)?
        }
        None => find_cli(&mut replica)?,
    };
    let preview = send(store, &replica, &status, ReplaceChoice::default(), true)?;
    update(store, |replicas| {
        free(replicas)?;
        replicas.push(replica);
        Ok(())
    })?;
    Ok(preview)
}

/// Stops syncing. The other machine is not told, and keeps its skills.
pub fn remove(store: &SkillStore, name: &str, target: Option<&str>) -> Result<Replica> {
    update(store, |replicas| {
        let index = find(replicas, name, target)?;
        Ok(replicas.remove(index))
    })
}

/// With `target`, another machine that took the name since does not count.
fn find(replicas: &[Replica], name: &str, target: Option<&str>) -> Result<usize> {
    let index = replicas.iter().position(|r| r.name == name);
    let index =
        index.with_context(|| format!("no replica is called '{name}'; see `replicas list`"))?;
    let now = &replicas[index].target;
    ensure!(
        target.unwrap_or(now) == now,
        "'{name}' is another machine now: {now}"
    );
    Ok(index)
}

pub fn sync(
    store: &SkillStore,
    name: &str,
    target: Option<&str>,
    replace: ReplaceChoice,
    dry_run: bool,
) -> Result<SyncReport> {
    let mut replicas = list(store)?;
    let index = find(&replicas, name, target)?;
    let replica = replicas.swap_remove(index);
    let same = |r: &Replica| {
        (&r.name, &r.target, &r.cli) == (&replica.name, &replica.target, &replica.cli)
    };
    let lock; // Until the end: two at once could leave the older package applied last.
    if !dry_run {
        lock = fs::File::create(central_repo::base_dir().join(".replica-sync.lock"))?;
        lock.lock_exclusive()?;
        // That can take long, and the choice to replace is for one machine. One
        // that was added again waits for its own first sync.
        let first = replica.last_synced_at.is_none();
        ensure!(
            list(store)?
                .iter()
                .any(|r| same(r) && (first || r.last_synced_at.is_some())),
            "'{name}' was removed or changed while this sync waited"
        );
    }
    let sent = (!dry_run).then(|| fingerprint(store));
    let mut done =
        ask_status(&replica).and_then(|status| send(store, &replica, &status, replace, dry_run));
    if !dry_run {
        let noted = update(store, |replicas| {
            // It may have been removed meanwhile.
            if let Some(replica) = replicas.iter_mut().find(|r| same(r)) {
                replica.note(&done, sent);
            }
            Ok(())
        });
        if let (Err(err), Ok(done)) = (noted, &mut done) {
            done.warning = Some(format!("cannot note this sync: {err:#}"));
        }
    }
    done
}

/// The library as [`Replica::is_due`] takes it. None if it syncs nothing by itself.
pub fn library_to_sync(store: &SkillStore) -> Result<Option<String>> {
    let any = list(store)?.iter().any(|r| r.last_synced_at.is_some());
    Ok((any && !state::is_replica()).then(|| fingerprint(store)))
}

impl Replica {
    /// Whether it should get `library` without being asked. The first sync is
    /// the user's. What failed is tried again after 1 to 16 minutes, but a
    /// machine that answered gets a new change at once.
    pub fn is_due(&self, library: &str, now: i64) -> bool {
        let wait = 30_000 << self.failures.min(5);
        let tried = now - self.tried_at.unwrap_or_default();
        let waited = !(0..wait).contains(&tried);
        self.last_synced_at.is_some()
            && match self.sent.as_deref() {
                Some(sent) if sent == library => self.failures > 0 && waited,
                Some(_) => true,
                None => self.failures == 0 || waited,
            }
    }

    fn note(&mut self, done: &Result<SyncReport>, sent: Option<String>) {
        let now = chrono::Utc::now().timestamp_millis();
        self.tried_at = Some(now);
        self.last_error = match done {
            Ok(done) => {
                self.last_synced_at = Some(now);
                self.differing = done.differing.clone();
                self.left_out = done.left_out.clone();
                let failed = done.report.failed.iter();
                let failed: Vec<_> = failed
                    .map(|f| format!("{}: {}", f.name, f.message))
                    .collect();
                (!failed.is_empty()).then(|| failed.join("; "))
            }
            Err(err) => Some(format!("{err:#}")),
        };
        let failed = self.last_error.is_some();
        self.failures = if failed { self.failures + 1 } else { 0 };
        self.sent = sent.filter(|_| done.is_ok());
    }
}

fn ask_status(replica: &Replica) -> Result<ReplicaStatus> {
    /// Another protocol can have another status.
    #[derive(Deserialize)]
    struct AnyStatus {
        protocol: u32,
        #[serde(flatten)]
        rest: serde_json::Map<String, serde_json::Value>,
    }
    let AnyStatus { protocol, mut rest } = run(replica, "replica status --files", None)?;
    ensure!(
        protocol == PROTOCOL,
        "Skills Manager on {} uses sync protocol {protocol}, but this one uses {PROTOCOL}; \
         install the same version on both",
        replica.target
    );
    rest.insert("protocol".into(), protocol.into());
    serde_json::from_value(rest.into()).context("cannot read the replica's status")
}

fn find_cli(replica: &mut Replica) -> Result<ReplicaStatus> {
    let mut failed = Vec::new();
    for place in PLACES {
        replica.cli = place.to_string();
        match ask_status(replica) {
            Ok(status) => return Ok(status),
            Err(err) => failed.push(err),
        }
    }
    // An old CLI says more than the places that have none.
    let telling = failed.iter().position(|err| !err.is::<NoAnswer>());
    let err = failed.swap_remove(telling.unwrap_or(0));
    Err(match err.downcast() {
        Ok(NoAnswer(message)) => NoAnswer(message + ", or give its place with --cli").into(),
        Err(err) => err,
    })
}

fn send(
    store: &SkillStore,
    replica: &Replica,
    status: &ReplicaStatus,
    replace: ReplaceChoice,
    dry_run: bool,
) -> Result<SyncReport> {
    let folder = tempfile::tempdir()?;
    let package = folder.path().join("package.zip");
    let held = status.files.clone().unwrap_or_default();
    let packed = pack_for(store, &package, &held, replace, dry_run)?;
    let command = match dry_run {
        true => "replica apply - --dry-run",
        false => "replica apply -",
    };
    let report: ApplyReport = run(replica, command, Some(&package))?;
    let mut differing = Vec::new();
    let mut left_out = Vec::new();
    for step in report.plan.skills.iter().chain(&report.plan.presets) {
        match step.action {
            // A skill and a preset can share a name, and are replaced together.
            _ if step.replaceable() && differing.contains(&step.name) => {}
            _ if step.replaceable() => differing.push(step.name.clone()),
            Action::Conflict | Action::Unsupported => left_out.push(step.name.clone()),
            _ => {}
        }
    }
    let agents = report.plan.agents.iter();
    let blocked = agents.filter(|step| step.action == AgentAction::Blocked);
    left_out.extend(blocked.map(|step| format!("{} ({})", step.skill, step.agent)));
    Ok(SyncReport {
        name: replica.name.clone(),
        target: replica.target.clone(),
        skipped_links: packed.skipped_links,
        differing,
        left_out,
        warning: None,
        report,
    })
}

/// The machine answered, but not as the CLI does.
#[derive(Debug)]
pub struct NoAnswer(String);

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoAnswer {}

/// Runs the CLI there and reads its answer. Every argument is a fixed word:
/// each system's shell quotes in its own way.
fn run<T: DeserializeOwned>(replica: &Replica, args: &str, stdin: Option<&Path>) -> Result<T> {
    let command = format!("{} --json {args}", replica.cli);
    let out = ssh(&replica.target, &command, stdin)?;
    let unsure = match args {
        "replica apply -" => ". It may have finished; sync again",
        _ => "",
    };
    if refused(&out) {
        ensure!(
            stdin.is_none(),
            "lost the connection to {}: {}{unsure}",
            replica.target,
            reason(&out)
        );
        bail!(unreachable(&replica.target, &out));
    }
    // A sync with failed items has a report too.
    if let Some(answer) = last_json(&out.stdout) {
        return Ok(answer);
    }

    #[derive(Deserialize)]
    struct Refusal {
        code: String,
        message: String,
    }
    match last_json::<Refusal>(&out.stderr) {
        // It does not know the command, or not all of it.
        Some(refusal) if refusal.code == "INVALID_ARGUMENT" => bail!(
            "Skills Manager on {} is too old to sync; update it: {INSTALL}",
            replica.target
        ),
        Some(refusal) => bail!("{}: {}", replica.target, refusal.message),
        // The status came first, so the CLI does run there.
        None if stdin.is_some() => bail!(
            "Skills Manager on {} stopped: {}{unsure}",
            replica.target,
            reason(&out)
        ),
        None => bail!(NoAnswer(format!(
            "`{}` does not run on {} ({}); install it there: {INSTALL}",
            replica.cli,
            replica.target,
            reason(&out)
        ))),
    }
}

/// A login script can print too, even on the same line.
fn last_json<T: DeserializeOwned>(output: &[u8]) -> Option<T> {
    let output = String::from_utf8_lossy(output);
    let mut lines = output.lines().rev();
    lines.find_map(|line| {
        let mut starts = line.match_indices('{');
        starts.find_map(|(at, _)| serde_json::from_str(&line[at..]).ok())
    })
}

fn refused(out: &Output) -> bool {
    out.status.code() == Some(255)
}

fn reason(out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    match stderr.trim().trim_end_matches('.') {
        // `LogLevel=ERROR` keeps ssh quiet about a timeout.
        "" if refused(out) => "it stopped answering".to_string(),
        "" => out.status.to_string(),
        text => text.to_string(),
    }
}

fn unreachable(target: &str, out: &Output) -> String {
    format!("cannot connect to {target}: {}", reason(out))
}

/// Checks that `ssh` gets in without a question. With `ask` it may first ask
/// its own, about the other machine's fingerprint or the key's passphrase.
fn connect(target: &str, ask: bool) -> Result<()> {
    let mut out = ssh(target, "exit", None)?;
    if refused(&out) && ask {
        let options = [
            "PasswordAuthentication=no",
            "KbdInteractiveAuthentication=no",
        ];
        let asked = ssh_command(&options)
            .args([target, "exit"])
            .stdout(Stdio::null())
            .status()
            .context("cannot start ssh")?;
        if asked.code() != Some(255) {
            out = ssh(target, "exit", None)?;
        }
    }
    if !refused(&out) {
        return Ok(());
    }
    let message = format!(
        "{}. `ssh {target}` must work without a password, and once in a terminal so that \
         it knows the machine. To send your key: `ssh-copy-id {target}`. If it has a \
         passphrase, `ssh-add` it",
        unreachable(target, &out)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The banner is for a key that changed or was revoked. Never offer that one.
    if stderr.contains("Host key verification failed") && !stderr.contains("@@@@") {
        if let Some((fingerprint, _)) = host_key(target)? {
            bail!(UnknownHost {
                fingerprint,
                message
            });
        }
    }
    bail!(message)
}

/// `ssh` does not know this machine yet. The user can say that it is the right one.
#[derive(Debug)]
pub struct UnknownHost {
    pub fingerprint: String,
    message: String,
}

impl std::fmt::Display for UnknownHost {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UnknownHost {}

/// The fingerprint a machine shows, and its lines for `known_hosts`. Nothing if
/// it is not this machine that `ssh` does not know, but one on the way to it.
fn host_key(target: &str) -> Result<Option<(String, String)>> {
    let folder = tempfile::tempdir()?;
    let known = folder.path().join("known_hosts");
    // `ssh` takes a backslash for an escape.
    let path = known.to_string_lossy().replace('\\', "/");
    quiet(ssh_command(&[
        "BatchMode=yes",
        "StrictHostKeyChecking=accept-new",
        &format!("UserKnownHostsFile=\"{path}\""),
        "PreferredAuthentications=none",
    ]))
    .args([target, "exit"])
    .stdin(Stdio::null())
    .output()?;
    let lines = fs::read_to_string(&known).unwrap_or_default();
    if lines.is_empty() {
        return Ok(None);
    }
    let mut keygen = Command::new("ssh-keygen");
    host_process::use_host_libraries(&mut keygen);
    let out = quiet(keygen).arg("-lf").arg(&known).output()?;
    // "256 SHA256:… host (ED25519)"
    let shown = String::from_utf8_lossy(&out.stdout);
    let fingerprint = shown.split_whitespace().nth(1);
    let fingerprint = fingerprint.context("cannot read the machine's fingerprint")?;
    Ok(Some((fingerprint.to_string(), lines)))
}

/// Makes `ssh` know a machine, if it still shows the fingerprint the user saw.
pub fn trust(target: &str, fingerprint: &str) -> Result<()> {
    check_word("address", target)?;
    let shown = host_key(target)?;
    let (found, lines) = shown.with_context(|| format!("cannot connect to {target}"))?;
    ensure!(
        found == fingerprint,
        "{target} now shows another fingerprint: {found}"
    );
    let folder = dirs::home_dir().context("cannot find the home folder")?;
    let folder = folder.join(".ssh");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(&folder)?;
    let path = folder.join("known_hosts");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    // The last line there may have no end. An empty line does no harm.
    write!(file, "\n{lines}").with_context(|| format!("cannot write {}", path.display()))
}

/// The address with the user `ssh` would log in as.
pub fn with_user(address: &str) -> Result<String> {
    check_word("address", address)?;
    let out = quiet(ssh_command(&[])).args(["-G", address]).output()?;
    let config = String::from_utf8_lossy(&out.stdout);
    let user = config.lines().find_map(|line| line.strip_prefix("user "));
    Ok(user.map_or(address.to_string(), |user| format!("{user}@{address}")))
}

/// Runs `command` in that machine's shell. Never asks anything.
fn ssh(target: &str, command: &str, stdin: Option<&Path>) -> Result<Output> {
    let mut cmd = quiet(ssh_command(&["BatchMode=yes"]));
    cmd.args([target, command]);
    cmd.stdin(match stdin {
        Some(path) => fs::File::open(path)?.into(),
        None => Stdio::null(),
    });
    cmd.output().context("cannot start ssh; is it installed?")
}

/// Without a console window on Windows.
#[cfg_attr(not(windows), allow(unused_mut))]
pub(super) fn quiet(mut cmd: Command) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd
}

fn ssh_command(options: &[&str]) -> Command {
    let mut cmd = Command::new("ssh");
    host_process::use_host_libraries(&mut cmd);
    cmd.arg("-T");
    let always = [
        "ConnectTimeout=10",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=4",
        "RemoteCommand=none",
        // Less would hide that a machine's key has changed.
        "LogLevel=ERROR",
        // A shared connection can be dead, and these limits do not apply to it.
        "ControlPath=none",
        // The user's port forwards can be taken by another session.
        "ClearAllForwardings=yes",
    ];
    for option in always.iter().chain(options) {
        cmd.args(["-o", option]);
    }
    cmd
}

/// `ssh` would take a leading `-` for an option.
fn check_word(what: &str, word: &str) -> Result<()> {
    ensure!(
        !word.is_empty()
            && !word.starts_with('-')
            && !word.contains(|c: char| c.is_whitespace() || c.is_control()),
        "not an SSH {what}: {word:?}"
    );
    Ok(())
}

/// The command is for the other machine's shell, so it may have quotes.
fn check_command(cli: &str) -> Result<()> {
    ensure!(
        !cli.trim().is_empty() && !cli.starts_with('-') && !cli.contains(char::is_control),
        "not a command: {cli:?}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_library_is_due_and_a_failed_sync_waits() {
        let mut replica: Replica = serde_json::from_value(serde_json::json!({
            "name": "vps", "target": "vps", "cli": "cli", "last_synced_at": null,
            "last_error": null, "differing": [],
        }))
        .unwrap();
        assert!(!replica.is_due("a", 0)); // The first sync is the user's.
        replica.last_synced_at = Some(0);
        assert!(replica.is_due("a", 0));
        replica.sent = Some("a".into());
        assert!(!replica.is_due("a", 0));
        assert!(replica.is_due("b", 0));

        let minute = 60_000;
        for minutes in [1, 2, 4, 8, 16, 16] {
            replica.note(&Err(anyhow::anyhow!("No route to host")), Some("b".into()));
            let tried = replica.tried_at.unwrap();
            assert!(!replica.is_due("b", tried + minutes * minute - 1));
            assert!(replica.is_due("b", tried + minutes * minute));
            assert!(replica.is_due("b", tried - 1)); // The clock was set back.
        }
        // What a failed sync left there is unknown.
        assert_eq!(replica.sent, None);

        // One skill failed there: that waits, a new change does not.
        replica.sent = Some("b".into());
        let tried = replica.tried_at.unwrap();
        assert!(!replica.is_due("b", tried));
        assert!(replica.is_due("b", tried + 16 * minute));
        assert!(replica.is_due("c", tried));
    }
}
