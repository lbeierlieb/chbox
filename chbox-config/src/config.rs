//! Settings, lowest to highest precedence: built-in defaults, defaults.conf,
//! the directory's own file under dirs/, CHBOX_<KEY> environment variables.
//! Files hold KEY=value lines and '#' comments.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::pci;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A positive integer.
    Count,
    /// A positive integer with a K, M or G suffix.
    Size,
    /// A comma-separated list of port forwards, see `Forward`.
    Forwards(Dir),
    /// A comma-separated list of host PCI addresses, see `pci`.
    Devices,
    /// One of a few words, which the menu cycles through.
    Choice(&'static [&'static str]),
    /// The account whose keys the agents get, see `account_dir`.
    Account,
    /// A line of text.
    Text,
}

/// Which way port forwards go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    /// The host listens (on ADDR:HOST) and connects to the VM's port.
    ToVm,
    /// The VM listens (on 127.0.0.1:VM) and connects to the host's
    /// 127.0.0.1:HOST.
    ToHost,
}

fn count(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit())
}

impl Kind {
    pub fn valid(self, v: &str) -> bool {
        match self {
            Kind::Count => count(v),
            Kind::Size => {
                matches!(v.as_bytes().last(), Some(b'K' | b'M' | b'G')) && count(&v[..v.len() - 1])
            }
            Kind::Forwards(dir) => parse_forwards(v, dir).is_ok(),
            Kind::Devices => pci::parse_addrs(v).is_ok(),
            Kind::Choice(values) => values.contains(&v),
            Kind::Account => v == NO_ACCOUNT || account_name(v),
            Kind::Text => !v.is_empty() && v.trim() == v && !v.contains(char::is_control),
        }
    }
}

/// A port forward: `[ADDR/]HOST[:VM]`, the host's port first in both
/// directions; VM defaults to HOST. ADDR is the host address, 127.0.0.1 if left
/// out. Into the VM, it's where the host listens. Out of the VM it can only be
/// 127.0.0.1: the VM reaches nothing else on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Forward {
    pub addr: Ipv4Addr,
    pub host: u16,
    pub guest: u16,
}

fn port(s: &str) -> Result<u16, String> {
    s.parse()
        .ok()
        .filter(|&p| p != 0 && count(s))
        .ok_or_else(|| format!("\"{s}\" is not a port (1-65535)"))
}

impl Forward {
    pub fn parse(s: &str, dir: Dir) -> Result<Self, String> {
        let (addr, ports) = match s.trim().split_once('/') {
            Some((a, rest)) => {
                let addr = a
                    .parse()
                    .map_err(|_| format!("\"{a}\" is not an IPv4 address"))?;
                (addr, rest)
            }
            None => (Ipv4Addr::LOCALHOST, s.trim()),
        };
        if dir == Dir::ToHost && addr != Ipv4Addr::LOCALHOST {
            return Err("the VM can only reach ports on the host's localhost".into());
        }
        let (host, guest) = ports.split_once(':').unwrap_or((ports, ports));
        Ok(Forward {
            addr,
            host: port(host)?,
            guest: port(guest)?,
        })
    }

    /// The shortest spelling, as written to config files.
    pub fn short(&self) -> String {
        let mut s = String::new();
        if self.addr != Ipv4Addr::LOCALHOST {
            write!(s, "{}/", self.addr).unwrap();
        }
        write!(s, "{}", self.host).unwrap();
        if self.guest != self.host {
            write!(s, ":{}", self.guest).unwrap();
        }
        s
    }

    /// Every part spelled out, for run.sh and chbox-relay.
    pub fn long(&self) -> String {
        format!("{}/{}:{}", self.addr, self.host, self.guest)
    }

    /// Whether the two would listen on the same port.
    fn clashes(&self, other: &Forward, dir: Dir) -> bool {
        match dir {
            Dir::ToVm => {
                self.host == other.host
                    && (self.addr == other.addr
                        || self.addr.is_unspecified()
                        || other.addr.is_unspecified())
            }
            Dir::ToHost => self.guest == other.guest,
        }
    }
}

/// Checks that no two forwards listen on the same port.
pub fn check_forwards(list: &[Forward], dir: Dir) -> Result<(), String> {
    for (i, f) in list.iter().enumerate() {
        if list[..i].iter().any(|g| g.clashes(f, dir)) {
            return Err(match dir {
                Dir::ToVm => format!("host port {} is forwarded twice", f.host),
                Dir::ToHost => format!("VM port {} is forwarded twice", f.guest),
            });
        }
    }
    Ok(())
}

