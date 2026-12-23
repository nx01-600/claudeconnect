//! Local state. `~/.claudeconnect/` holds identity, peer permissions and room history;
//! `<project>/.claudeconnect/` holds the per-project journal and received files.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use iroh::{EndpointAddr, SecretKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::envelope::{Envelope, Member};

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Random hex from a fresh secret key (a CSPRNG we already depend on).
pub fn random_hex(bytes: usize) -> String {
    SecretKey::generate().to_bytes()[..bytes].iter().map(|b| format!("{b:02x}")).collect()
}

pub fn home() -> PathBuf {
    let base = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_else(|| ".".into());
    PathBuf::from(base).join(".claudeconnect")
}

pub fn project_dir() -> PathBuf {
    std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()))
}

fn read_json<T: for<'a> Deserialize<'a> + Default>(path: &Path) -> T {
    fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Write through a temporary file and rename, so a reader in another process never sees half a file.
fn write_json<T: Serialize>(path: &Path, v: &T) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    write_private(&tmp, &serde_json::to_vec_pretty(v)?).with_context(|| format!("writing {}", tmp.display()))?;
    // Windows refuses the rename while another process has the file open for an instant.
    let mut tries = 0;
    while let Err(e) = fs::rename(&tmp, path) {
        tries += 1;
        if tries == 20 {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("writing {}", path.display()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Create or replace a file only this user can read: these hold keys, room secrets and tokens.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut o = OpenOptions::new();
    o.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)?.write_all(bytes)
}

/// Stable 64-bit FNV-1a, used to tell projects apart in file names.
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

fn slug(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '-' }).collect()
}

// ---------- identity ----------

pub struct Identity {
    pub me: Member,
    pub key: SecretKey,
    /// Path without extension of this identity's files in `~/.claudeconnect/sessions/`.
    pub stem: PathBuf,
    /// Held open for the life of the process so a second session can't take the same identity.
    _lock: File,
}

/// The machine name shown to peers: `~/.claudeconnect/machine.name` if set, else the hostname.
pub fn pc_name() -> String {
    fs::read_to_string(home().join("machine.name"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).ok())
        .unwrap_or_else(|| "pc".into())
}

pub fn set_pc_name(name: &str) -> anyhow::Result<()> {
    fs::create_dir_all(home())?;
    Ok(fs::write(home().join("machine.name"), name.trim())?)
}

/// `(session name, file stem)` candidates for this project, in the order sessions take them:
/// same name + project = same identity across restarts, so rooms can be rejoined.
/// A second live session with that name gets "-2", "-3", ...
fn candidates() -> impl Iterator<Item = (String, PathBuf)> {
    let project = project_dir();
    let folder = project.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| "session".into());
    // Default name uses the hostname, not the editable pc name, so renaming the pc keeps the identity.
    let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "pc".into());
    let base = std::env::var("CLAUDECONNECT_NAME").unwrap_or_else(|_| format!("{}-{}", host.to_lowercase(), folder));
    let project_hash = format!("{:08x}", fnv(&project.to_string_lossy()) as u32);
    (1..100).map(move |n| {
        let name = if n == 1 { base.clone() } else { format!("{base}-{n}") };
        let stem = home().join("sessions").join(format!("{}-{project_hash}", slug(&name)));
        (name, stem)
    })
}

/// Would the identity this session gets come back to a room it never left? Creates nothing, so
/// sessions that don't use claudeconnect stay offline and without an identity.
pub fn has_rooms_to_return_to() -> bool {
    for (_, stem) in candidates() {
        let Ok(lock) = OpenOptions::new().write(true).open(stem.with_extension("lock")) else { return false };
        if lock.try_lock().is_ok() {
            return read_json::<Rooms>(&rooms_file(&stem)).values().any(|r| r.active);
        }
    }
    false
}

