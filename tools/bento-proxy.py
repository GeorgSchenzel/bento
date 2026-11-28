#!/usr/bin/env python3
"""bento-proxy: the box's HTTP proxy to its cells (CELLS.md, Proxy).

  bento-proxy --port <n>   listen on 0.0.0.0:<n> in the box's own namespace

It routes each connection by its Host, `<port>.<cell>.stew[:port]`: it
opens a socket in the cell's network namespace (setns on this thread only,
then back), dials 127.0.0.1:<port> there, sends the request head on and
relays bytes both ways, so websocket upgrades pass too. Routing is per
connection. A client gets HEAD_TIMEOUT seconds for its request head; both
sockets of a relay have TCP keepalive, so a peer that vanished (half-open)
ends its relay and its threads. Unknown names get a plain-text 404, a port nobody listens on a
502. bento publishes the port on the box's loopback address; the in-box
resolver answers `*.stew` with an address of this namespace, so the same URL
works from the host, every cell and every container.

BENTO_PROXY_ROOT (tests only) puts every path under another dir and dials
without entering a namespace.
"""
import argparse
import os
import re
import socket
import sys
import threading

TEST_ROOT = os.environ.get("BENTO_PROXY_ROOT", "")
CELLS = TEST_ROOT + "/bento/data/cells"
NETNS = TEST_ROOT + "/var/run/netns"
MAX_HEAD = 64 * 1024
HEAD_TIMEOUT = 30

LABEL = re.compile(r"^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$")
ROOT_NS = None if TEST_ROOT else os.open("/proc/self/ns/net", os.O_RDONLY)


class Refused(Exception):
    def __init__(self, code, text):
        super().__init__(text)
        self.code = code
        self.text = text


def is_cell(name):
    """Whether a cell has a record and a namespace (is up)."""
    return os.path.isfile(f"{CELLS}/{name}/index") and os.path.exists(f"{NETNS}/{name}")


def route(host):
    """(cell, port) for a Host header's value."""
    name = re.sub(r":[0-9]*$", "", host.strip().lower()).rstrip(".")
    if not name.endswith(".stew"):
        raise Refused(404, f"not a .stew name: {name}")
    labels = name[:-len(".stew")].split(".")
    if len(labels) != 2 or not all(LABEL.match(l) for l in labels):
        raise Refused(404, f"no such stew: want <port>.<stew>.stew, got {name}")
    label, cell = labels
    if not is_cell(cell):
        raise Refused(404, f"no such stew: {cell}")
    if not label.isdigit() or not 0 < int(label) < 65536:
        raise Refused(404, f"no such port: {label}")
    return cell, int(label)


# ---------------------------------------------------------------- serve

def reply(conn, code, text):
    reason = {404: "Not Found", 431: "Request Header Fields Too Large",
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
    ap.add_argument("--port", type=int, required=True)
    serve(ap.parse_args().port)


if __name__ == "__main__":
    main()
