#!/usr/bin/env python3
"""bento-proxy: the box's HTTP proxy to its cells (CELLS.md, Proxy).

  bento-proxy serve --port <n>   listen on 0.0.0.0:<n> in the box's own namespace
  bento-proxy ports <cell> --port <n>   the cell's declared ports and their URLs, as JSON lines

`serve` routes each connection by its Host, `<label>.<stew>.stew[:port]`:
`<stew>` is a cell's name; `<label>` is a port number, or an alias from
`ports:` in the cell's `bento.yaml` files (read at each request), or
`<alias>.<repo>` (needed when two repos declare the alias). It
opens a socket in the cell's network namespace (setns on this thread only,
then back), dials 127.0.0.1:<port> there, sends the request head on and
relays bytes both ways, so websocket upgrades pass too. Routing is per
connection. A client gets HEAD_TIMEOUT seconds for its request head; both
sockets of a relay have TCP keepalive, so a peer that vanished (half-open)
ends its relay and its threads. Unknown names get a plain-text 404, a port nobody listens on a
502. bento publishes the port on the box's loopback address; the in-box
resolver answers `*.stew` with an address of this namespace, so the same URL
works from the host, every cell and every container.

A cell's `bento.yaml` files: `/workspace/<cell>/bento.yaml` (repo `root`) and
`/workspace/<cell>/<repo>/bento.yaml` of each dir with its own `.git`.
`ports:` maps aliases to ports (`web: 8080`). Whatever is wrong with a file is
a warning; the file is skipped.

BENTO_PROXY_ROOT (tests only) puts every path under another dir and dials
without entering a namespace.
"""
import argparse
import json
import os
import re
import socket
import sys
import threading

import yaml

TEST_ROOT = os.environ.get("BENTO_PROXY_ROOT", "")
CELLS = TEST_ROOT + "/bento/data/cells"
WORKSPACE = TEST_ROOT + "/workspace"
NETNS = TEST_ROOT + "/var/run/netns"
ROOT_REPO = "root"  # the repo name of a bento.yaml at the cell's root
MAX_HEAD = 64 * 1024
MAX_FILE = 64 * 1024
HEAD_TIMEOUT = 30

LABEL = re.compile(r"^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$")
ROOT_NS = None if TEST_ROOT else os.open("/proc/self/ns/net", os.O_RDONLY)


class Refused(Exception):
    def __init__(self, code, text):
        super().__init__(text)
        self.code = code
        self.text = text


# ------------------------------------------------------------------ cells

def cells():
    """The box's cells: those with a record and a namespace."""
    try:
        names = os.listdir(CELLS)
    except FileNotFoundError:
        return []
    return sorted(n for n in names
                  if os.path.isfile(f"{CELLS}/{n}/index") and os.path.exists(f"{NETNS}/{n}"))


def find_cell(stew):
    """A cell by its name."""
    if stew in cells():
        return stew
    raise Refused(404, f"no such stew: {stew}")


# ---------------------------------------------------------------- ports

def parse_ports(path, text, warn):
    """[(alias, port)] of one bento.yaml; None (with a warning) to skip it."""
    try:
        doc = yaml.safe_load(text)
    except yaml.YAMLError as e:
        warn(f"{path}: invalid YAML, skipped ({str(e).splitlines()[0]})")
        return None
    if doc is None:
        return []
    if not isinstance(doc, dict):
        warn(f"{path}: not a mapping, skipped")
        return None
    for key in doc:
        if key != "ports":
            warn(f"{path}: unknown key `{key}` ignored")
    ports = doc.get("ports")
    if ports is None:
        return []

    def port_ok(p):
        return isinstance(p, int) and not isinstance(p, bool) and 0 < p < 65536

    if isinstance(ports, dict):
        if all(isinstance(a, str) and LABEL.match(a) and not a.isdigit() and port_ok(p)
               for a, p in ports.items()):
            return list(ports.items())
    warn(f"{path}: `ports` must map names (lowercase letters, digits, '-') to TCP ports; skipped")
    return None


def read_file(path):
    with open(path, "rb") as f:
        return f.read(MAX_FILE).replace(b"\0", b"").decode("utf-8", "replace")


def declared(cell, warn):
    """[(repo, alias, port)] of a cell, read now."""
    out = []
    base = f"{WORKSPACE}/{cell}"
    files = [(ROOT_REPO, f"{base}/bento.yaml")]
    try:
        repos = sorted(os.listdir(base))
    except FileNotFoundError:
        repos = []
    for r in repos:
        if os.path.exists(f"{base}/{r}/.git"):
            files.append((r, f"{base}/{r}/bento.yaml"))
    for repo, path in files:
        try:
            text = read_file(path)
        except (FileNotFoundError, NotADirectoryError, IsADirectoryError):
            continue
        except OSError as e:
            warn(f"{path}: {e.strerror}, skipped")
            continue
        for alias, port in parse_ports(path, text, warn) or []:
            out.append((repo, alias, port))
    return out


