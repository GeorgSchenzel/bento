#!/usr/bin/env bash
# bento-cell: a box's cells (CELLS.md). Run as root in the box's own
# namespaces, by the boot script (`boot`) and by bento's `cell` commands and
# `exec --cell` (the rest).
#
#   bento-cell boot <proxy port>      at every boot: NAT, the resolver, the proxy, every cell with a record,
#                                     the docker of each that has docker data
#   bento-cell create <cell> [K=V]…   a new cell and its env; 4 if it exists
#   bento-cell up <cell>              (re)make its namespace, veth and docker socket
#   bento-cell env <cell>             make sure it's up, print its env (K=V\0…)
#   bento-cell stop <cell>            SIGHUP, SIGKILL after 5 s, its dockerd last
#   bento-cell rm <cell> [--force]    stop it, remove all of it; 5 while processes or containers run in it
#   bento-cell ls                     one name per line
#   bento-cell ports <cell>           `<port> <url>` per TCP port something listens on in it now
#
# Exit codes: 3 no such cell, 4 it exists, 5 busy, 1 anything else.
#
# A cell is its record and docker data under /bento/data/cells/<cell>/ (on
# the data disk), its dir /workspace/<cell>, the network namespace
# /var/run/netns/<cell> with a veth pair to the box's namespace (a /30 from
# 10.200/16 by the cell's index; interface names come from the index, never
# from the name), NAT out through eth0, and its docker socket
# /var/run/cells/<cell>/docker.sock (bento-dockerd, one for every cell of the
# box, told of new and removed cells by SIGHUP). /var/run is a tmpfs made
# at each boot (guest.rs), so namespaces, sockets and pids never outlive one.
set -euo pipefail
export PATH=/nix/var/nix/gcroots/bento/tools/bin:/nix/var/nix/profiles/default/bin:/usr/bin:/bin

CELLS=/bento/data/cells
RUN=/var/run/cells
NETNS=/var/run/netns
WS=/workspace
# the in-box resolver and the proxy's in-box address, on a dummy interface
# every cell reaches through its default route; outside 172.16/12 (msb's
# guest and gateway)
DNS=10.199.0.1

die() {
  echo "bento-cell: $1" >&2
  exit "${2:-1}"
}

check_name() { [[ $1 =~ ^[a-z0-9][a-z0-9-]{0,31}$ ]] || die "bad cell name '$1'"; }
exists() { [ -f "$CELLS/$1/index" ]; }
need() {
  check_name "$1"
  exists "$1" || die "no cell '$1'" 3
}
alive() { [ -f "$1" ] && kill -0 "$(cat "$1" 2>/dev/null)" 2>/dev/null; }

# One lock for every change to the cells. Children re-run with
# BENTO_CELL_LOCKED set don't take it again; daemons started under it get
# `9>&-` so they never hold it.
lock() {
  [ -n "${BENTO_CELL_LOCKED:-}" ] && return 0
  mkdir -p "$RUN"
  exec 9>"$RUN.lock"
  flock 9
  export BENTO_CELL_LOCKED=1
}

names() {
  local f d
  for f in "$CELLS"/*/index; do
    [ -f "$f" ] || continue
    d=${f%/index}
    echo "${d##*/}"
  done
}

next_index() {
  local used n
  used=" $(cat "$CELLS"/*/index 2>/dev/null | tr '\n' ' ' || true) "
  for ((n = 1; n <= 254; n++)); do
    if [[ $used != *" $n "* ]]; then
      echo "$n"
      return 0
    fi
  done
  die "no free cell index (254 cells at most)"
}

# One table for every cell: whatever leaves through the box's interface from
# a cell's /30 is masqueraded. (Without a box-level dockerd the FORWARD
# policy is accept.)
nat() {
  echo 1 >/proc/sys/net/ipv4/ip_forward
  nft -f - <<'EOF'
table ip bento
delete table ip bento
table ip bento {
  chain post {
    type nat hook postrouting priority srcnat; policy accept;
    ip saddr 10.200.0.0/16 oifname "eth0" masquerade
  }
}
EOF
}

# dnsmasq on $DNS: `*.stew` is $DNS itself (the proxy listens on every
# address of this namespace), the rest goes to msb's gateway (which answers
# DNS). The box's /etc/resolv.conf points at it: msb writes that file at every boot, and
# it is what every namespace reads (`nsenter --net` keeps the box's /etc) and
# what each cell's dockerd copies into its containers.
resolver() {
  local gw
  gw=$(ip -4 route show default | sed -n 's/.* via \([0-9.]*\).*/\1/p' | head -n 1)
  [ -n "$gw" ] || die "no default route (msb's gateway answers DNS)"
  ip link show bento0 >/dev/null 2>&1 || ip link add bento0 type dummy
  ip addr replace "$DNS/32" dev bento0
  ip link set bento0 up
  cat >"$RUN/dnsmasq.conf" <<EOF
listen-address=$DNS
bind-interfaces
no-resolv
no-hosts
server=$gw
address=/stew/$DNS
user=root
pid-file=$RUN/dnsmasq.pid
log-facility=$RUN/dnsmasq.log
EOF
  alive "$RUN/dnsmasq.pid" || dnsmasq --conf-file="$RUN/dnsmasq.conf" 9>&-
  printf 'nameserver %s\n' "$DNS" >/etc/resolv.conf
}

