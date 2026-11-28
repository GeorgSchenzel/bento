//! What runs inside a box: bento's paths, its env, and the boot script that
//! `create`, `start` and `restart` run before anything else (contracts.md,
//! Inside a box). Pure: everything here is a string, tested on the host.

use std::path::Path;

use crate::config::Config;
use crate::util::sh_quote;

/// The embedded tools' GC root (built in the box, see BOOTSTRAP).
pub const TOOLS: &str = "/nix/var/nix/gcroots/bento/tools";
/// The config's tools, one GC root each.
pub const EXTRA: &str = "/nix/var/nix/gcroots/bento/extra";
/// The command wrapper every `exec` runs through (tools/bento-run.c).
pub const RUN: &str = "/nix/var/nix/gcroots/bento/tools/bin/bento-run";
pub const BASH: &str = "/nix/var/nix/gcroots/bento/tools/bin/bash";
/// How `exec --cell` enters a cell's network namespace (util-linux).
pub const NSENTER: &str = "/nix/var/nix/gcroots/bento/tools/bin/nsenter";
/// Cells in the box (tools/bento-cell.sh).
pub const CELL_TOOL: &str = "/nix/var/nix/gcroots/bento/tools/bin/bento-cell";

/// The data disk, as msb mounts it; its subdirs are bound at boot.
pub const DATA: &str = "/bento/data";
/// `files` entries, as msb mounts them (read-only); bound at their guest
/// paths at boot.
pub const FILES: &str = "/bento/files";
/// Git token files (read-only), one per host.
pub const GIT: &str = "/bento/git";
/// Channel sockets.
pub const CHANNELS: &str = "/run/bento";
/// bento's own sockets, logs and pids in the box.
pub const SYS: &str = "/run/bento-sys";
/// The box's own nix-daemon (BOOTSTRAP starts it).
pub const NIX_SOCK: &str = "/nix/var/nix/daemon-socket/socket";
/// The image's bash: before the first boot's tools exist, it is all there is.
pub const IMAGE_BASH: &str = "/nix/var/nix/profiles/default/bin/bash";
/// Where BOOTSTRAP finds the tools flake's files.
pub const FLAKE_DIR: &str = "/bento/flake";
pub const GITCONFIG: &str = "/etc/bento/gitconfig";
pub const WORKSPACE: &str = "/workspace";

/// A cell's dir.
pub fn cell_dir(cell: &str) -> String {
    format!("{WORKSPACE}/{cell}")
}

/// A cell's network namespace (in a box /var/run is its own tmpfs, not /run).
pub fn cell_netns(cell: &str) -> String {
    format!("/var/run/netns/{cell}")
}

/// A cell's DOCKER_HOST (bento-dockerd listens there).
pub fn cell_docker_host(cell: &str) -> String {
    format!("unix:///var/run/cells/{cell}/docker.sock")
}

/// Path of a `files` entry's msb mount.
pub fn file_mount(i: usize) -> String {
    format!("{FILES}/{i}")
}

pub fn git_mount(i: usize) -> String {
    format!("{GIT}/{i}")
}