pub fn parse_forwards(v: &str, dir: Dir) -> Result<Vec<Forward>, String> {
    let list = v
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Forward::parse(s, dir))
        .collect::<Result<Vec<_>, _>>()?;
    check_forwards(&list, dir)?;
    Ok(list)
}

pub fn join_forwards(list: &[Forward], long: bool) -> String {
    let parts: Vec<String> = list
        .iter()
        .map(|f| if long { f.long() } else { f.short() })
        .collect();
    parts.join(if long { " " } else { ", " })
}

pub struct Setting {
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub default: &'static str,
    pub kind: Kind,
    /// Enabling it makes chbox use sudo; the menu marks it.
    pub sudo: bool,
    /// The submenu (its id) that has it, instead of the main list.
    pub menu: Option<&'static str>,
}

pub const ON_OFF: &[&str] = &["on", "off"];

/// The coding agents in the VM, by the command that starts them, or none
/// (just a shell).
pub const AGENTS: &[&str] = &["claude", "codex", "opencode", "none"];

pub const SETTINGS: &[Setting] = &[
    Setting {
        key: "CPUS",
        label: "vCPUs",
        help: "number of vCPUs",
        default: "4",
        kind: Kind::Count,
        sudo: false,
        menu: None,
    },
    Setting {
        key: "MEMORY",
        label: "Memory",
        help: "guest RAM, e.g. 8G or 512M",
        default: "8G",
        kind: Kind::Size,
        sudo: false,
        menu: None,
    },
    Setting {
        key: "NESTED",
        label: "Nested VMs",
        help: "on or off: whether the VM can run VMs itself with KVM, e.g. a NixOS \
               test's driverInteractive (builds run on the host and don't need it)",
        default: "on",
        kind: Kind::Choice(ON_OFF),
        sudo: false,
        menu: None,
    },
    Setting {
        key: "FORWARD_TO_VM",
        label: "Ports host → VM",
        help: "host ports forwarded to ports in the VM, e.g. 8080, 8080:3000 \
               (host:VM) or 0.0.0.0/8080 (all host interfaces, not just localhost)",
        default: "",
        kind: Kind::Forwards(Dir::ToVm),
        sudo: false,
        menu: None,
    },
    Setting {
        key: "FORWARD_TO_HOST",
        label: "Ports VM → host",
        help: "ports on the host's localhost the VM can reach on its own localhost, \
               e.g. 5432, or 5432:15432 (host:VM). Services on localhost often trust \
               every connection: only list what the VM may use",
        default: "",
        kind: Kind::Forwards(Dir::ToHost),
        sudo: false,
        menu: None,
    },
    Setting {
        key: "PCI_DEVICES",
        label: "PCI devices",
        help: "host PCI devices passed through to the VM with vfio-pci, \
               e.g. 01:00.0. The host can't use them while the VM runs",
        default: "",
        kind: Kind::Devices,
        sudo: true,
        menu: None,
    },
    Setting {
        key: "AGENT",
        label: "Agent",
        help: "the coding agent that starts in the VM: claude (Claude Code), codex, \
               opencode, or none for just a shell. All are installed, to start by hand",
        default: "claude",
        kind: Kind::Choice(AGENTS),
        sudo: false,
        menu: None,
    },
    Setting {
        key: "ACCOUNT",
        label: "Account",
        help: "whose keys the agents get (e.g. company or private): default, an account \
               you created, or none for no keys (log in in the VM instead). The keys \
               are in the agents' submenus",
        default: DEFAULT_ACCOUNT,
        kind: Kind::Account,
        sudo: false,
        menu: None,
    },
    note("CLAUDE_NOTE", "claude"),
    prompts("CLAUDE_PROMPTS", "claude"),
    note("CODEX_NOTE", "codex"),
    prompts("CODEX_PROMPTS", "codex"),
    note("OPENCODE_NOTE", "opencode"),
    prompts("OPENCODE_PROMPTS", "opencode"),
    Setting {
        key: "GIT_NAME",
        label: "Name",
        help: "the name on commits made in the VM, by default the user.name your git \
               config has for this directory (its .git/config, else the global one)",
        default: "",
        kind: Kind::Text,
        sudo: false,
        menu: Some("git"),
    },
    Setting {
        key: "GIT_EMAIL",
        label: "Email",
        help: "the email on commits made in the VM, by default the user.email your git \
               config has for this directory (its .git/config, else the global one)",
        default: "",
        kind: Kind::Text,
        sudo: false,
        menu: Some("git"),
    },
];

const fn note(key: &'static str, agent: &'static str) -> Setting {
    Setting {
        key,
        label: "Sandbox note",
        help: "on or off: whether the agent gets instructions about the VM: that the \
               Nix store and builds are the host's, how to get logs and debug NixOS \
               tests, not to collect garbage",
        default: "on",
        kind: Kind::Choice(ON_OFF),
        sudo: false,
        menu: Some(agent),
    }
}