# bento-proxy on $1, in this namespace, on every address: the host reaches it
# through msb's published port, cells and containers through $DNS. Its port
# is kept for `ports`' URLs.
proxy() {
  local i
  echo "$1" >"$RUN/proxy.port"
  alive "$RUN/proxy.pid" && return 0
  setsid bento-proxy --port "$1" </dev/null >>"$RUN/proxy.log" 2>&1 9>&- &
  echo $! >"$RUN/proxy.pid"
  for ((i = 0; i < 100; i++)); do
    (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0
    sleep 0.05
  done
  die "the proxy doesn't listen on $1 (see $RUN/proxy.log)"
}

# bento-dockerd: listens on every cell's docker socket. Started with SIGHUP
# ignored until it has its handler (a HUP during its startup would kill it;
# its first scan finds every cell anyway).
activator() {
  alive "$RUN/dockerd.pid" && return 0
  (
    trap '' HUP
    exec setsid bento-dockerd </dev/null >>"$RUN/dockerd.log" 2>&1 9>&-
  ) &
  echo $! >"$RUN/dockerd.pid"
}

up() {
  local c=$1 n h i
  n=$(cat "$CELLS/$c/index")
  h=vcell$n
  mkdir -p "$RUN/$c" "$WS/$c"
  [ -e "$NETNS/$c" ] || ip netns add "$c"
  ip -n "$c" link set lo up
  if ! ip -n "$c" link show eth0 >/dev/null 2>&1; then
    ip link del "$h" 2>/dev/null || true
    ip link add "$h" type veth peer name eth0 netns "$c"
  fi
  ip addr replace "10.200.$n.1/30" dev "$h"
  ip link set "$h" up
  ip -n "$c" addr replace "10.200.$n.2/30" dev eth0
  ip -n "$c" link set eth0 up
  ip -n "$c" route replace default via "10.200.$n.1"
  if [ ! -S "$RUN/$c/docker.sock" ] || ! alive "$RUN/dockerd.pid"; then
    activator
    kill -HUP "$(cat "$RUN/dockerd.pid")"
    for ((i = 0; i < 100; i++)); do
      [ -S "$RUN/$c/docker.sock" ] && return 0
      sleep 0.05
    done
    die "cell $c: its docker socket didn't appear (see $RUN/dockerd.log)"
  fi
}

# Every process in cell $1's network namespace.
netns_pids() {
  [ -e "$NETNS/$1" ] || return 0
  local want p
  want="net:[$(stat -L -c %i "$NETNS/$1")]"
  for p in /proc/[0-9]*; do
    if [ "$(readlink "$p/ns/net" 2>/dev/null)" = "$want" ]; then echo "${p#/proc/}"; fi
  done
}

# Whether process $1 is cell $2's docker: its dockerd and what it runs for its
# containers (containerd, the shims and docker-proxy live in the cell's
# namespace), and its containers, which live in its cgroup parent /cell-<cell>
# (most in their own namespaces, but one with --network host in the cell's).
is_docker() {
  case $(cat "/proc/$1/comm" 2>/dev/null) in
    dockerd | containerd | containerd-shim* | docker-proxy | runc | docker-init) return 0 ;;
  esac
  grep -qE "^0::/cell-$2(/|\$)" "/proc/$1/cgroup" 2>/dev/null
}

# Processes of the cell's own: everything but its docker, whose containers
# its dockerd stops.
user_pids() {
  local p
  for p in $(netns_pids "$1"); do
    if ! is_docker "$p" "$1"; then echo "$p"; fi
  done
}

stop() {
  local c=$1 pids i pidf
  pids=$(user_pids "$c")
  if [ -n "$pids" ]; then
    # shellcheck disable=SC2086
    kill -HUP $pids 2>/dev/null || true
    # shellcheck disable=SC2086
    kill -CONT $pids 2>/dev/null || true
    for ((i = 0; i < 50; i++)); do
      pids=$(user_pids "$c")
      [ -z "$pids" ] && break
      sleep 0.1
    done
    # shellcheck disable=SC2086
    if [ -n "$pids" ]; then kill -KILL $pids 2>/dev/null || true; fi
  fi
  # its dockerd last: SIGTERM stops its containers and its containerd
  pidf=$RUN/$c/docker.pid
  if alive "$pidf"; then
    kill -TERM "$(cat "$pidf")" 2>/dev/null || true
    for ((i = 0; i < 200; i++)); do
      alive "$pidf" || break
      sleep 0.1
    done
    if alive "$pidf"; then kill -KILL "$(cat "$pidf")" 2>/dev/null || true; fi
  fi
  # whatever is left: in the namespace, and in the containers' cgroup
  pids=$(netns_pids "$c")
  # shellcheck disable=SC2086
  if [ -n "$pids" ]; then kill -KILL $pids 2>/dev/null || true; fi
  if [ -f "/sys/fs/cgroup/cell-$c/cgroup.kill" ]; then
    echo 1 >"/sys/fs/cgroup/cell-$c/cgroup.kill" 2>/dev/null || true
  fi
}

