//! tools/bento-proxy.py, run on the host with python3 against a fake box
//! under a temp dir (BENTO_PROXY_ROOT: no namespaces, every cell dials the
//! host's 127.0.0.1): routing by name (`<port>.<cell>`, cell names whole),
//! the 404/502 answers, and bytes both ways after an upgrade. Skipped without
//! python3.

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
        .args(["-c", ""])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("no python3: skipping bento-proxy tests");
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
    let web = backend("web");

    let port = free_port();
    let _proxy = Kill(
        Command::new("python3")
            .args([PROXY, "--port", &port.to_string()])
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
    // cell names are used whole
    assert_eq!(
        get(port, &format!("{web}.stews-in-one-sandbox-z4n4.stew")),
        (200, "served-by-web".into())
    );
    assert_eq!(get(port, &format!("{web}.z4n4.stew")).0, 404);
    assert_eq!(get(port, &format!("{web}.dup.stew")).0, 404);
    // 404s: a name instead of a port, a port out of range, unknown cell,
    // bare stew, not .stew, a cell not up, too many labels
    for host in [
        "web.one.stew".to_string(),
        "0.one.stew".into(),
        "65536.one.stew".into(),
        format!("{web}.nope.stew"),
        "one.stew".into(),
        "example.org".into(),
        "".into(),
        "1.half.stew".into(),
        format!("a.{web}.one.stew"),
    ] {
        assert_eq!(get(port, &host).0, 404, "{host}");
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

    let _ = std::fs::remove_dir_all(&root);
}
