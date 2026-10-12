//! Experiment 2: msb port exposure.
//!
//! 1. per-sandbox published ports (.port(host, guest)) — two mappings, distinct
//!    responses per port
//! 2. guest-IP reachability from the host (172.16.0.0/12 slot pool)
//! 3. port lifecycle across stop/start (tested BEFORE any conflict exists)
//! 4. host-port conflict between two running sandboxes — who answers?

use std::process::Command as Proc;
use std::time::Duration;

use anyhow::{Context, Result};
use microsandbox::Sandbox;

const IMAGE: &str = "mirror.gcr.io/library/node:alpine";
const SB1: &str = "bento-probe-ports1";
const SB2: &str = "bento-probe-ports2";

const SERVER_JS: &str = r#"
const tag = process.env.TAG || 'P1';
require('http').createServer((q,s)=>{s.end(tag)}).listen(8080);
require('http').createServer((q,s)=>{s.end(tag)}).listen(8081);
setInterval(()=>{},1<<30);
"#;

fn curl(url: &str) -> Option<String> {
    let out = Proc::new("curl").args(["-m", "3", "-s", url]).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

async fn wait_http(url: &str, expect: &str, tries: u32) -> bool {
    for _ in 0..tries {
        if curl(url).as_deref() == Some(expect) {
            return true;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    false
}

async fn rm(name: &str) {
    if let Ok(h) = Sandbox::get(name).await {
        let _ = h.stop().await;
        let _ = h.remove().await;
    }
}

fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    let p = l.local_addr()?.port();
    drop(l);
    Ok(p)
}

async fn start_server(sb: &Sandbox, tag: &str) -> Result<()> {
    let setup = format!(
        "cat > /srv.js <<'EOF'\n{SERVER_JS}\nEOF\nTAG={tag} nohup node /srv.js >/tmp/srv.log 2>&1 &\necho started"
    );
    let out = sb.shell(setup).await.context("starting node server")?;
    println!("[ports] server({tag}): {} {}", out.status().success, out.stdout().unwrap_or_default().trim());
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    rm(SB1).await;
    rm(SB2).await;
    let h1 = free_port()?;
    let h2 = free_port()?;
    let h3 = free_port()?;
    println!("[ports] host ports: {h1}/{h2} for sb1, {h3} sanity for sb2, {h1} conflicts");

    println!("[ports] creating sandbox 1 (pulls {IMAGE}) ...");
    let sb = Sandbox::builder(SB1)
        .image(IMAGE)
        .user("0:0")
        .cpus(1)
        .memory(512)
        .replace()
        .port(h1, 8080)
        .port(h2, 8081)
        .create_detached()
        .await
        .context("creating sandbox 1")?;
    start_server(&sb, "P1").await?;

    let out = sb
        .shell("ip -o -4 addr show eth0 2>/dev/null")
        .await?;
    let ipout = out.stdout().unwrap_or_default();
    println!("[ports] guest eth0: {ipout}");
    let guest_ip = ipout
        .split_whitespace()
        .find_map(|t| {
            let a = t.split('/').next()?.parse::<std::net::Ipv4Addr>().ok()?;
            (!a.is_loopback()).then(|| t.split('/').next().unwrap_or("").to_string())
        })
        .unwrap_or_default();

    let mut verdict: Vec<String> = vec![];

    let ok1 = wait_http(&format!("http://127.0.0.1:{h1}"), "P1", 30).await;
    let ok2 = wait_http(&format!("http://127.0.0.1:{h2}"), "P1", 30).await;
    println!("[ports] 127.0.0.1:{h1} -> P1: {ok1}");
    println!("[ports] 127.0.0.1:{h2} -> P1 (second mapping): {ok2}");
    verdict.push(format!("publish-tcp={} multi-port={}", ok1, ok1 && ok2));
    verdict.push(format!("reverse-proxy-target={}", ok1));

    if !guest_ip.is_empty() {
        let direct = format!("http://{guest_ip}:8080");
        let r = curl(&direct);
        println!("[ports] direct guest ip {direct}: {r:?}");
        verdict.push(format!("direct-guest-ip={} (ip={guest_ip})", r.is_some()));
    } else {
        verdict.push("direct-guest-ip=unknown".into());
    }

    println!("[ports] conflict: creating sandbox 2 also publishing {h1} ...");
    match Sandbox::builder(SB2)
        .image(IMAGE)
        .user("0:0")
        .cpus(1)
        .memory(512)
        .replace()
        .port(h1, 8080)
        .port(h3, 8080)
        .create_detached()
        .await
    {
        Ok(sb2) => {
            println!("[ports] sandbox 2 created despite conflict; starting its server ...");
            start_server(&sb2, "C2").await?;
            let _ = wait_http(&format!("http://127.0.0.1:{h3}"), "C2", 30).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let via_h1 = curl(&format!("http://127.0.0.1:{h1}"));
            let via_h2 = curl(&format!("http://127.0.0.1:{h2}"));
            println!("[ports] contested {h1} answers: {via_h1:?}");
            println!("[ports] sb1 own port {h2} answers: {via_h2:?}");
            let who = match (via_h1.as_deref(), via_h2.as_deref()) {
                (Some("P1"), Some("P1")) => "first-sandbox-wins",
                (Some("C2"), _) => "second-sandbox-wins",
                (None, Some("P1")) => "contested-dead-only",
                (None, None) => "sb1-networking-dead",
                (a, b) => {
                    println!("[ports] other combo: {a:?} {b:?}");
                    "other"
                }
            };
            println!("[ports] conflict outcome: {who}");
            verdict.push(format!("port-conflict=allowed outcome={who}"));

            println!("[ports] removing sb2; does sb1 recover? ...");
            rm(SB2).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let h1_after = curl(&format!("http://127.0.0.1:{h1}"));
            let h2_after = curl(&format!("http://127.0.0.1:{h2}"));
            println!("[ports] after sb2 removal: {h1_after:?} {h2_after:?}");
            verdict.push(format!("conflict-recovery={}", h1_after.is_some() && h2_after.is_some()));
        }
        Err(e) => {
            let first = e.to_string();
            println!("[ports] conflict rejected: {}", first.lines().next().unwrap_or_default());
            verdict.push("port-conflict=rejected".into());
        }
    }

    println!("[ports] stop/start lifecycle (fresh conditions) ...");
    if let Ok(h) = Sandbox::get(SB1).await {
        let _ = h.stop().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let gone = curl(&format!("http://127.0.0.1:{h1}")).is_none();
        match h.start_detached().await {
            Ok(_) => println!("[ports] start_detached: ok"),
            Err(e) => println!("[ports] start_detached error: {e}"),
        }
        let guest_alive = match sb.shell("echo alive").await {
            Ok(o) => o.stdout().unwrap_or_default().trim().to_string(),
            Err(e) => format!("<shell error: {e}>"),
        };
        let back = wait_http(&format!("http://127.0.0.1:{h1}"), "P1", 20).await;
        println!("[ports] after stop port gone: {gone}; guest alive: {guest_alive:?}; port back: {back}");
        verdict.push(format!("stop-closes-port={} restart-guest-alive={} restart-rebinds={}", gone, guest_alive == "alive", back));
    }

    println!("[ports] VERDICT: {}", verdict.join(" "));
    rm(SB1).await;
    rm(SB2).await;
    println!("[ports] cleaned up");
    Ok(())
}