/// bento's own env, set in every process it starts (the names are
/// names::RESERVED_ENV, plus BENTO_BOX).
pub fn own_env(config: &Config, box_name: &str, home: &Path) -> Vec<(String, String)> {
    let mut path = vec![format!("{TOOLS}/bin")];
    for (tool, _) in &config.tools {
        path.push(format!("{EXTRA}/{tool}/bin"));
    }
    path.extend(
        [
            "/nix/var/nix/profiles/default/bin",
            "/usr/local/sbin",
            "/usr/local/bin",
            "/usr/sbin",
            "/usr/bin",
            "/sbin",
            "/bin",
        ]
        .map(String::from),
    );
    let certs = format!("{TOOLS}/etc/ssl/certs/ca-bundle.crt");
    vec![
        ("PATH".into(), path.join(":")),
        ("HOME".into(), home.display().to_string()),
        ("NIX_REMOTE".into(), format!("unix://{NIX_SOCK}")),
        (
            "NIX_CONFIG".into(),
            "experimental-features = nix-command flakes".into(),
        ),
        ("NIX_SSL_CERT_FILE".into(), certs.clone()),
        ("SSL_CERT_FILE".into(), certs.clone()),
        ("GIT_SSL_CAINFO".into(), certs),
        ("GIT_CONFIG_SYSTEM".into(), GITCONFIG.into()),
        // claude allows skipping permissions as root only in a sandbox
        ("IS_SANDBOX".into(), "1".into()),
        ("TERMINFO_DIRS".into(), format!("{TOOLS}/share/terminfo")),
        ("BENTO_BOX".into(), box_name.into()),
    ]
}

/// Merge env layers, later ones winning, keeping the first position of
/// each name.
pub fn merge_env(layers: &[&[(String, String)]]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for layer in layers {
        for (k, v) in layer.iter() {
            match out.iter_mut().find(|(name, _)| name == k) {
                Some(slot) => slot.1 = v.clone(),
                None => out.push((k.clone(), v.clone())),
            }
        }
    }
    out
}

/// The username a git host expects with a token.
pub fn git_user(host: &str) -> &'static str {
    if host == "github.com" {
        "x-access-token"
    } else {
        "oauth2"
    }
}