def resolve_label(cell, labels):
    """The port for `<port>`, `<alias>` or `<alias>.<repo>` in a cell."""
    if len(labels) == 1 and labels[0].isdigit():
        port = int(labels[0])
        if 0 < port < 65536:
            return port
        raise Refused(404, f"no such port: {labels[0]}")
    alias = labels[0]
    repo = labels[1] if len(labels) == 2 else None
    found = [(r, p) for r, a, p in declared(cell, lambda w: None)
             if a == alias and (repo is None or r == repo)]
    if not found:
        where = f"repo {repo} of " if repo else ""
        raise Refused(404, f"no alias '{alias}' in {where}{cell}")
    if len(found) > 1:
        repos = " and ".join(r for r, _ in found)
        raise Refused(409, f"alias '{alias}' is defined by both {repos} in {cell}; "
                           f"use {alias}.<repo>.{cell}.stew")
    return found[0][1]


def urls(cell, port, warn):
    """[{alias, port, repo, url}] of a cell: `<alias>.<cell>`, or
    `<alias>.<repo>.<cell>` for an alias more than one repo declares (what
    resolve_label refuses in its plain form)."""
    found = declared(cell, warn)
    out = []
    for repo, alias, p in found:
        shared = sum(1 for _, a, _ in found if a == alias) > 1
        label = f"{alias}.{repo}" if shared else alias
        out.append({"alias": alias, "port": p, "repo": repo,
                    "url": f"http://{label}.{cell}.stew:{port}/"})
    return out


def route(host):
    """(cell, port) for a Host header's value."""
    name = re.sub(r":[0-9]*$", "", host.strip().lower()).rstrip(".")
    if not name.endswith(".stew"):
        raise Refused(404, f"not a .stew name: {name}")
    labels = name[:-len(".stew")].split(".")
    if len(labels) < 2 or len(labels) > 3 or not all(LABEL.match(l) for l in labels):
        raise Refused(404, f"no such stew: want <port or alias>.<stew>.stew, got {name}")
    cell = find_cell(labels[-1])
    return cell, resolve_label(cell, labels[:-1])


# ---------------------------------------------------------------- serve

def reply(conn, code, text):
    reason = {404: "Not Found", 409: "Conflict", 431: "Request Header Fields Too Large",
              502: "Bad Gateway", 400: "Bad Request"}.get(code, "Error")
    body = (text + "\n").encode()
    conn.sendall(b"HTTP/1.1 %d %s\r\nContent-Type: text/plain; charset=utf-8\r\n"
                 b"Content-Length: %d\r\nConnection: close\r\n\r\n%s"
                 % (code, reason.encode(), len(body), body))


def dial(cell, port):
    """A TCP socket connected to 127.0.0.1:<port> in the cell's namespace."""
    if ROOT_NS is None:
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    else:
        fd = os.open(f"{NETNS}/{cell}", os.O_RDONLY)
        try:
            os.setns(fd, os.CLONE_NEWNET)  # this thread only
            try:
                s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)  # stays in the cell's
            finally:
                os.setns(ROOT_NS, os.CLONE_NEWNET)
        finally:
            os.close(fd)
    try:
        s.settimeout(5)
        s.connect(("127.0.0.1", port))
        s.settimeout(None)
    except OSError:
        s.close()
        raise
    return s


def keepalive(s):
    """Probe an idle connection after 60 s, every 10 s; drop it after 6 misses."""
    s.setsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE, 1)
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPIDLE, 60)
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPINTVL, 10)
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPCNT, 6)


def pipe(src, dst):
    try:
        while True:
            b = src.recv(65536)
            if not b:
                break
            dst.sendall(b)
    except OSError:
        pass
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def handle(conn):
    with conn:
        keepalive(conn)
        conn.settimeout(HEAD_TIMEOUT)
        head = b""
        try:
            while b"\r\n\r\n" not in head:
                b = conn.recv(65536)
                if not b:
                    return
                head += b
                if len(head) > MAX_HEAD:
                    return reply(conn, 431, "request head too large")
        except OSError:  # the timeout too
            return
        conn.settimeout(None)
        host = ""
        for line in head.split(b"\r\n\r\n", 1)[0].split(b"\r\n")[1:]:
            k, _, v = line.partition(b":")
            if k.strip().lower() == b"host":
                host = v.decode("latin-1")
                break
        try:
            cell, port = route(host)
        except Refused as e:
            return reply(conn, e.code, e.text)
        try:
            up = dial(cell, port)
        except OSError as e:
            return reply(conn, 502, f"{cell}: nothing answers on 127.0.0.1:{port} ({e.strerror or e})")
        with up:
            keepalive(up)
            up.sendall(head)  # the head as received, and whatever came with it
            t = threading.Thread(target=pipe, args=(up, conn), daemon=True)
            t.start()
            pipe(conn, up)
            t.join()


def serve(port):
    srv = socket.create_server(("0.0.0.0", port), backlog=256)
    print(f"bento-proxy on 0.0.0.0:{port}", file=sys.stderr, flush=True)
    while True:
        c, _ = srv.accept()
        threading.Thread(target=handle, args=(c,), daemon=True).start()


def main():
    ap = argparse.ArgumentParser(prog="bento-proxy")
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("serve")
    s.add_argument("--port", type=int, required=True)
    p = sub.add_parser("ports")
    p.add_argument("cell")
    p.add_argument("--port", type=int, required=True)
    a = ap.parse_args()
    if a.cmd == "serve":
        serve(a.port)
    else:
        warn = lambda w: print(f"warning: {w}", file=sys.stderr)  # noqa: E731
        for entry in urls(a.cell, a.port, warn):
            print(json.dumps(entry))


if __name__ == "__main__":
    main()
