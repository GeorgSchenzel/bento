//! tools/bento-proxy.py, run on the host with python3 (and pyyaml, from the
//! dev shell) against a fake box under a temp dir (BENTO_PROXY_ROOT: no
//! namespaces, every cell dials the host's 127.0.0.1): routing by name (cell
//! names whole), aliases read at request time, the 404/409/502 answers, bytes
//! both ways after an upgrade, and `ports` with its URLs. Skipped without python3 and yaml.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PROXY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tools/bento-proxy.py");

struct Kill(Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn have_python() -> bool {
    let ok = Command::new("python3")
        .args(["-c", "import yaml"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("no python3 with yaml: skipping bento-proxy tests");
    }
    ok
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A server on 127.0.0.1: answers `served-by-<tag>`; after a request with
/// `Upgrade`, a 101 and then an echo of everything.
fn backend(tag: &'static str) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { continue };
            std::thread::spawn(move || {
                let mut head = vec![];
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if c.read(&mut b).unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                if String::from_utf8_lossy(&head).contains("Upgrade") {
                    c.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                        .unwrap();
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = c.read(&mut buf) {
                        if n == 0 || c.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                } else {
                    let body = format!("served-by-{tag}");
                    let _ = write!(
                        c,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
        }
    });
    port
}

fn get(proxy: u16, host: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", proxy)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let code = out
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = out.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (code, body)
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn fake_box() -> PathBuf {
    let root = std::env::temp_dir().join(format!("bento-proxy-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (cell, i) in [
        ("one", 1),
        ("stews-in-one-sandbox-z4n4", 2),
        ("x-dup", 3),
        ("y-dup", 4),
    ] {
        write(
            &root,
            &format!("bento/data/cells/{cell}/index"),
            &format!("{i}\n"),
        );
        write(&root, &format!("var/run/netns/{cell}"), "");
        std::fs::create_dir_all(root.join(format!("workspace/{cell}"))).unwrap();
    }
    // a record without a namespace (not up) is no cell
    write(&root, "bento/data/cells/half/index", "5\n");
    root
}

#[test]
fn bento_proxy() {
    if !have_python() {
        return;
    }
    let root = fake_box();
    let (web, api, other) = (backend("web"), backend("api"), backend("other"));
    let ws = &root;
    write(
        ws,
        "workspace/one/bento.yaml",
        &format!("ports: {{site: {other}}}\n"),
    );
    write(ws, "workspace/one/app/.git/HEAD", "");
    write(
        ws,
        "workspace/one/app/bento.yaml",
        &format!("ports:\n  web: {web}\n  api: {api}\n"),
    );
    write(ws, "workspace/one/lib/.git/HEAD", "");
    write(
        ws,
        "workspace/one/lib/bento.yaml",
        &format!("ports: {{api: {other}}}\nextra: 1\n"),
    );
    // not a repo: its file doesn't count
    write(
        ws,
        "workspace/one/notes/bento.yaml",
        &format!("ports: {{notes: {web}}}\n"),
    );
    write(ws, "workspace/one/bad/.git/HEAD", "");
    write(ws, "workspace/one/bad/bento.yaml", "ports: {Bad_Name: 1}\n");

    let port = free_port();
    let _proxy = Kill(
        Command::new("python3")
            .args([PROXY, "serve", "--port", &port.to_string()])
            .env("BENTO_PROXY_ROOT", &root)
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let t0 = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "the proxy didn't start"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    assert_eq!(
        get(port, &format!("{web}.one.stew:{port}")),
        (200, "served-by-web".into())
    );
    assert_eq!(
        get(port, &format!("{web}.ONE.stew.")),
        (200, "served-by-web".into())
    );
    assert_eq!(
        get(port, &format!("web.one.stew:{port}")),
        (200, "served-by-web".into())
    );
    // cell names are used whole
    assert_eq!(
        get(port, &format!("{web}.stews-in-one-sandbox-z4n4.stew")),
        (200, "served-by-web".into())
    );
    assert_eq!(get(port, &format!("{web}.z4n4.stew")).0, 404);
    assert_eq!(get(port, &format!("{web}.dup.stew")).0, 404);
    // an alias in two repos: refused, naming both; `<alias>.<repo>` picks one
    let (code, body) = get(port, "api.one.stew");
    assert_eq!(code, 409);
    assert!(body.contains("app") && body.contains("lib"), "{body}");
    assert_eq!(get(port, "api.app.one.stew"), (200, "served-by-api".into()));
    assert_eq!(
        get(port, "api.lib.one.stew"),
        (200, "served-by-other".into())
    );
    // read at request time
    write(ws, "workspace/one/lib/bento.yaml", "ports: {}\n");
    assert_eq!(get(port, "api.one.stew"), (200, "served-by-api".into()));
    // 404s: unknown cell, bare stew, not .stew, a dir that isn't a repo, a cell not up
    for host in [
        "web.nope.stew",
        "one.stew",
        "example.org",
        "",
        "notes.one.stew",
        "1.half.stew",
        "a.b.c.one.stew",
    ] {
        assert_eq!(get(port, host).0, 404, "{host}");
    }
    // nothing listens: 502
    let dead = free_port();
    let (code, body) = get(port, &format!("{dead}.one.stew"));
    assert_eq!(code, 502, "{body}");

    // after an upgrade: bytes both ways, both directions closed cleanly
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(s, "GET /ws HTTP/1.1\r\nHost: {web}.one.stew\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").unwrap();
    let mut head = vec![];
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).unwrap();
        head.push(b[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 101"));
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let mut w = s.try_clone().unwrap();
    let d = data.clone();
    let writer = std::thread::spawn(move || {
        w.write_all(&d).unwrap();
        w.shutdown(std::net::Shutdown::Write).unwrap();
    });
    let mut got = vec![];
    s.read_to_end(&mut got).unwrap();
    writer.join().unwrap();
    assert_eq!(got, data);

    // the old list form of `ports:` is skipped with a warning
    write(
        ws,
        "workspace/one/bento.yaml",
        &format!("ports: [{other}]\n"),
    );
    assert_eq!(get(port, &format!("{other}.one.stew")).0, 200); // a port still routes
    let out = Command::new("python3")
        .args([PROXY, "ports", "one", "--port", "7080"])
        .env("BENTO_PROXY_ROOT", &root)
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&format!("{other}")));
    assert!(String::from_utf8_lossy(&out.stderr).contains("one/bento.yaml"));
    write(
        ws,
        "workspace/one/bento.yaml",
        &format!("ports: {{site: {other}}}\n"),
    );

    // `ports`: what `bento cell ports` lists, with the URLs the proxy routes
    write(
        ws,
        "workspace/one/lib/bento.yaml",
        &format!("ports: {{api: {other}}}\n"),
    );
    let out = Command::new("python3")
        .args([PROXY, "ports", "one", "--port", "7080"])
        .env("BENTO_PROXY_ROOT", &root)
        .output()
        .unwrap();
    let lines: Vec<serde_json::Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        lines,
        vec![
            serde_json::json!({"alias": "site", "port": other, "repo": "root", "url": "http://site.one.stew:7080/"}),
            serde_json::json!({"alias": "web", "port": web, "repo": "app", "url": "http://web.one.stew:7080/"}),
            serde_json::json!({"alias": "api", "port": api, "repo": "app", "url": "http://api.app.one.stew:7080/"}),
            serde_json::json!({"alias": "api", "port": other, "repo": "lib", "url": "http://api.lib.one.stew:7080/"}),
        ]
    );
    // each URL reaches its port
    for l in &lines {
        let host = l["url"].as_str().unwrap()["http://".len()..].trim_end_matches(":7080/");
        let want = if l["port"] == other {
            "served-by-other"
        } else if l["port"] == web {
            "served-by-web"
        } else {
            "served-by-api"
        };
        assert_eq!(get(port, host), (200, want.to_string()), "{host}");
    }
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("bad/bento.yaml"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}
