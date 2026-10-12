//! Experiment 4: does devenv (2.x, embedded nix libs) work in a box whose
//! /nix is a read-only mount of a shared store, with all writes going to a
//! nix-daemon in a separate store box (Experiment 3c topology)?
//!
//! Steps, each timed: A cold (empty store for the project), A re-run (same
//! workspace), B fresh workspace (warm store), then A+B fresh workspaces
//! concurrently. Afterwards: which gc roots the daemon recorded and whether
//! their targets are visible to it.
//!
//! BENTO_PROBE_STORE=<case-sensitive dir with pristine/> cargo run --example probe-devenv-daemon

use std::path::{Path, PathBuf};
use std::process::Command as Proc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use microsandbox::{ExecOutput, NetworkPolicy, NetworkProfile, Sandbox};

const IMAGE: &str = "mirror.gcr.io/nixos/nix:latest";
const PORT: u16 = 17778;
const SB_D: &str = "bento-probe-dd-store";
const SB_A: &str = "bento-probe-dd-a";
const SB_B: &str = "bento-probe-dd-b";

const SOCAT: &str = "/nix/store/a64164x5yrkgmm42vccw708ly9awyjnb-socat-1.8.1.3";
const DEVENV: &str = "/nix/store/z19pqr5ilkrrchv79pa6xyadvwwiwis0-devenv-wrapped-2.2.3";
const GIT: &str = "/nix/store/kj6aff4gmz3snpp35rl3gysbl9srd81a-git-2.55.0";

const NIX_CONF: &str = "sandbox = false
build-users-group =
experimental-features = nix-command flakes
substituters = https://cache.nixos.org https://devenv.cachix.org
trusted-public-keys = cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY= devenv.cachix.org-1:w1cLUi8dv3hnoSPGAuibQv+f9TZLr6cv/Hm9XgU50cw=
";

fn prelude() -> String {
    format!(
        "set -u\nexport PATH={DEVENV}/bin:{GIT}/bin:/root/.nix-profile/bin:/nix/var/nix/profiles/default/bin:/usr/bin:/bin\nexport NIX_CONFIG='{NIX_CONF}'\n"
    )
}

fn print_out(tag: &str, out: &ExecOutput) {
    println!("--- {tag} ---\n{}", out.stdout().unwrap_or_default().trim_end());
    let err = out.stderr().unwrap_or_default();
    if !err.trim().is_empty() {
        println!("--- {tag} stderr (tail) ---");
        for l in err.lines().rev().take(12).collect::<Vec<_>>().into_iter().rev() {
            println!("{}", &l[..l.len().min(240)]);
        }
    }
}

async fn rm(name: &str) {
    if let Ok(h) = Sandbox::get(name).await {
        let _ = h.stop().await;
        let _ = h.remove().await;
    }
}

