//! The global config (contracts.md, Global config): parsed strictly, since a
//! typo must not silently boot a box without a channel or a credential.

use std::fmt;
use std::marker::PhantomData;
use std::net::Ipv4Addr;
use std::path::{Component, Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::Deserialize;

use crate::instance::Instance;
use crate::names;

pub const DEFAULT_PREFIX: &str = "bento-";
pub const DEFAULT_LOOPBACK: &str = "127.77.0.0/24";
pub const DEFAULT_DISK_GIB: u64 = 64;
pub const DEFAULT_PROXY_PORT: u16 = 7080;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub instance: InstanceConfig,
    pub disk_gib: u64,
    pub proxy: ProxyConfig,
    /// Sorted by name (their vsock ports follow that order).
    pub channels: Vec<Channel>,
    /// In config order: earlier tools come first on PATH.
    pub tools: Vec<(String, String)>,
    pub files: Vec<Entry>,
    pub copy: Vec<Entry>,
    pub env: Vec<(String, String)>,
    pub env_files: Vec<(String, PathBuf)>,
    /// Git host (as in `https://<host>/…`) → token file.
    pub git: Vec<(String, PathBuf)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InstanceConfig {
    pub prefix: String,
    pub loopback: Loopback,
}

/// The box's HTTP proxy to its cells (CELLS.md, Proxy): one port, published
/// at boot on the box's loopback address.
#[derive(Debug, Clone, PartialEq)]
pub struct ProxyConfig {
    pub port: u16,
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

/// A `files` or `copy` entry: a guest path (absolute, `~` expanded to the
/// host's HOME) and a host path.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub guest: String,
    pub host: PathBuf,
    /// `copy` only: copied when the guest path is missing, never replaced (a
    /// file the box's programs keep their state in).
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
            proxy: ProxyConfig {
                port: DEFAULT_PROXY_PORT,
            },
            channels: vec![],
            tools: vec![],
            files: vec![],
            copy: vec![],
            env: vec![],
            env_files: vec![],
            git: vec![],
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
    proxy: Option<FileProxy>,
    #[serde(default)]
    channels: Pairs<FileChannel>,
    #[serde(default)]
    tools: Pairs<String>,
    #[serde(default)]
    files: Vec<FileEntry>,
    #[serde(default)]
    copy: Vec<FileCopy>,
    #[serde(default)]
    env: Pairs<String>,
    #[serde(default)]
    env_files: Pairs<String>,
    #[serde(default)]
    git: Pairs<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileInstance {
    prefix: Option<String>,
    loopback: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileProxy {
    port: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileChannel {
    socket: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileEntry {
    guest: String,
    host: String,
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
    if let Some(port) = file.proxy.and_then(|p| p.port) {
        config.proxy.port = u16::try_from(port)
            .ok()
            .filter(|n| *n >= 1024)
            .ok_or_else(|| anyhow!("proxy.port: expected a port, 1024 to 65535"))?;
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
        check_flake_ref(&name, &flake)?;
        config.tools.push((name, flake));
    }
    for (i, e) in file.files.into_iter().enumerate() {
        config.files.push(entry(
            &format!("files[{i}]"),
            &e.guest,
            &e.host,
            false,
            home,
        )?);
    }
    for (i, e) in file.copy.into_iter().enumerate() {
        let what = format!("copy[{i}]");
        config
            .copy
            .push(entry(&what, &e.guest, &e.host, e.if_missing, home)?);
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
    for (host, path) in file.git.0 {
        if !is_git_host(&host) {
            bail!("git: '{host}' is not a host name");
        }
        let path = expand(&format!("git.{host}"), &path, home)?;
        config.git.push((host, path));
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

/// A pinned flake ref the box can fetch itself: never a local path (a box
/// sees no host paths) and never something `nix build` reads as a flag.
pub fn check_flake_ref(name: &str, flake: &str) -> Result<()> {
    if flake.is_empty() || flake.starts_with('-') || flake.chars().any(char::is_whitespace) {
        bail!("tools.{name}: '{flake}' is not a flake ref");
    }
    for local in [
        "/",
        ".",
        "~",
        "path:",
        "file:",
        "git+file:",
        "tarball+file:",
    ] {
        if flake.starts_with(local) {
            bail!("tools.{name}: '{flake}' is a local path; a box only builds refs it can fetch");
        }
    }
    if !flake.contains('#') {
        bail!("tools.{name}: '{flake}' names no package (expected <flake>#<package>)");
    }
    Ok(())
}

/// A `files` or `copy` entry, its paths expanded and checked.
fn entry(what: &str, guest: &str, host: &str, if_missing: bool, home: &Path) -> Result<Entry> {
    let guest_path = expand(&format!("{what}.guest"), guest, home)?;
    check_guest_path(&format!("{what}.guest"), &guest_path, home)?;
    let guest = guest_path
        .to_str()
        .ok_or_else(|| anyhow!("{what}.guest: not UTF-8"))?
        .to_string();
    let host = expand(&format!("{what}.host"), host, home)?;
    Ok(Entry {
        guest,
        host,
        if_missing,
    })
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

fn check_overlaps(config: &Config) -> Result<()> {
    let all: Vec<&Entry> = config.files.iter().chain(&config.copy).collect();
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            let (pa, pb) = (Path::new(&a.guest), Path::new(&b.guest));
            if pa.starts_with(pb) || pb.starts_with(pa) {
                bail!(
                    "files/copy: guest paths '{}' and '{}' overlap",
                    a.guest,
                    b.guest
                );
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
proxy: {port: 7081}
channels:
  wok:  {socket: ~/.local/share/wok/wok.sock}
  stew: {socket: /run/user/1000/stew.sock}
tools:
  claude: github:o/r/abc#claude-code
  hc: github:o/hc/def#hc
files:
  - {guest: ~/.claude/skills, host: ~/.local/share/stew/skills}
  - {guest: ~/.config/nvim, host: ~/.config/nvim}
copy:
  - {guest: ~/.claude/.claude.json, host: /nix/store/x-claude.json, if_missing: true}
env:
  STEW_HUB: unix:/run/bento/stew.sock
  N: 3
env_files:
  CLAUDE_CODE_OAUTH_TOKEN: ~/.config/bento/secrets/claude
git:
  github.com: ~/.config/bento/secrets/github
  gitlab.example.com:8443: /etc/tok
"#;

    #[test]
    fn contract_example_parses() {
        let c = ok(FULL);
        assert_eq!(c.instance.prefix, "bento-");
        assert_eq!(c.proxy.port, 7081);
        assert_eq!(ok("").proxy.port, DEFAULT_PROXY_PORT);
        // sorted by name, ~ expanded
        assert_eq!(c.channels[0].name, "stew");
        assert_eq!(
            c.channels[1].socket,
            Path::new("/home/u/.local/share/wok/wok.sock")
        );
        assert_eq!(c.tools[0].0, "claude");
        assert_eq!(c.files[0].guest, "/home/u/.claude/skills");
        assert!(c.copy[0].if_missing && !c.files[0].if_missing);
        assert_eq!(
            c.files[0].host,
            Path::new("/home/u/.local/share/stew/skills")
        );
        assert!(c.env.contains(&("N".into(), "3".into())));
        assert_eq!(c.git[1].0, "gitlab.example.com:8443");
        assert_eq!(c.channel_ports()[1].1, CHANNEL_PORT_BASE + 1);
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
                "files: [{guest: /a, host: /b, ro: true}]",
                "files[0]: unknown field `ro`",
            ),
            ("env: {A: x, A: y}", "env: duplicate key `A`"),
        ] {
            let e = err(text);
            assert!(e.contains(want), "{text}: {e}");
        }
    }

    #[test]
    fn bad_values_fail() {
        for (text, want) in [
            ("instance: {loopback: 10.0.0.0/24}", "127.0.0.0/8"),
            ("instance: {loopback: 127.77.0.5/24}", "host bits"),
            ("instance: {loopback: 127.77.0.0/31}", "8 to 30"),
            ("instance: {prefix: Bad}", "prefix"),
            ("disk_gib: 0", "disk_gib"),
            ("proxy: {port: 80}", "proxy.port"),
            ("proxy: {port: x}", "proxy.port"),
            ("proxy: {bind: 0.0.0.0}", "proxy: unknown field `bind`"),
            ("disk_gib: -1", "disk_gib"),
            ("channels: {a: {}}", "socket"),
            ("channels: {A: {socket: /s}}", "bad name"),
            ("channels: {a: {socket: rel}}", "absolute"),
            ("tools: {x: /home/u/flake#x}", "local path"),
            ("tools: {x: path:/a#x}", "local path"),
            ("tools: {x: ./a#x}", "local path"),
            ("tools: {x: --impure}", "flake ref"),
            ("tools: {x: 'github:a/b#x --x'}", "flake ref"),
            ("tools: {x: github:a/b}", "no package"),
            ("tools: {'../x': github:a/b#c}", "bad name"),
            ("env: {PATH: /x}", "set by bento"),
            ("env: {BENTO_X: /x}", "set by bento"),
            ("env: {'A B': x}", "not an env name"),
            ("env: {A: [1]}", "expected a string"),
            ("env_files: {HOME: /x}", "set by bento"),
            ("env: {A: x}\nenv_files: {A: /x}", "both"),
            ("git: {'a/b': /x}", "not a host"),
            ("git: {'a:0': /x}", "not a host"),
            ("files: [{guest: ../x, host: /x}]", "absolute"),
            ("files: [{guest: /a/../b, host: /x}]", ".."),
            ("files: [{guest: /a}]", "host"),
            (
                "files: [{guest: /a, host: /x, if_missing: true}]",
                "files[0]: unknown field `if_missing`",
            ),
            (
                "copy: [{guest: /a, host: /x, if_missing: 1}]",
                "copy[0].if_missing: invalid type",
            ),
            (
                "files: {guest: /a}",
                "files: invalid type: map, expected a sequence",
            ),
            ("files: [{guest: /nix/x, host: /x}]", "bento's"),
            ("files: [{guest: /bento/data/home, host: /x}]", "bento's"),
            (
                "files: [{guest: /run/bento/stew.sock, host: /x}]",
                "bento's",
            ),
            ("files: [{guest: /workspace, host: /x}]", "data disk"),
            ("files: [{guest: '~', host: /x}]", "data disk"),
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
            "files: [{guest: /a, host: /x}, {guest: /a, host: /y}]",
            "files: [{guest: /a, host: /x}, {guest: /a/b, host: /y}]",
            "files: [{guest: /a/b/, host: /x}]\ncopy: [{guest: /a, host: /y}]",
            "files: [{guest: '~/.a', host: /x}]\ncopy: [{guest: /home/u/.a/b, host: /y}]",
        ] {
            assert!(err(text).contains("overlap"), "{text}");
        }
        // siblings and prefixes that aren't path prefixes are fine
        ok("files: [{guest: /a, host: /x}, {guest: /ab, host: /y}, {guest: /b/a, host: /z}]");
    }

    #[test]
    fn loopback_hosts() {
        let l = Loopback::parse("127.77.0.0/24").unwrap();
        let hosts: Vec<_> = l.hosts().collect();
        assert_eq!(hosts.len(), 254);
        assert_eq!(hosts[0], Ipv4Addr::new(127, 77, 0, 1));
        assert_eq!(hosts[253], Ipv4Addr::new(127, 77, 0, 254));
        assert_eq!(Loopback::parse("127.78.0.0/30").unwrap().hosts().count(), 2);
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
