#!/usr/bin/env bash
# The box's own nix: run by the image's bash at every boot, before boot.sh
# and before the box has any tool of bento's.
#
#   bootstrap.sh <tools hash> [<tool name> <flake ref>]…
#
# The store lives on the data disk (/bento/data/nix), seeded from the image's
# own /nix at the first boot and bound over /nix (with the image's mount: its
# profile has none, and the tools are in the store it binds); nix-daemon
# serves it; the tools flake (this file's dir, /bento/flake) and each config
# tool whose ref changed are built in it, each with its GC root (a tool no
# longer in the config loses its root). The store outlives recreates (the
# rootfs is the image again). Nothing collects garbage by itself: `bento gc`.
set -eu
export PATH=/nix/var/nix/profiles/default/bin
export NIX_SSL_CERT_FILE=/nix/var/nix/profiles/default/etc/ssl/certs/ca-bundle.crt
export NIX_CONFIG='experimental-features = nix-command flakes'
S=/run/bento-sys D=/bento/data
mkdir -p "$S"
fail() { echo "bento: $1" >&2; [ -n "${2:-}" ] && tail -n 20 "$2" >&2; exit 1; }
bound=
while read -r _ _ _ _ mp _; do [ "$mp" = /nix ] && bound=1; done </proc/self/mountinfo
if [ -z "$bound" ]; then
  mount=
  for m in /nix/store/*-util-linux-minimal-*-mount/bin/mount; do mount=$m; done
  [ -x "$mount" ] || fail "the image has no mount"
  if [ ! -e $D/nix/var/nix/db/db.sqlite ]; then
    # a store without its db is a seed that didn't finish: seeded again
    echo "bento: seeding the box's nix store from its image" >&2
    rm -rf $D/nix.seed $D/nix
    mkdir -p $D/nix.seed
    cp -a /nix/. $D/nix.seed/
    # on the disk before it is the store: a crash leaves the seed or the store whole
    sync
    mv -T $D/nix.seed $D/nix
  fi
  "$mount" --bind $D/nix /nix
fi
export NIX_REMOTE=unix:///nix/var/nix/daemon-socket/socket
if ! timeout 10 nix store info >/dev/null 2>&1; then
  rm -f /nix/var/nix/daemon-socket/socket
  # no build users and no sandbox: builds run as root in the box
  NIX_CONFIG='sandbox = false
build-users-group =
experimental-features = nix-command flakes
substituters = https://cache.nixos.org
trusted-public-keys = cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY='     NIX_REMOTE= nohup nix-daemon </dev/null >"$S/nix-daemon.log" 2>&1 &
  i=0
  until timeout 10 nix store info >/dev/null 2>"$S/nix-check.log"; do
    i=$((i+1)); [ $i -gt 50 ] && fail "the box's nix daemon doesn't answer: $(tail -n 3 "$S/nix-check.log")" "$S/nix-daemon.log"; sleep 0.2
  done
fi
T=/nix/var/nix/gcroots/bento/tools X=/nix/var/nix/gcroots/bento/extra
mkdir -p /nix/var/bento/extra $X
if [ "$(cat /nix/var/bento/tools.hash 2>/dev/null)" != "$1" ] || [ ! -e $T ]; then
  echo "bento: building the box's tools (the first boot downloads ~1 GB)" >&2
  # without a sandbox, nix refuses every build while the fake HOME exists
  rm -rf /homeless-shelter
  nix build path:/bento/flake#default --out-link $T >"$S/tools.log" 2>&1 ||
    fail "building the box's tools failed" "$S/tools.log"
  echo "$1" >/nix/var/bento/tools.hash
fi
shift
keep=" "
while [ $# -ge 2 ]; do
  name=$1 ref=$2
  shift 2
  keep="$keep$name "
  [ "$(cat /nix/var/bento/extra/$name.ref 2>/dev/null)" = "$ref" ] && [ -e $X/$name ] && continue
  echo "bento: building tool $name ($ref)" >&2
  rm -rf /homeless-shelter
  NIXPKGS_ALLOW_UNFREE=1 nix build --impure "$ref" --out-link $X/$name >"$S/tool-$name.log" 2>&1 ||
    fail "building tool $name ($ref) failed" "$S/tool-$name.log"
  printf %s "$ref" >/nix/var/bento/extra/$name.ref
done
# a tool no longer in the config: its GC root goes (`bento gc` frees its closure)
for f in $X/* /nix/var/bento/extra/*.ref; do
  [ -e "$f" ] || [ -L "$f" ] || continue
  name=${f##*/}
  name=${name%.ref}
  case $keep in *" $name "*) ;; *) rm -f "$f" ;; esac
done
