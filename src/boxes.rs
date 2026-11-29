//! Box lifecycle (contracts.md, Commands): create, start, restart, stop, rm,
//! ls, and the boot path every booting command goes through.

use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use microsandbox::sandbox::{Sandbox, SandboxStatus};
use microsandbox::{MicrosandboxError, NetworkPolicy, NetworkProfile};
use microsandbox_image::ext4::{format_ext4, Ext4FormatOptions};
use serde::Serialize;

use crate::config::{self, Config};
use crate::exec;
use crate::fail::{self, fail};
use crate::guest;
use crate::instance::Instance;
use crate::names;
use crate::state::{self, BoxState, Lock};
use crate::util;

/// Bump when what a box's msb spec means changes: recreates every box at
/// its next boot (keeping its data disk).
const BOX_SPEC_VERSION: &str = "box-v5.0";
/// Image of every box, pinned by its platform's manifest digest (msb 0.8
/// checks a pinned digest against the platform manifest it pulls, so the
/// multi-arch index digest, sha256:ff480dbb…, never matches). The box's store
/// starts as a copy of its `/nix` (tools/bootstrap.sh); bump it deliberately:
/// a box's existing store keeps the old image's nix.
#[cfg(target_arch = "x86_64")]
pub const IMAGE: &str =
    "mirror.gcr.io/nixos/nix@sha256:62c506c32c75395163676006f0c00d75c31578fffaac1167d600289f72477b78";
#[cfg(target_arch = "aarch64")]
pub const IMAGE: &str =
    "mirror.gcr.io/nixos/nix@sha256:16aaa9cad8d32a669c4c515fde477c9da0a473ddd545bac024597f8704ae24ba";
const CPUS: u8 = 4;
const MEMORY_MIB: u32 = 8192;

/// The global config, for the commands that may boot (no other reads it):
/// any error is 125.
fn load_config(instance: &Instance) -> Result<Config> {
    config::load(instance).map_err(|e| fail(fail::OTHER, format!("{e:#}")))
}

fn load_box(instance: &Instance, name: &str) -> Result<BoxState> {
    state::load(instance, name)?.ok_or_else(|| fail::no_box(name))
}

/// The box's msb sandbox, looked up (never started). msb 0.8.3 has no
/// connect-only exec: every exec, shell or fs call on a `Sandbox` starts a
/// stopped VM (attached to this process, without `init`), so callers check
/// its status first. A box a concurrent `bento stop` stops after that check
/// is booted that way by the next exec where the box's lock isn't held
/// (`cell ls`, `cell ports`, and exec and enter once `ensure_running`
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

/// `ls`'s state of a box: a box whose sandbox doesn't exist (yet) is
/// stopped too, and its next boot makes it.
pub async fn state_of(st: &BoxState) -> Result<&'static str> {
    Ok(match handle(&st.msb_name).await? {
        Some(h) if is_running(h.status().await?) => "running",
        _ => "stopped",
    })
}

#[derive(Serialize)]
pub struct Record {
    pub name: String,
    pub state: &'static str,
    /// The host's DNS servers changed since the box booted (see dns_stale).
    pub dns_stale: bool,
}

/// msb hands a box the host's DNS servers once, when it boots: after a
/// network change its names stop resolving until it is restarted.
pub fn dns_stale(st: &BoxState) -> bool {
    match (st.host_dns.as_ref(), util::host_dns()) {
        (Some(booted), Some(now)) => *booted != now,
        _ => false,
    }
}

pub async fn record(st: &BoxState) -> Result<Record> {
    let state = state_of(st).await?;
    Ok(Record {
        name: st.name.clone(),
        state,
        dns_stale: state == "running" && dns_stale(st),
    })
}

// ------------------------------------------------------------------ create