const fn prompts(key: &'static str, agent: &'static str) -> Setting {
    Setting {
        key,
        label: "Permission prompts",
        help: "skip or ask: whether the agent asks before running commands and \
               editing files. The VM is the sandbox, so it skips them by default",
        default: "skip",
        kind: Kind::Choice(&["skip", "ask"]),
        sudo: false,
        menu: Some(agent),
    }
}

/// A key or token for the agents: a file of its own in an account's
/// directory (see `account_dir`), only readable by the user.
pub struct Secret {
    pub file: &'static str,
    pub label: &'static str,
    /// For the summary in the main list.
    pub short: &'static str,
    pub help: &'static str,
}

pub const CLAUDE_TOKEN: Secret = Secret {
    file: "claude-token",
    label: "Claude token",
    short: "token",
    help: "a long-lived login for your Claude subscription, from 'claude \
           setup-token' (on the host or in the VM). Without one, log in in the VM, \
           once per directory",
};
pub const ANTHROPIC_KEY: Secret = Secret {
    file: "anthropic-api-key",
    label: "Anthropic API key",
    short: "Anthropic key",
    help: "an API key from console.anthropic.com, billed per use. Claude Code \
           uses it if there's no Claude token. Also used by opencode",
};
pub const OPENAI_KEY: Secret = Secret {
    file: "openai-api-key",
    label: "OpenAI API key",
    short: "OpenAI key",
    help: "an API key from platform.openai.com, billed per use. Without one, log \
           in to Codex in the VM (e.g. with ChatGPT), once per directory. Also used \
           by opencode",
};

/// Accounts are sets of keys for directories to choose from, each a directory
/// under accounts/ in the config home. Directories use `default` unless they
/// choose another; it may not exist yet (no keys).
pub const DEFAULT_ACCOUNT: &str = "default";
/// ACCOUNT=none: no keys at all.
pub const NO_ACCOUNT: &str = "none";

/// Whether `s` can name an account: a plain word (it's a directory name).
pub fn account_name(s: &str) -> bool {
    s != NO_ACCOUNT
        && s.len() <= 64
        && s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Where an account's keys are; none for ACCOUNT=none.
pub fn account_dir(home: &Path, account: &str) -> Option<PathBuf> {
    (account != NO_ACCOUNT).then(|| home.join("accounts").join(account))
}

/// The accounts there are: default, then the ones under accounts/.
pub fn accounts(home: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(home.join("accounts"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| account_name(n) && n != DEFAULT_ACCOUNT)
        .collect();
    names.sort();
    names.insert(0, DEFAULT_ACCOUNT.to_string());
    names
}

/// Creates an account's directory, only accessible by the user.
pub fn create_account(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

impl Secret {
    /// In `dir`, the account's directory.
    pub fn path(&self, dir: &Path) -> PathBuf {
        dir.join(self.file)
    }

    pub fn is_set(&self, dir: &Path) -> bool {
        fs::metadata(self.path(dir)).is_ok_and(|m| m.len() > 0)
    }

    pub fn save(&self, dir: &Path, value: &str) -> io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        create_account(dir)?;
        let path = self.path(dir);
        let tmp = path.with_extension("tmp");
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        writeln!(f, "{}", value.trim())?;
        fs::rename(&tmp, &path)
    }

    pub fn remove(&self, dir: &Path) -> io::Result<()> {
        fs::remove_file(self.path(dir))
    }
}

/// A submenu of the main list: keys, then the settings that name it.
pub struct Submenu {
    /// For an agent, its command.
    pub id: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub secrets: &'static [&'static Secret],
}

const AGENT_HELP: &str = "its keys, and how it runs in the VM. The keys are the \
                          account's (see Account), the rest is set like the other \
                          settings";

pub const SUBMENUS: &[Submenu] = &[
    Submenu {
        id: "claude",
        label: "Claude Code",
        help: AGENT_HELP,
        secrets: &[&CLAUDE_TOKEN, &ANTHROPIC_KEY],
    },
    Submenu {
        id: "codex",
        label: "Codex",
        help: AGENT_HELP,
        secrets: &[&OPENAI_KEY],
    },
    Submenu {
        id: "opencode",
        label: "opencode",
        help: AGENT_HELP,
        secrets: &[&ANTHROPIC_KEY, &OPENAI_KEY],
    },
    Submenu {
        id: "git",
        label: "Git",
        help: "who commits in the VM: the name and email git uses there, by default \
               the ones your git config has for this directory",
        secrets: &[],
    },
];

pub fn setting(key: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.key == key)
}

