//! Experiment 2c: `.port_bind(ip, port, port)` — same host port on two
//! different loopback IPs, one IP per box (e.g. 127.77.0.5 and 127.77.0.6,
//! created with `sudo ifconfig lo0 alias <ip> up` — the flow `bento setup`
//! will automate). Fails loudly when an alias is missing, the way bento's
//! pre-flight will.

use std::net::{IpAddr, TcpListener};
use std::process::Command as Proc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use microsandbox::Sandbox;

const IMAGE: &str = "mirror.gcr.io/library/node:alpine";
const SBA: &str = "bento-probe-ip-a";
const SBB: &str = "bento-probe-ip-b";

const SERVER_JS: &str = r#"
const tag = process.env.TAG;
require('http').createServer((q,s)=>{s.end(tag)}).listen(8080);
setInterval(()=>{},1<<30);
"#;

fn curl(url: &str) -> Option<String> {
    let out = Proc::new("curl")
        .args(["-m", "5", "-s", "-H", "Connection: close", url])
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

async fn rm(name: &str) {
    if let Ok(h) = Sandbox::get(name).await {
        let _ = h.stop().await;
        let _ = h.remove().await;
    }
}

fn host_bind(ip: IpAddr, port: u16) -> bool {
    TcpListener::bind((ip, port)).is_ok()
}

fn env_ip(key: &str, default: &str) -> Result<IpAddr> {
    std::env::var(key)
        .ok()
        .unwrap_or_else(|| default.to_string())
        .parse()
        .with_context(|| format!("parsing {key}"))
}

async fn make_box(name: &str, tag: &str, ip: IpAddr, port: u16) -> Result<Sandbox> {
    let sb = Sandbox::builder(name)
        .image(IMAGE)
        .user("0:0")
        .cpus(1)
        .memory(512)
        .replace()
        .port_bind(ip, port, 8080)
        .create_detached()
        .await
        .with_context(|| format!("creating {name} on {ip}:{port}"))?;
    let setup = format!(
        "cat > /srv.js <<'EOF'\n{SERVER_JS}\nEOF\nTAG={tag} nohup node /srv.js >/tmp/srv.log 2>&1 &\necho started"
    );
    sb.shell(setup).await?;
    Ok(sb)
}

#[tokio::main]
async fn main() -> Result<()> {
    rm(SBA).await;
    rm(SBB).await;

    let ip_a = env_ip("BENTO_PROBE_IP_A", "127.77.0.5")?;
    let ip_b = env_ip("BENTO_PROBE_IP_B", "127.77.0.6")?;
    println!("[ipbind] ip A = {ip_a}, ip B = {ip_b}");

    for &ip in &[ip_a, ip_b] {
        if !host_bind(ip, 0) {
            bail!(
                "cannot bind {ip}: lo0 alias missing — create it with:\n  sudo ifconfig lo0 alias {ip} up"
            );
        }
    }
    println!("[ipbind] both IPs bindable host-side");

    let port = [8080u16, 18080, 28080]
        .into_iter()
        .find(|&p| host_bind(ip_a, p) && host_bind(ip_b, p))
        .context("no free common port on both IPs")?;
    println!("[ipbind] SAME host port {port} on both IPs, guest 8080 in both boxes");

    make_box(SBA, "TAG-A", ip_a, port).await?;
    make_box(SBB, "TAG-B", ip_b, port).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;

    let a = curl(&format!("http://{ip_a}:{port}/"));
    let b = curl(&format!("http://{ip_b}:{port}/"));
    println!("[ipbind] {ip_a}:{port} -> {a:?}");
    println!("[ipbind] {ip_b}:{port} -> {b:?}");
    println!(
        "[ipbind] VERDICT: two-boxes-same-port-8080={}",
        a.as_deref() == Some("TAG-A") && b.as_deref() == Some("TAG-B")
    );

    rm(SBA).await;
    rm(SBB).await;
    println!("[ipbind] cleaned up");
    Ok(())
}
