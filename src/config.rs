//! The global config: parsed strictly, since a
//! typo must not silently boot a box without a channel or a credential.

use std::fmt;
use std::marker::PhantomData;
use std::net::Ipv4Addr;
use std::path::{Component, Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::Deserialize;

use crate::guest;
use crate::instance::Instance;
use crate::names;

pub const DEFAULT_PREFIX: &str = "bento-";
pub const DEFAULT_LOOPBACK: &str = "127.77.0.0/24";
pub const DEFAULT_DISK_GIB: u64 = 64;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub instance: InstanceConfig,
    pub disk_gib: u64,
    /// Sorted by name (their vsock ports follow that order).
    pub channels: Vec<Channel>,
    /// In config order: earlier tools come first on PATH.
    pub tools: Vec<(String, String)>,
    pub copy: Vec<Entry>,
    pub env: Vec<(String, String)>,
    pub env_files: Vec<(String, PathBuf)>,
    /// Git hosts (as in `https://<host>/…`), each with its token file and
    /// forge, in config order.
    pub git: Vec<GitHost>,
    /// The port in the URLs `cell ports` prints on the host (80: none). The
    /// proxy listens on guest::PROXY_PORT whatever it is: a host that sends
    /// another port there does that itself.
    pub url_port: u16,
    /// `boxes.<name>`, by name: what the config says of a box of that name.
    pub boxes: Vec<(String, BoxConfig)>,
}

/// A `git` entry: a host's token, for git's credential helper and, by its
/// kind, gh's or glab's config.
#[derive(Debug, Clone, PartialEq)]
pub struct GitHost {
    pub host: String,
    pub token: PathBuf,
    pub kind: GitKind,
}

/// The forge a git host runs: which CLI gets its token, and the username git
/// sends with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitKind {
    /// gh's hosts.yml.
    Github,
    /// glab's config.yml.
    Gitlab,
    /// git's credential helper only (Gitea, Forgejo, Bitbucket, ...).
    Other,
}

impl GitKind {
    /// The kind of a host whose entry names none: github.com is GitHub, any
    /// other host GitLab.
    pub fn of(host: &str) -> GitKind {
        if host == "github.com" {
            GitKind::Github
        } else {
            GitKind::Gitlab
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoxConfig {
    /// Its address, in place of the next free one: no other box gets it.
    pub ip: Option<Ipv4Addr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InstanceConfig {
    pub prefix: String,
    pub loopback: Loopback,
}

/// An IPv4 range inside 127.0.0.0/8, one address per box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Loopback {
    pub network: Ipv4Addr,
    pub len: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Channel {
    pub name: String,
    pub socket: PathBuf,
}

/// A `copy` entry: a guest path (absolute, `~` expanded to the host's HOME)
/// and a host path, copied in at each boot.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub guest: String,
    pub host: PathBuf,
    /// Copied when the guest path is missing, never replaced (a file the
    /// box's programs keep their state in).
    pub if_missing: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            instance: InstanceConfig {
                prefix: DEFAULT_PREFIX.into(),
                loopback: Loopback::parse(DEFAULT_LOOPBACK).expect("default loopback"),
            },
            disk_gib: DEFAULT_DISK_GIB,
            channels: vec![],
            tools: vec![],
            copy: vec![],
            env: vec![],
            env_files: vec![],
            git: vec![],
            url_port: guest::PROXY_PORT,
            boxes: vec![],
        }
    }
}

impl Loopback {
    pub fn parse(s: &str) -> Result<Loopback> {
        let (addr, len) = s
            .split_once('/')
            .ok_or_else(|| anyhow!("loopback '{s}': expected <address>/<length>"))?;
        let addr: Ipv4Addr = addr
            .parse()
            .map_err(|_| anyhow!("loopback '{s}': bad address"))?;
        let len: u8 = len
            .parse()
            .map_err(|_| anyhow!("loopback '{s}': bad length"))?;
        if !(8..=30).contains(&len) {
            bail!("loopback '{s}': the length must be 8 to 30");
        }
        let mask = u32::MAX << (32 - len);
        let network = Ipv4Addr::from(u32::from(addr) & mask);
        if network.octets()[0] != 127 {
            bail!("loopback '{s}': must be inside 127.0.0.0/8");
        }
        if u32::from(addr) != u32::from(network) {
            bail!("loopback '{s}': has host bits set (the network is {network}/{len})");
        }
        Ok(Loopback { network, len })
    }

