//! Box lifecycle (contracts.md, Commands): create, start, restart, stop, rm,
//! ls, and the boot path every booting command goes through.

use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use microsandbox::sandbox::{Sandbox, SandboxStatus};
use microsandbox::{MicrosandboxError, NetworkPolicy, NetworkProfile};
use microsandbox_image::ext4::{format_ext4, Ext4FormatOptions};
use serde::Serialize;

use crate::config::{self, Config};
use crate::exec;
use crate::fail::{self, fail};
use crate::guest::{self, BootInput};
use crate::instance::Instance;
use crate::names;
use crate::state::{self, Boot, BoxState, Lock, Phase};
use crate::util;

/// Bump when what a box's msb spec means changes: recreates every box at
/// its next boot (keeping its data disk).
const BOX_SPEC_VERSION: &str = "box-v4.0";
/// Image of every box, pinned by its platform's manifest digest (msb 0.8
/// checks a pinned digest against the platform manifest it pulls, so the
/// multi-arch index digest, sha256:ff480dbb…, never matches). The box's store
/// starts as a copy of its `/nix` (guest::BOOTSTRAP); bump it deliberately:
/// a box's existing store keeps the old image's nix.
#[cfg(target_arch = "x86_64")]
pub const IMAGE: &str =
    "mirror.gcr.io/nixos/nix@sha256:62c506c32c75395163676006f0c00d75c31578fffaac1167d600289f72477b78";
#[cfg(target_arch = "aarch64")]
pub const IMAGE: &str =
    "mirror.gcr.io/nixos/nix@sha256:16aaa9cad8d32a669c4c515fde477c9da0a473ddd545bac024597f8704ae24ba";
const CPUS: u8 = 4;
const MEMORY_MIB: u32 = 8192;

/// The global config for a command that may boot: any error is 125.
pub fn config_strict(instance: &Instance) -> Result<Config> {
    config::load(instance).map_err(|e| fail(fail::OTHER, format!("{e:#}")))
}

/// The global config for a command that only looks or cleans up: an error is
/// a warning (cleanup keeps working across a version skew).
pub fn config_lenient(instance: &Instance) -> Option<Config> {
    match config::load(instance) {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("bento: warning: {e:#}");
            None
        }
    }
}

fn load_box(instance: &Instance, name: &str) -> Result<BoxState> {
    state::load(instance, name)?.ok_or_else(|| fail::no_box(name))
}

/// The box's msb sandbox, looked up (never started). msb 0.8.3 has no
/// connect-only exec: every exec, shell or fs call on a `Sandbox` starts a
/// stopped VM (attached to this process, without `init`), so callers check
/// its status first. A box a concurrent `bento stop` stops after that check
/// is booted that way by the next exec where the box's lock isn't held
/// (`cell ls`, `cell ports`, and exec, enter and cp once `ensure_running`
/// has dropped it).
async fn handle(msb_name: &str) -> Result<Option<Sandbox>> {
    match Sandbox::get(msb_name).await {
        Ok(h) => Ok(Some(h)),
        Err(MicrosandboxError::SandboxNotFound(_)) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("looking up sandbox '{msb_name}'")),
    }
}

pub(crate) fn is_running(status: SandboxStatus) -> bool {
    matches!(
        status,
        SandboxStatus::Running
            | SandboxStatus::Starting
            | SandboxStatus::Paused
            | SandboxStatus::Draining
    )
}

/// `ls`'s state of a box.
pub async fn state_of(instance: &Instance, st: &BoxState) -> Result<&'static str> {
    if st.phase == Phase::Creating {
        return Ok(if Lock::box_busy(instance, &st.name)? {
            "creating"
        } else {
            "unknown"
        });
    }
    Ok(match handle(&st.msb_name).await? {
        None => "unknown",
        Some(h) if is_running(h.status().await?) => "running",
        Some(_) => "stopped",
    })
}

#[derive(Serialize)]
pub struct Record {
    pub name: String,
    pub state: &'static str,
    pub config_changed: bool,
    /// The host's DNS servers changed since the box booted (see dns_stale).
    pub dns_stale: bool,
}

