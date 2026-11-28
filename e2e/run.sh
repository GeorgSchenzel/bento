#!/usr/bin/env bash
# bento's VM tests, on the host, under a scratch BENTO_HOME. Run with
# `just e2e`. Needs KVM, nix, network.
#
# It builds bento (`nix build .#bento`), writes a scratch instance config
# (prefix p0-, loopback 127.78.0.0/24), creates the boxes p0-a and p0-b
# (each builds its own nix store, a few GB, on its data disk), and removes
# them and every host process it started (by PID) on exit; E2E_CLEAN=1 also
# removes the scratch instance. It never touches the live boxes; it checks so
# by comparing the live msb processes and dirs before and after.
#
# Optional:
#   E2E_GITHUB_TOKEN, E2E_GITLAB_TOKEN  token file paths for github.com and
#     gitlab.com (default ~/.config/bento/secrets/{github,gitlab}); when the
#     file is there the box's credential helper is checked against it (by
#     hash; no token is printed)
#   E2E_GITHUB_REPO=https://github.com/<you>/<repo>  clone + push a branch (and
#   E2E_GITLAB_REPO=https://gitlab.com/<you>/<repo>  delete it), with those tokens
#   E2E_AGENTS=1   also build claude and opencode as tools, set them up as the
#     home-manager presets do and have each run a shell command unprompted:
#     E2E_CLAUDE_TOKEN (default ~/.config/bento/secrets/claude), a token file,
#     E2E_OPENCODE_KEY (default ~/.config/bento/secrets/opencode-key), the API
#     key file of provider E2E_OPENCODE_PROVIDER (default zai-coding-plan),
#     and E2E_OPENCODE_MODEL (default: opencode's own choice)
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
section() { echo; echo "== $1"; }

echo "building bento..."
OUT=$(nix build "$ROOT#bento" --no-link --print-out-paths) || { echo "build failed"; exit 1; }
B=$OUT/bin/bento
bento() { "$B" "$@"; }
bx() { "$B" exec "$@" </dev/null; } # exec without stdin
out_of() { "$B" exec "$@" </dev/null 2>/dev/null; }
json_get() { python3 -c "import json,sys; d=json.load(sys.stdin); print(eval(sys.argv[1]))" "$1"; }

# --- the live instance, before -------------------------------------------
live_snapshot() {
  {
    ls -la --time-style=+%s "$HOME/.microsandbox" "$HOME/.microsandbox/sandboxes" \
      "$HOME/.local/share/bento" "$HOME/.local/share/bento/boxes" \
      "$HOME/.local/share/bento/msb/sandboxes" 2>/dev/null | grep -v ' \.\.$' # `..` is $HOME, ~/.local/share: anything touches them
    for p in /proc/[0-9]*; do
      local c
      c=$(tr '\0' ' ' <"$p/cmdline" 2>/dev/null) || continue
      case $c in *msb*|*bento*|*krun*) ;; *) continue ;; esac
      # ours: they carry the scratch MSB_HOME (or BENTO_HOME) in their env
      if tr '\0' '\n' <"$p/environ" 2>/dev/null | grep -qx "MSB_HOME=$BH/msb\|BENTO_HOME=$BH"; then continue; fi
      [ "${p#/proc/}" = $$ ] && continue
      case $c in *e2e/run.sh*|*"$BH"*) continue ;; esac
      echo "${p#/proc/} $c"
    done
  } | sort
}

