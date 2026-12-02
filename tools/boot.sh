#!/usr/bin/env bash
# Run as root at every boot of a box, after bootstrap.sh, with bento's env:
# binds the data disk's dirs, writes git's config, starts the channel shims,
# brings up the cells (bento-cell boot: NAT, the resolver, the proxy, every
# cell with a record), and returns once each answers.
#
#   boot.sh <home> <gitconfig> [<channel> <vsock port>]…
set -eu
home=$1 gitconfig=$2
shift 2
S=/run/bento-sys
mkdir -p "$S" /run/bento /etc/bento
ismnt() { findmnt -rn --mountpoint "$1" >/dev/null 2>&1; }
fail() {
  echo "bento: $1" >&2
  [ -n "${2:-}" ] && tail -n 20 "$2" >&2
  exit 1
}
ismnt /bento/data || fail "the data disk is not mounted at /bento/data"
mkdir -p /bento/data/workspace /bento/data/home
bindto() {
  mkdir -p "$2"
  ismnt "$2" || mount --bind "$1" "$2"
}
bindto /bento/data/workspace /workspace
bindto /bento/data/home "$home"
printf %s "$gitconfig" >/etc/bento/gitconfig
# channels: the route survives a stop, the shim and its socket don't (a stale
# socket file stays: remove it first). The shim's settings work around two
# bugs of msb's vsock.
channels=("$@")
for ((i = 0; i < ${#channels[@]}; i += 2)); do
  name=${channels[i]} port=${channels[i + 1]}
  rm -f "/run/bento/$name.sock"
  setsid -f socat -b 32768 "UNIX-LISTEN:/run/bento/$name.sock,fork,mode=666" \
    "VSOCK-CONNECT:2:$port,setsockopt=40:2:x0000000100000000,setsockopt=40:0:x0000000100000000" \
    </dev/null >"$S/channel-$name.log" 2>&1
done
# /run and /var/run are plain rootfs dirs (msb mounts no tmpfs; /run holds
# msb's own files), so pidfiles and sockets there would outlive a stop: on the
# next boot a stale pid belongs to another process. A tmpfs on /var/run (the
# cells' namespaces, docker sockets and pids, the git tokens and gh's and
# glab's configs made from them, bento's mark
# that the box has booted) starts it empty at every boot. The image has no
# /var/run. The cells come up after msb wrote /etc/resolv.conf (bento-cell
# points it at the in-box resolver).
mkdir -p /var/run
ismnt /var/run || mount -t tmpfs -o mode=755 tmpfs /var/run
mkdir -m 700 -p /var/run/bento-git /var/run/bento-gh /var/run/bento-glab
bento-cell boot >"$S/cells.log" 2>&1 || fail "the cells didn't come up" "$S/cells.log"
for ((i = 0; i < ${#channels[@]}; i += 2)); do
  name=${channels[i]}
  n=0
  until [ -S "/run/bento/$name.sock" ]; do
    n=$((n + 1))
    [ $n -gt 100 ] && fail "channel $name didn't start" "$S/channel-$name.log"
    sleep 0.1
  done
done