pub fn config_changed(st: &BoxState, config: Option<&Config>) -> bool {
    match (config, &st.boot) {
        (Some(c), Some(b)) => c.boot_hash() != b.config_hash,
        _ => false,
    }
}

/// msb hands a box the host's DNS servers once, when it boots: after a
/// network change its names stop resolving until it is restarted.
pub fn dns_stale(st: &BoxState) -> bool {
    match (
        st.boot.as_ref().and_then(|b| b.host_dns.as_ref()),
        util::host_dns(),
    ) {
        (Some(booted), Some(now)) => *booted != now,
        _ => false,
    }
}

pub async fn record(instance: &Instance, st: &BoxState, config: Option<&Config>) -> Result<Record> {
    let state = state_of(instance, st).await?;
    Ok(Record {
        name: st.name.clone(),
        state,
        config_changed: config_changed(st, config),
        dns_stale: state == "running" && dns_stale(st),
    })
}

// ------------------------------------------------------------------ create

pub async fn create(
    instance: &Instance,
    name: &str,
    env: Vec<(String, String)>,
) -> Result<BoxState> {
    names::check_box(name)?;
    check_host()?;
    let config = config_strict(instance)?;
    let msb_name = names::msb_box(&config.instance.prefix, name);
    let (mut st, lock) = {
        let _ilock = Lock::instance(instance)?;
        if state::load(instance, name)?.is_some() || instance.box_dir(name).exists() {
            return Err(fail(fail::EXISTS, format!("box '{name}' exists")));
        }
        if handle(&msb_name).await?.is_some() {
            return Err(fail(
                fail::EXISTS,
                format!("a sandbox '{msb_name}' exists without a box record; `bento rm --force {name}` removes it"),
            ));
        }
        let ip = state::pick_ip(&config.instance.loopback, &state::used_ips(instance)?)
            .ok_or_else(|| fail(fail::OTHER, "no free address left in instance.loopback"))?;
        let st = BoxState {
            name: name.to_string(),
            msb_name,
            ip,
            env,
            phase: Phase::Creating,
            boot: None,
        };
        let lock = Lock::box_lock(instance, name)?;
        state::save(instance, &st)?;
        (st, lock)
    };
    let res = boot(instance, &config, &mut st).await;
    if let Err(e) = res {
        // a failed create removes what it made
        if let Ok(Some(h)) = handle(&st.msb_name).await {
            let _ = h.stop().await;
            let _ = Sandbox::remove(&st.msb_name).await;
        }
        let _ = state::remove_dir(&instance.box_dir(name));
        drop(lock);
        return Err(fail(fail::OTHER, format!("creating box '{name}': {e:#}")));
    }
    st.phase = Phase::Ready;
    state::save(instance, &st)?;
    drop(lock);
    Ok(st)
}

/// msb's own check that this host can run VMs (KVM and the like).
fn check_host() -> Result<()> {
    let problems: Vec<String> = microsandbox::setup::diagnose()
        .problems
        .iter()
        .map(|p| format!("{}\n  {}", p.headline, p.hints.join("\n  ")))
        .collect();
    if !problems.is_empty() {
        return Err(fail(
            fail::OTHER,
            format!("this host can't run boxes:\n{}", problems.join("\n")),
        ));
    }
    Ok(())
}

// ------------------------------------------------------------------- start

/// `start`: boots a stopped box; on a running one warns when its config
/// changed since its boot, and does nothing.
pub async fn start(instance: &Instance, name: &str) -> Result<BoxState> {
    names::check_box(name)?;
    load_box(instance, name)?;
    let config = config_strict(instance)?;
    let _lock = Lock::box_lock(instance, name)?;
    let mut st = load_box(instance, name)?;
    check_ready(&st)?;
    match running_handle(&st).await? {
        Some(sb) => {
            if !initialized(&sb).await {
                init(instance, &config, &mut st, &sb).await?;
            }
            warn_config(&st, Some(&config));
        }
        None => {
            // a detached sandbox: dropping it leaves it running
            let _ = boot(instance, &config, &mut st).await?;
        }
    }
    Ok(st)
}

