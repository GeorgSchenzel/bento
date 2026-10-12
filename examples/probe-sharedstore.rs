//! Experiment 3b/3c: can several sandboxes write one shared /nix?
//!
//! Each scenario starts from an APFS clone (`cp -c`) of a pristine seeded
//! store, then two boxes concurrently substitute the same package set and
//! `nix-store --add` many small paths. A fresh verifier box then checks the
//! store, and the host runs sqlite's integrity_check on the db.
//!
//! - `naive-wal`:   both boxes mount the store rw at /nix (nix defaults)
//! - `naive-nowal`: same, with `use-sqlite-wal = false`
//! - `daemon`:      one store box owns /nix rw and runs nix-daemon, exposed
//!                  over TCP (socat) on a published port; client boxes mount
//!                  the store ro and talk to the daemon via
//!                  host.microsandbox.internal
//!
//! BENTO_PROBE_STORE=<case-sensitive dir> cargo run --example probe-sharedstore [scenario...]

use std::path::{Path, PathBuf};
use std::process::Command as Proc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use microsandbox::{ExecOutput, NetworkPolicy, NetworkProfile, Sandbox};

const IMAGE: &str = "mirror.gcr.io/nixos/nix:latest";
const ADDS: u32 = 150;
const DAEMON_PORT: u16 = 17777;

// nixos-unstable, aarch64-linux; substituted from cache.nixos.org
const PKGS: &str = "/nix/store/0xy6jlccm8kfpwmhkxabz3638lchyi74-hello-2.12.3 \
/nix/store/pz70apnaynyfxih80lbsgpi24akh9s1j-figlet-2.2.5 \
/nix/store/knhpzwcavw3d68lcq14f71d4ag8ykgz1-ripgrep-15.2.0 \
/nix/store/kr5py0dcqc9f3l9148qd1axh0z77lld3-jq-1.8.2-bin";
const SOCAT: &str = "/nix/store/a64164x5yrkgmm42vccw708ly9awyjnb-socat-1.8.1.3";

const PRELUDE: &str = r##"
set -u
export PATH=/root/.nix-profile/bin:/nix/var/nix/profiles/default/bin:/usr/bin:/bin
export NIX_CONFIG="$(printf 'sandbox = false\nbuild-users-group =\nexperimental-features = nix-command\n__EXTRA__')"
"##;

// Runs in each worker box: substitute PKGS in the background while adding
// ADDS unique paths, then exercise the result.
const WORKER: &str = r##"
while [ ! -e /out/go ]; do sleep 0.05; done
T0=$(date +%s)
( nix-store -r __PKGS__ >/out/$BOX.realise.out 2>/out/$BOX.realise.err; echo "realise_rc=$?" >/out/$BOX.realise.rc ) &
RP=$!
FAIL=0
for i in $(seq __ADDS__); do
  echo "$BOX-$i-$$-$RANDOM" > /tmp/f
  P=$(nix-store --add /tmp/f 2>>/out/$BOX.add.err) && echo "$P" >>/out/$BOX.paths || FAIL=$((FAIL+1))
done
wait $RP
echo "MARK_${BOX}_ADD_FAILS=$FAIL"
cat /out/$BOX.realise.rc
tail -3 /out/$BOX.realise.err
echo "elapsed=$(( $(date +%s) - T0 ))s"
for p in __PKGS__; do
  ls "$p/bin" >/dev/null 2>&1 || echo "MARK_${BOX}_MISSING_AFTER_REALISE $p"
