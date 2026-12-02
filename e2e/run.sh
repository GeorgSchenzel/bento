#!/usr/bin/env bash
# bento's VM tests, on the host, under a scratch BENTO_HOME. Needs KVM, nix,
# network.
#
#   e2e/run.sh              every section but `rm`, against the kept box (`just e2e`)
#   e2e/run.sh <section>…   the setup and those sections, against the kept box
#   e2e/run.sh full         from nothing: the box is removed first, then every
#                           section, `rm` last (`just e2e-full`)
#
# Sections: cli box exec disk enter channels cells proxy git agents gc rm.
#
# The setup builds bento, writes a scratch instance config (prefix p0-,
# loopback 127.78.0.0/24) and makes sure the box p0-a runs; when it isn't
# there it is created, which builds its nix store (a few GB) on its data disk.
# The box is stopped at the end and stays, with its disk, for the next run
# (`rm -rf` the scratch home to be rid of it). Each section starts by putting
# what it needs in the box as it wants it, so any one runs alone. Every host
# process the run started is killed (by PID) on exit. The scratch instance has
# its own msb home: the live boxes are never touched.
#
# Which bento: against the kept box, the dev shell's `cargo build`
# (target/debug/bento, a few seconds after a change) with the package's msb
# runtime, which doesn't depend on bento's source; `full` builds and tests the
# package itself (`nix build .#bento`), what gets installed. E2E_BUILD says
# otherwise.
#
# Optional:
#   E2E_GITHUB_TOKEN, E2E_GITLAB_TOKEN  token file paths for github.com and
#     E2E_GITLAB_HOST (default gitlab.com; default ~/.config/bento/secrets/{github,gitlab}); when the
#     file is there the box's credential helper is checked against it (by
#     hash; no token is printed)
#   E2E_GITHUB_REPO=https://github.com/<you>/<repo>  clone + push a branch (and
#   E2E_GITLAB_REPO=https://gitlab.com/<you>/<repo>  delete it), with those tokens
#   E2E_FORGES=1   also build gh and glab as tools and call each one's API
#     (`gh api user`, `glab api --hostname <gitlab host> $E2E_GITLAB_API`,
#     default `user`; a token without read_user needs e.g. projects/<id>)
#     with the tokens above: the configs bento makes from `git`
#   E2E_AGENTS=1   also build claude and opencode as tools, set them up as the
#     home-manager presets do and have each run a shell command unprompted:
#     E2E_CLAUDE_TOKEN (default ~/.config/bento/secrets/claude), a token file,
#     E2E_OPENCODE_KEY (default ~/.config/bento/secrets/opencode-key), the API
#     key file of provider E2E_OPENCODE_PROVIDER (default zai-coding-plan),
#     and E2E_OPENCODE_MODEL (default: opencode's own choice)
#   E2E_BUILD=cargo|nix  which bento, whatever the run
#   E2E_BENTO_HOME, E2E_LOOPBACK  override the scratch instance
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BH=${E2E_BENTO_HOME:-/tmp/bento-e2e}
NET=${E2E_LOOPBACK:-127.78.0.0/24}
H=$BH/host
export BENTO_HOME=$BH

for tool in python3 curl script git cmp; do
  if ! command -v $tool >/dev/null; then
    exec nix shell nixpkgs#python3 nixpkgs#curl nixpkgs#util-linux nixpkgs#git nixpkgs#diffutils \
      --command "$0" "$@"
  fi
done

ALL="cli box exec disk enter channels cells proxy git agents gc"
FULL=""
case "$*" in
  "") SECTIONS=$ALL ;;
  full) FULL=1 SECTIONS="$ALL rm" ;;
  *) SECTIONS=$* ;;
esac
for s in $SECTIONS; do
  case " $ALL rm " in *" $s "*) ;; *) echo "no section '$s' (sections: $ALL rm; or full)" >&2; exit 2 ;; esac
done

PIDS=()
pass=0
failed=()
skipped=()
ok() { echo "ok    $1"; pass=$((pass + 1)); }
bad() { echo "FAIL  $1"; failed+=("$1"); }
skip() { echo "skip  $1"; skipped+=("$1"); }
check() { local what=$1; shift; if "$@"; then ok "$what"; else bad "$what"; fi; }
# expect_code <what> <code> <command…>: stdin from /dev/null
expect_code() {
  local what=$1 want=$2; shift 2
  "$@" >"$H/last.out" 2>"$H/last.err" </dev/null
  local got=$?
  if [ "$got" = "$want" ]; then ok "$what"; else bad "$what (exit $got, want $want: $(tail -c 300 "$H/last.err"))"; fi
}
# each section's wall time, listed at the end
T0=$SECONDS NOW="" TIMES=()
section() {
  [ -n "$NOW" ] && TIMES+=("$(printf '%5ds  %s' $((SECONDS - T0)) "$NOW")")
  NOW=$1 T0=$SECONDS
  [ -z "$1" ] || { echo; echo "== $1"; }
}

B=""
bento() { "$B" "$@"; }
bx() { "$B" exec "$@" </dev/null; } # exec without stdin
out_of() { "$B" exec "$@" </dev/null 2>/dev/null; }
cx() { "$B" exec "$1" --cell "$2" "${@:3}" </dev/null; } # exec in a cell, without stdin
cell_out() { cx "$@" 2>/dev/null; }
# in_pty <command line>: run it under a pseudo-terminal, stdin passed through
# (util-linux script on Linux; macOS has BSD script, whose syntax differs)
in_pty() {
  if [ "$(uname)" = Darwin ]; then script -q /dev/null sh -c "$1"; else script -qec "$1" /dev/null; fi
}
export -f in_pty # the checks run it under bash -c
state_is() { "$B" ls --json | grep -q "\"name\":\"p0-a\",\"state\":\"$1\""; }
# whether a dockerd runs for a cell (its waiter, which has dockerd's arguments, is none)
has_dockerd() { "$B" exec p0-a -- sh -c "pgrep -x dockerd -a | grep -q -- '--data-root /bento/data/cells/$1/'" </dev/null >/dev/null 2>&1; }
no_dockerd() { ! has_dockerd "$1"; }

