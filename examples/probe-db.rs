//! Experiment 1 follow-up: the overlay mounts, but nix fails with
//! "file is not a database" on /nix/var/nix/db/db.sqlite. Compare the file
//! as seen by the host, the ro virtiofs mount, the overlaid /nix, and the
//! copy-up in the tmpfs upper to pinpoint where it breaks.

use anyhow::{Context, Result};
use std::process::Command as Proc;

use microsandbox::Sandbox;

const IMAGE: &str = "mirror.gcr.io/nixos/nix:latest";
const SB: &str = "bento-probe-db";

const SCRIPT: &str = r##"
set -u
export PATH=/root/.nix-profile/bin:/nix/var/nix/profiles/default/bin:$PATH
unset NIX_REMOTE
CH=/nix/var/nix/profiles/per-user/root/channels
[ -d "$CH/nixpkgs" ] && export NIX_PATH="nixpkgs=$CH/nixpkgs"

UP=$(nix-build '<nixpkgs>' -A util-linux --no-out-link 2>/nb.err) || { echo MARK_NIXBUILD_FAIL; tail -3 /nb.err; exit 0; }
MOUNT="$UP/bin/mount"
CK=$(ls -d /nix/store/*-coreutils-*/bin 2>/dev/null | head -1)
echo "CK=$CK"

mkdir -p /tmp/tm
$MOUNT -t tmpfs tmpfs /tmp/tm 2>/dev/null || true
mkdir -p /tmp/tm/u /tmp/tm/w
$MOUNT -t overlay ovl -o lowerdir=/nix-ro,upperdir=/tmp/tm/u,workdir=/tmp/tm/w,userxattr /nix \
  && echo MARK_OVERLAY_UP || { echo MARK_OVERLAY_FAIL; exit 0; }

DB=var/nix/db/db.sqlite
echo "--- sizes ---"
"$CK/ls" -la /nix-ro/$DB /nix/$DB 2>&1
echo "--- lower header ---"
"$CK/head" -c 16 /nix-ro/$DB | "$CK/od" -c | "$CK/head" -2
echo "--- overlay header ---"
"$CK/head" -c 16 /nix/$DB | "$CK/od" -c | "$CK/head" -2
echo "--- md5 lower vs overlay vs host ---"
"$CK/md5sum" /nix-ro/$DB /nix/$DB 2>&1
echo "HOST_MD5=__HOST_MD5__"

echo "--- trigger copy-up: nix-store --add ---"
echo x > /tmp/x
nix-store --add /tmp/x 2>&1 | "$CK/head" -5
echo "--- copy-up file in upper ---"
if [ -f /tmp/tm/u/$DB ]; then
  "$CK/ls" -la /tmp/tm/u/$DB
  "$CK/head" -c 16 /tmp/tm/u/$DB | "$CK/od" -c | "$CK/head" -2
  "$CK/md5sum" /tmp/tm/u/$DB
else
  echo MARK_NO_COPYUP_YET
fi

echo "--- wal sidecars ---"
"$CK/ls" -la /nix-ro/var/nix/db/ 2>&1 | "$CK/head" -10
"##;

#[tokio::main]
async fn main() -> Result<()> {
    let store = std::env::var("BENTO_PROBE_STORE").context("BENTO_PROBE_STORE not set")?;
    let store = std::fs::canonicalize(&store).context("canonicalizing store dir")?;
    let db = store.join("var/nix/db/db.sqlite");
    let host_md5 = Proc::new("md5")
        .arg("-q")
        .arg(&db)
        .output()
        .context("running md5 on host")?;
    let host_md5 = String::from_utf8_lossy(&host_md5.stdout).trim().to_string();
    println!("[db-probe] host db: {} md5={}", db.display(), host_md5);

    if let Ok(h) = Sandbox::get(SB).await {
        let _ = h.stop().await;
        let _ = h.remove().await;
    }
    let sb = Sandbox::builder(SB)
        .image(IMAGE)
        .user("0:0")
        .cpus(2)
        .memory(4096)
        .replace()
        .volume("/nix-ro", |m| m.bind(&store).readonly())
        .create_detached()
        .await
        .context("creating sandbox")?;
    let script = SCRIPT.replace("__HOST_MD5__", &host_md5);
    let out = sb.shell(script).await.context("diag script")?;
    println!("--- stdout ---\n{}", out.stdout().unwrap_or_default());
    println!("--- stderr ---\n{}", out.stderr().unwrap_or_default());

    if let Ok(h) = Sandbox::get(SB).await {
        let _ = h.stop().await;
        let _ = h.remove().await;
    }
    Ok(())
}