/// `restart`: stop, then start; a stopped box just starts.
pub async fn restart(instance: &Instance, name: &str) -> Result<BoxState> {
    names::check_box(name)?;
    load_box(instance, name)?;
    let config = config_strict(instance)?;
    let _lock = Lock::box_lock(instance, name)?;
    let mut st = load_box(instance, name)?;
    check_ready(&st)?;
    if let Some(sb) = running_handle(&st).await? {
        halt(&st, Some(&sb)).await?;
    }
    let _ = boot(instance, &config, &mut st).await?;
    Ok(st)
}

fn check_ready(st: &BoxState) -> Result<()> {
    if st.phase == Phase::Creating {
        return Err(fail(
            fail::OTHER,
            format!(
                "box '{}' is unknown (its create was killed); `bento rm --force {}` removes it",
                st.name, st.name
            ),
        ));
    }
    Ok(())
}

/// The box, when it runs (msb connects at its first exec).
async fn running_handle(st: &BoxState) -> Result<Option<Sandbox>> {
    let Some(h) = handle(&st.msb_name).await? else {
        return Ok(None);
    };
    let status = h
        .status()
        .await
        .with_context(|| format!("looking up box '{}'", st.name))?;
    Ok(is_running(status).then_some(h))
}

/// A running box for exec, enter and cp: boots a stopped one through the
/// full start path unless `no_start` (then 122).
pub async fn ensure_running(
    instance: &Instance,
    name: &str,
    no_start: bool,
) -> Result<(Sandbox, BoxState, Config)> {
    let (sb, st, config, _lock) = ensure_running_locked(instance, name, no_start).await?;
    Ok((sb, st, config))
}

/// `ensure_running`, keeping the box's lock: for the cell commands, which
/// change the box while it must stay up and record its cells.
pub async fn ensure_running_locked(
    instance: &Instance,
    name: &str,
    no_start: bool,
) -> Result<(Sandbox, BoxState, Config, Lock)> {
    names::check_box(name)?;
    load_box(instance, name)?;
    let config = config_strict(instance)?;
    let lock = Lock::box_lock(instance, name)?;
    let mut st = load_box(instance, name)?;
    check_ready(&st)?;
    if let Some(sb) = running_handle(&st).await? {
        if !initialized(&sb).await {
            init(instance, &config, &mut st, &sb).await?;
        }
        return Ok((sb, st, config, lock));
    }
    if no_start {
        return Err(fail(
            fail::NOT_RUNNING,
            format!("box '{name}' is not running"),
        ));
    }
    let sb = boot(instance, &config, &mut st).await?;
    Ok((sb, st, config, lock))
}

/// The box's record, and the box when it runs (and has finished booting);
/// never boots it.
pub async fn if_running(instance: &Instance, name: &str) -> Result<(BoxState, Option<Sandbox>)> {
    names::check_box(name)?;
    let st = load_box(instance, name)?;
    let sb = match running_handle(&st).await? {
        Some(sb) if initialized(&sb).await => Some(sb),
        _ => None,
    };
    Ok((st, sb))
}

// -------------------------------------------------------------------- boot

/// What a boot does with the box's msb sandbox.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// None yet (a new box, or one whose sandbox is gone).
    Create,
    /// The spec changed (what msb sets up: the image, mounts, channels, the
    /// published port): a new sandbox, same disk. The rest of the config
    /// applies at each boot or exec and never recreates a box.
    Recreate,
    Start,
}

pub fn plan(existing_spec: Option<Option<&str>>, want_spec: &str) -> Plan {
    match existing_spec {
        None => Plan::Create,
        Some(label) if label != Some(want_spec) => Plan::Recreate,
        Some(_) => Plan::Start,
    }
}

