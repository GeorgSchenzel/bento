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

bento-cell starts it with SIGHUP ignored, and main() installs its handler
before anything else: a SIGHUP sent at once can't kill it during startup
(its first scan finds every cell anyway). A failed fork or accept is logged,
never fatal. When it is started again after one died, the dockerds the dead
one started still run and serve their cells' sockets (the socket files stay,
bound to the listening sockets those dockerds hold): it leaves such a cell's
socket to its dockerd and listens on it again once that dockerd exits. It
never stops them, so their containers keep running.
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
    except OSError as e:
        log(f"turning connections away: {e}")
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


def running(pid):
    """Whether pid runs (a zombie doesn't)."""
    try:
        with open(f"/proc/{pid}/stat") as f:
            return f.read().rsplit(")", 1)[1].split()[0] != "Z"
    except (OSError, IndexError):
        return False


def orphan(cell):
    """The pid of the cell's dockerd, if one a previous bento-dockerd started still runs."""
    try:
        with open(f"{RUN}/{cell}/docker.pid") as f:
            pid = int(f.read())
    except (OSError, ValueError):
        return None
    return pid if running(pid) else None


class Cell:
    def __init__(self, srv, pid=None):
        self.srv = srv  # None while an orphaned dockerd serves the cell's socket
        self.pid = pid  # its dockerd's, while one runs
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
            c = cells.pop(name)
            if c.srv:
                c.srv.close()
    for name in want - set(cells):
        pid = orphan(name)
        if pid and os.path.exists(f"{RUN}/{name}/docker.sock"):
            log(f"{name}: its dockerd ({pid}) still runs; its socket stays its own")
            cells[name] = Cell(None, pid)
            continue
        try:
            cells[name] = Cell(listen(name))
        except OSError as e:
            log(f"{name}: {e}")


def adopt(cells):
    """Listen again on the sockets of cells whose orphaned dockerd exited."""
    for name, c in cells.items():
        if c.srv is None and not (c.pid and running(c.pid)):
            c.pid = None
            try:
                c.srv = listen(name)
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
    changed = [True]
    signal.signal(signal.SIGHUP, lambda *_: changed.__setitem__(0, True))
    os.makedirs(RUN, exist_ok=True)
    with open(f"{RUN}/dockerd.pid", "w") as f:
        f.write(f"{os.getpid()}\n")
    cells = {}
    while True:
        if changed[0]:
            changed[0] = False
            rescan(cells)
        reap(cells)
        adopt(cells)
        now = time.monotonic()
        idle = {c.srv: name for name, c in cells.items()
                if c.srv is not None and c.pid is None and now >= c.hold}
        ready, _, _ = select.select(list(idle), [], [], 1)
        for srv in ready:
            c = cells[idle[srv]]
            c.started = time.monotonic()
            try:
                c.pid = start_dockerd(idle[srv], srv)
            except OSError as e:
                log(f"{idle[srv]}: starting dockerd: {e}")
                c.hold = time.monotonic() + 1


if __name__ == "__main__":
    main()