cleanup() {
  section ""
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null; done
  [ -n "$B" ] && bento stop p0-a >/dev/null 2>&1
  echo
  echo "seconds per section (of $SECONDS):"
  printf '%s\n' "${TIMES[@]}"
  echo
  echo "passed: $pass  failed: ${#failed[@]}  skipped: ${#skipped[@]}"
  for f in "${failed[@]}"; do echo "  FAIL $f"; done
  for s in "${skipped[@]}"; do echo "  skip $s"; done
  [ ${#failed[@]} = 0 ]
}

mkdir -p "$H"
trap 'cleanup; exit $?' EXIT
trap 'exit 130' INT TERM

section "setup: build"
case ${E2E_BUILD:-${FULL:+nix}} in
  nix)
    OUT=$(nix build "$ROOT#bento" --no-link --print-out-paths) || { echo "build failed"; exit 1; }
    B=$OUT/bin/bento
    ;;
  cargo | "")
    # as the package's wrapper has it: the runtime from the package, git on PATH
    # (checked above)
    RT=$(nix build "$ROOT#bento.runtime" --no-link --print-out-paths) || { echo "build failed"; exit 1; }
    export MSB_PATH=$RT/bin/msb MSB_LIBKRUNFW_PATH
    # libkrunfw.so.<x.y.z> on Linux, libkrunfw.<x>.dylib on macOS
    for f in "$RT"/lib/libkrunfw.so.*.*.* "$RT"/lib/libkrunfw.*.dylib; do
      [ -e "$f" ] && MSB_LIBKRUNFW_PATH=$f
    done
    (cd "$ROOT" && devenv shell -- cargo build) || { echo "build failed"; exit 1; }
    B=$ROOT/target/debug/bento
    ;;
  *) echo "E2E_BUILD is cargo or nix" >&2; exit 2 ;;
esac

# --- the scratch instance's config ---------------------------------------
REV=$(python3 -c "import json; print(json.load(open('$ROOT/flake.lock'))['nodes']['nixpkgs']['locked']['rev'])")
echo copy-1 >"$H/copy.txt"
echo keep-1 >"$H/keep.txt"
# a copied dir with links inside, one to a file and one to a dir outside it
rm -rf "$H/copydir" && mkdir -p "$H/copydir" "$H/linked/d"
echo linked-1 >"$H/linked/f"
echo linked-d >"$H/linked/d/inner"
ln -s "$H/linked/f" "$H/copydir/f"
ln -s "$H/linked/d" "$H/copydir/d"
printf 'secret-1\n' >"$H/secret"
GH_TOKEN_FILE=${E2E_GITHUB_TOKEN:-$HOME/.config/bento/secrets/github}
GL_TOKEN_FILE=${E2E_GITLAB_TOKEN:-$HOME/.config/bento/secrets/gitlab}
GL_HOST=${E2E_GITLAB_HOST:-gitlab.com}
# a fake host with a fake token (always), one whose token file is missing (a
# warning, not a failed boot), and the real ones when their files are there
printf 'fake-token-1\n' >"$H/fake-token"
GIT="  git.e2e.invalid: $H/fake-token"$'\n'"  missing.e2e.invalid: $H/no-such-token"$'\n'
[ -f "$GH_TOKEN_FILE" ] && GIT+="  github.com: $GH_TOKEN_FILE"$'\n'
[ -f "$GL_TOKEN_FILE" ] && GIT+="  $GL_HOST: $GL_TOKEN_FILE"$'\n'
# a host of each other form: GitHub by its kind, a forge with no CLI
GIT+="  ghe.e2e.invalid: {token: $H/fake-token, kind: github}"$'\n'
GIT+="  gitea.e2e.invalid: {token: $H/fake-token, kind: other}"$'\n'
TOOLS="  hello: github:NixOS/nixpkgs/$REV#hello"$'\n'
if [ "${E2E_FORGES:-}" = 1 ]; then
  TOOLS+="  gh: github:NixOS/nixpkgs/$REV#gh"$'\n'"  glab: github:NixOS/nixpkgs/$REV#glab"$'\n'
fi
# what the home-manager presets add for the agents (nix/home-manager.nix)
A_COPY="" A_ENV="" A_ENVF=""
if [ "${E2E_AGENTS:-}" = 1 ]; then
  CLAUDE_TOKEN=${E2E_CLAUDE_TOKEN:-$HOME/.config/bento/secrets/claude}
  OPENCODE_KEY=${E2E_OPENCODE_KEY:-$HOME/.config/bento/secrets/opencode-key}
  OPENCODE_PROVIDER=${E2E_OPENCODE_PROVIDER:-zai-coding-plan}
  # the provider's env name, as the preset makes it: `zai-coding-plan` → ZAI_CODING_PLAN
  OPENCODE_KEY_VAR=OPENCODE_KEY_$(echo "$OPENCODE_PROVIDER" | tr 'a-z.-' 'A-Z__')
  TOOLS+="  claude: github:NixOS/nixpkgs/$REV#claude-code"$'\n'
  TOOLS+="  opencode: github:NixOS/nixpkgs/$REV#opencode"$'\n'
  echo '{"permissions":{"defaultMode":"bypassPermissions"},"skipDangerousModePermissionPrompt":true}' >"$H/claude-managed.json"
  echo '{"hasCompletedOnboarding":true}' >"$H/claude-state.json"
  python3 -c 'import json, sys
c = {"$schema": "https://opencode.ai/config.json", "permission": {"*": "allow"},
     "provider": {sys.argv[1]: {"options": {"apiKey": "{env:%s}" % sys.argv[2]}}}}
if sys.argv[3]: c["model"] = sys.argv[3]
print(json.dumps(c))' "$OPENCODE_PROVIDER" "$OPENCODE_KEY_VAR" "${E2E_OPENCODE_MODEL:-}" >"$H/opencode-box.json"
  A_COPY+="  - {guest: /etc/claude-code/managed-settings.json, host: $H/claude-managed.json}"$'\n'
  A_COPY+="  - {guest: /etc/opencode-bento/opencode.json, host: $H/opencode-box.json}"$'\n'
  A_COPY+="  - {guest: ~/.claude/.claude.json, host: $H/claude-state.json, if_missing: true}"$'\n'
  A_ENV+="  CLAUDE_CONFIG_DIR: $HOME/.claude"$'\n'"  CLAUDE_CODE_SANDBOXED: \"1\""$'\n'
  A_ENV+="  OPENCODE_CONFIG: /etc/opencode-bento/opencode.json"$'\n'
  A_ENVF+="  CLAUDE_CODE_OAUTH_TOKEN: $CLAUDE_TOKEN"$'\n'"  CLAUDE_ACCOUNT_E2E_TOKEN: $CLAUDE_TOKEN"$'\n'
  A_ENVF+="  $OPENCODE_KEY_VAR: $OPENCODE_KEY"$'\n'
