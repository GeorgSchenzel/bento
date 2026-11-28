#!/usr/bin/env python3
"""bento-dockerd: the box's docker sockets, one per cell, each cell's dockerd
started on the first connection to its socket (CELLS.md, What a cell is).

bento-cell starts one for the box, in the box's own namespace, and sends it
SIGHUP when a cell comes or goes. It listens on
/var/run/cells/<cell>/docker.sock (the cell's DOCKER_HOST) for every cell
with a record and a namespace. When a client connects to a cell's socket and
no dockerd runs for that cell, it starts one in the cell's network namespace
and hands it the listening socket (systemd's LISTEN_FDS protocol, `-H
fd://`), so dockerd accepts that connection and every later one itself. When
that dockerd exits (`bento-cell stop`), the next connection starts another.
An idle cell costs no dockerd.
"""
import os
import select
import signal
import socket
import sys
import time

CELLS = "/bento/data/cells"
RUN = "/var/run/cells"
NETNS = "/var/run/netns"


def log(msg):
    print(f"bento-dockerd: {msg}", file=sys.stderr, flush=True)


def dockerd_argv(cell):
    run = f"{RUN}/{cell}"
    return [
        "dockerd",
        "--data-root", f"{CELLS}/{cell}/docker",  # on the data disk, outside /workspace/<cell>
        "--exec-root", f"{run}/exec",
        "--pidfile", f"{run}/docker.pid",
        "-H", "fd://",
        # docker's defaults (172.17/16, …) lie in 172.16/12, msb's guest and
        # gateway; every cell can use the same pools (its own namespace)
        "--bip", "10.210.0.1/24",
        "--default-address-pool", "base=10.211.0.0/16,size=24",
        "--cgroup-parent", f"/cell-{cell}",
    ]


def start_dockerd(cell, srv):
    """Fork dockerd in the cell's namespace with `srv` as its fd 3."""
    pid = os.fork()
    if pid:
        return pid
    try:
        os.setsid()
        fd = os.open(f"{NETNS}/{cell}", os.O_RDONLY)
        os.setns(fd, os.CLONE_NEWNET)
        os.close(fd)
        if srv.fileno() != 3:
            os.dup2(srv.fileno(), 3)
        os.set_inheritable(3, True)
        log_fd = os.open(f"{RUN}/{cell}/dockerd.log", os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
        os.dup2(log_fd, 1)
        os.dup2(log_fd, 2)
        env = dict(os.environ, LISTEN_FDS="1", LISTEN_PID=str(os.getpid()))
        os.execvpe("dockerd", dockerd_argv(cell), env)
    except BaseException as e:  # noqa: BLE001 (the child must never return)
        log(f"{cell}: {e}")
    os._exit(127)


def turn_away(srv):
    """Close the connections that wait, so their clients see an error, not a hang."""
    srv.setblocking(False)
    try:
        while True:
            c, _ = srv.accept()
            c.close()
    except BlockingIOError:
        pass
    finally:
        srv.setblocking(True)


def listen(cell):
    path = f"{RUN}/{cell}/docker.sock"
    os.makedirs(f"{RUN}/{cell}", exist_ok=True)
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(path + ".new")
    os.chmod(path + ".new", 0o660)
    srv.listen(128)
    os.rename(path + ".new", path)  # bento-cell waits for the socket: only a listening one appears
    return srv


class Cell:
    def __init__(self, srv):
        self.srv = srv
        self.pid = None  # its dockerd's, while one runs
        self.started = 0.0
        self.hold = 0.0  # no new dockerd before this


def wanted():
    """The cells with a record and a namespace."""
    try:
        names = os.listdir(CELLS)
    except FileNotFoundError:
        return set()
    return {n for n in names
            if os.path.isfile(f"{CELLS}/{n}/index") and os.path.exists(f"{NETNS}/{n}")}


def rescan(cells):
    """Listen for the cells there are; close the sockets of the ones gone."""
    want = wanted()
    for name in list(cells):
        if name not in want or not os.path.exists(f"{RUN}/{name}/docker.sock"):
            cells.pop(name).srv.close()
    for name in want - set(cells):
        try:
            cells[name] = Cell(listen(name))
        except OSError as e:
            log(f"{name}: {e}")


def reap(cells):
    while True:
        try:
            pid, status = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            return
        if pid == 0:
            return
        for name, c in cells.items():
            if c.pid == pid:
                log(f"{name}: dockerd exited ({os.waitstatus_to_exitcode(status)})")
                c.pid = None
                if time.monotonic() - c.started < 5:
                    turn_away(c.srv)
                    c.hold = time.monotonic() + 1


def main():
    os.makedirs(RUN, exist_ok=True)
    with open(f"{RUN}/dockerd.pid", "w") as f:
        f.write(f"{os.getpid()}\n")
    changed = [True]
    signal.signal(signal.SIGHUP, lambda *_: changed.__setitem__(0, True))
    cells = {}
    while True:
        if changed[0]:
            changed[0] = False
            rescan(cells)
        reap(cells)
        now = time.monotonic()
        idle = {c.srv: name for name, c in cells.items() if c.pid is None and now >= c.hold}
        ready, _, _ = select.select(list(idle), [], [], 1)
        for srv in ready:
            c = cells[idle[srv]]
            c.started = time.monotonic()
            c.pid = start_dockerd(idle[srv], srv)


if __name__ == "__main__":
    main()
