//! Experiment 1: can a box overlay a writable layer on top of a shared,
//! read-only /nix store dir volume (in-guest overlayfs, lower = virtiofs)?
//!
//! Phase A seeds a host dir with the image's /nix (what the builder would do
//! once). Phase B mounts that dir read-only into a fresh box and tries the
//! overlay mount + nix writes + nix-shell. Markers in the output are grepped
//! for the verdict. Scratch data lands in the opencode temp dir.

use std::path::{Path, PathBuf};
use std::process::Command as Proc;

use anyhow::{bail, Context, Result};
use microsandbox::{ExecOutput, Sandbox};

const IMAGE: &str = "mirror.gcr.io/nixos/nix:latest";
const SEED_SB: &str = "bento-probe-seed";
const OVL_SB: &str = "bento-probe-ovl";
const MOUNT1_OK: &str = "MARK_MOUNT1_OK";
const MOUNT2_OK_USERXATTR: &str = "MARK_MOUNT2_OK_USERXATTR";
const MOUNT2_OK_PLAIN: &str = "MARK_MOUNT2_OK_PLAIN";
const MOUNT2_FAIL: &str = "MARK_MOUNT2_FAIL";
const STORE_ADD2_OK: &str = "MARK_STORE_ADD2_OK";
const NIXSHELL_OK: &str = "MARK_NIXSHELL_OK";

const SEED_SCRIPT: &str = "\
set -e
echo MARK_SEED_START
cp -a /nix/. /shared/
echo MARK_SEED_COPIED
find /shared -type f | wc -l
";

const PROBE_SCRIPT: &str = r##"
set -u
p() { echo; echo "===== $* ====="; }

p KERNEL
uname -a
grep -w overlay /proc/filesystems && echo MARK_OVERLAY_IN_PROCFS || echo MARK_OVERLAY_MISSING

p LOCATE_OR_BOOTSTRAP_MOUNT
echo "PATH=$PATH"
export PATH=/root/.nix-profile/bin:/nix/var/nix/profiles/default/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
unset NIX_REMOTE
MOUNT=""
for c in /bin/mount /usr/bin/mount /sbin/mount /usr/sbin/mount; do
  [ -x "$c" ] && MOUNT="$c" && break
done
UMOUNT="umount"
if [ -z "$MOUNT" ]; then
  CH=/nix/var/nix/profiles/per-user/root/channels
  [ -d "$CH/nixpkgs" ] && export NIX_PATH="nixpkgs=$CH/nixpkgs"
  if UP=$(nix-build '<nixpkgs>' -A util-linux --no-out-link 2>/nb.err); then
    echo MARK_NIXBUILD_OK
    MOUNT="$UP/bin/mount"
    UMOUNT="$UP/bin/umount"
  else
    echo MARK_NIXBUILD_FAIL
    tail -3 /nb.err
  fi
fi
echo "MOUNT=$MOUNT"

p FILESYSTEM_CENSUS
grep -E ' / |/nix-ro|/scratch-vol ' /proc/mounts

UPPER_BASE=""
UPPER_KIND=""
mkdir -p /tmp/tm
if [ -n "$MOUNT" ] && $MOUNT -t tmpfs tmpfs /tmp/tm 2>/tmp/tm.err; then
  UPPER_BASE=/tmp/tm
  UPPER_KIND=tmpfs
elif grep -q ' /scratch-vol ' /proc/mounts; then
  UPPER_BASE=/scratch-vol
  UPPER_KIND=named-volume-virtiofs
else
  echo MARK_NO_UPPER_FS
fi
echo "UPPER_BASE=$UPPER_BASE ($UPPER_KIND)"