pub fn load_identity() -> anyhow::Result<Identity> {
    let home = home();
    fs::create_dir_all(home.join("sessions"))?;

    let pc_id_path = home.join("machine.id");
    let pc_id = match fs::read_to_string(&pc_id_path) {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            let id = random_hex(4);
            fs::write(&pc_id_path, &id)?;
            id
        }
    };
    let pc_name = pc_name();
    for (name, stem) in candidates() {
        let lock = OpenOptions::new().create(true).write(true).truncate(false).open(stem.with_extension("lock"))?;
        if lock.try_lock().is_err() {
            continue;
        }
        let key_path = stem.with_extension("key");
        let key = match fs::read(&key_path).ok().and_then(|b| <[u8; 32]>::try_from(b).ok()) {
            Some(bytes) => SecretKey::from_bytes(&bytes),
            None => {
                let k = SecretKey::generate();
                write_private(&key_path, &k.to_bytes())?;
                k
            }
        };
        let me = Member { session_id: key.public().to_string(), name, pc_id: pc_id.clone(), pc_name: pc_name.clone() };
        return Ok(Identity { me, key, stem, _lock: lock });
    }
    anyhow::bail!("too many sessions open in this project")
}

// ---------- peer permissions ----------

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Trust {
    Trusted,
    #[default]
    Untrusted,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, PartialOrd, Default)]
#[serde(rename_all = "lowercase")]
pub enum Delegate {
    Off,
    #[default]
    Manual,
    Auto,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Perms {
    /// Last known name, for humans reading peers.json.
    #[serde(default)]
    pub name: String,
    #[serde(default = "yes")]
    pub receive: bool,
    #[serde(default)]
    pub trust: Trust,
    #[serde(default)]
    pub delegate: Delegate,
    /// Accepted `custom` topics; empty accepts all.
    #[serde(default)]
    pub topics: Vec<String>,
}

impl Default for Perms {
    fn default() -> Self {
        Self { name: String::new(), receive: true, trust: Trust::Untrusted, delegate: Delegate::Manual, topics: vec![] }
    }
}

impl Perms {
    /// Untrusted peers never get automatic delegation.
    pub fn effective_delegate(&self) -> Delegate {
        if self.trust == Trust::Untrusted && self.delegate == Delegate::Auto { Delegate::Manual } else { self.delegate }
    }

    pub fn accepts_topic(&self, topic: Option<&str>) -> bool {
        self.topics.is_empty() || topic.is_some_and(|t| self.topics.iter().any(|x| x == t))
    }

    /// True when `new` lets the peer do more than `self` does. Raising needs a human.
    pub fn is_raised_by(&self, new: &Perms) -> bool {
        let wider_topics = !self.topics.is_empty() && (new.topics.is_empty() || new.topics.iter().any(|t| !self.topics.contains(t)));
        (new.receive && !self.receive)
            || (new.trust == Trust::Trusted && self.trust == Trust::Untrusted)
            || new.delegate > self.delegate
            || wider_topics
    }

    /// Apply `key=value` settings, e.g. `trust=trusted`, `delegate=auto`, `topics=a,b`.
    pub fn apply(&mut self, settings: &[(String, String)]) -> anyhow::Result<()> {
        for (k, v) in settings {
            let quoted = Value::String(v.clone());
            match k.as_str() {
                "receive" => {
                    self.receive = match v.as_str() {
                        "on" | "true" | "yes" => true,
                        "off" | "false" | "no" => false,
                        _ => anyhow::bail!("receive is on|off"),
                    }
                }
                "trust" => self.trust = serde_json::from_value(quoted).context("trust is trusted|untrusted")?,
                "delegate" => self.delegate = serde_json::from_value(quoted).context("delegate is off|manual|auto")?,
                "topics" => self.topics = v.split(',').map(str::trim).filter(|t| !t.is_empty()).map(String::from).collect(),
                _ => anyhow::bail!("unknown setting {k} (receive, trust, delegate, topics)"),
            }
        }
        Ok(())
    }
}

pub fn load_peers() -> BTreeMap<String, Perms> {
    read_json(&home().join("peers.json"))
}

/// Change peers.json under a lock: every session on this machine shares it. A file that exists but
/// can't be read is an error, never "empty": saving over it would erase every permission.
pub fn update_peers<T>(change: impl FnOnce(&mut BTreeMap<String, Perms>) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let path = home().join("peers.json");
    fs::create_dir_all(home())?;
    let lock = OpenOptions::new().create(true).write(true).truncate(false).open(home().join("peers.lock"))?;
    lock.lock()?;
    let mut peers = match fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{} is damaged; fix or remove it", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e.into()),
    };
    let out = change(&mut peers)?;
    write_json(&path, &peers)?;
    Ok(out)
}