fn sh(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Proc::new(cmd).args(args).output().with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        bail!("{cmd} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

async fn client(name: &str, store: &Path, out: &Path, proj: &Path) -> Result<Sandbox> {
    rm(name).await;
    Sandbox::builder(name)
        .image(IMAGE)
        .user("0:0")
        .cpus(4)
        .memory(4096)
        .replace()
        .volume("/nix", |m| m.bind(store).readonly())
        .volume("/out", |m| m.bind(out))
        .volume("/proj", |m| m.bind(proj).readonly())
        .network(|n| n.policy(NetworkPolicy::from_profiles([NetworkProfile::Public, NetworkProfile::Host])))
        .create_detached()
        .await
        .with_context(|| format!("creating {name}"))
}

/// One devenv run in /ws/<ws>; `fresh` copies the project in anew.
fn devenv_step(ws: &str, fresh: bool) -> String {
    let copy = if fresh { format!("rm -rf /ws/{ws}; mkdir -p /ws/{ws}; cp -r /proj/. /ws/{ws}/") } else { String::new() };
    format!(
        r#"{copy}
cd /ws/{ws}
T0=$(date +%s%N)
devenv shell -- sh -c 'rustc --version; python --version; pg_ctl --version; echo MARK_IN_SHELL' >/tmp/{ws}.out 2>/out/{ws}.err
RC=$?
T1=$(date +%s%N)
echo "MARK_STEP ws={ws} rc=$RC ms=$(( (T1 - T0) / 1000000 ))"
cat /tmp/{ws}.out
[ $RC -ne 0 ] && tail -15 /out/{ws}.err
true"#
    )
}

const CLIENT_PRE: &str = r#"
nohup __SOCAT__/bin/socat UNIX-LISTEN:/tmp/nix.sock,fork TCP:host.microsandbox.internal:__PORT__ >/dev/null 2>&1 </dev/null &
for i in $(seq 50); do [ -S /tmp/nix.sock ] && break; sleep 0.1; done
export NIX_REMOTE=unix:///tmp/nix.sock
devenv version 2>&1 | head -1
touch /nix/x 2>/dev/null && echo MARK_STORE_WRITABLE_BAD || echo MARK_STORE_RO_OK
"#;

async fn step(sb: &Sandbox, tag: &str, body: String) -> Result<()> {
    let pre = CLIENT_PRE.replace("__SOCAT__", SOCAT).replace("__PORT__", &PORT.to_string());
    let t = Instant::now();
    let out = sb.shell(format!("{}{pre}{body}", prelude())).await?;
    print_out(tag, &out);
    println!("[{tag}] host wall {:.1}s", t.elapsed().as_secs_f32());
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let root = std::fs::canonicalize(std::env::var("BENTO_PROBE_STORE").context("BENTO_PROBE_STORE")?)?;
    let pristine = root.join("pristine");
    if !pristine.join("store").exists() {
        bail!("run probe-sharedstore first to seed {}", pristine.display());
    }
    let store = root.join("run-devenv");
    let out = root.join("out-devenv");
    // BENTO_PROBE_KEEP=1 reuses the store from a previous run (warm)
    let keep = std::env::var_os("BENTO_PROBE_KEEP").is_some() && store.exists();
    if out.exists() {
        std::fs::remove_dir_all(&out)?;
    }
    if !keep {
        if store.exists() {
            std::fs::remove_dir_all(&store)?;
        }
        sh("/bin/cp", &["-c", "-R", pristine.to_str().unwrap(), store.to_str().unwrap()])?;
    }
    std::fs::create_dir_all(&out)?;
    let proj: PathBuf = std::fs::canonicalize("compare/case-b")?;

    // store box: owns /nix rw, runs the daemon, exposes it over TCP
    rm(SB_D).await;
    let d = Sandbox::builder(SB_D)
        .image(IMAGE)
        .user("0:0")
        .cpus(4)
        .memory(4096)
        .replace()
        // msb caps guest growth of a bind mount at 4 GiB by default
        // (DEFAULT_BIND_QUOTA_MIB); a cold devenv env alone is ~4.5 GB
        .volume("/nix", |m| m.bind(&store).quota(100 * 1024u32))
        .volume("/out", |m| m.bind(&out))
        .port(PORT, PORT)
        .create_detached()
        .await?;
    let start = format!(
        "{}nix-store -r {SOCAT} {DEVENV} {GIT} >/dev/null 2>/out/d.err || {{ echo MARK_PREFETCH_FAIL; tail -5 /out/d.err; exit 1; }}
nohup nix-daemon >/out/daemon.log 2>&1 </dev/null &
for i in $(seq 100); do [ -S /nix/var/nix/daemon-socket/socket ] && break; sleep 0.1; done
nohup {SOCAT}/bin/socat TCP-LISTEN:{PORT},reuseaddr,fork UNIX-CONNECT:/nix/var/nix/daemon-socket/socket >/dev/null 2>&1 </dev/null &
sleep 0.5; echo MARK_DAEMON_UP",
        prelude()
    );
    print_out("store box", &d.shell(start).await?);

    let a = client(SB_A, &store, &out, &proj).await?;
    let b = client(SB_B, &store, &out, &proj).await?;

    step(&a, "A cold", devenv_step("a1", true)).await?;
    let diag = "df -h / /tmp /nix 2>&1; du -sxh /tmp /root 2>/dev/null; ls /tmp | head -5";
    print_out("store box disk", &d.shell(diag).await?);
    print_out("box A disk", &a.shell(diag).await?);
    if std::env::var_os("BENTO_PROBE_FIRST_ONLY").is_some() {
        for n in [SB_A, SB_B, SB_D] {
            rm(n).await;
        }
        return Ok(());
    }
    step(&a, "A reuse", devenv_step("a1", false)).await?;
    step(&b, "B fresh (warm store)", devenv_step("b1", true)).await?;
    let t = Instant::now();
    let (ra, rb) = tokio::join!(
        step(&a, "A fresh concurrent", devenv_step("a2", true)),
        step(&b, "B fresh concurrent", devenv_step("b2", true)),
    );
    ra?;
    rb?;
    println!("[concurrent] wall {:.1}s", t.elapsed().as_secs_f32());

    let roots = d
        .shell(format!(
            "{}echo '--- gcroots/auto (target as seen from the store box) ---'
for l in /nix/var/nix/gcroots/auto/*; do t=$(readlink $l); [ -e \"$t\" ] && v=visible || v=DANGLING; echo \"$v $t\"; done 2>/dev/null | sort | uniq -c | head -20
echo '--- dead paths (what GC would delete) ---'
nix-store --gc --print-dead 2>/dev/null | wc -l
echo \"connections: $(grep -c 'accepted connection' /out/daemon.log)\"
du -sh /nix/store | cut -f1",
            prelude()
        ))
        .await?;
    print_out("store box after", &roots);
    let ic = sh("sqlite3", &[store.join("var/nix/db/db.sqlite").to_str().unwrap(), "PRAGMA integrity_check;"])?;
    println!("--- host sqlite integrity_check ---\n{ic}");

    for n in [SB_A, SB_B, SB_D] {
        rm(n).await;
    }
    Ok(())
}
