#!/usr/bin/env python3
"""bento-dockerd <cell>: a cell's docker socket, its dockerd started on the
first connection (CELLS.md, What a cell is).

bento-cell starts one per cell, in the box's own namespace. It listens on
/var/run/cells/<cell>/docker.sock (the cell's DOCKER_HOST). When a client
connects and no dockerd runs, it starts one in the cell's network namespace
and hands it the listening socket (systemd's LISTEN_FDS protocol, `-H
fd://`), so dockerd accepts that connection and every later one itself; this
process only waits for it. When that dockerd exits (`bento-cell stop`), the
next connection starts another. An idle cell costs no dockerd.
"""
import os
import select
import socket
import sys
import time

CELLS = "/bento/data/cells"
RUN = "/var/run/cells"
NETNS = "/var/run/netns"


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
        env = dict(os.environ, LISTEN_FDS="1", LISTEN_PID=str(os.getpid()))
        os.execvpe("dockerd", dockerd_argv(cell), env)
    except BaseException as e:  # noqa: BLE001 (the child must never return)
        print(f"bento-dockerd: {cell}: {e}", file=sys.stderr, flush=True)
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


def main():
    cell = sys.argv[1]
    run = f"{RUN}/{cell}"
    path = f"{run}/docker.sock"
    os.makedirs(run, exist_ok=True)
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(path + ".new")
    os.chmod(path + ".new", 0o660)
    srv.listen(128)
    os.rename(path + ".new", path)  # bento-cell waits for the socket: only a listening one appears
    with open(f"{run}/activator.pid", "w") as f:
        f.write(f"{os.getpid()}\n")
    while True:
        select.select([srv], [], [])
        started = time.monotonic()
        pid = start_dockerd(cell, srv)
        _, status = os.waitpid(pid, 0)
        print(f"bento-dockerd: {cell}: dockerd exited ({os.waitstatus_to_exitcode(status)})",
              file=sys.stderr, flush=True)
        if time.monotonic() - started < 5:
            turn_away(srv)
            time.sleep(1)


if __name__ == "__main__":
    main()