fi
# write_config [<env lines> [<git lines> [<channel lines>]]]
write_config() {
  cat >"$BH/config.yaml" <<EOF
instance: {prefix: p0-, loopback: $NET}
disk_gib: 8
channels:
  e2e: {socket: $H/echo.sock}
${3:-}
tools:
$TOOLS
copy:
  - {guest: /etc/e2e-copy, host: $H/copy.txt}
  - {guest: /etc/e2e-keep, host: $H/keep.txt, if_missing: true}
  - {guest: /etc/e2e-copydir, host: $H/copydir}
$A_COPY
env:
  E2E_ENV: one
$A_ENV
${1:-}
env_files:
  E2E_SECRET: $H/secret
$A_ENVF
git:
$GIT
${2:-}
EOF
}
write_config

# the channel's host side: an echo server
cat >"$H/echo.py" <<'EOF'
import os, socket, sys, threading
p = sys.argv[1]
try: os.unlink(p)
except FileNotFoundError: pass
s = socket.socket(socket.AF_UNIX); s.bind(p); s.listen(64)
def serve(c):
    with c:
        while True:
            b = c.recv(1 << 16)
            if not b: return
            c.sendall(b)
while True:
    c, _ = s.accept()
    threading.Thread(target=serve, args=(c,), daemon=True).start()
EOF
python3 "$H/echo.py" "$H/echo.sock" &
PIDS+=($!)

# --- the box ---------------------------------------------------------------
if [ -n "$FULL" ]; then bento rm --force p0-a >/dev/null 2>&1; fi
if [ -e "$BH/boxes/p0-a/box.json" ]; then
  section "setup: start the kept box"
  expect_code "start p0-a" 0 bento start p0-a
else
  section "setup: create the box"
  # the record is the box: a create that is killed leaves a box, which start
  # finishes
  "$B" create p0-a </dev/null >/dev/null 2>&1 &
  CREATE_PID=$!
  sleep 3
  kill -9 $CREATE_PID 2>/dev/null; wait $CREATE_PID 2>/dev/null
  check "a killed create leaves a box" sh -c "'$B' ls --json | grep -Eq '\"name\":\"p0-a\",\"state\":\"(running|stopped)\"'"
  expect_code "... which start finishes" 0 bento start p0-a
  check "a fresh box builds its tools in itself" grep -q "building tool hello" "$H/last.err"
fi
state_is running || { bad "the box doesn't run: no section can"; exit 1; }

s_cli() {
  expect_code "a bad name is 120" 120 bento create Bad_Name
  expect_code "no such box is 121" 121 bento exec p0-none -- true
  expect_code "create of an existing name is 123" 123 bento create p0-a
}

s_box() {
  check "the box's /nix is its data disk's store" sh -c "'$B' exec p0-a -- findmnt -n -o SOURCE --mountpoint /nix </dev/null | grep -q '\[/nix\]\$'"
  check "... served by its own nix-daemon" sh -c "'$B' exec p0-a -- nix store info </dev/null 2>&1 | grep -q 'Store URL: daemon'"
  check "... which builds" sh -c "'$B' exec p0-a -- nix build --no-link --print-out-paths --impure --expr 'derivation { name = \"e2e\"; system = builtins.currentSystem; builder = \"/bin/sh\"; args = [\"-c\" \"echo \$RANDOM > \$out\"]; }' </dev/null >/dev/null 2>&1"
  check "ls shows p0-a running" state_is running
  check "tools: on PATH" sh -c "'$B' exec p0-a -- hello </dev/null | grep -q 'Hello, world'"
  check "copy: links inside a dir are followed" test "$(out_of p0-a -- sh -c 'test ! -L /etc/e2e-copydir/f && test ! -L /etc/e2e-copydir/d && cat /etc/e2e-copydir/f /etc/e2e-copydir/d/inner')" = "linked-1
linked-d"
}

s_exec() {
  head -c 16777216 /dev/urandom >"$H/blob"
  check "exec -i --no-start: 16 MiB of stdin and stdout exact" \
    sh -c "'$B' exec p0-a -i --no-start -- cat <'$H/blob' | cmp -s - '$H/blob'"
  check "stderr is byte-exact too" \
    sh -c "'$B' exec p0-a -i -- sh -c 'cat >&2' <'$H/blob' 2>&1 >/dev/null | cmp -s - '$H/blob'"
  check "without -i stdin is empty" test "$(echo hi | "$B" exec p0-a -- sh -c 'cat | wc -c' 2>/dev/null)" = 0
  expect_code "the command's exit code" 7 bx p0-a -- sh -c 'exit 7'
  expect_code "a signal is 128+n" 137 bx p0-a -- sh -c 'kill -9 $$'
  expect_code "not found is 127" 127 bx p0-a -- no-such-command-e2e
  expect_code "-w relative is 120" 120 bx p0-a -w rel -- true
  expect_code "-w missing is 125" 125 bx p0-a -w /no/such/dir -- true
  check "-w sets the dir" test "$(out_of p0-a -w /etc -- pwd)" = /etc
  check "the default dir is /workspace" test "$(out_of p0-a -- pwd)" = /workspace
  expect_code "-t without a terminal is 120" 120 bx p0-a -t -- true
  expect_code "-e of bento's own name is 120" 120 bx p0-a -e HOME=/ -- true
  check "global env" test "$(out_of p0-a -- printenv E2E_ENV)" = one
  check "env_files, trailing newline dropped" test "$(out_of p0-a -- printenv E2E_SECRET)" = secret-1
  check "-e wins" test "$(out_of p0-a -e E2E_ENV=two -- printenv E2E_ENV)" = two
  check "-e wins over env_files" test "$(out_of p0-a -e E2E_SECRET=from-e -- printenv E2E_SECRET)" = from-e
  check "HOME is the host's" test "$(out_of p0-a -- printenv HOME)" = "$HOME"
  mv "$H/secret" "$H/secret.away"
  expect_code "an unreadable env_files file: the command runs, the variable unset" 0 bx p0-a -- sh -c 'test -z "${E2E_SECRET+x}"'
  check "... with a warning" grep -q 'warning: env_files.E2E_SECRET: .*E2E_SECRET is not set' "$H/last.err"
  mv "$H/secret.away" "$H/secret"

  # the caller drops: SIGHUP reaches the command
  "$B" exec p0-a -- sh -c 'trap "echo hup > /workspace/hup; exit 0" HUP; rm -f /workspace/hup; while :; do sleep 0.1; done' </dev/null >/dev/null 2>&1 &
  EXEC_PID=$!
  sleep 3
  kill -9 $EXEC_PID 2>/dev/null; wait $EXEC_PID 2>/dev/null
  sleep 2
  check "a dropped connection hangs up the command" test "$(out_of p0-a -- cat /workspace/hup)" = hup
}