impl Setting {
    /// Why `v` is not a valid value, if it isn't.
    pub fn check(&self, v: &str) -> Result<(), String> {
        match self.kind {
            Kind::Forwards(dir) => parse_forwards(v, dir).map(|_| ()),
            Kind::Devices => pci::parse_addrs(v).map(|_| ()),
            kind if kind.valid(v) => Ok(()),
            _ => Err(self.help.to_string()),
        }
    }

    /// `v` (valid) normalized: lists in the spelled-out form, space-separated.
    pub fn resolved(&self, v: &str) -> String {
        match self.kind {
            Kind::Forwards(dir) => join_forwards(&parse_forwards(v, dir).unwrap_or_default(), true),
            Kind::Devices => pci::parse_addrs(v).unwrap_or_default().join(" "),
            _ => v.to_string(),
        }
    }

    /// `v` (valid) for display.
    pub fn display(&self, v: &str) -> String {
        match self.kind {
            Kind::Forwards(_) | Kind::Devices | Kind::Text if v.trim().is_empty() => {
                "none".to_string()
            }
            Kind::Forwards(dir) => {
                join_forwards(&parse_forwards(v, dir).unwrap_or_default(), false)
            }
            Kind::Devices => {
                let list = pci::parse_addrs(v).unwrap_or_default();
                let short: Vec<&str> = list.iter().map(|a| pci::short_addr(a)).collect();
                short.join(", ")
            }
            _ => v.to_string(),
        }
    }
}

fn env_var(key: &str) -> String {
    format!("CHBOX_{key}")
}

/// `$XDG_CONFIG_HOME/chbox`, or `~/.config/chbox`.
pub fn config_home() -> Result<PathBuf, String> {
    let nonempty = |var| std::env::var_os(var).filter(|v| !v.is_empty());
    let base = match nonempty("XDG_CONFIG_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(nonempty("HOME").ok_or("HOME is not set")?).join(".config"),
    };
    Ok(base.join("chbox"))
}

/// The file for a directory is named after its path, see `dir_name`.
pub fn dir_config_path(home: &Path, dir: &Path) -> PathBuf {
    home.join("dirs").join(format!("{}.conf", dir_name(dir)))
}

/// The directory's persistent agent state (logins, sessions, the agents' own
/// settings): a subdirectory per agent, shared into the VM read-write.
pub fn dir_state_path(home: &Path, dir: &Path) -> PathBuf {
    home.join("state").join(dir_name(dir))
}

/// A name after the directory's path: '/' becomes '-', bytes outside a safe
/// set become %XX (so the mapping is unambiguous), e.g.
/// /home/me/src/my-app -> home-me-src-my%2Dapp.
fn dir_name(dir: &Path) -> String {
    let bytes = dir.as_os_str().as_bytes();
    let mut name = String::new();
    for &b in bytes.strip_prefix(b"/").unwrap_or(bytes) {
        match b {
            b'/' => name.push('-'),
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'.'
            | b'_'
            | b'+'
            | b','
            | b'@'
            | b'='
            | b'~' => name.push(b as char),
            _ => write!(name, "%{b:02X}").unwrap(),
        }
    }
    if name.is_empty() {
        name.push('-');
    }
    // Stay below the usual 255-byte file name limit.
    if name.len() > 200 {
        name.truncate(150);
        write!(name, "~{:016x}", fnv1a(bytes)).unwrap();
    }
    name
}

/// A stable hash (unlike std's), so long names map to the same file over time.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

#[derive(Default, Debug)]
pub struct Parsed {
    pub values: BTreeMap<String, String>,
    /// Lines with settings this version doesn't know, kept when saving.
    pub extra: Vec<String>,
    pub warnings: Vec<String>,
}

fn is_key(k: &str) -> bool {
    let mut bytes = k.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_uppercase())
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// `name` is used in messages.
pub fn parse(text: &str, name: &str) -> Result<Parsed, String> {
    let mut p = Parsed::default();
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .filter(|(k, _)| is_key(k))
            .ok_or_else(|| format!("{name}:{n}: expected KEY=value"))?;
        let value = value.trim_end();
        match setting(key) {
            None => {
                p.warnings
                    .push(format!("{name}:{n}: unknown setting {key}, ignored"));
                p.extra.push(line.to_string());
            }
            Some(s) => match s.check(value) {
                Ok(()) => {
                    p.values.insert(key.to_string(), value.to_string());
                }
                Err(why) => return Err(format!("{name}:{n}: invalid {key}={value} ({why})")),
            },
        }
    }
    Ok(p)
}