done
/nix/store/*-hello-2.12.3/bin/hello >/dev/null 2>&1 && echo "MARK_${BOX}_HELLO_RUNS" || echo "MARK_${BOX}_HELLO_FAILS"
sort -u /out/$BOX.add.err 2>/dev/null | head -5
"##;

const VERIFY: &str = r##"
echo "--- verify (fresh box, exclusive) ---"
nix-store --verify --check-contents >/tmp/v.out 2>&1; echo "verify_rc=$?"
grep -v '^checking\|^reading' /tmp/v.out | sort | uniq -c | sort -rn | head -8
for b in A B; do
  n=$(wc -l < /out/$b.paths 2>/dev/null || echo 0)
  bad=$(nix-store --check-validity $(cat /out/$b.paths) 2>&1 | wc -l)
  echo "MARK_${b}_ADDED=$n INVALID_ERRS=$bad"
done
for p in __PKGS__; do
  nix-store --check-validity "$p" 2>/dev/null || echo "MARK_PKG_NOT_VALID $p"
done
echo "valid paths: $(nix path-info --all 2>/dev/null | wc -l)"
"##;

fn store_root() -> Result<PathBuf> {
    let root = std::env::var_os("BENTO_PROBE_STORE")
        .map(PathBuf::from)
        .context("BENTO_PROBE_STORE must point at a case-sensitive volume")?;
    std::fs::create_dir_all(&root)?;
    Ok(std::fs::canonicalize(root)?)
}

fn sh(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Proc::new(cmd).args(args).output().with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        bail!("{cmd} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn print_out(tag: &str, out: &ExecOutput) {
    println!("--- {tag} ---\n{}", out.stdout().unwrap_or_default());
    let err = out.stderr().unwrap_or_default();
    if !err.trim().is_empty() {
        println!("--- {tag} stderr (tail) ---");
        for l in err.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev() {
            println!("{l}");
        }
    }
}

async fn rm(name: &str) {
    if let Ok(h) = Sandbox::get(name).await {
        let _ = h.stop().await;
        let _ = h.remove().await;
    }
}

struct Box_ {
    name: &'static str,
    store: PathBuf,
    store_ro: bool,
    out: PathBuf,
    port: Option<u16>,
    host_access: bool,
}

async fn create(b: Box_) -> Result<Sandbox> {
    rm(b.name).await;
    let mut builder = Sandbox::builder(b.name)
        .image(IMAGE)
        .user("0:0")
        .cpus(2)
        .memory(2048)
        .replace()
        .volume("/nix", |m| {
            let m = m.bind(&b.store);
            if b.store_ro { m.readonly() } else { m }
        })
        .volume("/out", |m| m.bind(&b.out));
    if let Some(p) = b.port {
        builder = builder.port(p, p);
    }
    if b.host_access {
        builder = builder.network(|n| {
            n.policy(NetworkPolicy::from_profiles([NetworkProfile::Public, NetworkProfile::Host]))
        });
    }
    builder.create_detached().await.with_context(|| format!("creating {}", b.name))
}

async fn seed(root: &Path) -> Result<PathBuf> {
    let pristine = root.join("pristine");
    if pristine.join("store").exists() {
        return Ok(pristine);
    }
    std::fs::create_dir_all(&pristine)?;
    println!("[store] seeding pristine store from {IMAGE} /nix ...");
    rm("bento-probe-seed").await;
    let sb = Sandbox::builder("bento-probe-seed")
        .image(IMAGE)
        .user("0:0")
        .cpus(2)
        .memory(2048)
        .replace()
        .volume("/shared", |m| m.bind(&pristine))
        .create_detached()
        .await?;
    let out = sb.shell("set -e; cp -a /nix/. /shared/; echo MARK_SEEDED").await?;
    print_out("seed", &out);
    rm("bento-probe-seed").await;
    if !out.status().success {
        bail!("seed failed");
    }
    Ok(pristine)
}

fn fresh(root: &Path, pristine: &Path, scenario: &str) -> Result<(PathBuf, PathBuf)> {
    let store = root.join(format!("run-{scenario}"));
    let out = root.join(format!("out-{scenario}"));
    for d in [&store, &out] {
        if d.exists() {
            std::fs::remove_dir_all(d)?;
        }
    }
    // APFS clonefile: instant, no extra space
    sh("/bin/cp", &["-c", "-R", pristine.to_str().unwrap(), store.to_str().unwrap()])?;
    std::fs::create_dir_all(&out)?;
    if scenario.contains("nowal") {
        // the seeded db is persistently in WAL mode; nix with
        // use-sqlite-wal = false then can't open it at all
        let db = store.join("var/nix/db/db.sqlite");
        println!("[store] journal_mode -> {}", sh("sqlite3", &[db.to_str().unwrap(), "PRAGMA journal_mode=DELETE;"])?);
    }
    Ok((store, out))
}

fn worker_script(box_: &str, extra_conf: &str, pre: &str) -> String {
    format!(
        "{}export BOX={box_}\n{pre}\n{}",
        PRELUDE.replace("__EXTRA__", extra_conf),
        WORKER.replace("__PKGS__", PKGS).replace("__ADDS__", &ADDS.to_string())
    )
}

async fn run_workers(a: &Sandbox, b: &Sandbox, out: &Path, sa: String, sb_: String) -> Result<()> {
    let t = Instant::now();
    let go = async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        std::fs::write(out.join("go"), "").ok();
    };
    let (ra, rb, _) = tokio::join!(a.shell(sa), b.shell(sb_), go);
    print_out("box A", &ra.context("box A")?);
    print_out("box B", &rb.context("box B")?);
    println!("[workers] wall {:.1}s", t.elapsed().as_secs_f32());
    Ok(())
}

async fn verify(store: &Path, out: &Path, extra_conf: &str) -> Result<()> {
    let v = create(Box_ {
        name: "bento-probe-verify",
        store: store.into(),
        store_ro: false,
        out: out.into(),
        port: None,
        host_access: false,
    })
    .await?;
    let script = format!("{}{}", PRELUDE.replace("__EXTRA__", extra_conf), VERIFY.replace("__PKGS__", PKGS));
    print_out("verifier", &v.shell(script).await?);
    rm("bento-probe-verify").await;
    let db = store.join("var/nix/db/db.sqlite");
    let ic = Proc::new("sqlite3").arg(&db).arg("PRAGMA integrity_check;").output()?;
    println!(
        "--- host sqlite integrity_check ---\n{}{}",
        String::from_utf8_lossy(&ic.stdout),
        String::from_utf8_lossy(&ic.stderr)
    );
    Ok(())
}

async fn naive(root: &Path, pristine: &Path, scenario: &str, extra_conf: &str) -> Result<()> {
    println!("\n===== scenario {scenario} =====");
    let (store, out) = fresh(root, pristine, scenario)?;
    let mk = |name| Box_ {
        name,
        store: store.clone(),
        store_ro: false,
        out: out.clone(),
        port: None,
        host_access: false,
    };
    let a = create(mk("bento-probe-store-a")).await?;
    let b = create(mk("bento-probe-store-b")).await?;
    run_workers(&a, &b, &out, worker_script("A", extra_conf, ""), worker_script("B", extra_conf, "")).await?;
    rm("bento-probe-store-a").await;
    rm("bento-probe-store-b").await;
    verify(&store, &out, extra_conf).await
}

async fn daemon(root: &Path, pristine: &Path) -> Result<()> {
    println!("\n===== scenario daemon =====");
    let (store, out) = fresh(root, pristine, "daemon")?;
    let d = create(Box_ {
        name: "bento-probe-store-d",
        store: store.clone(),
        store_ro: false,
        out: out.clone(),
        port: Some(DAEMON_PORT),
        host_access: false,
    })
    .await?;
    let start = format!(
        "{}nix-store -r {SOCAT} >/dev/null 2>/out/d.socat.err || {{ echo MARK_SOCAT_FAIL; tail -3 /out/d.socat.err; exit 1; }}
nohup nix-daemon >/out/daemon.log 2>&1 </dev/null &
for i in $(seq 100); do [ -S /nix/var/nix/daemon-socket/socket ] && break; sleep 0.1; done
nohup {SOCAT}/bin/socat TCP-LISTEN:{DAEMON_PORT},reuseaddr,fork UNIX-CONNECT:/nix/var/nix/daemon-socket/socket >/out/socat-d.log 2>&1 </dev/null &
sleep 0.5; echo MARK_DAEMON_UP",
        PRELUDE.replace("__EXTRA__", "")
    );
    print_out("store box", &d.shell(start).await?);

    let mk = |name| Box_ {
        name,
        store: store.clone(),
        store_ro: true,
        out: out.clone(),
        port: None,
        host_access: true,
    };
    let a = create(mk("bento-probe-store-a")).await?;
    let b = create(mk("bento-probe-store-b")).await?;
    let pre = format!(
        "nohup {SOCAT}/bin/socat UNIX-LISTEN:/tmp/nix.sock,fork TCP:host.microsandbox.internal:{DAEMON_PORT} >/out/socat-$BOX.log 2>&1 </dev/null &
for i in $(seq 50); do [ -S /tmp/nix.sock ] && break; sleep 0.1; done
export NIX_REMOTE=unix:///tmp/nix.sock
nix-store -q --hash {SOCAT} >/dev/null && echo MARK_${{BOX}}_DAEMON_REACHABLE || echo MARK_${{BOX}}_DAEMON_UNREACHABLE
touch /nix/probe-write 2>/dev/null && echo MARK_${{BOX}}_STORE_WRITABLE_BAD || echo MARK_${{BOX}}_STORE_RO_OK"
    );
    run_workers(&a, &b, &out, worker_script("A", "", &pre), worker_script("B", "", &pre)).await?;
    rm("bento-probe-store-a").await;
    rm("bento-probe-store-b").await;
    rm("bento-probe-store-d").await;
    verify(&store, &out, "").await
}

#[tokio::main]
async fn main() -> Result<()> {
    let root = store_root()?;
    let pristine = seed(&root).await?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let want = |s: &str| args.is_empty() || args.iter().any(|a| a == s);
    if want("naive-wal") {
        naive(&root, &pristine, "naive-wal", "").await?;
    }
    if want("naive-nowal") {
        naive(&root, &pristine, "naive-nowal", "use-sqlite-wal = false\n").await?;
    }
    if want("daemon") {
        daemon(&root, &pristine).await?;
    }
    Ok(())
}