/// `create`: the record is the box. It is written first, then the box
/// boots; a create that fails or is killed leaves a stopped box, which
/// `start` boots (a boot makes what is missing: the disk, the sandbox).
pub async fn create(instance: &Instance, name: &str) -> Result<()> {
    names::check_box(name)?;
    check_host()?;
    let config = load_config(instance)?;
    let (mut st, _lock) = {
        let _ilock = Lock::instance(instance)?;
        if state::load(instance, name)?.is_some() {
            return Err(fail(fail::EXISTS, format!("box '{name}' exists")));
        }
        let ip = state::pick_ip(&config.instance.loopback, &state::used_ips(instance)?)
            .ok_or_else(|| fail(fail::OTHER, "no free address left in instance.loopback"))?;
        let st = BoxState {
            name: name.to_string(),
            msb_name: names::msb_box(&config.instance.prefix, name),
            ip,
            cells: vec![],
            host_dns: None,
        };
        let lock = Lock::box_lock(instance, name)?;
        state::save(instance, &st)?;
        (st, lock)
    };
    // a detached sandbox: dropping it leaves it running
    let _ = boot(instance, &config, &mut st).await.map_err(|e| {
        fail(
            fail::OTHER,
            format!("creating box '{name}': {e:#}; it is there, stopped: `bento start {name}` boots it, `bento rm {name}` removes it"),
        )
    })?;
    Ok(())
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

/// `start`: boots a stopped box; on a running one warns when its DNS is
/// stale, and does nothing.
pub async fn start(instance: &Instance, name: &str) -> Result<()> {
    names::check_box(name)?;
    load_box(instance, name)?;
    let config = load_config(instance)?;
    let _lock = Lock::box_lock(instance, name)?;
    let mut st = load_box(instance, name)?;
    match running_handle(&st).await? {
        Some(sb) => {
            if !initialized(&sb).await {
                init(instance, &config, &mut st, &sb).await?;
            }
            warn_dns(&st);
        }
        None => {
            // a detached sandbox: dropping it leaves it running
            let _ = boot(instance, &config, &mut st).await?;
        }
    }
    Ok(())
}

/// `restart`: stop, then start; a stopped box just starts.
pub async fn restart(instance: &Instance, name: &str) -> Result<()> {
    names::check_box(name)?;
    load_box(instance, name)?;
    let config = load_config(instance)?;
    let _lock = Lock::box_lock(instance, name)?;
    let mut st = load_box(instance, name)?;
    if let Some(sb) = running_handle(&st).await? {
        halt(&st, Some(&sb)).await?;
    }
    let _ = boot(instance, &config, &mut st).await?;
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

/// A running box for exec and enter: a stopped one boots through the full
/// start path unless `no_start` (then 122). A running one is taken as it is:
/// the command's own exec tells when it hasn't booted (exec::NotBooted), and
/// `ensure_booted` is for then.
pub async fn ensure_running(
    instance: &Instance,
    name: &str,
    no_start: bool,
) -> Result<(Sandbox, Config)> {
    names::check_box(name)?;
    load_box(instance, name)?;
    let config = load_config(instance)?;
    let _lock = Lock::box_lock(instance, name)?;
    let mut st = load_box(instance, name)?;
    if let Some(sb) = running_handle(&st).await? {
        return Ok((sb, config));
    }
    if no_start {
        return Err(fail(
            fail::NOT_RUNNING,
            format!("box '{name}' is not running"),
        ));
    }
    let sb = boot(instance, &config, &mut st).await?;
    Ok((sb, config))
}

/// A running box that has booted, with its lock: for the cell commands,
/// which change the box's cells while it must stay up.
pub async fn ensure_booted(
    instance: &Instance,
    name: &str,
) -> Result<(Sandbox, BoxState, Config, Lock)> {
    names::check_box(name)?;
    load_box(instance, name)?;
    let config = load_config(instance)?;
    let lock = Lock::box_lock(instance, name)?;
    let mut st = load_box(instance, name)?;
    let sb = match running_handle(&st).await? {
        Some(sb) => {
            if !initialized(&sb).await {
                init(instance, &config, &mut st, &sb).await?;
            }
            sb
        }
        None => boot(instance, &config, &mut st).await?,
    };
    Ok((sb, st, config, lock))
}

/// The box's record, and the box when it runs (and has finished booting);
/// never boots it. The caller checks the name.
pub async fn if_running(instance: &Instance, name: &str) -> Result<(BoxState, Option<Sandbox>)> {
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

/// What msb sets up for a box beyond its image and size: the spec.
struct Mounts {
    disk: PathBuf,
    channels: Vec<(PathBuf, u32)>,
}

fn mounts(config: &Config, disk: &Path) -> Result<Mounts> {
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
        channels,
    })
}

fn spec_of(m: &Mounts) -> String {
    let desc = format!(
        "{BOX_SPEC_VERSION}|{CPUS}|{MEMORY_MIB}|{:?}|{:?}|{}",
        m.disk,
        m.channels,
        guest::PROXY_PORT
    );
    util::fingerprint(&[IMAGE, &desc])
}

/// msb fails a boot on a host port that is taken: say which, before.
fn check_port(ip: Ipv4Addr, port: u16) -> Result<()> {
    TcpListener::bind((ip, port)).map(drop).map_err(|e| {
        fail(
            fail::OTHER,
            format!("host port {ip}:{port} is busy: {e}; the box publishes its proxy there"),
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
    check_port(st.ip, guest::PROXY_PORT)?;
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
    for (sock, port) in &m.channels {
        b = b.vsock(sock, *port);
    }
    // the proxy (bento-proxy), on the box's own address: the host alone
    // reaches it
    b = b.port_bind(IpAddr::V4(st.ip), guest::PROXY_PORT, guest::PROXY_PORT);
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

/// Whether the box has booted: msb finds what `init` links last
/// (guest::BOOTED).
async fn initialized(sb: &Sandbox) -> bool {
    let probe = format!("{}/true", guest::BOOTED);
    exec::tool(sb, &[&probe], &[], None, false).await.is_ok()
}

/// Run a script of the tools flake (tools/, written to guest::FLAKE_DIR)
/// with `bash`; `live` and `stdin` as exec::tool's. Fails unless it exits 0.
async fn script(
    sb: &Sandbox,
    bash: &str,
    name: &str,
    args: &[&str],
    env: &[(String, String)],
    stdin: Option<Vec<u8>>,
    live: bool,
) -> Result<()> {
    let path = format!("{}/{name}", guest::FLAKE_DIR);
    let mut argv = vec![bash, &path];
    argv.extend(args);
    exec::tool(sb, &argv, env, stdin, live)
        .await
        .and_then(|out| out.check(name))
        .map_err(|e| fail(fail::OTHER, format!("{e:#}")))?;
    Ok(())
}

/// The box's own nix (tools/bootstrap.sh, run by the image's bash), with the
/// tools flake's files written for it; its progress goes to stderr as it
/// happens.
async fn bootstrap(config: &Config, sb: &Sandbox) -> Result<()> {
    let mkdir = format!("{}/mkdir", guest::IMAGE_BIN);
    exec::tool(sb, &[&mkdir, "-p", guest::FLAKE_DIR], &[], None, false)
        .await?
        .check("preparing the box")?;
    for (name, content) in guest::FLAKE_FILES {
        sb.fs()
            .write(&format!("{}/{name}", guest::FLAKE_DIR), *content)
            .await?;
    }
    let hash = guest::tools_hash();
    let mut args = vec![hash.as_str()];
    for (name, flake) in &config.tools {
        args.extend([name.as_str(), flake.as_str()]);
    }
    let bash = format!("{}/bash", guest::IMAGE_BIN);
    script(sb, &bash, "bootstrap.sh", &args, &[], None, true).await
}

/// Everything bento does in a freshly booted box, before anything else runs.
async fn init(instance: &Instance, config: &Config, st: &mut BoxState, sb: &Sandbox) -> Result<()> {
    bootstrap(config, sb).await?;
    let home = &instance.user_home;
    let own = guest::own_env(config, &st.name, home);
    let env = guest::merge_env(&[&own, &config.env]);
    let identity = git_identity();
    let identity = identity.as_ref().map(|(n, e)| (n.as_str(), e.as_str()));
    let args = guest::boot_args(config, home, identity);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    script(sb, guest::BASH, "boot.sh", &args, &env, None, false).await?;
    git_tokens(config, sb).await?;
    for e in &config.copy {
        copy_in(sb, e, &env).await?;
    }
    // booted: from here on the box has guest::BOOTED
    let bin = format!("{}/bin", guest::TOOLS);
    exec::tool(sb, &[&format!("{bin}/ln"), "-sfn", &bin, guest::BOOTED], &[], None, false)
        .await?
        .check("booting the box")?;
    st.host_dns = util::host_dns();
    state::save(instance, st)?;
    Ok(())
}

/// Each git host's token, read from its file now and put in the box under
/// the host's name (guest::GIT, where the box's credential helper looks). A
/// missing token file leaves that host without credentials, it doesn't fail
/// the boot (only `copy` and tools do).
async fn git_tokens(config: &Config, sb: &Sandbox) -> Result<()> {
    for (host, path) in &config.git {
        match std::fs::read(path) {
            Ok(token) => sb
                .fs()
                .write(&format!("{}/{host}", guest::GIT), token)
                .await
                .with_context(|| format!("git.{host}: its token"))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => eprintln!(
                "bento: warning: git.{host}: {}: no such file; {host} gets no credentials",
                path.display()
            ),
            Err(err) => {
                return Err(fail(
                    fail::OTHER,
                    format!("git.{host}: {}: {err}", path.display()),
                ))
            }
        }
    }
    Ok(())
}

/// A `copy` entry: the host file or dir (its links followed), replacing the
/// guest path (tools/copy-in.sh; with `if_missing`, only when there is none).
/// A dangling link or a loop fails before the box is touched.
async fn copy_in(sb: &Sandbox, e: &config::Entry, env: &[(String, String)]) -> Result<()> {
    let dir = crate::copy::parent_of(&e.guest);
    let name = crate::copy::base_name(&e.guest);
    let mut archive = vec![];
    crate::copy::tree(&e.host, &name)
        .and_then(|items| crate::copy::write_archive(&items, &mut archive))
        .map_err(|e| fail(fail::OTHER, format!("copy: {e:#}")))?;
    let mut args = vec![dir.as_str(), name.as_str()];
    if e.if_missing {
        args.push("if-missing");
    }
    script(sb, guest::BASH, "copy-in.sh", &args, env, Some(archive), false).await
}

fn warn_dns(st: &BoxState) {
    if dns_stale(st) {
        eprintln!(
            "bento: warning: box '{}': the host's DNS servers changed since its boot; names may not resolve in it until `bento restart {}`",
            st.name, st.name
        );
    }
}

// -------------------------------------------------------------- stop and rm

/// Stop a running box: each cell stops (its processes, then its dockerd and
/// its containers), bento's own daemons get SIGTERM, every other process
/// SIGHUP, then SIGKILL after 5 s (`bento-cell halt`), then the VM stops.
async fn halt(st: &BoxState, sb: Option<&Sandbox>) -> Result<()> {
    if let Some(sb) = sb {
        let _ = tokio::time::timeout(
            Duration::from_secs(45),
            exec::tool(sb, &[guest::CELL_TOOL, "halt"], &[], None, false),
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

/// `rm`: the box's sandbox, its disk, then its record, so an interrupted
/// `rm` is run again. With `force`, a missing box is fine and a step that
/// fails is a warning (the next step is taken).
pub async fn rm(instance: &Instance, name: &str, force: bool) -> Result<()> {
    names::check_box(name)?;
    let _lock = Lock::box_lock(instance, name)?;
    let dir = instance.box_dir(name);
    let st = match state::load(instance, name) {
        Ok(Some(st)) => st,
        Ok(None) if force => return Ok(()),
        Ok(None) => return Err(fail::no_box(name)),
        // bento writes it whole: a record it can't read is another version's
        Err(e) if force => {
            eprintln!("bento: warning: {e:#}; its sandbox, if any, stays");
            return state::remove_dir(&dir);
        }
        Err(e) => {
            return Err(fail(
                fail::OTHER,
                format!("{e:#}; `bento rm --force {name}` removes its dir anyway"),
            ))
        }
    };
    let step = |res: Result<()>| -> Result<()> {
        match res {
            Err(e) if force => {
                eprintln!("bento: warning: {e:#}");
                Ok(())
            }
            Err(e) => Err(fail(
                fail::OTHER,
                format!("{e:#} (run it again, or `bento rm --force {name}` to go on past it)"),
            )),
            ok => ok,
        }
    };
    step(remove_sandbox(&st).await)?;
    step(state::remove_file(&st.disk(instance)))?;
    state::remove_dir(&dir)
}

/// A box's sandbox, stopped first as at `stop`.
async fn remove_sandbox(st: &BoxState) -> Result<()> {
    let Some(h) = handle(&st.msb_name).await? else {
        return Ok(());
    };
    if h.status().await.is_ok_and(is_running) {
        halt(st, Some(&h)).await?;
    }
    Sandbox::remove(&st.msb_name)
        .await
        .context("removing the sandbox")
}

// --------------------------------------------------------------------- gc

/// `gc`: collects the garbage of the box's nix store (everything no GC root
/// holds: older tools, tools no longer in the config, what was built or
/// fetched by hand), nix's output streamed (its last line says what it
/// freed). Boots a stopped box, as exec does.
pub async fn gc(instance: &Instance, name: &str) -> Result<()> {
    let (sb, ..) = ensure_booted(instance, name).await?;
    let gc = format!("{}/nix-collect-garbage", guest::IMAGE_BIN);
    let env = [("NIX_REMOTE".to_string(), format!("unix://{}", guest::NIX_SOCK))];
    exec::tool(&sb, &[&gc], &env, None, true)
        .await
        .and_then(|out| out.check("collecting the store's garbage"))
        .map_err(|e| fail(fail::OTHER, format!("{e:#}")))?;
    Ok(())
}

// --------------------------------------------------------------------- ls

pub async fn ls(instance: &Instance) -> Result<Vec<Record>> {
    let mut out = vec![];
    for name in state::names(instance)? {
        // a dir without its record is no box (what an interrupted rm leaves)
        match state::load(instance, &name) {
            Ok(Some(st)) => out.push(record(&st).await?),
            Ok(None) => {}
            Err(e) => eprintln!("bento: warning: {e:#}"),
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
        assert!(format!("{err:#}").contains("publishes its proxy"));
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
    fn a_dir_without_its_record_is_no_box() {
        let d = std::env::temp_dir().join(format!("bento-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let inst = Instance::resolve(Some(d.join("bh").as_os_str()), Some(d.as_os_str())).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let code = |r: Result<()>| r.err().map(|e| fail::code_of(&e));
        assert_eq!(code(rt.block_on(rm(&inst, "x", false))), Some(fail::NO_BOX));
        assert_eq!(code(rt.block_on(rm(&inst, "x", true))), None);
        // what an rm interrupted after the record leaves
        std::fs::create_dir_all(inst.box_dir("x")).unwrap();
        assert_eq!(code(rt.block_on(rm(&inst, "x", false))), Some(fail::NO_BOX));
        assert!(rt.block_on(ls(&inst)).unwrap().is_empty());
        // a record bento can't read: only --force removes it
        std::fs::write(state::record_path(&inst, "x"), "{").unwrap();
        assert_eq!(code(rt.block_on(rm(&inst, "x", false))), Some(fail::OTHER));
        assert!(inst.box_dir("x").exists());
        assert_eq!(code(rt.block_on(rm(&inst, "x", true))), None);
        assert!(!inst.box_dir("x").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn nothing_of_the_host_is_mounted_but_the_disk() {
        // the spec's mounts: the disk image; git tokens and `copy` entries
        // are pushed at boot, and change no spec
        let d = std::env::temp_dir().join(format!("bento-mounts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("cfgdir")).unwrap();
        let inst = Instance::resolve(None, Some(d.as_os_str())).unwrap();
        let c = config::parse(None, &inst).unwrap();
        let m = mounts(&c, Path::new("/d.img")).unwrap();
        let text = format!(
            "git: {{github.com: {0}/tok}}\ncopy: [{{guest: /etc/y, host: {0}/cfgdir}}]",
            d.display()
        );
        let with = config::parse(Some(&text), &inst).unwrap();
        assert_eq!(spec_of(&mounts(&with, Path::new("/d.img")).unwrap()), spec_of(&m));
        // a missing host path fails the boot
        let bad = config::parse(
            Some("copy: [{guest: /etc/x, host: /nonexistent/bento}]"),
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
        let _ = std::fs::remove_dir_all(&d);
    }
}