# Everything of a cell, its record first (a cell half removed is no cell).
remove() {
  local c=$1 n="" m
  n=$(cat "$CELLS/$c/index" 2>/dev/null || true)
  stop "$c"
  rm -f "$CELLS/$c/index"
  # mounts its dockerd left behind (overlays, containers' namespaces)
  { findmnt -rn -o TARGET | grep -E "^($CELLS/$c|$RUN/$c)(/|\$)" | sort -r || true; } |
    while read -r m; do umount -l "$m" 2>/dev/null || true; done
  if [ -e "$NETNS/$c" ]; then ip netns del "$c" || true; fi
  if [ -n "$n" ]; then ip link del "vcell$n" 2>/dev/null || true; fi
  if [ -d "/sys/fs/cgroup/cell-$c" ]; then
    find "/sys/fs/cgroup/cell-$c" -depth -type d -exec rmdir {} + 2>/dev/null || true
  fi
  rm -rf "${RUN:?}/$c" "${CELLS:?}/$c" "${WS:?}/$c"
  # its socket goes from bento-dockerd
  if alive "$RUN/dockerd.pid"; then kill -HUP "$(cat "$RUN/dockerd.pid")" || true; fi
}

cmd=${1:-}
[ $# -gt 0 ] && shift
case $cmd in
  boot)
    [[ ${1:-} =~ ^[0-9]+$ ]] || die "usage: bento-cell boot <proxy port>"
    mkdir -p "$RUN" "$CELLS"
    nat
    resolver
    proxy "$1"
    activator
    # a cell that doesn't come up doesn't fail the boot: its next exec tries
    # again and says why
    for c in $(names); do
      "$0" up "$c" || echo "bento-cell: cell $c didn't come up" >&2
    done
    # a connection to its socket starts a cell's dockerd: where docker was
    # used, containers with a restart policy come back by themselves
    for c in $(names); do
      if [ -d "$CELLS/$c/docker" ]; then
        socat -u /dev/null "UNIX-CONNECT:$RUN/$c/docker.sock" || echo "bento-cell: cell $c: its docker didn't start" >&2
      fi
    done
    ;;
  create)
    [ $# -ge 1 ] || die "usage: bento-cell create <cell> [K=V]…"
    c=$1
    shift
    check_name "$c"
    lock
    exists "$c" && die "cell '$c' exists" 4
    n=$(next_index)
    mkdir -p "$CELLS/$c"
    if [ $# -gt 0 ]; then printf '%s\0' "$@" >"$CELLS/$c/env"; else : >"$CELLS/$c/env"; fi
    echo "$n" >"$CELLS/$c/index.new"
    mv "$CELLS/$c/index.new" "$CELLS/$c/index"
    if ! "$0" up "$c"; then
      remove "$c"
      die "cell '$c' didn't come up; nothing of it is left"
    fi
    ;;
  up)
    need "${1:-}"
    lock
    up "$1"
    ;;
  env)
    need "${1:-}"
    if ! { [ -e "$NETNS/$1" ] && [ -S "$RUN/$1/docker.sock" ] && alive "$RUN/dockerd.pid"; }; then
      lock
      need "$1"
      up "$1"
    fi
    cat "$CELLS/$1/env"
    ;;
  stop)
    need "${1:-}"
    stop "$1"
    ;;
  rm)
    c=${1:-}
    force=${2:-}
    check_name "$c"
    lock
    if ! exists "$c"; then
      [ "$force" = --force ] || die "no cell '$c'" 3
      exit 0
    fi
    if [ "$force" != --force ]; then
      pids=$(user_pids "$c")
      [ -z "$pids" ] || die "processes run in cell '$c' ($(echo "$pids" | tr '\n' ' ')); stop it first, or --force" 5
      if alive "$RUN/$c/docker.pid"; then
        ids=$(docker -H "unix://$RUN/$c/docker.sock" ps -q)
        [ -z "$ids" ] || die "containers run in cell '$c' ($(echo "$ids" | tr '\n' ' ')); stop it first, or --force" 5
      fi
    fi
    remove "$c"
    ;;
  ls)
    names
    ;;
  ports)
    # TCP listeners in the cell's namespace, IPv4 and IPv6, each port once;
    # the URL is the proxy's name for it
    need "${1:-}"
    [ -e "$NETNS/$1" ] || exit 0
    p=$(cat "$RUN/proxy.port")
    nsenter --net="$NETNS/$1" ss -ltnH | sed -nE 's/^\S+\s+\S+\s+\S+\s+\S*:([0-9]+)\s.*/\1/p' | sort -nu |
      while read -r port; do echo "$port http://$port.$1.stew:$p/"; done
    ;;
  *)
    die "usage: bento-cell boot|create|up|env|stop|rm|ls|ports …"
    ;;
esac
