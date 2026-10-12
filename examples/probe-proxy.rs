//! Experiment 2b: the actual use case — two sandboxes both exposing the SAME
//! guest port (8080, e.g. two worktree boxes running the same app), reached
//! through a host reverse proxy that routes by Host header.
//!
//! Model: bento allocates a distinct host port per sandbox for guest 8080;
//! a host proxy maps <name>.bento.test -> 127.0.0.1:<host port>.
//! Also probes whether unprivileged bind of 127.0.0.1:80 works (macOS).

use std::collections::HashMap;
use std::process::Command as Proc;
use std::time::Duration;

use anyhow::{Context, Result};
use microsandbox::Sandbox;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const IMAGE: &str = "mirror.gcr.io/library/node:alpine";
const SBA: &str = "bento-probe-px-a";
const SBB: &str = "bento-probe-px-b";

const SERVER_JS: &str = r#"
const tag = process.env.TAG;
require('http').createServer((q,s)=>{s.end(tag)}).listen(8080);
setInterval(()=>{},1<<30);
"#;

fn curl_host(proxy_port: u16, host_header: &str) -> Option<String> {
    let out = Proc::new("curl")
        .args(["-m", "5", "-s", "-H", &format!("Host: {host_header}"), "-H", "Connection: close", &format!("http://127.0.0.1:{proxy_port}/")])
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn curl_plain(url: &str) -> Option<String> {
    let out = Proc::new("curl").args(["-m", "5", "-s", "-H", "Connection: close", url]).output().ok()?;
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

fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    let p = l.local_addr()?.port();
    drop(l);
    Ok(p)
}

async fn make_box(name: &str, tag: &str, host_port: u16) -> Result<Sandbox> {
    let sb = Sandbox::builder(name)
        .image(IMAGE)
        .user("0:0")
        .cpus(1)
        .memory(512)
        .replace()
        .port(host_port, 8080)
        .create_detached()
        .await
        .with_context(|| format!("creating {name}"))?;
    let setup = format!(
        "cat > /srv.js <<'EOF'\n{SERVER_JS}\nEOF\nTAG={tag} nohup node /srv.js >/tmp/srv.log 2>&1 &\necho started"
    );
    sb.shell(setup).await?;
    Ok(sb)
}

/// Naive Host-header routing proxy: read request head, pick upstream by Host,
/// forward. Sufficient for GET probes; not a general proxy.
async fn run_proxy(listener: TcpListener, routes: HashMap<String, String>) -> Result<()> {
    loop {
        let (mut client, _) = listener.accept().await?;
        let routes = routes.clone();
        tokio::spawn(async move {
            let mut head = Vec::with_capacity(8192);
            let mut buf = [0u8; 4096];
            let host = loop {
                let n = match client.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                head.extend_from_slice(&buf[..n]);
                if let Ok(s) = std::str::from_utf8(&head) {
                    if let Some(line) = s
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("host:"))
                    {
                        break line[5..].trim().to_ascii_lowercase();
                    }
                    if s.contains("\r\n\r\n") {
                        return;
                    }
                }
                if head.len() > 8192 {
                    return;
                }
            };
            let host_base = host.split(':').next().unwrap_or_default().to_string();
            let Some(upstream) = routes.get(&host_base) else {
                let _ = client.write_all(b"HTTP/1.1 404 no route\r\ncontent-length: 0\r\n\r\n").await;
                return;
            };
            let Ok(mut up) = TcpStream::connect(upstream).await else {
                let _ = client.write_all(b"HTTP/1.1 502 upstream down\r\ncontent-length: 0\r\n\r\n").await;
                return;
            };
            if up.write_all(&head).await.is_err() {
                return;
            }
            let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
        });
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    rm(SBA).await;
    rm(SBB).await;

    let h_a = free_port()?;
    let h_b = free_port()?;
    println!("[proxy] allocated host ports: {SBA} -> {h_a}, {SBB} -> {h_b} (both guest 8080)");

    make_box(SBA, "TAG-A", h_a).await?;
    make_box(SBB, "TAG-B", h_b).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;

    let direct_a = curl_plain(&format!("http://127.0.0.1:{h_a}"));
    let direct_b = curl_plain(&format!("http://127.0.0.1:{h_b}"));
    println!("[proxy] direct: {SBA}:8080 -> {direct_a:?}, {SBB}:8080 -> {direct_b:?}");

    let mut routes = HashMap::new();
    routes.insert("a.bento.test".to_string(), format!("127.0.0.1:{h_a}"));
    routes.insert("b.bento.test".to_string(), format!("127.0.0.1:{h_b}"));

    let port80 = TcpListener::bind(("127.0.0.1", 80)).await.is_ok();
    let (proxy_port, listener) = if port80 {
        let l = TcpListener::bind(("127.0.0.1", 80)).await?;
        (80u16, l)
    } else {
        let p = free_port()?;
        let l = TcpListener::bind(("127.0.0.1", p)).await?;
        (p, l)
    };
    println!("[proxy] reverse proxy on 127.0.0.1:{proxy_port} (unprivileged port-80 bind: {port80})");
    tokio::spawn(run_proxy(listener, routes));

    let via_a = curl_host(proxy_port, "a.bento.test");
    let via_b = curl_host(proxy_port, "b.bento.test");
    let no_route = curl_host(proxy_port, "nope.bento.test");
    println!("[proxy] Host a.bento.test -> {via_a:?}");
    println!("[proxy] Host b.bento.test -> {via_b:?}");
    println!("[proxy] Host nope.bento.test -> {no_route:?}");

    println!(
        "[proxy] VERDICT: same-guest-port-both-boxes={} host-port-alloc={} proxy-routing={} unrouted-404={}",
        direct_a.as_deref() == Some("TAG-A") && direct_b.as_deref() == Some("TAG-B"),
        direct_a.is_some() && direct_b.is_some(),
        via_a.as_deref() == Some("TAG-A") && via_b.as_deref() == Some("TAG-B"),
        no_route.as_deref() == Some(""),
    );

    rm(SBA).await;
    rm(SBB).await;
    println!("[proxy] cleaned up");
    Ok(())
}
