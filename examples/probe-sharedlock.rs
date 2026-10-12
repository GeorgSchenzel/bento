//! Experiment 3a: do POSIX (fcntl) and flock locks on a shared writable dir
//! volume exclude across sandboxes, and against the host?
//!
//! Box A holds an exclusive lock on a file in the shared dir; box B (and the
//! host) then try to take the same lock non-blocking. Control: a second
//! process inside box A tries the same, which must be refused. Also measures
//! how long a file created by A takes to become visible in B.

use std::process::{Command as Proc, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use microsandbox::Sandbox;

const IMAGE: &str = "mirror.gcr.io/library/python:3-alpine";
const SB_A: &str = "bento-probe-lock-a";
const SB_B: &str = "bento-probe-lock-b";

// Holds fcntl + flock locks on two files for HOLD seconds; meanwhile a forked
// child (same kernel) tries to take them — the in-VM control.
const HOLDER: &str = r##"
cat > /tmp/hold.py <<'EOF'
import fcntl, os, sys, time
a = open("/shared/posix.lock", "w"); fcntl.lockf(a, fcntl.LOCK_EX)
b = open("/shared/flock.lock", "w"); fcntl.flock(b, fcntl.LOCK_EX)
open("/shared/held", "w").write(str(time.time()))
print("MARK_A_HELD", flush=True)
if os.fork() == 0:
    for name, fn in (("posix", fcntl.lockf), ("flock", fcntl.flock)):
        f = open(f"/shared/{name}.lock", "w")
        try:
            fn(f, fcntl.LOCK_EX | fcntl.LOCK_NB); print(f"MARK_CONTROL_{name}_ACQUIRED (BAD)", flush=True)
        except OSError as e:
            print(f"MARK_CONTROL_{name}_REFUSED errno={e.errno}", flush=True)
    os._exit(0)
os.wait()
time.sleep(int(sys.argv[1]))
print("MARK_A_RELEASED", flush=True)
EOF
python3 /tmp/hold.py 25
"##;

const CONTENDER: &str = r##"
cat > /tmp/try.py <<'EOF'
import fcntl, os, time
t0 = time.time()
while not os.path.exists("/shared/held"):
    if time.time() - t0 > 30: print("MARK_B_NEVER_SAW_HELD"); raise SystemExit
    time.sleep(0.05)
print(f"MARK_B_SAW_HELD after {time.time()-t0:.2f}s", flush=True)
for name, fn in (("posix", fcntl.lockf), ("flock", fcntl.flock)):
    f = open(f"/shared/{name}.lock", "w")
    try:
        fn(f, fcntl.LOCK_EX | fcntl.LOCK_NB); print(f"MARK_B_{name}_ACQUIRED", flush=True)
    except OSError as e:
        print(f"MARK_B_{name}_REFUSED errno={e.errno}", flush=True)
EOF
python3 /tmp/try.py
"##;

const HOST_TRY: &str = r##"
import fcntl, sys
for name, fn in (("posix", fcntl.lockf), ("flock", fcntl.flock)):
    f = open(f"{sys.argv[1]}/{name}.lock", "w")
    try:
        fn(f, fcntl.LOCK_EX | fcntl.LOCK_NB); print(f"MARK_HOST_{name}_ACQUIRED")
    except OSError as e:
        print(f"MARK_HOST_{name}_REFUSED errno={e.errno}")
"##;

async fn rm(name: &str) {
    if let Ok(h) = Sandbox::get(name).await {
        let _ = h.stop().await;
        let _ = h.remove().await;
    }
}

async fn mk(name: &str, dir: &std::path::Path) -> Result<Sandbox> {
    Sandbox::builder(name)
        .image(IMAGE)
        .user("0:0")
        .replace()
        .volume("/shared", |m| m.bind(dir))
        .create_detached()
        .await
        .with_context(|| format!("creating {name}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dir = std::fs::canonicalize(dir.path())?;
    rm(SB_A).await;
    rm(SB_B).await;
    let a = mk(SB_A, &dir).await?;
    let b = mk(SB_B, &dir).await?;

    let host = async {
        // probe from the host once A reports holding the locks
        for _ in 0..300 {
            if dir.join("held").exists() {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let out = Proc::new("python3")
                    .args(["-c", HOST_TRY])
                    .arg(&dir)
                    .stderr(Stdio::inherit())
                    .output()
                    .expect("host python3");
                return String::from_utf8_lossy(&out.stdout).to_string();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        "MARK_HOST_NEVER_SAW_HELD".to_string()
    };
    let (oa, ob, oh) = tokio::join!(a.shell(HOLDER), b.shell(CONTENDER), host);
    let (oa, ob) = (oa.context("box A")?, ob.context("box B")?);
    println!("--- box A ---\n{}{}", oa.stdout().unwrap_or_default(), oa.stderr().unwrap_or_default());
    println!("--- box B ---\n{}{}", ob.stdout().unwrap_or_default(), ob.stderr().unwrap_or_default());
    println!("--- host ---\n{oh}");

    rm(SB_A).await;
    rm(SB_B).await;
    Ok(())
}