    /// Addresses for boxes: the range without its network and broadcast
    /// addresses, in order.
    pub fn hosts(&self) -> impl Iterator<Item = Ipv4Addr> {
        let base = u32::from(self.network);
        let size = 1u32 << (32 - self.len);
        (1..size - 1).map(move |i| Ipv4Addr::from(base + i))
    }

    /// Whether `ip` is one of `hosts`.
    pub fn holds(&self, ip: Ipv4Addr) -> bool {
        let (base, ip) = (u32::from(self.network), u32::from(ip));
        let size = 1u32 << (32 - self.len);
        ip > base && ip - base < size - 1
    }
}

/// Read and check the config of `instance`. A missing file is the defaults,
/// unless `BENTO_HOME` is set (then it must exist and set `instance`).
pub fn load(instance: &Instance) -> Result<Config> {
    let path = instance.config_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    parse(text.as_deref(), instance).with_context(|| format!("config {}", path.display()))
}

/// The file as written: an unknown key fails, and serde's message names it
/// by its path (`channels.wok.mode`). The values are checked by `parse`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, expecting = "a mapping")]
struct File {
    instance: Option<FileInstance>,
    disk_gib: Option<u64>,
    #[serde(default)]
    channels: Pairs<FileChannel>,
    #[serde(default)]
    tools: Pairs<String>,
    #[serde(default)]
    copy: Vec<FileCopy>,
    #[serde(default)]
    env: Pairs<String>,
    #[serde(default)]
    env_files: Pairs<String>,
    #[serde(default)]
    git: Pairs<FileGit>,
    url_port: Option<u16>,
    #[serde(default)]
    boxes: Pairs<FileBox>,
}

/// A `git` value: the token file, or `{token, kind}`.
#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "a token file path, or {token: <path>, kind: github|gitlab|other}"
)]
enum FileGit {
    Path(String),
    Entry(FileGitEntry),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileGitEntry {
    token: String,
    kind: Option<GitKind>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileBox {
    ip: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileInstance {
    prefix: Option<String>,
    loopback: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileChannel {
    socket: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileCopy {
    guest: String,
    host: String,
    #[serde(default)]
    if_missing: bool,
}

/// A mapping with string keys, in the file's order (a scalar value is its
/// text: `N: 3` is "3").
struct Pairs<T>(Vec<(String, T)>);

impl<T> Default for Pairs<T> {
    fn default() -> Self {
        Pairs(vec![])
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Pairs<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for V<T> {
            type Value = Pairs<T>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a mapping")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut m: A,
            ) -> std::result::Result<Pairs<T>, A::Error> {
                let mut out: Vec<(String, T)> = vec![];
                while let Some((k, v)) = m.next_entry::<String, T>()? {
                    if out.iter().any(|(name, _)| *name == k) {
                        return Err(de::Error::custom(format!("duplicate key `{k}`")));
                    }
                    out.push((k, v));
                }
                Ok(Pairs(out))
            }
        }
        d.deserialize_map(V(PhantomData))
    }
}

/// Parse the config text (None: no file).
pub fn parse(text: Option<&str>, instance: &Instance) -> Result<Config> {
    let home = &instance.user_home;
    let file: File = match text {
        None if instance.explicit => {
            bail!("missing; BENTO_HOME is set, so it must exist and set `instance`")
        }
        None => return Ok(Config::default()),
        Some(text) => serde_yaml::from_str(text)?,
    };
    if instance.explicit && file.instance.is_none() {
        bail!("`instance` must be set when BENTO_HOME is set");
    }
    let mut config = Config::default();
    if let Some(inst) = file.instance {
        if let Some(p) = inst.prefix {
            names::check_prefix(&p).map_err(|e| anyhow!(e))?;
            config.instance.prefix = p;
        }
        if let Some(l) = inst.loopback {
            config.instance.loopback = Loopback::parse(&l).context("instance.loopback")?;
        }
    }
    if let Some(n) = file.disk_gib {
        if !(1..=16 * 1024).contains(&n) {
            bail!("disk_gib: expected a whole number of GiB, 1 to 16384");
        }
        config.disk_gib = n;
    }
    if let Some(p) = file.url_port {
        if p == 0 {
            bail!("url_port: expected a port, 1 to 65535");
        }
        config.url_port = p;
    }
    for (name, b) in file.boxes.0 {
        names::check_box(&name).map_err(|e| anyhow!("boxes: {e:#}"))?;
        let ip = match b.ip {
            None => None,
            Some(text) => {
                let range = config.instance.loopback;
                let ip: Ipv4Addr = text
                    .parse()
                    .map_err(|_| anyhow!("boxes.{name}.ip '{text}': not an IPv4 address"))?;
                if !range.holds(ip) {
                    bail!(
                        "boxes.{name}.ip {ip}: not a box address of instance.loopback ({}/{})",
                        range.network,
                        range.len
                    );
                }
                if let Some((other, _)) = config.boxes.iter().find(|(_, o)| o.ip == Some(ip)) {
                    bail!("boxes.{name}.ip {ip}: boxes.{other}.ip too");
                }
                Some(ip)
            }
        };
        config.boxes.push((name, BoxConfig { ip }));
    }
    for (name, ch) in file.channels.0 {
        let ok = !name.is_empty()
            && name.len() <= 32
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
            && name.as_bytes()[0].is_ascii_alphanumeric();
        if !ok {
            bail!("channels: bad name '{name}' (lowercase letters, digits, '-', '_', at most 32)");
        }
        let socket = expand(&format!("channels.{name}.socket"), &ch.socket, home)?;
        config.channels.push(Channel { name, socket });
    }
    config.channels.sort_by(|a, b| a.name.cmp(&b.name));
    for (name, flake) in file.tools.0 {
        let ok = !name.is_empty()
            && name.len() <= 64
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if !ok {
            bail!("tools: bad name '{name}'");
        }
        config.tools.push((name, flake));
    }
    for (i, e) in file.copy.into_iter().enumerate() {
        let guest = expand(&format!("copy[{i}].guest"), &e.guest, home)?;
        check_guest_path(&format!("copy[{i}].guest"), &guest, home)?;
        let guest = guest
            .to_str()
            .ok_or_else(|| anyhow!("copy[{i}].guest: not UTF-8"))?
            .to_string();
        let host = expand(&format!("copy[{i}].host"), &e.host, home)?;
        config.copy.push(Entry {
            guest,
            host,
            if_missing: e.if_missing,
        });
    }
    for (name, value) in file.env.0 {
        check_env_name("env", &name)?;
        config.env.push((name, value));
    }
    for (name, path) in file.env_files.0 {
        check_env_name("env_files", &name)?;
        let path = expand(&format!("env_files.{name}"), &path, home)?;
        config.env_files.push((name, path));
    }
    for (host, value) in file.git.0 {
        if !is_git_host(&host) {
            bail!("git: '{host}' is not a host name");
        }
        let (path, kind) = match value {
            FileGit::Path(p) => (p, None),
            FileGit::Entry(e) => (e.token, e.kind),
        };
        let token = expand(&format!("git.{host}"), &path, home)?;
        let kind = kind.unwrap_or_else(|| GitKind::of(&host));
        config.git.push(GitHost { host, token, kind });
    }
    check_overlaps(&config)?;
    for (name, _) in &config.env_files {
        if config.env.iter().any(|(k, _)| k == name) {
            bail!("{name} is in both env and env_files");
        }
    }
    Ok(config)
}

impl Config {
    /// The address the config pins box `name` to.
    pub fn pin(&self, name: &str) -> Option<Ipv4Addr> {
        self.boxes.iter().find(|(n, _)| n == name)?.1.ip
    }

    /// The vsock port of each channel, in name order.
    pub fn channel_ports(&self) -> Vec<(&Channel, u32)> {
        self.channels
            .iter()
            .enumerate()
            .map(|(i, c)| (c, CHANNEL_PORT_BASE + i as u32))
            .collect()
    }
}

/// vsock ports for channels start here.
pub const CHANNEL_PORT_BASE: u32 = 6000;

/// `~` and `~/…` are the host's HOME; anything else must be absolute. `..`
/// is refused, `.` and repeated slashes are dropped.
pub fn expand(what: &str, path: &str, home: &Path) -> Result<PathBuf> {
    let p = if path == "~" {
        home.to_path_buf()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(path)
    };
    if !p.is_absolute() {
        bail!("{what} '{path}': must be absolute or start with ~/");
    }
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => bail!("{what} '{path}': '..' isn't allowed"),
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    Ok(out)
}

/// Guest paths bento itself owns or that would hide the data disk.
fn check_guest_path(what: &str, guest: &Path, home: &Path) -> Result<()> {
    for exact in [Path::new("/"), Path::new("/workspace"), home] {
        if guest == exact {
            bail!("{what} '{}': would hide a data disk dir", guest.display());
        }
    }
    for owned in [
        "/nix",
        "/bento",
        "/run/bento",
        "/run/bento-sys",
        "/proc",
        "/sys",
        "/dev",
        "/etc/bento",
    ] {
        if guest.starts_with(owned) {
            bail!(
                "{what} '{}': {owned} is bento's or the kernel's",
                guest.display()
            );
        }
    }
    Ok(())
}

/// One copy inside another would depend on their order.
fn check_overlaps(config: &Config) -> Result<()> {
    let all = &config.copy;
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            let (pa, pb) = (Path::new(&a.guest), Path::new(&b.guest));
            if pa.starts_with(pb) || pb.starts_with(pa) {
                bail!("copy: guest paths '{}' and '{}' overlap", a.guest, b.guest);
            }
        }
    }
    Ok(())
}

fn check_env_name(what: &str, name: &str) -> Result<()> {
    if !names::is_env_name(name) {
        bail!("{what}: '{name}' is not an env name");
    }
    if names::is_reserved_env(name) {
        bail!("{what}: {name} is set by bento");
    }
    Ok(())
}

/// `host` or `host:port`, letters, digits, '.' and '-'.
pub fn is_git_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    let name_ok = !name.is_empty()
        && name.len() <= 253
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    let port_ok = port.is_none_or(|p| p.parse::<u16>().is_ok_and(|n| n > 0));
    name_ok && port_ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn default_instance() -> Instance {
        Instance::resolve(None, Some(OsStr::new("/home/u"))).unwrap()
    }

    fn explicit() -> Instance {
        Instance::resolve(Some(OsStr::new("/tmp/b")), Some(OsStr::new("/home/u"))).unwrap()
    }

    fn ok(text: &str) -> Config {
        parse(Some(text), &default_instance()).unwrap()
    }

    fn err(text: &str) -> String {
        format!("{:#}", parse(Some(text), &default_instance()).unwrap_err())
    }

    const FULL: &str = r#"
instance:
  prefix: bento-
  loopback: 127.77.0.0/24
disk_gib: 64
channels:
  wok:  {socket: ~/.local/share/wok/wok.sock}
  stew: {socket: /run/user/1000/stew.sock}
tools:
  claude: github:o/r/abc#claude-code
  hc: github:o/hc/def#hc
copy:
  - {guest: ~/.claude/.claude.json, host: /nix/store/x-claude.json, if_missing: true}
  - {guest: ~/.config/nvim, host: ~/.config/nvim}
env:
  STEW_HUB: unix:/run/bento/stew.sock
  N: 3
env_files:
  CLAUDE_CODE_OAUTH_TOKEN: ~/.config/bento/secrets/claude
git:
  github.com: ~/.config/bento/secrets/github
  gitlab.example.com:8443: /etc/tok
url_port: 80
boxes:
  stews: {ip: 127.77.0.10}
  other: {}
"#;

    #[test]
    fn contract_example_parses() {
        let c = ok(FULL);
        assert_eq!(c.instance.prefix, "bento-");
        // sorted by name, ~ expanded
        assert_eq!(c.channels[0].name, "stew");
        assert_eq!(
            c.channels[1].socket,
            Path::new("/home/u/.local/share/wok/wok.sock")
        );
        assert_eq!(c.tools[0].0, "claude");
        assert_eq!(c.copy[1].guest, "/home/u/.config/nvim");
        assert!(c.copy[0].if_missing && !c.copy[1].if_missing);
        assert_eq!(c.copy[1].host, Path::new("/home/u/.config/nvim"));
        assert!(c.env.contains(&("N".into(), "3".into())));
        assert_eq!(c.git[1].host, "gitlab.example.com:8443");
        assert_eq!(c.channel_ports()[1].1, CHANNEL_PORT_BASE + 1);
        assert_eq!(c.url_port, 80);
        assert_eq!(Config::default().url_port, 7080);
        assert_eq!(c.pin("stews"), Some(Ipv4Addr::new(127, 77, 0, 10)));
        assert_eq!(c.pin("other"), None);
        assert_eq!(c.pin("nope"), None);
    }

    #[test]
    fn missing_or_empty_file_is_defaults() {
        assert_eq!(parse(None, &default_instance()).unwrap(), Config::default());
        assert_eq!(ok(""), Config::default());
    }

    #[test]
    fn bento_home_requires_instance() {
        assert!(parse(None, &explicit()).is_err());
        assert!(parse(Some(""), &explicit()).is_err());
        assert!(parse(Some("disk_gib: 2"), &explicit()).is_err());
        let c = parse(Some("instance: {prefix: dev-}"), &explicit()).unwrap();
        assert_eq!(c.instance.prefix, "dev-");
        assert_eq!(
            c.instance.loopback,
            Loopback::parse(DEFAULT_LOOPBACK).unwrap()
        );
    }

    #[test]
    fn unknown_keys_fail() {
        for (text, want) in [
            ("chanels: {}", "unknown field `chanels`"),
            ("instance: {prefx: a-}", "instance: unknown field `prefx`"),
            (
                "channels: {a: {socket: /s, mode: x}}",
                "channels.a: unknown field `mode`",
            ),
            (
                "copy: [{guest: /a, host: /b, ro: true}]",
                "copy[0]: unknown field `ro`",
            ),
            ("env: {A: x, A: y}", "env: duplicate key `A`"),
            (
                "boxes: {a: {addr: 127.77.0.2}}",
                "boxes.a: unknown field `addr`",
            ),
        ] {
            let e = err(text);
            assert!(e.contains(want), "{text}: {e}");
        }
    }

    #[test]
    fn git_entries_with_and_without_a_kind() {
        let c = ok(r#"
git:
  github.com: ~/gh
  gitlab.example.com: /gl
  ghe.example.com: {token: /ghe, kind: github}
  gitea.example.com: {token: ~/gt, kind: other}
  gitlab.com: {token: /glc}
"#);
        let got: Vec<_> = c
            .git
            .iter()
            .map(|g| (g.host.as_str(), g.token.to_str().unwrap(), g.kind))
            .collect();
        assert_eq!(
            got,
            [
                ("github.com", "/home/u/gh", GitKind::Github),
                ("gitlab.example.com", "/gl", GitKind::Gitlab),
                ("ghe.example.com", "/ghe", GitKind::Github),
                ("gitea.example.com", "/home/u/gt", GitKind::Other),
                ("gitlab.com", "/glc", GitKind::Gitlab),
            ]
        );
    }

    #[test]
    fn bad_values_fail() {
        for (text, want) in [
            ("instance: {loopback: 10.0.0.0/24}", "127.0.0.0/8"),
            ("instance: {loopback: 127.77.0.5/24}", "host bits"),
            ("instance: {loopback: 127.77.0.0/31}", "8 to 30"),
            ("instance: {prefix: Bad}", "prefix"),
            ("disk_gib: 0", "disk_gib"),
            ("disk_gib: -1", "disk_gib"),
            ("url_port: 0", "url_port"),
            ("url_port: 65536", "url_port"),
            ("boxes: {a: {ip: 127.77.0}}", "not an IPv4 address"),
            (
                "boxes: {a: {ip: 127.78.0.2}}",
                "not a box address of instance.loopback",
            ),
            ("boxes: {a: {ip: 127.77.0.0}}", "not a box address"),
            ("boxes: {a: {ip: 127.77.0.255}}", "not a box address"),
            (
                "boxes: {a: {ip: 127.77.0.2}, b: {ip: 127.77.0.2}}",
                "boxes.a.ip too",
            ),
            ("boxes: {A: {ip: 127.77.0.2}}", "boxes:"),
            ("channels: {a: {}}", "socket"),
            ("channels: {A: {socket: /s}}", "bad name"),
            ("channels: {a: {socket: rel}}", "absolute"),
            ("tools: {'../x': github:a/b#c}", "bad name"),
            ("env: {PATH: /x}", "set by bento"),
            ("env: {BENTO_X: /x}", "set by bento"),
            ("env: {'A B': x}", "not an env name"),
            ("env: {A: [1]}", "expected a string"),
            ("env_files: {HOME: /x}", "set by bento"),
            ("env: {A: x}\nenv_files: {A: /x}", "both"),
            ("git: {'a/b': /x}", "not a host"),
            ("git: {'a:0': /x}", "not a host"),
            (
                "git: {a.org: {token: /x, kind: gitea}}",
                "a token file path, or",
            ),
            (
                "git: {a.org: {token: /x, typo: 1}}",
                "a token file path, or",
            ),
            ("git: {a.org: {kind: other}}", "a token file path, or"),
            ("copy: [{guest: ../x, host: /x}]", "absolute"),
            ("copy: [{guest: /a/../b, host: /x}]", ".."),
            ("copy: [{guest: /a}]", "host"),
            (
                "copy: [{guest: /a, host: /x, if_missing: 1}]",
                "copy[0].if_missing: invalid type",
            ),
            (
                "copy: {guest: /a}",
                "copy: invalid type: map, expected a sequence",
            ),
            ("copy: [{guest: /nix/x, host: /x}]", "bento's"),
            ("copy: [{guest: /bento/data/home, host: /x}]", "bento's"),
            ("copy: [{guest: /run/bento/stew.sock, host: /x}]", "bento's"),
            ("copy: [{guest: /workspace, host: /x}]", "data disk"),
            ("copy: [{guest: '~', host: /x}]", "data disk"),
            ("copy: [{guest: /, host: /x}]", "data disk"),
            ("[1, 2]", "expected a mapping"),
            (": :", "while parsing"),
        ] {
            let e = err(text);
            assert!(e.contains(want), "{text}: {e}");
        }
    }

    #[test]
    fn overlapping_guest_paths_fail() {
        for text in [
            "copy: [{guest: /a, host: /x}, {guest: /a, host: /y}]",
            "copy: [{guest: /a, host: /x}, {guest: /a/b, host: /y}]",
            "copy: [{guest: /a/b/, host: /x}, {guest: /a, host: /y}]",
            "copy: [{guest: '~/.a', host: /x}, {guest: /home/u/.a/b, host: /y}]",
        ] {
            assert!(err(text).contains("overlap"), "{text}");
        }
        // siblings and prefixes that aren't path prefixes are fine
        ok("copy: [{guest: /a, host: /x}, {guest: /ab, host: /y}, {guest: /b/a, host: /z}]");
    }

    #[test]
    fn loopback_hosts() {
        let l = Loopback::parse("127.77.0.0/24").unwrap();
        let hosts: Vec<_> = l.hosts().collect();
        assert_eq!(hosts.len(), 254);
        assert_eq!(hosts[0], Ipv4Addr::new(127, 77, 0, 1));
        assert_eq!(hosts[253], Ipv4Addr::new(127, 77, 0, 254));
        assert_eq!(Loopback::parse("127.78.0.0/30").unwrap().hosts().count(), 2);
        assert!(l.holds(Ipv4Addr::new(127, 77, 0, 1)) && l.holds(Ipv4Addr::new(127, 77, 0, 254)));
        for no in [
            [127, 77, 0, 0],
            [127, 77, 0, 255],
            [127, 77, 1, 1],
            [127, 76, 255, 254],
        ] {
            assert!(!l.holds(Ipv4Addr::from(no)), "{no:?}");
        }
    }

    #[test]
    fn git_hosts() {
        for good in [
            "github.com",
            "gitlab.com",
            "git.example.org:8443",
            "localhost",
        ] {
            assert!(is_git_host(good), "{good}");
        }
        for bad in ["", "a/b", "a b", "-x", "a:", "a:x", "https://github.com"] {
            assert!(!is_git_host(bad), "{bad}");
        }
    }
}