p MOUNT1_OVERLAY_SMOKE_TEST
mkdir -p "$UPPER_BASE/smoke-u" "$UPPER_BASE/smoke-w" /lt /mt
echo lower-content > /lt/f
if [ -n "$MOUNT" ] && $MOUNT -t overlay ovl1 -o lowerdir=/lt,upperdir="$UPPER_BASE/smoke-u",workdir="$UPPER_BASE/smoke-w" /mt 2>/err1; then
  echo MARK_MOUNT1_OK
  cat /mt/f
  echo upper-content > /mt/g
  cat "$UPPER_BASE/smoke-u/g" >/dev/null 2>&1 && echo MARK_UPPER_WRITE_OK || echo MARK_UPPER_WRITE_FAIL
  $UMOUNT /mt 2>/dev/null || true
else
  echo MARK_MOUNT1_FAIL
  cat /err1
  dmesg 2>/dev/null | tail -5
fi

p MOUNT2_VIRTIOFS_LOWER
ls /nix-ro >/dev/null 2>&1 && echo MARK_VOLUME_VISIBLE || echo MARK_VOLUME_MISSING
mkdir -p "$UPPER_BASE/nix-u" "$UPPER_BASE/nix-w"
CK=$(ls -d /nix/store/*-coreutils-*/bin 2>/dev/null | head -1)
if [ -n "$CK" ] && [ "$UPPER_KIND" = tmpfs ]; then
  mkdir -p "$UPPER_BASE/nix-u/var/nix"
  "$CK/cp" -a /nix-ro/var/nix/db "$UPPER_BASE/nix-u/var/nix/" \
    && echo MARK_PRECOPY_OK || echo MARK_PRECOPY_FAIL
fi
if [ -n "$MOUNT" ] && $MOUNT -t overlay ovl2 -o lowerdir=/nix-ro,upperdir="$UPPER_BASE/nix-u",workdir="$UPPER_BASE/nix-w",userxattr /nix 2>/err2; then
  echo MARK_MOUNT2_OK_USERXATTR
elif [ -n "$MOUNT" ] && $MOUNT -t overlay ovl2 -o lowerdir=/nix-ro,upperdir="$UPPER_BASE/nix-u",workdir="$UPPER_BASE/nix-w" /nix 2>/err2b; then
  echo MARK_MOUNT2_OK_PLAIN
else
  echo MARK_MOUNT2_FAIL
  cat /err2 /err2b 2>/dev/null
  dmesg 2>/dev/null | tail -5
fi
grep ' /nix ' /proc/mounts || true

p NIX_WRITES_ON_OVERLAID_STORE
if grep -q ' /nix ' /proc/mounts; then
  nix-store --version && echo MARK_NIX_BINARY_RUNS || echo MARK_NIX_BINARY_MISSING
  echo probe-one > /tmp/p1
  nix-store --add /tmp/p1 >/dev/null && echo MARK_STORE_ADD1_OK || echo MARK_STORE_ADD1_FAIL
  echo probe-two > /tmp/p2
  nix-store --add /tmp/p2 >/dev/null && echo MARK_STORE_ADD2_OK || echo MARK_STORE_ADD2_FAIL
  echo "upper layer contents:"; ls "$UPPER_BASE/nix-u" 2>/dev/null
  echo "upper store paths:"; ls "$UPPER_BASE/nix-u/store" 2>/dev/null | wc -l
  echo "upper kbytes:"; du -sk "$UPPER_BASE/nix-u" 2>/dev/null | cut -f1
else
  echo MARK_SKIPPED_NO_OVERLAY
fi

p NIXSHELL_NETWORK_BEST_EFFORT
if grep -q ' /nix ' /proc/mounts; then
  CH=/nix/var/nix/profiles/per-user/root/channels
  [ -d "$CH/nixpkgs" ] && export NIX_PATH="nixpkgs=$CH/nixpkgs"
  TO=""
  command -v timeout >/dev/null 2>&1 && TO="timeout 240"
  $TO nix-shell -p hello --run 'hello' >/dev/null 2>/ns.err \
    && echo MARK_NIXSHELL_OK \
    || { echo MARK_NIXSHELL_FAIL; tail -3 /ns.err; }
  echo "upper store paths after nix-shell:"; ls "$UPPER_BASE/nix-u/store" 2>/dev/null | wc -l