/// A value in a git config file: quoted, with `\` and `"` escaped and
/// newlines dropped.
fn git_value(v: &str) -> String {
    let clean: String = v.chars().filter(|c| *c != '\n' && *c != '\r').collect();
    format!("\"{}\"", clean.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The box's system git config: a credential helper per configured host
/// whose token file is there (`present[i]`; missing ones were warned about),
/// the host's identity if it has one.
pub fn gitconfig(config: &Config, present: &[bool], identity: Option<(&str, &str)>) -> String {
    let mut out = String::new();
    for (i, (host, _)) in config.git.iter().enumerate() {
        if !present.get(i).copied().unwrap_or(false) {
            continue;
        }
        out.push_str(&format!(
            "[credential \"https://{host}\"]\n\thelper =\n\thelper = {}\n",
            git_value(&format!("/etc/bento/git-credential-{i}"))
        ));
    }
    if let Some((name, email)) = identity {
        out.push_str(&format!(
            "[user]\n\tname = {}\n\temail = {}\n",
            git_value(name),
            git_value(email)
        ));
    }
    out
}

/// A credential helper script: answers `get` with the token file's content.
pub fn git_helper(i: usize, host: &str) -> String {
    format!(
        "#!{BASH}\n[ \"$1\" = get ] || exit 0\nprintf 'username=%s\\npassword=%s\\n' {} \"$(cat {})\"\n",
        git_user(host),
        git_mount(i)
    )
}

/// What the boot script needs beyond the config.
pub struct BootInput<'a> {
    pub config: &'a Config,
    pub home: &'a Path,
    /// For each `files` entry: whether its host side is a dir.
    pub files_are_dirs: Vec<bool>,
    /// For each `git` entry: whether its token file is there (and mounted).
    pub git_present: Vec<bool>,
    pub identity: Option<(String, String)>,
}

/// Runs as root at every boot, after BOOTSTRAP: binds the data disk's
/// dirs and the read-only files, writes git's config, starts the channel
/// shims, brings up the cells (bento-cell boot: NAT, the
/// resolver, the proxy, every cell with a record), and returns once each
/// answers.
pub fn boot_script(input: &BootInput) -> String {
    let c = input.config;
    let home = input.home.display().to_string();
    let q = |s: &str| sh_quote(s);
    let mut s = String::new();
    s.push_str(&format!(
        r#"set -eu
S={SYS}
mkdir -p "$S" {CHANNELS} /etc/bento
ismnt() {{ findmnt -rn --mountpoint "$1" >/dev/null 2>&1; }}
fail() {{ echo "bento: $1" >&2; [ -n "${{2:-}}" ] && tail -n 20 "$2" >&2; exit 1; }}
ismnt {DATA} || fail "the data disk is not mounted at {DATA}"
mkdir -p {DATA}/workspace {DATA}/home
bindto() {{ mkdir -p "$2"; ismnt "$2" || mount --bind "$1" "$2"; }}
bindto {DATA}/workspace {WORKSPACE}
bindto {DATA}/home {home}
rofile() {{
  if [ "$3" = dir ]; then mkdir -p "$2"; else mkdir -p "$(dirname "$2")"; [ -e "$2" ] || : > "$2"; fi
  ismnt "$2" || {{ mount --bind "$1" "$2" && mount -o remount,bind,ro "$2"; }} || fail "can't mount $2"
}}
"#,
        home = q(&home),
    ));
    for (i, entry) in c.files.iter().enumerate() {
        let kind = if input.files_are_dirs.get(i).copied().unwrap_or(false) {
            "dir"
        } else {
            "file"
        };
        s.push_str(&format!(
            "rofile {} {} {kind}\n",
            file_mount(i),
            q(&entry.guest)
        ));
    }
    let identity = input
        .identity
        .as_ref()
        .map(|(n, e)| (n.as_str(), e.as_str()));
    s.push_str(&format!(
        "printf %s {} > {GITCONFIG}\n",
        q(&gitconfig(c, &input.git_present, identity))
    ));
    s.push_str("rm -f /etc/bento/git-credential-*\n");
    for (i, (host, _)) in c.git.iter().enumerate() {
        if !input.git_present.get(i).copied().unwrap_or(false) {
            continue;
        }
        let path = format!("/etc/bento/git-credential-{i}");
        s.push_str(&format!(
            "printf %s {} > {path}\nchmod 755 {path}\n",
            q(&git_helper(i, host))
        ));
    }
    // channels: the route survives a stop, the shim and its socket don't
    // (a stale socket file stays: remove it first). The shim's settings work
    // around msb's vsock bugs A and B (phase0.md).
    for (ch, port) in c.channel_ports() {
        let sock = format!("{CHANNELS}/{}.sock", ch.name);
        s.push_str(&format!(
            "rm -f {sock}\nsetsid -f socat -b 32768 UNIX-LISTEN:{sock},fork,mode=666 \
             VSOCK-CONNECT:2:{port},setsockopt=40:2:x0000000100000000,setsockopt=40:0:x0000000100000000 \
             </dev/null >\"$S/channel-{name}.log\" 2>&1\n",
            name = ch.name
        ));
    }
    // /run and /var/run are plain rootfs dirs (msb mounts no tmpfs; /run
    // holds msb's own files), so pidfiles and sockets there would outlive a
    // stop: on the next boot a stale pid belongs to another process. A tmpfs
    // on /var/run (the cells' namespaces, docker sockets and pids) starts it
    // empty at every boot. The image has no /var/run. The cells come up
    // after msb wrote /etc/resolv.conf (bento-cell points it at the in-box
    // resolver).
    s.push_str(&format!(
        r#"mkdir -p /var/run; ismnt /var/run || mount -t tmpfs -o mode=755 tmpfs /var/run
{CELL_TOOL} boot {proxy} >"$S/cells.log" 2>&1 || fail "the cells didn't come up" "$S/cells.log"
"#,
        proxy = c.proxy.port,
    ));
    for (ch, _) in c.channel_ports() {
        let sock = format!("{CHANNELS}/{}.sock", ch.name);
        s.push_str(&format!(
            "i=0; until [ -S {sock} ]; do i=$((i+1)); [ $i -gt 100 ] && fail \"channel {name} didn't start\" \"$S/channel-{name}.log\"; sleep 0.1; done\n",
            name = ch.name
        ));
    }
    s
}

/// The tools flake's files, written to FLAKE_DIR before BOOTSTRAP.
pub const FLAKE_FILES: &[(&str, &str)] = &[
    ("flake.nix", include_str!("../tools/flake.nix")),
    ("flake.lock", include_str!("../tools/flake.lock")),
    ("bento-run.c", include_str!("../tools/bento-run.c")),
    ("bento-cell.sh", include_str!("../tools/bento-cell.sh")),
    (
        "bento-dockerd.py",
        include_str!("../tools/bento-dockerd.py"),
    ),
    ("bento-proxy.py", include_str!("../tools/bento-proxy.py")),
];

/// The tools flake's fingerprint: BOOTSTRAP rebuilds the tools when it changes.
pub fn tools_hash() -> String {
    let files: Vec<&str> = FLAKE_FILES.iter().flat_map(|(n, c)| [*n, *c]).collect();
    crate::util::fingerprint(&files)
}

/// The box's own nix, run by IMAGE_BASH at every boot before the boot script
/// (`$1` the tools' hash, then a name and a flake ref per config tool). The
/// store lives on the data disk (`/bento/data/nix`), seeded from the image's
/// own `/nix` at the first boot and bound over `/nix` (with the image's
/// mount: its profile has none, and the tools are in the store it binds);
/// nix-daemon serves it; the tools flake and each config tool whose ref
/// changed are built in it, each with its GC root (a tool no longer in the
/// config loses its root). The store outlives recreates (the rootfs is the
/// image again). Nothing collects garbage by itself: `bento gc` (GC).
pub const BOOTSTRAP: &str = r#"set -eu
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
"#;

/// `bento gc`: collects the garbage of the box's store (everything no GC root
/// holds: older tools, tools no longer in the config, what was built or
/// fetched by hand); nix says what it freed.
pub const GC: &str = r#"export NIX_REMOTE=unix:///nix/var/nix/daemon-socket/socket
exec /nix/var/nix/profiles/default/bin/nix-collect-garbage"#;

/// Copies a `copy` entry in: replaces the guest path with the archive's
/// single top-level entry (named `$2` in it), extracted into `$1`.
pub const COPY_IN: &str = r#"set -eu
mkdir -p -- "$1"
rm -rf -- "$1/$2"
tar -x --no-same-owner -C "$1" -f -"#;

/// `bento cp` into the box: extract the archive into an existing dir.
pub const EXTRACT: &str = r#"set -eu
tar -x --no-same-owner -C "$1" -f -"#;

/// What a guest path is: `dir`, `file` (anything else that exists, links
/// included), `missing` (its parent is a dir) or `noparent`.
pub const STAT: &str = r#"if [ -d "$1" ] && [ ! -L "$1" ]; then echo dir
elif [ -e "$1" ] || [ -L "$1" ]; then echo file
elif [ -d "$(dirname -- "$1")" ]; then echo missing
else echo noparent; fi"#;

/// Archive `$2` (a name in dir `$1`, or `.`) to stdout.
pub const ARCHIVE: &str = r#"set -eu
tar -c -C "$1" -f - -- "$2""#;

/// Before HANGUP_ALL: stops the docker activator (no client starts a dockerd
/// from here on), then every cell at once (bento-cell stop: its own processes
/// get HUP, then its dockerd TERM, which stops its containers, those with
/// --network host too), then ends with TERM what bento started in the box
/// (the proxy, the resolver, nix-daemon; the activator and dnsmasq take HUP
/// as a reload), so the hang-up doesn't wait out its 5 s for them.
pub const STOP_CELLS: &str = r#"R=/var/run/cells
[ -f $R/dockerd.pid ] && kill -TERM "$(cat $R/dockerd.pid)" 2>/dev/null
for c in $(/nix/var/nix/gcroots/bento/tools/bin/bento-cell ls); do
  /nix/var/nix/gcroots/bento/tools/bin/bento-cell stop "$c" &
done
wait
for f in $R/proxy.pid $R/dnsmasq.pid; do
  [ -f $f ] && kill -TERM "$(cat $f)" 2>/dev/null
done
/nix/var/nix/gcroots/bento/tools/bin/pkill -TERM -x nix-daemon
exit 0"#;

/// Signals every process but PID 1 and itself: HUP, then KILL after 5 s.
/// Run (by bash, it forks nothing while it looks) before a stop, so commands
/// see SIGHUP first (contracts.md, stop). Kernel threads and zombies have an
/// empty cmdline and don't count.
pub const HANGUP_ALL: &str = r#"busy() {
  local p c
  for p in /proc/[0-9]*; do
    p=${p#/proc/}
    [[ $p == 1 || $p == $$ ]] && continue
    c=
    read -r -d '' c < "/proc/$p/cmdline" 2>/dev/null
    [[ -n $c ]] && return 0
  done
  return 1
}
kill -HUP -1 2>/dev/null
kill -CONT -1 2>/dev/null
i=0
while (( i < 50 )); do
  busy || exit 0
  sleep 0.1
  i=$((i+1))
done
kill -KILL -1 2>/dev/null
exit 0"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, Entry};
    use std::ffi::OsStr;
    use std::path::PathBuf;

    fn cfg() -> Config {
        let inst = crate::instance::Instance::resolve(None, Some(OsStr::new("/home/u"))).unwrap();
        config::parse(
            Some(
                r#"
channels: {wok: {socket: /w.sock}, stew: {socket: /s.sock}}
tools: {claude: github:a/b/c#claude, hc: github:a/hc/d#hc}
git: {github.com: /t1, gitlab.com: /t2}
"#,
            ),
            &inst,
        )
        .unwrap()
    }

    #[test]
    fn path_has_bentos_tools_then_the_configs() {
        let env = own_env(&cfg(), "b", Path::new("/home/u"));
        let path = &env.iter().find(|(k, _)| k == "PATH").unwrap().1;
        assert!(path.starts_with(&format!("{TOOLS}/bin:{EXTRA}/claude/bin:{EXTRA}/hc/bin:")));
        for (k, _) in &env {
            assert!(crate::names::is_reserved_env(k), "{k} must be reserved");
        }
    }

    #[test]
    fn env_layers_later_wins() {
        let a = vec![("A".to_string(), "1".to_string()), ("B".into(), "1".into())];
        let b = vec![("B".to_string(), "2".to_string()), ("C".into(), "2".into())];
        let c = vec![("A".to_string(), "3".to_string())];
        assert_eq!(
            merge_env(&[&a, &b, &c]),
            vec![
                ("A".to_string(), "3".to_string()),
                ("B".into(), "2".into()),
                ("C".into(), "2".into())
            ]
        );
    }

    #[test]
    fn gitconfig_quotes_identity() {
        let g = gitconfig(&cfg(), &[true, true], Some(("A \"b\" \\c\n[core]", "a@b")));
        assert!(g.contains("[credential \"https://github.com\"]"));
        assert!(g.contains("helper = \"/etc/bento/git-credential-1\""));
        // a host whose token file is missing gets no helper
        let partial = gitconfig(&cfg(), &[true, false], None);
        assert!(partial.contains("git-credential-0") && !partial.contains("git-credential-1"));
        assert!(g.contains("name = \"A \\\"b\\\" \\\\c[core]\""));
        assert_eq!(g.matches("[core]").count(), 1); // inside a quoted value only
        assert!(!g.contains("\n[core]"));
        let h = git_helper(0, "github.com");
        assert!(h.contains("x-access-token") && h.contains("/bento/git/0"));
        assert!(git_helper(1, "gitlab.com").contains("oauth2"));
    }

    #[test]
    fn git_helper_runs() {
        let dir = std::env::temp_dir().join(format!("bento-gh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tok = dir.join("tok");
        std::fs::write(&tok, "secret-1\n").unwrap();
        let script = git_helper(0, "github.com")
            .replace(&format!("#!{BASH}\n"), "")
            .replace("/bento/git/0", tok.to_str().unwrap());
        let run = |arg: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", &script, "sh", arg])
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(run("get"), "username=x-access-token\npassword=secret-1\n");
        assert_eq!(run("store"), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn boot_script_quotes_paths_and_starts_everything() {
        let mut c = cfg();
        c.files.push(Entry {
            guest: "/home/u/it's $(x)".into(),
            host: PathBuf::from("/h"),
            if_missing: false,
        });
        let s = boot_script(&BootInput {
            config: &c,
            home: Path::new("/home/u"),
            files_are_dirs: vec![true],
            git_present: vec![true; 2],
            identity: Some(("n".into(), "e".into())),
        });
        assert!(s.contains("rofile /bento/files/0 '/home/u/it'\\''s $(x)' dir\n"));
        assert!(s.contains("VSOCK-CONNECT:2:6000,")); // stew, first by name
        assert!(s.contains("UNIX-LISTEN:/run/bento/stew.sock,fork,mode=666"));
        assert!(s.contains("UNIX-LISTEN:/run/bento/wok.sock"));
        assert!(s.contains("VSOCK-CONNECT:2:6001,"));
        // nix is the box's own (BOOTSTRAP), nothing reaches the host for it
        assert!(!s.contains("host.microsandbox.internal") && !s.contains("nix-daemon"));
        assert!(s.contains("-b 32768"));
        // no box-level dockerd: docker runs per cell
        assert!(!s.contains("dockerd") && !s.contains("/var/lib/docker"));
        // the cells' pids and sockets never outlive a boot: a fresh /var/run
        // first, made where the image has none
        let run = s
            .find("mkdir -p /var/run; ismnt /var/run || mount -t tmpfs -o mode=755 tmpfs /var/run")
            .unwrap();
        assert!(run < s.find("bento-cell boot 7080 ").unwrap());
        // binds happen before files (which may lie in HOME) and before services
        let home = s.find("bindto /bento/data/home '/home/u'").unwrap();
        let files = s.find("rofile /bento/files/0").unwrap();
        let shim = s.find("setsid -f socat").unwrap();
        assert!(home < files && files < shim);
        // the whole script is valid sh
        let out = std::process::Command::new("sh")
            .args(["-n", "-c", &s])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn sh(script: &str, args: &[&str]) -> std::process::Output {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", script, "sh"]).args(args);
        cmd.output().unwrap()
    }

    #[test]
    fn stat_script() {
        let dir = std::env::temp_dir().join(format!("bento-stat-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("f"), "").unwrap();
        std::os::unix::fs::symlink("/nonexistent", dir.join("l")).unwrap_or(());
        std::os::unix::fs::symlink(dir.join("d"), dir.join("ld")).unwrap_or(());
        let st = |p: &str| {
            String::from_utf8(sh(STAT, &[dir.join(p).to_str().unwrap()]).stdout)
                .unwrap()
                .trim()
                .to_string()
        };
        assert_eq!(st("d"), "dir");
        assert_eq!(st("f"), "file");
        assert_eq!(st("l"), "file");
        assert_eq!(st("ld"), "file");
        assert_eq!(st("m"), "missing");
        assert_eq!(st("m/x"), "noparent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn helper_scripts_parse() {
        for s in [
            COPY_IN, EXTRACT, STAT, ARCHIVE, STOP_CELLS, HANGUP_ALL, BOOTSTRAP, GC,
        ] {
            let out = std::process::Command::new("bash")
                .args(["-n", "-c", s])
                .output()
                .unwrap();
            assert!(out.status.success(), "{s}");
        }
    }
}