# The data disk across stop, start and a recreate; with them, what a boot
# copies in.
s_disk() {
  write_config
  bx p0-a -- sh -c 'echo w > /workspace/w; echo h > ~/h; echo r > /etc/rootfs-marker' >/dev/null 2>&1
  bx p0-a -- sh -c 'echo copy-edited > /etc/e2e-copy; rm -f /etc/e2e-keep' >/dev/null 2>&1
  expect_code "stop" 0 bento stop p0-a
  expect_code "stop of a stopped box is 0" 0 bento stop p0-a
  check "ls shows p0-a stopped" state_is stopped
  expect_code "exec --no-start on a stopped box is 122" 122 bx p0-a --no-start -- true
  expect_code "start" 0 bento start p0-a
  check "a missing git token file is a warning" grep -q 'warning: git.missing.e2e.invalid' "$H/last.err"
  check "after stop/start: workspace, HOME" test "$(out_of p0-a -- sh -c 'cat /workspace/w ~/h')" = "w
h"
  check "after stop/start: the rootfs stays" test "$(out_of p0-a -- cat /etc/rootfs-marker)" = r
  check "copy: copied again at boot" test "$(out_of p0-a -- cat /etc/e2e-copy)" = copy-1
  check "copy if_missing: copied in" test "$(out_of p0-a -- cat /etc/e2e-keep)" = keep-1
  bx p0-a -- sh -c 'echo keep-edited > /etc/e2e-keep' >/dev/null 2>&1
  echo keep-2 >"$H/keep.txt"

  write_config "  E2E_ENV2: x"
  check "a changed env applies at the next exec, without a restart" test "$(out_of p0-a -- printenv E2E_ENV2)" = x
  expect_code "restart after a changed env" 0 bento restart p0-a
  check "... without a recreate: the rootfs stays" test "$(out_of p0-a -- cat /etc/rootfs-marker)" = r
  check "copy if_missing: the box's version stays" test "$(out_of p0-a -- cat /etc/e2e-keep)" = keep-edited
  KEEP=$(out_of p0-a -- sh -c 'echo e2e-keep > /tmp/keep && nix store add-file /tmp/keep')
  write_config "  E2E_ENV2: x" "  git2.e2e.invalid: $H/fake-token"
  expect_code "restart with a new git host" 0 bento restart p0-a
  check "... without a recreate" test "$(out_of p0-a -- cat /etc/rootfs-marker)" = r
  check "... its token is there" sh -c "printf 'protocol=https\nhost=git2.e2e.invalid\n\n' | '$B' exec p0-a -i -- git credential fill 2>/dev/null | grep -qx password=fake-token-1"
  write_config "  E2E_ENV2: x" "" "  e2e2: {socket: $H/echo.sock}"
  expect_code "a changed spec (a new channel) recreates" 0 bento restart p0-a
  check "... said so" grep -q "recreating (its spec changed" "$H/last.err"
  check "... and nothing was rebuilt" sh -c "! grep -q building '$H/last.err'"
  check "after a recreate: workspace, HOME" test "$(out_of p0-a -- sh -c 'cat /workspace/w ~/h')" = "w
h"
  expect_code "after a recreate: the rootfs is reset" 1 bx p0-a -- test -e /etc/rootfs-marker
  check "after a recreate: the new spec" bx p0-a -- test -S /run/bento/e2e2.sock
  check "after a recreate: the store stays" sh -c "test -n '$KEEP' && '$B' exec p0-a -- nix path-info '$KEEP' </dev/null >/dev/null 2>&1"
  # the config every section starts from (the box's spec follows at its next boot)
  write_config
}

s_enter() {
  bento stop p0-a >/dev/null 2>&1
  check "enter starts a stopped box" bash -c "printf 'echo entered-\$((40+2))\nexit\n' | in_pty '$B enter p0-a' | grep -q entered-42"
  "$B" exec p0-a -- sleep 1000 </dev/null >/dev/null 2>&1 &
  EXEC_PID=$!
  sleep 2
  bento stop p0-a >/dev/null 2>&1
  wait $EXEC_PID
  code=$?
  if [ $code = 129 ] || [ $code = 137 ]; then ok "stop ends a running exec with 128+n ($code)"; else bad "stop under an exec: exit $code"; fi
  bento start p0-a >/dev/null 2>&1
  # a box that runs but hasn't booted (what a killed boot leaves): exec boots it
  bx p0-a -- rm /var/run/bento >/dev/null 2>&1
  check "cell ls of a box that hasn't booted: as of a stopped one" sh -c "! '$B' cell ls p0-a | grep -q '  up  '"
  expect_code "exec in a running box that hasn't booted boots it first" 0 bx p0-a --no-start -- true
}