/// The disk image, formatted if it doesn't exist yet. An existing one is
/// never touched: it is the box's workspace.
pub fn ensure_disk(path: &Path, gib: u64) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    let tmp = path.with_extension("img.new");
    let _ = std::fs::remove_file(&tmp);
    let opts = Ext4FormatOptions {
        size_bytes: gib * 1024 * 1024 * 1024,
        ..Default::default()
    };
    format_ext4(&tmp, &opts).map_err(|e| anyhow!("formatting {}: {e:?}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("creating {}", path.display()))?;
    Ok(())
}

/// The msb mounts of a box, as (guest, host, kind) for the spec fingerprint.
struct Mounts {
    disk: PathBuf,
    /// `files` entries: msb mount path, canonical host path, is a dir.
    files: Vec<(String, PathBuf, bool)>,
    git: Vec<(String, PathBuf)>,
    channels: Vec<(PathBuf, u32)>,
    /// The proxy's port, published on the box's address.
    proxy_port: u16,
}

fn mounts(config: &Config, disk: &Path) -> Result<Mounts> {
    let mut files = vec![];
    for (i, e) in config.files.iter().enumerate() {
        let host = std::fs::canonicalize(&e.host)
            .map_err(|err| fail(fail::OTHER, format!("files: {}: {err}", e.host.display())))?;
        let is_dir = host.is_dir();
        files.push((guest::file_mount(i), host, is_dir));
    }
    let mut git = vec![];
    for (i, (host, tok)) in config.git.iter().enumerate() {
        match std::fs::canonicalize(tok) {
            Ok(tok) => git.push((guest::git_mount(i), tok)),
            // a missing token file leaves that host without credentials, it
            // doesn't fail the boot (only `files`/`copy`/tools do)
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => eprintln!(
                "bento: warning: git.{host}: {}: no such file; {host} gets no credentials",
                tok.display()
            ),
            Err(err) => {
                return Err(fail(
                    fail::OTHER,
                    format!("git.{host}: {}: {err}", tok.display()),
                ))
            }
        }
    }
    for e in &config.copy {
        std::fs::metadata(&e.host)
            .map_err(|err| fail(fail::OTHER, format!("copy: {}: {err}", e.host.display())))?;
    }
    let channels = config
        .channel_ports()
        .into_iter()
        .map(|(c, port)| (c.socket.clone(), port))
        .collect();
    Ok(Mounts {
        disk: disk.to_path_buf(),
        files,
        git,
        channels,
        proxy_port: config.proxy.port,
    })
}

fn spec_of(m: &Mounts) -> String {
    let desc = format!(
        "{BOX_SPEC_VERSION}|{CPUS}|{MEMORY_MIB}|{:?}|{:?}|{:?}|{:?}|{}",
        m.disk, m.files, m.git, m.channels, m.proxy_port
    );
    util::fingerprint(&[IMAGE, &desc])
}

/// msb fails a boot on a host port that is taken: say which, before.
fn check_port(ip: Ipv4Addr, port: u16) -> Result<()> {
    TcpListener::bind((ip, port)).map(drop).map_err(|e| {
        fail(
            fail::OTHER,
            format!("host port {ip}:{port} (proxy.port) is busy: {e}; the box publishes its proxy there"),
        )
    })
}

/// The full start path: disk, the msb sandbox (created, recreated or
/// started), then `init`. A failed boot leaves the box stopped, so the next
/// boot starts over.
async fn boot(instance: &Instance, config: &Config, st: &mut BoxState) -> Result<Sandbox> {
    let disk = st.disk(instance);
    ensure_disk(&disk, config.disk_gib)?;
    let m = mounts(config, &disk)?;
    let want = spec_of(&m);
    check_port(st.ip, config.proxy.port)?;
    let existing = handle(&st.msb_name).await?;
    let label = match &existing {
        Some(h) => Some(
            util::label(h, "bento.spec")
                .await
                .with_context(|| format!("looking up box '{}'", st.name))?,
        ),
        None => None,
    };
    let sb = match plan(label.as_ref().map(|l| l.as_deref()), &want) {
        Plan::Start => Sandbox::start_detached(&st.msb_name)
            .await
            .with_context(|| format!("starting box '{}'", st.name))?,
        p => {
            if let Some(h) = existing {
                if p == Plan::Recreate {
                    eprintln!(
                        "bento: box '{}': recreating (its spec changed; the data disk stays)",
                        st.name
                    );
                }
                let _ = h.stop().await;
                Sandbox::remove(&st.msb_name)
                    .await
                    .with_context(|| format!("removing the old sandbox of box '{}'", st.name))?;
            }
            create_sandbox(st, &m, &want).await?
        }
    };
    if let Err(e) = init(instance, config, st, &sb).await {
        // the cells may be up already (a `copy` entry failed): they stop as
        // at any halt, their dockerds stopping their containers
        let _ = halt(st, Some(&sb)).await;
        return Err(e);
    }
    Ok(sb)
}

async fn create_sandbox(st: &BoxState, m: &Mounts, spec: &str) -> Result<Sandbox> {
    let mut b = Sandbox::builder(st.msb_name.clone())
        .image(IMAGE)
        .user("0:0")
        .cpus(CPUS)
        .memory(MEMORY_MIB)
        .workdir("/")
        .label("bento.box", st.name.clone())
        .label("bento.spec", spec)
        // the internet and msb's DNS; never the host's own services
        .network(|n| n.policy(NetworkPolicy::from_profiles([NetworkProfile::Public])))
        .volume(guest::DATA, |v| v.disk(&m.disk).fstype("ext4"));
    for (guest, host, _) in &m.files {
        b = b.volume(guest.clone(), |v| v.bind(host).readonly());
    }
    for (guest, host) in &m.git {
        b = b.volume(guest.clone(), |v| v.bind(host).readonly());
    }
    for (sock, port) in &m.channels {
        b = b.vsock(sock, *port);
    }
    // the proxy (bento-proxy), on the box's own address: the host alone
    // reaches it
    b = b.port_bind(IpAddr::V4(st.ip), m.proxy_port, m.proxy_port);
    b.create_detached()
        .await
        .with_context(|| format!("creating the sandbox of box '{}'", st.name))
}

/// The host's git identity, if it has one.
fn git_identity() -> Option<(String, String)> {
    let get = |key: &str| {
        let out = std::process::Command::new("git")
            .args(["config", "--global", "--get", key])
            .output()
            .ok()?;
        let v = String::from_utf8(out.stdout).ok()?.trim().to_string();
        (out.status.success() && !v.is_empty()).then_some(v)
    };
    Some((get("user.name")?, get("user.email")?))
}

/// The boot script's marker: this boot's id, written last.
const BOOTED: &str = "/run/bento-sys/booted";

async fn initialized(sb: &Sandbox) -> bool {
    let check =
        format!("[ \"$(cat {BOOTED} 2>/dev/null)\" = \"$(cat /proc/sys/kernel/random/boot_id)\" ]");
    matches!(exec::script(sb, &check, &[], &[]).await, Ok(o) if o.code == 0)
}

/// The box's own nix (guest::BOOTSTRAP), with the tools flake's files
/// written for it; its progress goes to stderr as it happens.
async fn bootstrap(config: &Config, sb: &Sandbox) -> Result<()> {
    sb.shell(format!("mkdir -p {}", guest::FLAKE_DIR)).await?;
    for (name, content) in guest::FLAKE_FILES {
        sb.fs()
            .write(&format!("{}/{name}", guest::FLAKE_DIR), *content)
            .await?;
    }
    let mut args = vec![guest::tools_hash()];
    for (name, flake) in &config.tools {
        args.extend([name.clone(), flake.clone()]);
    }
    let args: Vec<String> = args.iter().map(|a| util::sh_quote(a)).collect();
    let script = format!(
        "exec {} -c {} bash {}",
        guest::IMAGE_BASH,
        util::sh_quote(guest::BOOTSTRAP),
        args.join(" ")
    );
    util::run_streamed(sb, "preparing the box's nix", script)
        .await
        .map_err(|e| fail(fail::OTHER, format!("{e:#}")))
}

/// Everything bento does in a freshly booted box, before anything else runs.
async fn init(instance: &Instance, config: &Config, st: &mut BoxState, sb: &Sandbox) -> Result<()> {
    bootstrap(config, sb).await?;
    let home = &instance.user_home;
    let own = guest::own_env(config, &st.name, home);
    let env = guest::merge_env(&[&own, &config.env, &st.env]);
    let input = BootInput {
        config,
        home,
        files_are_dirs: config
            .files
            .iter()
            .map(|e| std::fs::metadata(&e.host).is_ok_and(|m| m.is_dir()))
            .collect(),
        git_present: config.git.iter().map(|(_, tok)| tok.exists()).collect(),
        identity: git_identity(),
    };
    exec::script(sb, &guest::boot_script(&input), &[], &env)
        .await?
        .check("booting the box")
        .map_err(|e| fail(fail::OTHER, format!("{e:#}")))?;
    for e in &config.copy {
        if e.if_missing && exists(sb, &e.guest).await? {
            continue;
        }
        copy_in(sb, &e.host, &e.guest, &env).await?;
    }
    exec::script(
        sb,
        &format!("cat /proc/sys/kernel/random/boot_id > {BOOTED}"),
        &[],
        &env,
    )
    .await?
    .check("booting the box")?;
    st.boot = Some(Boot {
        config_hash: config.boot_hash(),
        env: guest::merge_env(&[&own, &config.env]),
        env_files: config.env_files.clone(),
        proxy_port: config.proxy.port,
        host_dns: util::host_dns(),
    });
    state::save(instance, st)?;
    Ok(())
}

/// Whether a guest path exists (a dangling link counts).
async fn exists(sb: &Sandbox, guest_path: &str) -> Result<bool> {
    let out = exec::script(sb, r#"[ -e "$1" ] || [ -L "$1" ]"#, &[guest_path], &[]).await?;
    Ok(out.code == 0)
}

/// A `copy` entry: the host file or dir, replacing the guest path.
async fn copy_in(
    sb: &Sandbox,
    host: &Path,
    guest_path: &str,
    env: &[(String, String)],
) -> Result<()> {
    let dir = crate::cp::parent_of(guest_path);
    let name = crate::cp::base_name(guest_path);
    let host = host.to_path_buf();
    let n = name.clone();
    exec::script_with_input(sb, guest::COPY_IN, &[&dir, &name], env, move |w| {
        crate::cp::write_archive_following_top(&host, &n, w)
    })
    .await?
    .check(&format!("copying {guest_path} in"))
    .map_err(|e| fail(fail::OTHER, format!("{e:#}")))?;
    Ok(())
}

fn warn_config(st: &BoxState, config: Option<&Config>) {
    if config_changed(st, config) {
        eprintln!(
            "bento: warning: box '{}': the global config changed since its boot; it applies at the next boot (`bento restart {}`)",
            st.name, st.name
        );
    }
    if dns_stale(st) {
        eprintln!(
            "bento: warning: box '{}': the host's DNS servers changed since its boot; names may not resolve in it until `bento restart {}`",
            st.name, st.name
        );
    }
}

// -------------------------------------------------------------- stop and rm

/// Stop a running box: the docker activator stops, each cell stops (its
/// processes, then its dockerd and its containers), bento's own daemons get
/// SIGTERM (guest::STOP_CELLS), every other process SIGHUP, then SIGKILL
/// after 5 s, then the VM stops.
async fn halt(st: &BoxState, sb: Option<&Sandbox>) -> Result<()> {
    if let Some(sb) = sb {
        let _ = tokio::time::timeout(
            Duration::from_secs(30),
            exec::script(sb, guest::STOP_CELLS, &[], &[]),
        )
        .await;
        let _ = tokio::time::timeout(
            Duration::from_secs(15),
            exec::script(sb, guest::HANGUP_ALL, &[], &[]),
        )
        .await;
    }
    let Some(h) = handle(&st.msb_name).await? else {
        return Ok(());
    };
    if !is_running(h.status().await?) {
        return Ok(());
    }
    if let Err(e) = h.stop_with_timeout(Duration::from_secs(30)).await {
        eprintln!(
            "bento: warning: stopping box '{}': {e}; killing it",
            st.name
        );
        h.kill()
            .await
            .with_context(|| format!("stopping box '{}'", st.name))?;
    }
    Ok(())
}

pub async fn stop(instance: &Instance, name: &str) -> Result<()> {
    names::check_box(name)?;
    load_box(instance, name)?;
    let _lock = Lock::box_lock(instance, name)?;
    let st = load_box(instance, name)?;
    if let Some(sb) = running_handle(&st).await? {
        halt(&st, Some(&sb)).await?;
    }
    Ok(())
}

pub async fn rm(instance: &Instance, name: &str, force: bool) -> Result<()> {
    names::check_box(name)?;
    let _lock = Lock::box_lock(instance, name)?;
    let st = state::load(instance, name);
    let st = match (st, force) {
        (Ok(Some(st)), _) => Some(st),
        (Ok(None), false) if !instance.box_dir(name).exists() => return Err(fail::no_box(name)),
        // a dir without its record is a broken state: removes nothing (contract)
        (Ok(None), false) => {
            return Err(fail(
                fail::OTHER,
                format!("box '{name}' has no record; `bento rm --force {name}` removes it anyway"),
            ))
        }
        (Ok(None), true) => None,
        (Err(e), false) => {
            return Err(fail(
                fail::OTHER,
                format!("{e:#}; `bento rm --force {name}` removes it anyway"),
            ))
        }
        (Err(e), true) => {
            eprintln!("bento: warning: {e:#}");
            None
        }
    };
    // the sandbox: by the record's name, else (--force) the config's prefix
    let msb_name = match &st {
        Some(st) => Some(st.msb_name.clone()),
        None => config_lenient(instance).map(|c| names::msb_box(&c.instance.prefix, name)),
    };
    let step = |res: Result<()>| -> Result<()> {
        match res {
            Err(e) if force => {
                eprintln!("bento: warning: {e:#}");
                Ok(())
            }
            Err(e) => Err(fail(
                fail::OTHER,
                format!("{e:#}; nothing removed (`bento rm --force {name}` removes it anyway)"),
            )),
            ok => ok,
        }
    };
    if let Some(msb_name) = &msb_name {
        let h = match handle(msb_name).await {
            Ok(h) => h,
            Err(e) => {
                step(Err(e))?;
                None
            }
        };
        if let Some(h) = h {
            if h.status().await.is_ok_and(is_running) {
                let stopping = async {
                    let sb = Some(h.clone());
                    let fake = st.clone().unwrap_or_else(|| BoxState {
                        name: name.into(),
                        msb_name: msb_name.clone(),
                        ip: Ipv4Addr::UNSPECIFIED,
                        env: vec![],
                        phase: Phase::Ready,
                        boot: None,
                    });
                    halt(&fake, sb.as_ref()).await
                };
                step(stopping.await)?;
            }
            step(
                Sandbox::remove(msb_name)
                    .await
                    .context("removing the sandbox"),
            )?;
        }
    } else if !force {
        bail!("no config to find the sandbox by");
    }
    step(state::remove_dir(&instance.box_dir(name)))?;
    Ok(())
}

// --------------------------------------------------------------------- gc

/// `gc`: collects the garbage of the box's nix store, nix's output streamed
/// (its last line says what it freed). Boots a stopped box, as exec does.
pub async fn gc(instance: &Instance, name: &str) -> Result<()> {
    let (sb, _, _) = ensure_running(instance, name, false).await?;
    util::run_streamed(&sb, "collecting the store's garbage", guest::GC.to_string())
        .await
        .map_err(|e| fail(fail::OTHER, format!("{e:#}")))
}

// --------------------------------------------------------------------- ls

pub async fn ls(instance: &Instance) -> Result<Vec<Record>> {
    let config = config_lenient(instance);
    let mut out = vec![];
    for name in state::names(instance)? {
        match state::load(instance, &name) {
            Ok(Some(st)) => out.push(record(instance, &st, config.as_ref()).await?),
            Ok(None) => out.push(Record {
                name,
                state: "unknown",
                config_changed: false,
                dns_stale: false,
            }),
            Err(e) => {
                eprintln!("bento: warning: {e:#}");
                out.push(Record {
                    name,
                    state: "unknown",
                    config_changed: false,
                    dns_stale: false,
                });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_plans() {
        assert_eq!(plan(None, "s"), Plan::Create);
        assert_eq!(plan(Some(Some("s")), "s"), Plan::Start);
        assert_eq!(plan(Some(Some("old")), "s"), Plan::Recreate);
        assert_eq!(plan(Some(None), "s"), Plan::Recreate);
    }

    #[test]
    fn the_data_disk_is_never_reformatted() {
        let d = std::env::temp_dir().join(format!("bento-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let disk = d.join("disk.img");
        ensure_disk(&disk, 1).unwrap();
        let meta = std::fs::metadata(&disk).unwrap();
        assert_eq!(meta.len(), 1 << 30);
        use std::os::unix::fs::MetadataExt as _;
        // sparse: far less allocated than its size
        assert!(
            meta.blocks() * 512 < 256 << 20,
            "{} bytes allocated",
            meta.blocks() * 512
        );
        // what the box wrote stays, whatever the size asked
        std::fs::write(&disk, b"workspace").unwrap();
        ensure_disk(&disk, 64).unwrap();
        assert_eq!(std::fs::read(&disk).unwrap(), b"workspace");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_busy_proxy_port_is_said_before_the_boot() {
        let ip = Ipv4Addr::new(127, 0, 0, 1);
        let taken = TcpListener::bind((ip, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let err = check_port(ip, port).unwrap_err();
        assert_eq!(fail::code_of(&err), fail::OTHER);
        assert!(format!("{err:#}").contains("proxy.port"));
        drop(taken);
        // a child another test forks holds a copy of the socket until its
        // exec closes it (close-on-exec): wait that out
        assert!((0..200).any(|_| {
            let free = check_port(ip, port).is_ok();
            if !free {
                std::thread::sleep(Duration::from_millis(10));
            }
            free
        }));
    }

    #[test]
    fn rm_refuses_a_dir_without_its_record() {
        let d = std::env::temp_dir().join(format!("bento-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let inst = Instance::resolve(Some(d.join("bh").as_os_str()), Some(d.as_os_str())).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let code = |r: Result<()>| r.err().map(|e| fail::code_of(&e));
        assert_eq!(code(rt.block_on(rm(&inst, "x", false))), Some(fail::NO_BOX));
        std::fs::create_dir_all(inst.box_dir("x")).unwrap();
        std::fs::write(inst.box_dir("x").join("data.img"), "disk").unwrap();
        assert_eq!(code(rt.block_on(rm(&inst, "x", false))), Some(fail::OTHER));
        assert!(
            inst.box_dir("x").join("data.img").exists(),
            "nothing removed"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn mounts_never_include_a_writable_host_dir() {
        // the spec's mounts: the disk image, read-only files and token
        // files; nothing else from the host
        let d = std::env::temp_dir().join(format!("bento-mounts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("cfgdir")).unwrap();
        std::fs::write(d.join("tok"), "t").unwrap();
        let inst = Instance::resolve(None, Some(d.as_os_str())).unwrap();
        let text = format!(
            "files: [{{guest: /etc/x, host: {0}/cfgdir}}]\ngit: {{github.com: {0}/tok}}\ncopy: [{{guest: /etc/y, host: {0}/tok}}]",
            d.display()
        );
        let c = config::parse(Some(&text), &inst).unwrap();
        let m = mounts(&c, Path::new("/d.img")).unwrap();
        assert_eq!(m.files.len(), 1);
        assert!(m.files[0].2);
        assert_eq!(m.git.len(), 1);
        // a missing git token file is a warning: that host is left out
        let text = format!(
            "git: {{github.com: {0}/tok, gitlab.com: {0}/no-such-token}}",
            d.display()
        );
        let c = config::parse(Some(&text), &inst).unwrap();
        let m = mounts(&c, Path::new("/d.img")).unwrap();
        assert_eq!(
            m.git,
            vec![(guest::git_mount(0), d.join("tok").canonicalize().unwrap())]
        );
        // a missing host path fails the boot
        let bad = config::parse(
            Some("files: [{guest: /etc/x, host: /nonexistent/bento}]"),
            &inst,
        )
        .unwrap();
        assert_eq!(
            fail::code_of(&mounts(&bad, Path::new("/d")).err().unwrap()),
            fail::OTHER
        );
        // the spec changes with the mounts
        let c2 = config::parse(Some("channels: {wok: {socket: /w}}"), &inst).unwrap();
        let m2 = mounts(&c2, Path::new("/d.img")).unwrap();
        assert_ne!(spec_of(&m), spec_of(&m2));
        // and with the proxy's port (published at create)
        let c3 = config::parse(Some("proxy: {port: 7081}"), &inst).unwrap();
        let m3 = mounts(&c3, Path::new("/d.img")).unwrap();
        let m3b = mounts(&config::Config::default(), Path::new("/d.img")).unwrap();
        assert_ne!(spec_of(&m3), spec_of(&m3b));
        let _ = std::fs::remove_dir_all(&d);
    }
}