cleanup() {
  section "cleanup"
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null; done
  for b in p0-a p0-b; do bento rm --force "$b" >/dev/null 2>&1 && echo "removed box $b"; done
  live_snapshot >"$H/live-after.txt"
  if diff -u "$H/live-before.txt" "$H/live-after.txt" >"$H/live.diff"; then
    ok "the live boxes are untouched"
  else
    bad "the live instance changed (diff in $H/live.diff; a live box may have stopped on its own)"
  fi
  if [ "${E2E_CLEAN:-}" = 1 ]; then rm -rf "$BH"; echo "removed $BH"; fi
  echo
  echo "passed: $pass  failed: ${#failed[@]}  skipped: ${#skipped[@]}"
  for f in "${failed[@]}"; do echo "  FAIL $f"; done
  for s in "${skipped[@]}"; do echo "  skip $s"; done
  [ ${#failed[@]} = 0 ]
}

mkdir -p "$H"
live_snapshot >"$H/live-before.txt"
trap 'cleanup; exit $?' EXIT
trap 'exit 130' INT TERM

# --- the scratch instance's config ---------------------------------------
REV=$(python3 -c "import json; print(json.load(open('$ROOT/flake.lock'))['nodes']['nixpkgs']['locked']['rev'])")
mkdir -p "$H/ro" "$H/cpdir/sub"
echo ro-content >"$H/ro/file"
echo copy-1 >"$H/copy.txt"
echo keep-1 >"$H/keep.txt"
printf 'secret-1\n' >"$H/secret"
echo A >"$H/cpdir/a"
echo B >"$H/cpdir/sub/b"
GH_TOKEN_FILE=${E2E_GITHUB_TOKEN:-$HOME/.config/bento/secrets/github}
GL_TOKEN_FILE=${E2E_GITLAB_TOKEN:-$HOME/.config/bento/secrets/gitlab}
# a fake host with a fake token (always), one whose token file is missing (a
# warning, not a failed boot), and the real ones when their files are there
printf 'fake-token-1\n' >"$H/fake-token"
GIT="  git.e2e.invalid: $H/fake-token"$'\n'"  missing.e2e.invalid: $H/no-such-token"$'\n'
[ -f "$GH_TOKEN_FILE" ] && GIT+="  github.com: $GH_TOKEN_FILE"$'\n'
[ -f "$GL_TOKEN_FILE" ] && GIT+="  gitlab.com: $GL_TOKEN_FILE"$'\n'
TOOLS="  hello: github:NixOS/nixpkgs/$REV#hello"$'\n'
# what the home-manager presets add for the agents (nix/home-manager.nix)
A_FILES="" A_COPY="" A_ENV="" A_ENVF=""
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
  A_FILES+="  - {guest: /etc/claude-code/managed-settings.json, host: $H/claude-managed.json}"$'\n'
  A_FILES+="  - {guest: /etc/opencode-bento/opencode.json, host: $H/opencode-box.json}"$'\n'
  A_COPY+="  - {guest: ~/.claude/.claude.json, host: $H/claude-state.json, if_missing: true}"$'\n'
  A_ENV+="  CLAUDE_CONFIG_DIR: $HOME/.claude"$'\n'"  CLAUDE_CODE_SANDBOXED: \"1\""$'\n'
  A_ENV+="  OPENCODE_CONFIG: /etc/opencode-bento/opencode.json"$'\n'
  A_ENVF+="  CLAUDE_CODE_OAUTH_TOKEN: $CLAUDE_TOKEN"$'\n'"  CLAUDE_ACCOUNT_E2E_TOKEN: $CLAUDE_TOKEN"$'\n'
  A_ENVF+="  $OPENCODE_KEY_VAR: $OPENCODE_KEY"$'\n'
fi
write_config() {
  cat >"$BH/config.yaml" <<EOF
instance: {prefix: p0-, loopback: $NET}
disk_gib: 8
channels:
  e2e: {socket: $H/echo.sock}
tools:
$TOOLS
files:
  - {guest: ~/.config/e2e-ro, host: $H/ro}
  - {guest: /etc/e2e-ro-file, host: $H/ro/file}
$A_FILES
${2:-}
copy:
  - {guest: /etc/e2e-copy, host: $H/copy.txt}
  - {guest: /etc/e2e-keep, host: $H/keep.txt, if_missing: true}
$A_COPY
env:
  E2E_ENV: one
$A_ENV
$1
env_files:
  E2E_SECRET: $H/secret
$A_ENVF
git:
$GIT
EOF
}
write_config ""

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

section "cli"
check "--version names contract 2" sh -c "'$B' --version | grep -q '(contract 2)'"
expect_code "a bad name is 120" 120 bento create Bad_Name
expect_code "t<digits> is 120" 120 bento create t12
expect_code "no such box is 121" 121 bento exec p0-none -- true
expect_code "cp with two box paths is 120" 120 bento cp a:/x b:/y

section "create"
expect_code "create p0-a" 0 bento create p0-a
check "a missing git token file is a warning" grep -q 'warning: git.missing.e2e.invalid' "$H/last.err"
check "a fresh box builds its tools in itself" grep -q "building tool hello" "$H/last.err"
check "... its /nix is its data disk's store" sh -c "'$B' exec p0-a -- findmnt -n -o SOURCE --mountpoint /nix </dev/null | grep -q '\[/nix\]\$'"
check "... served by its own nix-daemon" sh -c "'$B' exec p0-a -- nix store info </dev/null 2>&1 | grep -q 'Store URL: daemon'"
check "... which builds" sh -c "'$B' exec p0-a -- nix build --no-link --print-out-paths --impure --expr 'derivation { name = \"e2e\"; system = builtins.currentSystem; builder = \"/bin/sh\"; args = [\"-c\" \"echo \$RANDOM > \$out\"]; }' </dev/null >/dev/null 2>&1"
check "ls shows p0-a running" sh -c "'$B' ls --json | grep -q '\"name\":\"p0-a\",\"state\":\"running\"'"
expect_code "create of an existing name is 123" 123 bento create p0-a
check "no box-level dockerd: docker is used from cells" sh -c "! '$B' exec p0-a -- docker info >/dev/null 2>&1 </dev/null"
expect_code "create -e" 0 bento create p0-b -e BOXVAR=b1
check "create -e is set in the box" test "$(out_of p0-b -- printenv BOXVAR)" = b1
expect_code "create -e of bento's own name is 120" 120 bento create p0-c -e PATH=/x

section "exec"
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
check "-e NAME: the caller's value, over env_files" \
  test "$(E2E_SECRET=from-caller out_of p0-a -e E2E_SECRET -- printenv E2E_SECRET)" = from-caller
check "-e NAME unset in the caller: the global value stays" \
  test "$(unset E2E_ENV; out_of p0-a -e E2E_ENV -- printenv E2E_ENV)" = one
check "HOME is the host's" test "$(out_of p0-a -- printenv HOME)" = "$HOME"
mv "$H/secret" "$H/secret.away"
expect_code "an unreadable env_files file: the command runs, the variable unset" 0 bx p0-a -- sh -c 'test -z "${E2E_SECRET+x}"'
check "... with a warning" grep -q 'warning: env_files.E2E_SECRET: .*E2E_SECRET is not set' "$H/last.err"
expect_code "... cp too" 0 bento cp p0-a:/etc/e2e-copy "$H/c-unreadable.txt"
mv "$H/secret.away" "$H/secret"

# the caller drops: SIGHUP reaches the command
"$B" exec p0-a -- sh -c 'trap "echo hup > /workspace/hup; exit 0" HUP; rm -f /workspace/hup; while :; do sleep 0.1; done' </dev/null >/dev/null 2>&1 &
EXEC_PID=$!
sleep 3
kill -9 $EXEC_PID 2>/dev/null; wait $EXEC_PID 2>/dev/null
sleep 2
check "a dropped connection hangs up the command" test "$(out_of p0-a -- cat /workspace/hup)" = hup

section "files, copy, tools"
check "files: read-only file content" test "$(out_of p0-a -- cat "$HOME/.config/e2e-ro/file")" = ro-content
check "files: a single file" test "$(out_of p0-a -- cat /etc/e2e-ro-file)" = ro-content
expect_code "files: a single file is not writable" 1 bx p0-a -- sh -c "echo x > /etc/e2e-ro-file || exit 1"
expect_code "files: not writable" 1 bx p0-a -- sh -c "echo x > $HOME/.config/e2e-ro/file || exit 1"
check "copy: copied in" test "$(out_of p0-a -- cat /etc/e2e-copy)" = copy-1
check "copy if_missing: copied in" test "$(out_of p0-a -- cat /etc/e2e-keep)" = keep-1
check "tools: on PATH" sh -c "'$B' exec p0-a -- hello </dev/null | grep -q 'Hello, world'"
if [ "${E2E_AGENTS:-}" = 1 ]; then
  check "the presets' account and key variables" bx p0-a -- sh -c "test -n \"\$CLAUDE_ACCOUNT_E2E_TOKEN\" && test -n \"\$$OPENCODE_KEY_VAR\""
  expect_code "claude runs" 0 bx p0-a -- claude --version
  expect_code "opencode runs" 0 bx p0-a -- opencode --version
  # unprompted: without the permission settings the shell command is denied
  bx p0-a -- timeout 300 claude -p "Use the Bash tool to run exactly this command: touch /workspace/claude-ran . Then reply done." >"$H/claude.out" 2>&1
  check "claude runs a shell command without a permission prompt" bx p0-a -- test -e /workspace/claude-ran
  # a fresh HOME has no models cache: the first run looks the model up in the
  # bundled snapshot (older than models.dev) and fails on a newer model
  bx p0-a -- timeout 120 opencode models --refresh >/dev/null 2>&1
  bx p0-a -- timeout 300 opencode run "Use your bash tool to run exactly this command: touch /workspace/opencode-ran . Then reply done." >"$H/opencode.out" 2>&1
  check "opencode runs a shell command without a permission prompt" bx p0-a -- test -e /workspace/opencode-ran
else
  skip "claude and opencode as tools (E2E_AGENTS=1)"
fi

section "the data disk"
bx p0-a -- sh -c 'echo w > /workspace/w; echo h > ~/h; mkdir -p ~/.local/state/herdr-core; echo id1 > ~/.local/state/herdr-core/core.json; echo r > /etc/rootfs-marker' >/dev/null 2>&1
bx p0-a -- sh -c 'echo copy-edited > /etc/e2e-copy; echo keep-edited > /etc/e2e-keep' >/dev/null 2>&1
echo copy-2 >"$H/copy.txt"
echo keep-2 >"$H/keep.txt"
expect_code "stop" 0 bento stop p0-a
expect_code "stop of a stopped box is 0" 0 bento stop p0-a
check "ls shows p0-a stopped" sh -c "'$B' ls --json | grep -q '\"name\":\"p0-a\",\"state\":\"stopped\"'"
expect_code "exec --no-start on a stopped box is 122" 122 bx p0-a --no-start -- true
expect_code "start" 0 bento start p0-a
check "after stop/start: workspace, HOME, hc's state" \
  test "$(out_of p0-a -- sh -c 'cat /workspace/w ~/h ~/.local/state/herdr-core/core.json')" = "w
h
id1"
check "after stop/start: the rootfs stays" test "$(out_of p0-a -- cat /etc/rootfs-marker)" = r
check "copy: re-copied at boot" test "$(out_of p0-a -- cat /etc/e2e-copy)" = copy-2
check "copy if_missing: the box's version stays" test "$(out_of p0-a -- cat /etc/e2e-keep)" = keep-edited

write_config "  E2E_ENV2: x"
ls_of() { "$B" ls --json | json_get "[(b['state'], b['config_changed']) for b in d['boxes'] if b['name']=='$1']"; }
check "a changed config shows as config_changed" test "$(ls_of p0-a)" = "[('running', True)]"
check "start on a running box warns about the config" sh -c "'$B' start p0-a 2>&1 | grep -q 'config changed'"
expect_code "restart applies a changed env" 0 bento restart p0-a
check "... without a recreate: the rootfs stays" test "$(out_of p0-a -- cat /etc/rootfs-marker)" = r
check "... the new env" test "$(out_of p0-a -- printenv E2E_ENV2)" = x
check "config_changed is false again" test "$(ls_of p0-a)" = "[('running', False)]"
KEEP=$(out_of p0-a -- sh -c 'echo e2e-keep > /tmp/keep && nix store add-file /tmp/keep')
write_config "  E2E_ENV2: x" "  - {guest: /etc/e2e-ro-2, host: $H/ro/file}"
expect_code "a changed spec (a new files entry) recreates" 0 bento restart p0-a
check "... said so" grep -q "recreating (its spec changed" "$H/last.err"
check "... and nothing was rebuilt" sh -c "! grep -q building '$H/last.err'"
check "after a recreate: workspace, HOME, hc's state" \
  test "$(out_of p0-a -- sh -c 'cat /workspace/w ~/h ~/.local/state/herdr-core/core.json')" = "w
h
id1"
expect_code "after a recreate: the rootfs is reset" 1 bx p0-a -- test -e /etc/rootfs-marker
check "after a recreate: the new spec" test "$(out_of p0-a -- cat /etc/e2e-ro-2)" = ro-content
check "after a recreate: the store stays" sh -c "test -n '$KEEP' && '$B' exec p0-a -- nix path-info '$KEEP' </dev/null >/dev/null 2>&1"

section "enter, stop under a command"
bento stop p0-a >/dev/null 2>&1
check "enter starts a stopped box" sh -c "printf 'echo entered-\$((40+2))\nexit\n' | script -qec '$B enter p0-a' /dev/null | grep -q entered-42"
"$B" exec p0-a -- sleep 1000 </dev/null >/dev/null 2>&1 &
EXEC_PID=$!
sleep 2
bento stop p0-a >/dev/null 2>&1
wait $EXEC_PID
code=$?
if [ $code = 129 ] || [ $code = 137 ]; then ok "stop ends a running exec with 128+n ($code)"; else bad "stop under an exec: exit $code"; fi
bento start p0-a >/dev/null 2>&1

section "channels"
check "a channel: 16 MiB each way, 8 clients" sh -c "'$B' exec p0-a -i -- python3 - 8 <'$H/client.py' >/dev/null 2>&1"
bento restart p0-a >/dev/null 2>&1
check "a channel after a restart" sh -c "'$B' exec p0-a -i -- python3 - 1 <'$H/client.py' >/dev/null 2>&1"
kill "${PIDS[0]}" 2>/dev/null
sleep 0.5
check "no host listener: EOF before any reply" sh -c "'$B' exec p0-a -- python3 -c '
import socket; s=socket.socket(socket.AF_UNIX); s.connect(\"/run/bento/e2e.sock\"); s.sendall(b\"x\"); print(repr(s.recv(10)))' 2>/dev/null | grep -qx \"b''\""
python3 "$H/echo.py" "$H/echo.sock" &
PIDS+=($!)

section "cells"
cx() { "$B" exec "$1" --cell "$2" "${@:3}" </dev/null; } # exec in a cell, without stdin
cell_out() { cx "$@" 2>/dev/null; }
expect_code "cell create one" 0 bento cell create p0-a one -e CELLVAR=c1 --json
check "... --json: name, box, dir" grep -q '{"name":"one","box":"p0-a","dir":"/workspace/one"}' "$H/last.out"
expect_code "cell create two" 0 bento cell create p0-a two
expect_code "cell create of an existing cell is 123" 123 bento cell create p0-a one
expect_code "cell create in a missing box is 121" 121 bento cell create p0-none one
expect_code "cell create with a bad name is 120" 120 bento cell create p0-a Bad_Name
expect_code "exec --cell of a missing cell is 121" 121 cx p0-a nope -- true
check "... the message names the cell" grep -q "no cell 'nope' in box 'p0-a'" "$H/last.err"
check "cell ls --json" test "$("$B" cell ls p0-a --json)" = '[{"name":"one","dir":"/workspace/one","state":"up"},{"name":"two","dir":"/workspace/two","state":"up"}]'
expect_code "cell ls of a missing box is 121" 121 bento cell ls p0-none
check "exec --cell: the cell's dir" test "$(cell_out p0-a one -- pwd)" = /workspace/one
check "exec --cell -w relative: under the cell's dir" sh -c "'$B' exec p0-a --cell one -- mkdir -p sub </dev/null && test \"\$('$B' exec p0-a --cell one -w sub -- pwd </dev/null)\" = /workspace/one/sub"
check "exec --cell: env of the box, the cell, then -e" test "$(cell_out p0-a one -e E2E_ENV=x -- sh -c 'echo $E2E_ENV $CELLVAR $BENTO_CELL $DOCKER_HOST')" = "x c1 one unix:///var/run/cells/one/docker.sock"
check "exec --cell: the cell's own network namespace" sh -c "test \"\$('$B' exec p0-a --cell one -- readlink /proc/self/ns/net </dev/null)\" != \"\$('$B' exec p0-a -- readlink /proc/self/ns/net </dev/null)\""
check "enter --cell: bash in the cell's dir" sh -c "printf 'echo in-\$BENTO_CELL-\$PWD\nexit\n' | script -qec '$B enter p0-a --cell two' /dev/null | grep -q in-two-/workspace/two"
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
check "... and its dockerd" sh -c "! '$B' exec p0-a -- pgrep -f '[d]ockerd --data-root /bento/data/cells/one/' </dev/null >/dev/null 2>&1"
check "... two's stay" sh -c "'$B' exec p0-a -- pgrep -f '[s]leep 1001' </dev/null >/dev/null && test \"\$('$B' exec p0-a --cell two -- curl -sS http://127.0.0.1:8080/ </dev/null)\" = served-by-two"
check "... one works again at once (its docker too)" test "$(cell_out p0-a one -- sh -c 'docker image ls -q nginx:alpine | wc -l')" = 1
cx p0-a one -- docker start web >/dev/null 2>&1
check "... only its container runs in it" sh -c "test \"\$('$B' exec p0-a --cell one -- docker ps -q </dev/null | wc -l)\" = 1"
expect_code "cell rm without --force refuses while containers run" 125 bento cell rm p0-a one
check "... naming them" grep -q "containers run in cell 'one'" "$H/last.err"
expect_code "cell stop of a missing cell is 121" 121 bento cell stop p0-a nope
# a container with --network host lives in the cell's namespace: cell stop
# leaves it to its dockerd (SIGTERM), never hangs it up
cx p0-a one -- sh -c "docker rm -f hostnet >/dev/null 2>&1; mkdir -p /bento/data/e2e-hostnet && rm -f /bento/data/e2e-hostnet/got &&
  docker run -d --name hostnet --network host -v /bento/data/e2e-hostnet:/m alpine:3 sh -c 'trap \"echo hup > /m/got; exit 0\" HUP; trap \"echo term > /m/got; exit 0\" TERM; while :; do sleep 0.2; done'" >/dev/null 2>&1
# the activator dies: the next exec --cell starts another (which a SIGHUP at
# once doesn't kill); the dockerds the dead one started keep their sockets
ACT=$(out_of p0-a -- cat /var/run/cells/dockerd.pid)
bx p0-a -- sh -c "kill -9 $ACT" >/dev/null 2>&1
expect_code "after the activator died: docker in a cell" 0 cx p0-a two -- docker info
check "... a new activator runs" bx p0-a -- sh -c "p=\$(cat /var/run/cells/dockerd.pid) && [ \"\$p\" != '$ACT' ] && kill -0 \$p"
check "... the old dockerd and its container went on" test "$(cell_out p0-a two -- curl -sS -m 5 http://127.0.0.1:8080/)" = served-by-two
expect_code "cell stop with a --network host container" 0 bento cell stop p0-a one
check "... it got SIGTERM from its dockerd, not SIGHUP" test "$(out_of p0-a -- cat /bento/data/e2e-hostnet/got)" = term
sleep 2 # the new activator listens again on one's socket once its old dockerd is gone (it looks each second)
expect_code "... then docker in that cell starts a dockerd through the new activator" 0 cx p0-a one -- docker info
cx p0-a one -- docker rm -f hostnet >/dev/null 2>&1
# a restart: each cell's dockerd stops its containers properly first; both
# cells come back, and their containers with a restart policy by themselves
for c in one two; do
  cx p0-a $c -- sh -c "docker rm -f term >/dev/null 2>&1; mkdir -p /bento/data/e2e-term-$c && rm -f /bento/data/e2e-term-$c/got &&
    docker run -d --name term -v /bento/data/e2e-term-$c:/m alpine:3 sh -c 'trap \"echo term > /m/got; exit 0\" TERM; while :; do sleep 0.2; done'" >/dev/null 2>&1
done
expect_code "restart with cells" 0 bento restart p0-a
check "after a restart: both cells" test "$("$B" cell ls p0-a)" = "one  up  /workspace/one
two  up  /workspace/two"
for c in one two; do
  check "before the stop: $c's containers got SIGTERM from its dockerd" test "$(out_of p0-a -- cat /bento/data/e2e-term-$c/got)" = term
  # nothing touched the cell's docker yet: its dockerd came up at boot
  check "after a restart: $c's container with a restart policy" test "$(cell_out p0-a $c -- curl -sS -m 10 --retry 10 --retry-all-errors http://127.0.0.1:8080/)" = served-by-$c
  check "after a restart: $c's images" test "$(cell_out p0-a $c -- sh -c 'docker image ls -q nginx:alpine | wc -l')" = 1
  check "after a restart: $c's DNS and HTTPS" sh -c "'$B' exec p0-a --cell $c -- curl -sS -o /dev/null -w '%{http_code}' https://cache.nixos.org/nix-cache-info </dev/null 2>/dev/null | grep -qx 200"
done
expect_code "stop the box" 0 bento stop p0-a
check "cell ls of a stopped box: none, without booting it" sh -c "test \"\$('$B' cell ls p0-a --json)\" = '[]' && '$B' ls --json | grep -q '\"name\":\"p0-a\",\"state\":\"stopped\"'"
expect_code "cell stop on a stopped box: 0" 0 bento cell stop p0-a one
check "... without booting it" sh -c "'$B' ls --json | grep -q '\"name\":\"p0-a\",\"state\":\"stopped\"'"
bento start p0-a >/dev/null 2>&1
# rm: everything of one goes, two stays
expect_code "cell rm --force" 0 bento cell rm p0-a one --force
check "... its dir, record, docker data and namespace are gone" sh -c "'$B' exec p0-a -- sh -c 'test ! -e /workspace/one && test ! -e /bento/data/cells/one && test ! -e /var/run/netns/one && test ! -e /var/run/cells/one' </dev/null"
check "... cell ls shows two only" test "$("$B" cell ls p0-a)" = "two  up  /workspace/two"
check "... two still serves" test "$(cell_out p0-a two -- curl -sS -m 10 --retry 10 --retry-all-errors http://127.0.0.1:8080/)" = served-by-two
expect_code "cell rm of a missing cell is 121" 121 bento cell rm p0-a one
expect_code "cell rm --force of a missing cell is 0" 0 bento cell rm p0-a one --force
expect_code "a new cell gets a fresh dir" 0 bento cell create p0-a one
check "... empty" test "$(cell_out p0-a one -- sh -c 'ls -A | wc -l')" = 0

section "proxy"
IP=$(python3 -c "import json; print(json.load(open('$BH/boxes/p0-a/box.json'))['ip'])")
P=7080 # the default proxy.port
expect_code "no per-box ports: \`bento ports\` is gone" 120 bento ports p0-a
expect_code "cell create e2e-stew-k3fq" 0 bento cell create p0-a e2e-stew-k3fq
for c in one two e2e-stew-k3fq; do
  cx p0-a $c -- sh -c "mkdir -p app/.git lib/.git notrepo api && echo served-by-$c > index.html && echo api-of-$c > api/index.html &&
    printf 'ports:\n  web: 5173\n  api: 5174\n' > app/bento.yaml && printf 'ports: {api: 5175}\n' > lib/bento.yaml &&
    printf 'ports: {site: 5176}\n' > bento.yaml && printf 'ports: {notes: 5173}\n' > notrepo/bento.yaml &&
    setsid -f python3 -m http.server 5173 --bind 127.0.0.1 >/dev/null 2>&1 &&
    setsid -f python3 -m http.server 5175 --bind 127.0.0.1 --directory api >/dev/null 2>&1" >/dev/null 2>&1
done
sleep 1
hcurl() { curl -sS -m 10 --resolve "$1:$P:$IP" "http://$1:$P/" 2>&1; }  # from the host, as a resolver rule would
hcode() { curl -s -m 10 -o /dev/null -w '%{http_code}' --resolve "$1:$P:$IP" "http://$1:$P/"; }
for c in one two; do
  check "host: 5173.$c.stew reaches $c" test "$(hcurl 5173.$c.stew)" = served-by-$c
  check "host: web.$c.stew (an alias) reaches $c" test "$(hcurl web.$c.stew)" = served-by-$c
done
check "host: 8080.two.stew reaches two's container (docker -p in the cell)" test "$(hcurl 8080.two.stew)" = served-by-two
check "host: a whole cell name" test "$(hcurl web.e2e-stew-k3fq.stew)" = served-by-e2e-stew-k3fq
check "host: no short form of a cell name" test "$(hcode web.k3fq.stew)" = 404
check "an alias in two repos is refused, naming both" sh -c "test \"\$(curl -s -m 10 --resolve api.one.stew:$P:$IP http://api.one.stew:$P/)\" != api-of-one && curl -s -m 10 --resolve api.one.stew:$P:$IP http://api.one.stew:$P/ | grep -q 'app and lib'"
check "... <alias>.<repo> picks one" test "$(hcurl api.lib.one.stew)" = api-of-one
for h in nope.stew 5173.nope.stew one.stew notes.one.stew; do
  check "an unknown name is a 404 ($h)" test "$(hcode $h)" = 404
done
check "a dead port is a 502" test "$(hcode 5999.one.stew)" = 502
check "inside a cell: another cell's URL" test "$(cell_out p0-a one -- curl -sS -m 10 http://5173.two.stew:$P/)" = served-by-two
check "inside a cell: its own alias" test "$(cell_out p0-a two -- curl -sS -m 10 http://web.two.stew:$P/)" = served-by-two
check "inside the box's own namespace" test "$(out_of p0-a -- curl -sS -m 10 http://web.e2e-stew-k3fq.stew:$P/)" = served-by-e2e-stew-k3fq
check "from a container in a cell" test "$(cell_out p0-a two -- docker run --rm alpine:3 wget -qO- http://5173.one.stew:$P/)" = served-by-one
check "from a container in a cell, to its own cell" test "$(cell_out p0-a two -- docker run --rm alpine:3 wget -qO- http://web.two.stew:$P/)" = served-by-two
check "cell ports --json" test "$("$B" cell ports p0-a one --json 2>/dev/null)" = '[{"alias":"site","port":5176,"repo":"root","url":"http://site.one.stew:7080/"},{"alias":"web","port":5173,"repo":"app","url":"http://web.one.stew:7080/"},{"alias":"api","port":5174,"repo":"app","url":"http://api.app.one.stew:7080/"},{"alias":"api","port":5175,"repo":"lib","url":"http://api.lib.one.stew:7080/"}]'
expect_code "cell ports of a missing cell is 121" 121 bento cell ports p0-a nope
cx p0-a one -- sh -c "printf 'ports:\n  web: 5175\n' > app/bento.yaml" >/dev/null 2>&1
check "aliases are read at request time" test "$(hcurl web.one.stew)" = api-of-one
expect_code "restart" 0 bento restart p0-a
check "after a restart: the proxy is published again" test "$(curl -sf -m 10 --retry 10 --retry-all-errors --resolve 8080.two.stew:$P:$IP http://8080.two.stew:$P/ 2>/dev/null)" = served-by-two
check "after a restart: a cell that never used docker has no dockerd" sh -c "'$B' exec p0-a -- pgrep -f '[d]ockerd --data-root /bento/data/cells/two/' </dev/null >/dev/null && ! '$B' exec p0-a -- pgrep -f '[d]ockerd --data-root /bento/data/cells/e2e-stew-k3fq/' </dev/null >/dev/null"
expect_code "stop the box" 0 bento stop p0-a
check "cell ports of a stopped box: empty, without booting it" sh -c "test \"\$('$B' cell ports p0-a one --json)\" = '[]' && '$B' ls --json | grep -q '\"name\":\"p0-a\",\"state\":\"stopped\"'"
bento start p0-a >/dev/null 2>&1

section "cp"
rm -rf "$H/out1" "$H/out2" "$H/c.txt" # a previous run's copies: cp into an existing dir nests
expect_code "cp a dir in" 0 bento cp "$H/cpdir" p0-a:/workspace/
check "... lands as /workspace/cpdir" test "$(out_of p0-a -- cat /workspace/cpdir/sub/b)" = B
expect_code "cp a dir out to a new path" 0 bento cp p0-a:/workspace/cpdir "$H/out1"
check "... its contents land there" test "$(cat "$H/out1/sub/b")" = B
expect_code "cp a file out" 0 bento cp p0-a:/etc/e2e-copy "$H/c.txt"
check "... exact" test "$(cat "$H/c.txt")" = copy-2
bx p0-a -- sh -c 'mkdir -p /workspace/evil && ln -sfn /etc /workspace/evil/l && ln -sfn / /workspace/evil/root' >/dev/null 2>&1
expect_code "cp out a dir with links" 0 bento cp p0-a:/workspace/evil "$H/out2"
check "... links stay links, never followed" sh -c "test -L '$H/out2/l' && test -L '$H/out2/root' && test \$(ls -A '$H/out2' | wc -l) = 2"
expect_code "cp of a missing source is 125" 125 bento cp p0-a:/no/such "$H/x"
expect_code "cp into a missing parent is 125" 125 bento cp "$H/cpdir/a" p0-a:/no/such/dir/a

section "git"
cred() { # <host>: the box's credential helper's answer
  printf 'protocol=https\nhost=%s\n\n' "$1" | "$B" exec p0-a -i -- git credential fill 2>/dev/null
}
check "git: the helper answers with the token file" \
  test "$(cred git.e2e.invalid)" = "protocol=https
host=git.e2e.invalid
username=oauth2
password=fake-token-1"
check "git: no helper for a host whose token file is missing" \
  sh -c "! printf 'protocol=https\nhost=missing.e2e.invalid\n\n' | '$B' exec p0-a -i -e GIT_TERMINAL_PROMPT=0 -- git credential fill >/dev/null 2>&1"
# a real token: compared by hash, never printed
pw_hash() { sed -n 's/^password=//p' | tr -d '\n' | sha256sum; }
for hf in "github.com $GH_TOKEN_FILE" "gitlab.com $GL_TOKEN_FILE"; do
  set -- $hf
  if [ -f "$2" ]; then
    check "git: $1's helper gives the token in its file" \
      test "$(cred "$1" | pw_hash)" = "$(printf 'password=%s\n' "$(cat "$2")" | pw_hash)"
  else
    skip "git: $1's helper ($2 missing)"
  fi
done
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

section "gc"
expect_code "gc" 0 bento gc p0-a
check "... nix says what it freed" grep -q 'freed' "$H/last.err"
check "... the tools stay" sh -c "'$B' exec p0-a -- hello </dev/null | grep -q 'Hello, world'"

section "rm"
expect_code "rm" 0 bento rm p0-b
check "... the box and its disk are gone" sh -c "! '$B' ls --json | grep -q p0-b && test ! -e '$BH/boxes/p0-b'"
expect_code "rm of a missing box is 121" 121 bento rm p0-b
expect_code "rm --force of a missing box is 0" 0 bento rm --force p0-b