s_channels() {
  # in the box: N clients, 16 MiB each way, no half-close
  cat >"$H/client.py" <<'EOF'
import hashlib, os, socket, sys, threading
N = 16 << 20
def one(i, res):
    data = os.urandom(N)
    s = socket.socket(socket.AF_UNIX); s.connect("/run/bento/e2e.sock")
    t = threading.Thread(target=s.sendall, args=(data,)); t.start()
    got = bytearray()
    while len(got) < N:
        b = s.recv(1 << 20)
        if not b: break
        got += b
    t.join(); s.close()
    res[i] = bytes(got) == data
n = int(sys.argv[1]); res = [False] * n
ts = [threading.Thread(target=one, args=(i, res)) for i in range(n)]
[t.start() for t in ts]; [t.join() for t in ts]
print(sum(res)); sys.exit(0 if all(res) else 1)
EOF
  check "a channel: 16 MiB each way, 8 clients" sh -c "'$B' exec p0-a -i -- python3 - 8 <'$H/client.py' >/dev/null 2>&1"
  bento restart p0-a >/dev/null 2>&1
  check "a channel after a restart" sh -c "'$B' exec p0-a -i -- python3 - 1 <'$H/client.py' >/dev/null 2>&1"
  kill "${PIDS[0]}" 2>/dev/null
  sleep 0.5
  check "no host listener: EOF before any reply" sh -c "'$B' exec p0-a -- python3 -c '
import socket; s=socket.socket(socket.AF_UNIX); s.connect(\"/run/bento/e2e.sock\"); s.sendall(b\"x\"); print(repr(s.recv(10)))' 2>/dev/null | grep -qx \"b''\""
  python3 "$H/echo.py" "$H/echo.sock" &
  PIDS[0]=$!
}

s_cells() {
  for c in one two; do bento cell rm p0-a $c --force >/dev/null 2>&1; done
  expect_code "cell create one" 0 bento cell create p0-a one -e CELLVAR=c1
  expect_code "cell create two" 0 bento cell create p0-a two
  expect_code "cell create of an existing cell is 123" 123 bento cell create p0-a one
  expect_code "cell create in a missing box is 121" 121 bento cell create p0-none one
  expect_code "cell create with a bad name is 120" 120 bento cell create p0-a Bad_Name
  expect_code "exec --cell of a missing cell is 121" 121 cx p0-a nope -- true
  check "... the message names the cell" grep -q "no cell 'nope' in box 'p0-a'" "$H/last.err"
  check "cell ls --json" sh -c "'$B' cell ls p0-a --json | grep -q '{\"name\":\"one\",\"dir\":\"/workspace/one\",\"state\":\"up\"},{\"name\":\"two\",\"dir\":\"/workspace/two\",\"state\":\"up\"}'"
  expect_code "cell ls of a missing box is 121" 121 bento cell ls p0-none
  check "exec --cell: the cell's dir" test "$(cell_out p0-a one -- pwd)" = /workspace/one
  check "exec --cell -w relative: under the cell's dir" sh -c "'$B' exec p0-a --cell one -- mkdir -p sub </dev/null && test \"\$('$B' exec p0-a --cell one -w sub -- pwd </dev/null)\" = /workspace/one/sub"
  check "exec --cell: env of the box, the cell, then -e" test "$(cell_out p0-a one -e E2E_ENV=x -- sh -c 'echo $E2E_ENV $CELLVAR $BENTO_CELL $DOCKER_HOST')" = "x c1 one unix:///var/run/cells/one/docker.sock"
  check "exec --cell: the cell's own network namespace" sh -c "test \"\$('$B' exec p0-a --cell one -- readlink /proc/self/ns/net </dev/null)\" != \"\$('$B' exec p0-a -- readlink /proc/self/ns/net </dev/null)\""
  check "exec --cell: the cell's own cgroup" test "$(cell_out p0-a one -- cat /proc/self/cgroup)" = 0::/cell-one/user
  check "enter --cell: bash in the cell's dir" bash -c "printf 'echo in-\$BENTO_CELL-\$PWD\nexit\n' | in_pty '$B enter p0-a --cell two' | grep -q in-two-/workspace/two"
  expect_code "exec without --cell: the box's own namespace, as before" 0 bx p0-a -- sh -c 'test -z "$BENTO_CELL" && test "$(pwd)" = /workspace'
  for c in one two; do
    check "$c: HTTPS out" sh -c "'$B' exec p0-a --cell $c -- curl -sS -o /dev/null -w '%{http_code}' https://cache.nixos.org/nix-cache-info </dev/null 2>/dev/null | grep -qx 200"
    check "$c: DNS" sh -c "'$B' exec p0-a --cell $c -- python3 -c 'import socket; socket.gethostbyname(\"example.org\")' </dev/null"
  done
  # the same loopback-only port in both
  for c in one two; do
    bx p0-a -- sh -c "mkdir -p /bento/data/e2e-web-$c && echo served-by-$c > /bento/data/e2e-web-$c/index.html" >/dev/null 2>&1
    cx p0-a $c -- sh -c "setsid -f python3 -m http.server 5173 --bind 127.0.0.1 --directory /bento/data/e2e-web-$c >/dev/null 2>&1" >/dev/null 2>&1
  done
  sleep 1
  for c in one two; do
    check "$c: its own 127.0.0.1:5173" test "$(cell_out p0-a $c -- curl -sS http://127.0.0.1:5173/)" = served-by-$c
  done
  check "the box's namespace doesn't see a cell's loopback" sh -c "! '$B' exec p0-a -- curl -sS -m 2 http://127.0.0.1:5173/ </dev/null >/dev/null 2>&1"
  # docker per cell: the same published port in both
  check "a cell nobody used docker in runs no dockerd" sh -c "! '$B' exec p0-a -- pgrep -x dockerd </dev/null >/dev/null 2>&1"
  # as testcontainers does: the socket itself, no docker CLI
  check "two: the first connection to its socket starts its dockerd" test "$(cell_out p0-a two -- sh -c 'curl -sS -m 30 --unix-socket "${DOCKER_HOST#unix://}" http://d/_ping')" = OK
  check "... its own" has_dockerd two
  check "... and no other" no_dockerd one
  for c in one two; do
    expect_code "$c: docker starts on first use" 0 cx p0-a $c -- docker info
    expect_code "$c: a container with -p 8080:80" 0 cx p0-a $c -- sh -c "docker rm -f web >/dev/null 2>&1; docker run -d --name web --restart unless-stopped -p 8080:80 -v /bento/data/e2e-web-$c:/usr/share/nginx/html:ro nginx:alpine"
  done
  sleep 2
  for c in one two; do
    check "$c: its own container on 127.0.0.1:8080" test "$(cell_out p0-a $c -- curl -sS -m 5 http://127.0.0.1:8080/)" = served-by-$c
    check "$c: DNS and HTTPS from a container" sh -c "'$B' exec p0-a --cell $c -- docker run --rm alpine:3 sh -c 'wget -qO- https://cache.nixos.org/nix-cache-info' </dev/null 2>/dev/null | grep -q StoreDir"
  done
  # stop: one's processes go, two's stay; the cell is usable at once
  cx p0-a one -- sh -c 'setsid -f sleep 1000 >/dev/null 2>&1' >/dev/null 2>&1
  cx p0-a two -- sh -c 'setsid -f sleep 1001 >/dev/null 2>&1' >/dev/null 2>&1
  expect_code "cell rm without --force refuses while processes run" 125 bento cell rm p0-a one
  expect_code "cell stop" 0 bento cell stop p0-a one
  check "... one's processes are gone" sh -c "! '$B' exec p0-a -- pgrep -f '[s]leep 1000|[h]ttp.server 5173 --bind 127.0.0.1 --directory /bento/data/e2e-web-one' </dev/null >/dev/null 2>&1"
  check "... and its dockerd" no_dockerd one
  check "... two's stay" sh -c "'$B' exec p0-a -- pgrep -f '[s]leep 1001' </dev/null >/dev/null && test \"\$('$B' exec p0-a --cell two -- curl -sS http://127.0.0.1:8080/ </dev/null)\" = served-by-two"
  check "... one works again at once (its docker too)" test "$(cell_out p0-a one -- sh -c 'docker image ls -q nginx:alpine | wc -l')" = 1
  cx p0-a one -- docker start web >/dev/null 2>&1
  check "... only its container runs in it" sh -c "test \"\$('$B' exec p0-a --cell one -- docker ps -q </dev/null | wc -l | tr -d ' ')\" = 1"
  expect_code "cell rm without --force refuses while containers run" 125 bento cell rm p0-a one
  check "... naming them" grep -q "containers run in cell 'one'" "$H/last.err"
  expect_code "cell stop of a missing cell is 121" 121 bento cell stop p0-a nope
  # a container with --network host lives in the cell's namespace: cell stop
  # leaves it to its dockerd (SIGTERM), never hangs it up
  cx p0-a one -- sh -c "docker rm -f hostnet >/dev/null 2>&1; mkdir -p /bento/data/e2e-hostnet && rm -f /bento/data/e2e-hostnet/got &&
    docker run -d --name hostnet --network host -v /bento/data/e2e-hostnet:/m alpine:3 sh -c 'trap \"echo hup > /m/got; exit 0\" HUP; trap \"echo term > /m/got; exit 0\" TERM; while :; do sleep 0.2; done'" >/dev/null 2>&1
  # a dockerd that died: its socket refuses until the cell is entered again
  bx p0-a -- sh -c 'kill -9 "$(cat /var/run/cells/two/docker.pid)"' >/dev/null 2>&1
  expect_code "after a cell's dockerd died: its next exec starts docker again" 0 cx p0-a two -- docker info
  cx p0-a two -- docker start web >/dev/null 2>&1
  expect_code "cell stop with a --network host container" 0 bento cell stop p0-a one
  check "... it got SIGTERM from its dockerd, not SIGHUP" test "$(out_of p0-a -- cat /bento/data/e2e-hostnet/got)" = term
  cx p0-a one -- docker rm -f hostnet >/dev/null 2>&1
  # a restart: each cell's dockerd stops its containers properly first; both
  # cells come back, and their containers with a restart policy by themselves
  for c in one two; do
    cx p0-a $c -- sh -c "docker rm -f term >/dev/null 2>&1; mkdir -p /bento/data/e2e-term-$c && rm -f /bento/data/e2e-term-$c/got &&
      docker run -d --name term -v /bento/data/e2e-term-$c:/m alpine:3 sh -c 'trap \"echo term > /m/got; exit 0\" TERM; while :; do sleep 0.2; done'" >/dev/null 2>&1
  done
  expect_code "restart with cells" 0 bento restart p0-a
  check "after a restart: both cells" sh -c "'$B' cell ls p0-a | tr '\n' ' ' | grep -q 'one  up  /workspace/one two  up  /workspace/two '"
  for c in one two; do
    check "before the stop: $c's containers got SIGTERM from its dockerd" test "$(out_of p0-a -- cat /bento/data/e2e-term-$c/got)" = term
    # nothing touched the cell's docker yet: its dockerd came up at boot
    check "after a restart: $c's container with a restart policy" test "$(cell_out p0-a $c -- curl -sS -m 10 --retry 10 --retry-all-errors http://127.0.0.1:8080/)" = served-by-$c
    check "after a restart: $c's images" test "$(cell_out p0-a $c -- sh -c 'docker image ls -q nginx:alpine | wc -l')" = 1
    check "after a restart: $c's DNS and HTTPS" sh -c "'$B' exec p0-a --cell $c -- curl -sS -o /dev/null -w '%{http_code}' https://cache.nixos.org/nix-cache-info </dev/null 2>/dev/null | grep -qx 200"
  done
  expect_code "stop the box" 0 bento stop p0-a
  check "cell ls of a stopped box: its cells down, without booting it" sh -c "'$B' cell ls p0-a --json | grep -q '{\"name\":\"one\",\"dir\":\"/workspace/one\",\"state\":\"down\"},{\"name\":\"two\",\"dir\":\"/workspace/two\",\"state\":\"down\"}' && '$B' ls --json | grep -q '\"name\":\"p0-a\",\"state\":\"stopped\"'"
  check "... in plain text" sh -c "'$B' cell ls p0-a | tr '\n' ' ' | grep -q 'one  down  /workspace/one two  down  /workspace/two '"
  expect_code "cell stop on a stopped box: 0" 0 bento cell stop p0-a one
  check "... without booting it" state_is stopped
  bento start p0-a >/dev/null 2>&1
  # rm: everything of one goes, two stays; right after a boot, while one's
  # dockerd may still be starting
  expect_code "cell rm --force" 0 bento cell rm p0-a one --force
  check "... its docker too" sh -c "! '$B' exec p0-a -- pgrep -f '[d]ockerd --data-root /bento/data/cells/one/' </dev/null >/dev/null"
  check "... its dir, record, docker data and namespace are gone" sh -c "'$B' exec p0-a -- sh -c 'test ! -e /workspace/one && test ! -e /bento/data/cells/one && test ! -e /var/run/netns/one && test ! -e /var/run/cells/one' </dev/null"
  check "... cell ls shows it no more" sh -c "'$B' cell ls p0-a | grep -q '^two  up' && ! '$B' cell ls p0-a | grep -q '^one '"
  check "... two still serves" test "$(cell_out p0-a two -- curl -sS -m 10 --retry 10 --retry-all-errors http://127.0.0.1:8080/)" = served-by-two
  expect_code "cell rm of a missing cell is 121" 121 bento cell rm p0-a one
  expect_code "cell rm --force of a missing cell is 0" 0 bento cell rm p0-a one --force
  expect_code "a new cell gets a fresh dir" 0 bento cell create p0-a one
  check "... empty" test "$(cell_out p0-a one -- sh -c 'ls -A | wc -l')" = 0
}

s_proxy() {
  IP=$(python3 -c "import json; print(json.load(open('$BH/boxes/p0-a/box.json'))['ip'])")
  P=7080 # the proxy's port, a constant
  # its three cells, with nothing running in them; e2e-stew-k3fq never uses docker
  bento cell rm p0-a e2e-stew-k3fq --force >/dev/null 2>&1
  for c in one two e2e-stew-k3fq; do
    bento cell create p0-a $c >/dev/null 2>&1
    bento cell stop p0-a $c >/dev/null 2>&1
    cx p0-a $c -- sh -c "echo served-by-$c > index.html && setsid -f python3 -m http.server 5173 --bind 127.0.0.1 >/dev/null 2>&1" >/dev/null 2>&1
  done
  bx p0-a -- sh -c "mkdir -p /bento/data/e2e-web-two && echo served-by-two > /bento/data/e2e-web-two/index.html" >/dev/null 2>&1
  expect_code "two: a container with -p 8080:80" 0 cx p0-a two -- sh -c "docker rm -f web >/dev/null 2>&1; docker run -d --name web --restart unless-stopped -p 8080:80 -v /bento/data/e2e-web-two:/usr/share/nginx/html:ro nginx:alpine"
  # one port on IPv4 and IPv6 at once
  cx p0-a one -- sh -c "mkdir -p api && echo api-of-one > api/index.html &&
    setsid -f python3 -m http.server 5175 --bind 127.0.0.1 --directory api >/dev/null 2>&1 &&
    setsid -f python3 -m http.server 5175 --bind ::1 --directory api >/dev/null 2>&1" >/dev/null 2>&1
  sleep 2
  hcurl() { curl -sS -m 10 --resolve "$1:$P:$IP" "http://$1:$P/" 2>&1; }  # from the host, as a resolver rule would
  hcode() { curl -s -m 10 -o /dev/null -w '%{http_code}' --resolve "$1:$P:$IP" "http://$1:$P/"; }
  for c in one two; do
    check "host: 5173.$c.stew reaches $c" test "$(hcurl 5173.$c.stew)" = served-by-$c
  done
  check "host: 8080.two.stew reaches two's container (docker -p in the cell)" test "$(hcurl 8080.two.stew)" = served-by-two
  check "host: a whole cell name" test "$(hcurl 5173.e2e-stew-k3fq.stew)" = served-by-e2e-stew-k3fq
  check "host: no short form of a cell name" test "$(hcode 5173.k3fq.stew)" = 404
  check "host: 5175.one.stew" test "$(hcurl 5175.one.stew)" = api-of-one
  for h in nope.stew 5173.nope.stew one.stew web.one.stew 5173.app.one.stew; do
    check "an unknown name is a 404 ($h)" test "$(hcode $h)" = 404
  done
  check "a dead port is a 502" test "$(hcode 5999.one.stew)" = 502
  check "inside a cell: another cell's URL" test "$(cell_out p0-a one -- curl -sS -m 10 http://5173.two.stew:$P/)" = served-by-two
  check "inside a cell: its own URL" test "$(cell_out p0-a two -- curl -sS -m 10 http://5173.two.stew:$P/)" = served-by-two
  check "inside the box's own namespace" test "$(out_of p0-a -- curl -sS -m 10 http://5173.e2e-stew-k3fq.stew:$P/)" = served-by-e2e-stew-k3fq
  check "from a container in a cell" test "$(cell_out p0-a two -- docker run --rm alpine:3 wget -qO- http://5173.one.stew:$P/)" = served-by-one
  check "from a container in a cell, to its own cell" test "$(cell_out p0-a two -- docker run --rm alpine:3 wget -qO- http://5173.two.stew:$P/)" = served-by-two
  check "cell ports --json: what listens, a port on IPv4 and IPv6 once" test "$("$B" cell ports p0-a one --json)" = '[{"port":5173,"url":"http://5173.one.stew:7080/"},{"port":5175,"url":"http://5175.one.stew:7080/"}]'
  check "... in plain text" test "$("$B" cell ports p0-a one)" = " 5173  http://5173.one.stew:7080/
 5175  http://5175.one.stew:7080/"
  check "... a container's published port too" sh -c "'$B' cell ports p0-a two --json | grep -q '{\"port\":5173,\"url\":\"http://5173.two.stew:7080/\"},.*{\"port\":8080,\"url\":\"http://8080.two.stew:7080/\"}'"
  # url_port: the host's URLs only; the proxy stays on 7080
  write_config && echo "url_port: 80" >>"$BH/config.yaml"
  check "url_port 80: the host's URLs carry no port" test "$("$B" cell ports p0-a one)" = " 5173  http://5173.one.stew/
 5175  http://5175.one.stew/"
  check "... the box's own URLs still carry 7080" sh -c "'$B' exec p0-a -- bento-cell ports one </dev/null | grep -qx '5173 http://5173.one.stew:7080/'"
  write_config
  expect_code "cell ports of a missing cell is 121" 121 bento cell ports p0-a nope
  expect_code "cell ports of a missing box is 121" 121 bento cell ports p0-none one
  expect_code "restart" 0 bento restart p0-a
  check "after a restart: the proxy is published again" test "$(curl -sf -m 10 --retry 10 --retry-all-errors --resolve 8080.two.stew:$P:$IP http://8080.two.stew:$P/ 2>/dev/null)" = served-by-two
  check "after a restart: the dockerd of a cell with docker data" has_dockerd two
  check "... a cell that never used docker has none" no_dockerd e2e-stew-k3fq
  # a pinned address: the box moves to it at its next boot; no other box gets it
  PIN=$(python3 -c 'import ipaddress, sys; h = list(ipaddress.ip_network(sys.argv[1]).hosts()); print(h[9] if str(h[9]) != sys.argv[2] else h[10])' "$NET" "$IP")
  write_config && printf 'boxes:\n  p0-a: {ip: %s}\n  p0-pinned: {ip: %s}\n' "$PIN" "$IP" >>"$BH/config.yaml"
  expect_code "a create whose pin another box holds is refused" 125 bento create p0-pinned
  check "... naming that box, making nothing" sh -c "grep -q \"box 'p0-a' has that address\" '$H/last.err' && test ! -e '$BH/boxes/p0-pinned'"
  expect_code "restart with a pin" 0 bento restart p0-a
  check "... the record has the pin" test "$(python3 -c "import json; print(json.load(open('$BH/boxes/p0-a/box.json'))['ip'])")" = "$PIN"
  check "... the proxy is published there" test "$(curl -sf -m 10 --retry 10 --retry-all-errors --resolve 8080.two.stew:$P:$PIN http://8080.two.stew:$P/ 2>/dev/null)" = served-by-two
  check "... and no more on the old address" sh -c "! curl -s -m 3 --resolve 8080.two.stew:$P:$IP http://8080.two.stew:$P/ >/dev/null"
  write_config
  expect_code "stop the box" 0 bento stop p0-a
  check "cell ports of a stopped box: empty, without booting it" sh -c "test \"\$('$B' cell ports p0-a one --json)\" = '[]' && '$B' ls --json | grep -q '\"name\":\"p0-a\",\"state\":\"stopped\"'"
  check "cell ls of a stopped box: cell create and cell rm kept its record" test "$("$B" cell ls p0-a)" = "e2e-stew-k3fq  down  /workspace/e2e-stew-k3fq
one  down  /workspace/one
two  down  /workspace/two"
  bento start p0-a >/dev/null 2>&1
}

s_git() {
  cred() { # <host>: the box's credential helper's answer
    printf 'protocol=https\nhost=%s\n\n' "$1" | "$B" exec p0-a -i -- git credential fill 2>/dev/null
  }
  check "git: the helper answers with the token file" \
    test "$(cred git.e2e.invalid)" = "protocol=https
host=git.e2e.invalid
username=oauth2
password=fake-token-1"
  check "git: no answer for a host whose token file is missing" \
    sh -c "! printf 'protocol=https\nhost=missing.e2e.invalid\n\n' | '$B' exec p0-a -i -e GIT_TERMINAL_PROMPT=0 -- git credential fill >/dev/null 2>&1"
  # a real token: compared by hash, never printed
  pw_hash() { sed -n 's/^password=//p' | tr -d '\n' | sha256sum; }
  for hf in "github.com $GH_TOKEN_FILE" "$GL_HOST $GL_TOKEN_FILE"; do
    set -- $hf
    if [ -f "$2" ]; then
      check "git: $1's helper gives the token in its file" \
        test "$(cred "$1" | pw_hash)" = "$(printf 'password=%s\n' "$(cat "$2")" | pw_hash)"
    else
      skip "git: $1's helper ($2 missing)"
    fi
  done
  # gh's and glab's configs, from the tokens by each host's kind
  check "git: glab's config has the gitlab hosts, mode 0600" \
    bx p0-a -- sh -c 'c=$GLAB_CONFIG_DIR/config.yml; [ "$(stat -c %a "$c")" = 600 ] && grep -q "^  git.e2e.invalid:" "$c" && grep -q "api_host: git.e2e.invalid" "$c" && ! grep -q "ghe\.e2e\|gitea\|missing\.e2e" "$c"'
  check "git: gh's hosts.yml has the github hosts, mode 0600" \
    bx p0-a -- sh -c 'c=$GH_CONFIG_DIR/hosts.yml; [ "$(stat -c %a "$c")" = 600 ] && grep -q "^ghe.e2e.invalid:" "$c" && grep -q "oauth_token: fake-token-1$" "$c" && ! grep -q "gitea" "$c" && grep -qx "version: \"1\"" "$GH_CONFIG_DIR/config.yml"'
  check "git: a github-kind host's username is x-access-token" \
    sh -c "cred() { printf 'protocol=https\nhost=%s\n\n' \"\$1\" | '$B' exec p0-a -i -- git credential fill 2>/dev/null; }; cred ghe.e2e.invalid | grep -qx username=x-access-token"
  if [ "${E2E_FORGES:-}" = 1 ]; then
    if [ -f "$GH_TOKEN_FILE" ]; then
      expect_code "gh: api user, with the token from git" 0 bx p0-a -- gh api user
    else
      skip "gh api user ($GH_TOKEN_FILE missing)"
    fi
    if [ -f "$GL_TOKEN_FILE" ]; then
      expect_code "glab: api ${E2E_GITLAB_API:-user} on $GL_HOST, with the token from git" 0 bx p0-a -- glab api --hostname "$GL_HOST" "${E2E_GITLAB_API:-user}"
    else
      skip "glab api user ($GL_TOKEN_FILE missing)"
    fi
  else
    skip "gh and glab API calls (E2E_FORGES=1)"
  fi
  gitpush() { # <repo url> <what>
    bx p0-a -- sh -c 'cd /workspace && rm -rf gp && git clone -q "$1" gp && cd gp && git checkout -q -b "$2" && git -c user.name=bento-e2e -c user.email=e2e@bento commit -q --allow-empty -m "bento e2e" && git push -q origin "$2" && git push -q origin --delete "$2"' sh "$1" "bento-e2e-$$"
  }
  if [ -n "${E2E_GITHUB_REPO:-}" ] && [ -f "$GH_TOKEN_FILE" ]; then
    expect_code "GitHub: clone, push a branch, delete it" 0 gitpush "$E2E_GITHUB_REPO"
  else
    skip "GitHub clone and push (E2E_GITHUB_REPO and $GH_TOKEN_FILE)"
  fi
  if [ -n "${E2E_GITLAB_REPO:-}" ] && [ -f "$GL_TOKEN_FILE" ]; then
    expect_code "GitLab: clone, push a branch, delete it" 0 gitpush "$E2E_GITLAB_REPO"
  else
    skip "GitLab clone and push (E2E_GITLAB_REPO and $GL_TOKEN_FILE)"
  fi
}

s_agents() {
  if [ "${E2E_AGENTS:-}" != 1 ]; then
    skip "claude and opencode as tools (E2E_AGENTS=1)"
    return
  fi
  check "the presets' account and key variables" bx p0-a -- sh -c "test -n \"\$CLAUDE_ACCOUNT_E2E_TOKEN\" && test -n \"\$$OPENCODE_KEY_VAR\""
  expect_code "claude runs" 0 bx p0-a -- claude --version
  expect_code "opencode runs" 0 bx p0-a -- opencode --version
  # unprompted: without the permission settings the shell command is denied
  bx p0-a -- rm -f /workspace/claude-ran /workspace/opencode-ran
  bx p0-a -- timeout 300 claude -p "Use the Bash tool to run exactly this command: touch /workspace/claude-ran . Then reply done." >"$H/claude.out" 2>&1
  check "claude runs a shell command without a permission prompt" bx p0-a -- test -e /workspace/claude-ran
  # a fresh HOME has no models cache: the first run looks the model up in the
  # bundled snapshot (older than models.dev) and fails on a newer model
  bx p0-a -- timeout 120 opencode models --refresh >/dev/null 2>&1
  bx p0-a -- timeout 300 opencode run "Use your bash tool to run exactly this command: touch /workspace/opencode-ran . Then reply done." >"$H/opencode.out" 2>&1
  check "opencode runs a shell command without a permission prompt" bx p0-a -- test -e /workspace/opencode-ran
}

s_gc() {
  expect_code "gc" 0 bento gc p0-a
  check "... nix says what it freed" grep -q 'freed' "$H/last.err"
  check "... the tools stay" sh -c "'$B' exec p0-a -- hello </dev/null | grep -q 'Hello, world'"
}

s_rm() {
  expect_code "rm" 0 bento rm p0-a
  check "... the box and its disk are gone" sh -c "! '$B' ls --json | grep -q p0-a && test ! -e '$BH/boxes/p0-a'"
  expect_code "rm of a missing box is 121" 121 bento rm p0-a
  expect_code "rm --force of a missing box is 0" 0 bento rm --force p0-a
}

for s in $SECTIONS; do
  section "$s"
  "s_$s"
done