fn read(path: &Path) -> Result<Parsed, String> {
    match fs::read_to_string(path) {
        Ok(text) => parse(&text, &path.display().to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Parsed::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Default,
    Global,
    Dir,
    /// The environment variable's name.
    Env(String),
    /// Git config, for the settings that default to it: which one.
    Git(String),
}

pub struct Config {
    pub dir: PathBuf,
    pub global_path: PathBuf,
    pub dir_path: PathBuf,
    pub state_path: PathBuf,
    /// The config home, e.g. ~/.config/chbox: also where the accounts are.
    pub home: PathBuf,
    pub global: BTreeMap<String, String>,
    /// The directory's own settings: what the menu edits and saves.
    pub dircfg: BTreeMap<String, String>,
    pub extra: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    /// Settings that default to git config: their value there, and which
    /// config it is. Filled by `read_git`.
    pub from_git: BTreeMap<String, (String, String)>,
}

impl Config {
    pub fn load(
        dir: &Path,
        home: &Path,
        getenv: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let global_path = home.join("defaults.conf");
        let dir_path = dir_config_path(home, dir);
        let global = read(&global_path)?;
        let own = read(&dir_path)?;
        let mut env = BTreeMap::new();
        for s in SETTINGS {
            let var = env_var(s.key);
            if let Some(v) = getenv(&var).filter(|v| !v.is_empty()) {
                if let Err(why) = s.check(&v) {
                    return Err(format!("invalid {var}={v} ({why})"));
                }
                env.insert(s.key.to_string(), v);
            }
        }
        let mut warnings = global.warnings;
        warnings.extend(own.warnings);
        Ok(Config {
            dir: dir.to_path_buf(),
            global_path,
            dir_path,
            state_path: dir_state_path(home, dir),
            home: home.to_path_buf(),
            global: global.values,
            dircfg: own.values,
            extra: own.extra,
            env,
            warnings,
            from_git: BTreeMap::new(),
        })
    }

    /// What the directory inherits: from defaults.conf, git config or built in.
    pub fn inherited(&self, key: &str) -> (String, Source) {
        if let Some(v) = self.global.get(key) {
            (v.clone(), Source::Global)
        } else if let Some((v, which)) = self.from_git.get(key) {
            (v.clone(), Source::Git(which.clone()))
        } else {
            (
                setting(key).map_or("", |s| s.default).to_string(),
                Source::Default,
            )
        }
    }

    /// Reads the git identity the directory has (its repo's config, else the
    /// global one), which GIT_NAME and GIT_EMAIL default to.
    pub fn read_git(&mut self) {
        for (key, name) in [("GIT_NAME", "user.name"), ("GIT_EMAIL", "user.email")] {
            let out = std::process::Command::new("git")
                .args(["config", "--show-scope", "--get", name])
                .current_dir(&self.dir)
                .stderr(std::process::Stdio::null())
                .output();
            let Ok(out) = out else { continue };
            let text = String::from_utf8_lossy(&out.stdout);
            let Some((scope, value)) = text.trim_end_matches('\n').split_once('\t') else {
                continue;
            };
            let which = match scope {
                "local" | "worktree" => "repo's git config",
                "global" => "global git config",
                "system" => "system git config",
                _ => "git config",
            };
            if setting(key).is_some_and(|s| s.check(value).is_ok()) {
                self.from_git
                    .insert(key.to_string(), (value.to_string(), which.to_string()));
            }
        }
    }

    /// The directory of the account the directory uses; none for no keys.
    pub fn key_dir(&self) -> Option<PathBuf> {
        account_dir(&self.home, &self.effective("ACCOUNT").0)
    }

    /// The account must exist, or the VM would quietly boot without keys.
    pub fn check_account(&self) -> Result<(), String> {
        let account = self.effective("ACCOUNT").0;
        match self.key_dir() {
            Some(dir) if account != DEFAULT_ACCOUNT && !dir.is_dir() => Err(format!(
                "there's no account {account} ({} doesn't exist): create it in the menu, \
                 chbox -m",
                dir.display()
            )),
            _ => Ok(()),
        }
    }

    /// Checks the settings that are fine alone but not together: a VM port
    /// forwarded both ways would have the guest relay forward to itself.
    pub fn check_combination(&self) -> Result<(), String> {
        let list = |key, dir| parse_forwards(&self.effective(key).0, dir).unwrap_or_default();
        let to_vm = list("FORWARD_TO_VM", Dir::ToVm);
        for f in list("FORWARD_TO_HOST", Dir::ToHost) {
            if to_vm.iter().any(|g| g.guest == f.guest) {
                return Err(format!(
                    "VM port {} is forwarded both to and from the host",
                    f.guest
                ));
            }
        }
        Ok(())
    }

    pub fn effective(&self, key: &str) -> (String, Source) {
        if let Some(v) = self.env.get(key) {
            (v.clone(), Source::Env(env_var(key)))
        } else if let Some(v) = self.dircfg.get(key) {
            (v.clone(), Source::Dir)
        } else {
            self.inherited(key)
        }
    }

    pub fn render(&self) -> String {
        let mut out = format!(
            "# chbox settings for {}\n# Written by 'chbox --menu', which does not keep comments.\n",
            self.dir.display()
        );
        for s in SETTINGS {
            if let Some(v) = self.dircfg.get(s.key) {
                writeln!(out, "{}={v}", s.key).unwrap();
            }
        }
        for line in &self.extra {
            writeln!(out, "{line}").unwrap();
        }
        out
    }

    /// Writes the directory's file atomically.
    pub fn save(&self) -> io::Result<()> {
        if let Some(parent) = self.dir_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self
            .dir_path
            .with_extension(format!("conf.{}.tmp", std::process::id()));
        fs::write(&tmp, self.render())
            .and_then(|()| fs::rename(&tmp, &self.dir_path))
            .inspect_err(|_| {
                let _ = fs::remove_file(&tmp);
            })
    }

    /// For `chbox --show-config`.
    pub fn show(&self) -> String {
        let mut out = format!("directory: {}\n", self.dir.display());
        let missing = if self.dir_path.exists() {
            ""
        } else {
            " (not created yet)"
        };
        writeln!(out, "config:    {}{missing}", self.dir_path.display()).unwrap();
        writeln!(out, "state:     {}", self.state_path.display()).unwrap();
        let keys = self
            .key_dir()
            .map_or("none".to_string(), |d| d.display().to_string());
        writeln!(out, "keys:      {keys}\n").unwrap();
        for s in SETTINGS {
            let (value, source) = self.effective(s.key);
            let source = match source {
                Source::Default => "default".to_string(),
                Source::Global => self.global_path.display().to_string(),
                Source::Dir => self.dir_path.display().to_string(),
                Source::Env(var) => format!("${var}"),
                Source::Git(which) => which,
            };
            writeln!(out, "{:<14} {:<8} {source}", s.key, s.display(&value)).unwrap();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("chbox-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("dirs")).unwrap();
        dir
    }

    #[test]
    fn secrets() {
        use std::os::unix::fs::PermissionsExt;
        let home = tmp_home("secrets");
        assert!(!OPENAI_KEY.is_set(&home));
        OPENAI_KEY.save(&home, " sk-abc\n").unwrap();
        assert!(OPENAI_KEY.is_set(&home));
        let path = OPENAI_KEY.path(&home);
        assert_eq!(fs::read_to_string(&path).unwrap(), "sk-abc\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        OPENAI_KEY.remove(&home).unwrap();
        assert!(!OPENAI_KEY.is_set(&home));
        // Every submenu setting is in a submenu that exists.
        for s in SETTINGS {
            if let Some(id) = s.menu {
                assert!(SUBMENUS.iter().any(|m| m.id == id), "{}", s.key);
            }
        }
    }

    #[test]
    fn accounts_() {
        use std::os::unix::fs::PermissionsExt;
        let home = tmp_home("accounts");
        for ok in ["work", "Private_2", "a-b"] {
            assert!(Kind::Account.valid(ok), "{ok}");
        }
        for bad in ["", "-x", "a/b", "..", "a b", &"x".repeat(65)] {
            assert!(!Kind::Account.valid(bad), "{bad}");
        }
        assert!(Kind::Account.valid("none") && !account_name("none"));
        assert_eq!(account_dir(&home, "none"), None);
        let default = home.join("accounts/default");
        assert_eq!(account_dir(&home, "default"), Some(default.clone()));
        let work = account_dir(&home, "work").unwrap();
        assert_eq!(work, home.join("accounts/work"));

        assert_eq!(accounts(&home), ["default"]);
        CLAUDE_TOKEN.save(&work, "t").unwrap();
        let mode = fs::metadata(&work).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        create_account(&home.join("accounts/abc")).unwrap();
        fs::write(home.join("accounts/file"), "").unwrap();
        assert_eq!(accounts(&home), ["default", "abc", "work"]);

        // A directory's account must exist, except the default.
        let dir = Path::new("/p");
        let account = |v: &str| {
            let v = v.to_string();
            Config::load(dir, &home, move |k| {
                (k == "CHBOX_ACCOUNT").then(|| v.clone())
            })
            .unwrap()
        };
        let c = account("work");
        assert_eq!(c.key_dir(), Some(work));
        assert!(c.check_account().is_ok());
        assert!(account("gone").check_account().is_err());
        assert!(account("none").check_account().is_ok());
        let c = Config::load(dir, &home, |_| None).unwrap();
        assert_eq!(c.key_dir(), Some(default.clone()));
        assert!(c.check_account().is_ok());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn validation() {
        assert!(Kind::Count.valid("4"));
        assert!(Kind::Count.valid("12"));
        for bad in ["", "0", "04", "-1", "4 ", "x"] {
            assert!(!Kind::Count.valid(bad), "{bad:?}");
        }
        assert!(Kind::Size.valid("8G"));
        assert!(Kind::Size.valid("512M"));
        for bad in ["", "G", "8", "0G", "8T", "8g", "8GB", "ä"] {
            assert!(!Kind::Size.valid(bad), "{bad:?}");
        }
        const ON: Kind = Kind::Choice(ON_OFF);
        assert!(ON.valid("on") && ON.valid("off"));
        for bad in ["", "On", "yes", "1"] {
            assert!(!ON.valid(bad), "{bad:?}");
        }
    }

    #[test]
    fn escaping() {
        let home = Path::new("/h");
        let name = |dir: &str| {
            let p = dir_config_path(home, Path::new(dir));
            p.file_name().unwrap().to_str().unwrap().to_string()
        };
        assert_eq!(name("/home/me/src/my-app"), "home-me-src-my%2Dapp.conf");
        assert_eq!(name("/tmp/my-dir ä"), "tmp-my%2Ddir%20%C3%A4.conf");
        assert_eq!(name("/"), "-.conf");
        assert_ne!(name("/a-b"), name("/a/b"));
        let long = format!("/{}", "x".repeat(300));
        let n = name(&long);
        assert!(n.len() < 255);
        assert_ne!(n, name(&format!("{long}y")));
        assert_eq!(
            dir_state_path(home, Path::new("/home/me/src/my-app")),
            Path::new("/h/state/home-me-src-my%2Dapp")
        );
    }

    #[test]
    fn parsing() {
        let p = parse("# c\n\n  # indented\nCPUS=2  \nFOO=1\n", "f").unwrap();
        assert_eq!(p.values["CPUS"], "2");
        assert_eq!(p.extra, ["FOO=1"]);
        assert_eq!(p.warnings, ["f:5: unknown setting FOO, ignored"]);
        assert_eq!(
            parse("garbage", "f").unwrap_err(),
            "f:1: expected KEY=value"
        );
        assert_eq!(
            parse(" CPUS=2", "f").unwrap_err(),
            "f:1: expected KEY=value"
        );
        assert!(
            parse("MEMORY=lots", "f")
                .unwrap_err()
                .starts_with("f:1: invalid MEMORY=lots")
        );
    }

    #[test]
    fn layering_and_save() {
        let home = tmp_home("layers");
        let dir = Path::new("/some/project");
        fs::write(
            home.join("defaults.conf"),
            "MEMORY=16G\nFORWARD_TO_VM=8080\n",
        )
        .unwrap();
        fs::write(dir_config_path(&home, dir), "CPUS=2\nMEMORY=4G\nNEW=x\n").unwrap();
        let env = |k: &str| (k == "CHBOX_CPUS").then(|| "6".to_string());
        let mut c = Config::load(dir, &home, env).unwrap();
        assert_eq!(
            c.effective("CPUS"),
            ("6".into(), Source::Env("CHBOX_CPUS".into()))
        );
        assert_eq!(c.effective("MEMORY"), ("4G".into(), Source::Dir));
        assert_eq!(
            c.effective("FORWARD_TO_VM"),
            ("8080".into(), Source::Global)
        );
        assert_eq!(c.inherited("CPUS"), ("4".into(), Source::Default));

        c.dircfg.remove("MEMORY");
        c.save().unwrap();
        let c = Config::load(dir, &home, |_| None).unwrap();
        assert_eq!(c.effective("CPUS"), ("2".into(), Source::Dir));
        assert_eq!(c.effective("MEMORY"), ("16G".into(), Source::Global));
        assert_eq!(c.extra, ["NEW=x"]);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn bad_env() {
        let home = tmp_home("env");
        let env = |k: &str| (k == "CHBOX_CPUS").then(|| "0".to_string());
        let err = Config::load(Path::new("/p"), &home, env).err().unwrap();
        assert_eq!(err, "invalid CHBOX_CPUS=0 (number of vCPUs)");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn forwards() {
        let f = Forward::parse("8080", Dir::ToVm).unwrap();
        assert_eq!((f.addr, f.host, f.guest), (Ipv4Addr::LOCALHOST, 8080, 8080));
        let f = Forward::parse(" 0.0.0.0/8080:3000 ", Dir::ToVm).unwrap();
        assert_eq!(
            (f.addr, f.host, f.guest),
            (Ipv4Addr::UNSPECIFIED, 8080, 3000)
        );
        assert_eq!(f.short(), "0.0.0.0/8080:3000");
        assert_eq!(
            Forward::parse("8080:8080", Dir::ToVm).unwrap().short(),
            "8080"
        );
        assert_eq!(
            Forward::parse("1/2:3", Dir::ToVm).unwrap_err(),
            "\"1\" is not an IPv4 address"
        );
        for bad in ["", "0", "65536", "+80", "080", "80:", ":80", "80:x"] {
            assert!(Forward::parse(bad, Dir::ToVm).is_err(), "{bad:?}");
        }

        let list = parse_forwards("8080, 9000:3000,,0.0.0.0/5000", Dir::ToVm).unwrap();
        assert_eq!(join_forwards(&list, false), "8080, 9000:3000, 0.0.0.0/5000");
        assert_eq!(
            join_forwards(&list, true),
            "127.0.0.1/8080:8080 127.0.0.1/9000:3000 0.0.0.0/5000:5000"
        );
        assert!(parse_forwards("", Dir::ToVm).unwrap().is_empty());
        assert!(parse_forwards("8080, 127.0.0.2/8080", Dir::ToVm).is_ok());
        let twice = "host port 8080 is forwarded twice";
        assert_eq!(
            parse_forwards("8080, 8080:1", Dir::ToVm).unwrap_err(),
            twice
        );
        assert_eq!(
            parse_forwards("8080, 0.0.0.0/8080", Dir::ToVm).unwrap_err(),
            twice
        );

        let s = setting("FORWARD_TO_VM").unwrap();
        assert_eq!(s.display(""), "none");
        assert_eq!(s.resolved("80:8000"), "127.0.0.1/80:8000");
        let p = parse("FORWARD_TO_VM=\nCPUS=2\n", "f").unwrap();
        assert_eq!(p.values["FORWARD_TO_VM"], "");
        assert!(
            parse("FORWARD_TO_VM=1,1", "f")
                .unwrap_err()
                .ends_with("(host port 1 is forwarded twice)")
        );
    }

    #[test]
    fn forwards_to_host() {
        let f = Forward::parse("5432:15432", Dir::ToHost).unwrap();
        assert_eq!((f.host, f.guest), (5432, 15432));
        assert!(Forward::parse("127.0.0.1/5432", Dir::ToHost).is_ok());
        assert_eq!(
            Forward::parse("0.0.0.0/5432", Dir::ToHost).unwrap_err(),
            "the VM can only reach ports on the host's localhost"
        );
        // Unique by the port the VM listens on.
        assert!(parse_forwards("5432, 5433:5432", Dir::ToHost).is_err());
        assert!(parse_forwards("5432, 5432:5433", Dir::ToHost).is_ok());
        assert_eq!(
            setting("FORWARD_TO_HOST").unwrap().resolved("5432"),
            "127.0.0.1/5432:5432"
        );
    }

    #[test]
    fn devices() {
        let s = setting("PCI_DEVICES").unwrap();
        assert!(s.check("01:00.0, 0000:01:00.1").is_ok());
        assert_eq!(
            s.check("01:00.0,1:0.0").unwrap_err(),
            "\"1:0.0\" is not a PCI address like 0000:01:00.0"
        );
        assert_eq!(
            s.resolved("01:00.0, 0000:01:00.1"),
            "0000:01:00.0 0000:01:00.1"
        );
        assert_eq!(
            s.display("0000:01:00.0,0001:02:00.0"),
            "01:00.0, 0001:02:00.0"
        );
        assert_eq!(s.display(""), "none");
    }

    #[test]
    fn combination() {
        let home = tmp_home("combination");
        let dir = Path::new("/p");
        let env = |vm: &'static str, host: &'static str| {
            move |k: &str| match k {
                "CHBOX_FORWARD_TO_VM" => Some(vm.to_string()),
                "CHBOX_FORWARD_TO_HOST" => Some(host.to_string()),
                _ => None,
            }
        };
        let c = Config::load(dir, &home, env("8080:3000", "3000")).unwrap();
        assert_eq!(
            c.check_combination().unwrap_err(),
            "VM port 3000 is forwarded both to and from the host"
        );
        let c = Config::load(dir, &home, env("8080:3000", "3000:3001")).unwrap();
        assert!(c.check_combination().is_ok());
        fs::remove_dir_all(home).unwrap();
    }
}