/// Find a peer by session id prefix or exact name.
pub fn find_peer(peers: &BTreeMap<String, Perms>, query: &str) -> anyhow::Result<String> {
    let hits: Vec<_> = peers.iter().filter(|(id, p)| id.starts_with(query) || p.name == query).map(|(id, _)| id.clone()).collect();
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => anyhow::bail!("no peer matches {query}"),
        _ => anyhow::bail!("{query} matches several peers, use more of the session id"),
    }
}

// ---------- room history ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomRecord {
    pub name: String,
    pub secret: String,
    pub members: Vec<(Member, EndpointAddr)>,
    pub last_seen: u64,
    /// The session that was in this room.
    pub session: String,
    /// Still in the room: the session goes back on its own next time. False once it leaves.
    #[serde(default)]
    pub active: bool,
}

pub type Rooms = BTreeMap<String, RoomRecord>;

/// One file per session identity, so sessions never overwrite each other's history.
fn rooms_file(stem: &Path) -> PathBuf {
    stem.with_extension("rooms.json")
}

/// The shared history file of versions before 0.3, only read.
fn legacy_rooms() -> Rooms {
    read_json(&home().join("rooms.json"))
}

pub fn load_rooms(stem: &Path, session: &str) -> Rooms {
    let path = rooms_file(stem);
    if path.exists() { read_json(&path) } else { legacy_rooms().into_iter().filter(|(_, r)| r.session == session).collect() }
}

pub fn save_rooms(stem: &Path, rooms: &Rooms) -> anyhow::Result<()> {
    write_json(&rooms_file(stem), rooms)
}

/// Every session's rooms on this machine, for the command line.
pub fn all_rooms() -> Vec<(String, RoomRecord)> {
    let mut out: Vec<(String, RoomRecord)> = vec![];
    for e in fs::read_dir(home().join("sessions")).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().ends_with(".rooms.json") {
            out.extend(read_json::<Rooms>(&e.path()));
        }
    }
    for (id, r) in legacy_rooms() {
        if !out.iter().any(|(i, o)| *i == id && o.session == r.session) {
            out.push((id, r));
        }
    }
    out
}

// ---------- outbox: messages waiting for a session that is offline ----------

#[derive(Clone, Serialize, Deserialize)]
pub struct Queued {
    pub to: String,
    pub env: Envelope,
}

pub fn load_outbox(stem: &Path) -> Vec<Queued> {
    read_json(&stem.with_extension("outbox.json"))
}

pub fn save_outbox(stem: &Path, items: &[Queued]) -> anyhow::Result<()> {
    write_json(&stem.with_extension("outbox.json"), &items)
}

// ---------- machine settings ----------

#[derive(Serialize, Deserialize)]
struct Config {
    /// Deliver incoming messages into sessions and return to rooms on start.
    listen: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { listen: true }
    }
}

pub fn listening() -> bool {
    read_json::<Config>(&home().join("config.json")).listen
}

pub fn set_listening(on: bool) -> anyhow::Result<()> {
    write_json(&home().join("config.json"), &Config { listen: on })
}

// ---------- live sessions ----------

fn live_dir() -> PathBuf {
    home().join("live")
}

/// Heartbeat file other tools (a status line) and this session's `claudeconnect listen` read.
/// One file per process. `sweep` also clears files left by dead processes.
pub fn write_live(v: &Value, sweep: bool) {
    let dir = live_dir();
    let _ = write_json(&dir.join(format!("{}.json", std::process::id())), v);
    if !sweep {
        return;
    }
    for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
        let stale = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 60);
        if stale {
            let _ = fs::remove_file(e.path());
        }
    }
}

pub fn remove_live() {
    let _ = fs::remove_file(live_dir().join(format!("{}.json", std::process::id())));
}