else
  echo MARK_SKIPPED_NO_OVERLAY
fi
"##;

fn scratch_store() -> PathBuf {
    std::env::var_os("BENTO_PROBE_STORE")
        .map(PathBuf::from)
        .expect("BENTO_PROBE_STORE must point at a case-sensitive volume")
}

fn count_files(dir: &Path) -> usize {
    match Proc::new("find").arg(dir).arg("-type").arg("f").output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).lines().count(),
        _ => usize::MAX,
    }
}

fn print_out(out: &ExecOutput) {
    println!("--- stdout ---\n{}", out.stdout().unwrap_or_default());
    println!("--- stderr ---\n{}", out.stderr().unwrap_or_default());
}

async fn rm(name: &str) {
    if let Ok(h) = Sandbox::get(name).await {
        let _ = h.stop().await;
        let _ = h.remove().await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let store = scratch_store();
    std::fs::create_dir_all(&store).context("creating scratch store dir")?;
    // Resolve the macOS symlinked temp dir to the real path (as bento does).
    let store = std::fs::canonicalize(&store).context("canonicalizing scratch store dir")?;
    let seeded = count_files(&store) > 0;

    rm(SEED_SB).await;
    rm(OVL_SB).await;

    if !seeded {
        println!("[probe] phase A: seeding shared store from image /nix (this copies ~1 GB over virtiofs) ...");
        let sb = Sandbox::builder(SEED_SB)
            .image(IMAGE)
            .user("0:0")
            .cpus(2)
            .memory(4096)
            .replace()
            .volume("/shared", |m| m.bind(&store))
            .create_detached()
            .await
            .context("creating seed sandbox")?;
        let out = sb.shell(SEED_SCRIPT).await.context("seed copy")?;
        print_out(&out);
        if !out.status().success {
            bail!("seed copy failed");
        }
    } else {
        println!("[probe] phase A: scratch store already seeded, skipping");
    }

    let before = count_files(&store);
    println!("[probe] shared store files before probe: {before}");

    println!("[probe] phase B: creating overlay probe sandbox ...");
    let sb = Sandbox::builder(OVL_SB)
        .image(IMAGE)
        .user("0:0")
        .cpus(2)
        .memory(4096)
        .replace()
        .volume("/nix-ro", |m| m.bind(&store).readonly())
        .volume("/scratch-vol", |m| {
            m.named_with("bento-probe-upper", |v| v.ensure_exists())
        })
        .create_detached()
        .await
        .context("creating probe sandbox")?;
    let out = sb.shell(PROBE_SCRIPT).await.context("probe script")?;
    print_out(&out);

    let after = count_files(&store);
    println!("[probe] shared store files after probe: {after} (pristine: {})", after == before);

    let stdout = out.stdout().unwrap_or_default();
    let checks = [
        ("MARK_OVERLAY_IN_PROCFS", "kernel-overlay"),
        (MOUNT1_OK, "overlay-basic"),
        (MOUNT2_OK_USERXATTR, "overlay-virtiofs-userxattr"),
        (MOUNT2_OK_PLAIN, "overlay-virtiofs-plain"),
        (MOUNT2_FAIL, "overlay-virtiofs-FAILED"),
        (STORE_ADD2_OK, "nix-db-write"),
        (NIXSHELL_OK, "nix-shell-network"),
    ];
    let verdict: Vec<String> = checks
        .iter()
        .map(|(m, l)| format!("{l}={}", stdout.contains(m)))
        .collect();
    println!("[probe] VERDICT: {}", verdict.join(" "));

    rm(SEED_SB).await;
    rm(OVL_SB).await;
    let _ = microsandbox::Volume::remove("bento-probe-upper").await;
    println!("[probe] sandboxes removed; scratch store kept at {}", store.display());
    Ok(())
}