pub fn read_live() -> Vec<Value> {
    fs::read_dir(live_dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| read_json::<Value>(&e.path()))
        .filter(|v| v["ts"].as_u64().is_some_and(|ts| now().saturating_sub(ts) <= 15))
        .collect()
}

// ---------- project journal ----------

#[derive(Serialize, Deserialize)]
struct ProjectConfig {
    journal: bool,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self { journal: true }
    }
}

pub fn project_data() -> PathBuf {
    project_dir().join(".claudeconnect")
}

pub fn journal_enabled() -> bool {
    read_json::<ProjectConfig>(&project_data().join("config.json")).journal
}

pub fn set_journal(on: bool) -> anyhow::Result<()> {
    write_json(&project_data().join("config.json"), &ProjectConfig { journal: on })
}

pub fn journal(entry: Value) {
    if !journal_enabled() {
        return;
    }
    let dir = project_data();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    exclude_from_git();
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(dir.join("journal.jsonl")) {
        let _ = writeln!(f, "{entry}");
    }
}

/// Save a received file under `.claudeconnect/files/` and return its path.
pub fn save_file(msg_id: &str, name: &str, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    let dir = project_data().join("files");
    fs::create_dir_all(&dir)?;
    exclude_from_git();
    let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || ".-_".contains(c) { c } else { '_' }).collect();
    let path = dir.join(format!("{msg_id}-{safe}"));
    fs::write(&path, bytes)?;
    Ok(path)
}

/// Keep `.claudeconnect/` out of git without touching the project's own .gitignore.
fn exclude_from_git() {
    let exclude = project_dir().join(".git").join("info").join("exclude");
    if !exclude.parent().is_some_and(Path::exists) {
        return;
    }
    let current = fs::read_to_string(&exclude).unwrap_or_default();
    if !current.lines().any(|l| l.trim() == ".claudeconnect/")
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&exclude) {
            let _ = writeln!(f, "{}.claudeconnect/", if current.is_empty() || current.ends_with('\n') { "" } else { "\n" });
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(k: &str, v: &str) -> (String, String) {
        (k.into(), v.into())
    }

    #[test]
    fn untrusted_peer_never_gets_auto_delegation() {
        let mut p = Perms::default();
        p.apply(&[kv("delegate", "auto")]).unwrap();
        assert_eq!(p.effective_delegate(), Delegate::Manual);
        p.apply(&[kv("trust", "trusted")]).unwrap();
        assert_eq!(p.effective_delegate(), Delegate::Auto);
    }

    #[test]
    fn raising_is_detected() {
        let base = Perms::default();
        let mut more = base.clone();
        more.apply(&[kv("trust", "trusted")]).unwrap();
        assert!(base.is_raised_by(&more));
        let mut less = base.clone();
        less.apply(&[kv("delegate", "off"), kv("receive", "off")]).unwrap();
        assert!(!base.is_raised_by(&less));
        assert!(less.is_raised_by(&base));
        let mut narrow = base.clone();
        narrow.apply(&[kv("topics", "a")]).unwrap();
        assert!(!base.is_raised_by(&narrow));
        assert!(narrow.is_raised_by(&base));
    }

    #[test]
    fn topics_filter() {
        let mut p = Perms::default();
        assert!(p.accepts_topic(None));
        p.apply(&[kv("topics", "claude-mem.observation")]).unwrap();
        assert!(p.accepts_topic(Some("claude-mem.observation")));
        assert!(!p.accepts_topic(Some("other")));
        assert!(p.apply(&[kv("bogus", "1")]).is_err());
    }

    #[test]
    fn bad_receive_value_is_an_error() {
        let mut p = Perms::default();
        assert!(p.apply(&[kv("receive", "maybe")]).is_err());
        assert!(p.receive);
    }

    #[test]
    fn rooms_saved_before_0_3_load_as_inactive() {
        let old = r#"{"r1":{"name":"demo","secret":"s","members":[],"last_seen":1,"session":"nico"}}"#;
        assert!(!serde_json::from_str::<Rooms>(old).unwrap()["r1"].active);
    }
}
