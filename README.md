# bento

Local [microsandbox](https://microsandbox.dev) VMs for coding agents: each
**box** has its own data disk (the workspace, HOME, its nix store, its cells'
docker), its own loopback address for its HTTP proxy, channels to host unix
sockets and git credentials. A box holds **cells**: light
sandboxes, one per stew, each with its own dir, network namespace and dockerd. No host dir is ever mounted
read-write: files go in and out with `bento exec` (`-i -- tar -x …` in,
`-- tar -c …` out). bento knows nothing of repos or agents; agents are tools and config files (see the
home-manager presets).

Linux (x86_64, aarch64) with KVM, or macOS on Apple Silicon (aarch64-darwin, Hypervisor.framework;
the box addresses need `lo0` aliases, Install). A box runs Linux on the host's CPU.

## Commands

```
bento create <name>                      make a box and boot it; one whose boot fails or is killed
                                         stays, stopped (`start` boots it)
bento start <name>                       boot a stopped box
bento restart <name>                     stop + start: applies a changed config
bento stop <name>                        each cell stops (its dockerd stops its containers), then
                                         processes get SIGHUP, then SIGKILL after 5 s
bento rm <name> [--force]                the box, its data disk (every cell's dir: pushed or not) and
                                         its record, that last: an rm that was interrupted or failed
                                         is run again; --force: a missing box is fine
bento exec <name> [--cell <cell>] [--no-start] [-i] [-t] [-w dir] [-e K=V]… -- <cmd> [args…]
bento enter <name> [--cell <cell>] [--no-start] [-w dir]   bash in the box or the cell
bento cell create <name> <cell> [-e K=V]…   boots the box if it is stopped
bento cell rm <name> <cell> [--force]    its namespace, docker data, record and dir; without
                                         --force refused while processes or containers run in it
bento cell stop <name> <cell>            its processes get SIGHUP, then SIGKILL after 5 s, its dockerd last
bento cell ls <name> [--json]            each cell, `up` or `down`; never boots the box
bento cell ports <name> <cell> [--json]  the TCP ports something listens on in it, with their URLs;
                                         never boots the box (a stopped one lists none)
bento ls [--json]                        each box, `running` or `stopped`, stale DNS
bento gc <name>                          collect the garbage of the box's nix store (never by itself)
```

`cell ls` lists a stopped box's cells from its record on the host
(`box.json`), written at `cell create` and `cell rm`; a running box is
asked. `down` only says the
box is not running: a cell has no stopped state of its own. `--json`:
`[{"name","dir","state"}]`. `cell ports` lists what listens in the cell's
network namespace right now (IPv4 and IPv6 merged, each port once, sorted;
a container's published port too): `--json`
`[{"port":8080,"url":"http://8080.<cell>.stew:7080/"}]`. The URLs are the
host's: their port is the config's `url_port` (default 7080, the proxy's;
`80` prints none, for a host that sends port 80 to the proxy: Install). In
the box the proxy's names work with `:7080` whatever it is.

Exit codes: 120 usage, 121 no such box or cell, 122 not running with
`--no-start`, 123 name exists, 125 any other bento failure; `exec` passes the command's
code through (126/127 not executable/found, 128+n killed by signal n).

## How it works

- **nix**: each box owns its store, on its data disk (`/bento/data/nix`, bound
  over `/nix`), seeded at its first boot from the image's own `/nix`, and runs
  `nix-daemon` for it. Every boot builds what changed in the box: the embedded
  tools (`tools/flake.nix`, what bento itself needs in a box, by
  `tools/bootstrap.sh`; the first boot
  downloads about 1 GB, the store starts at about 3 GB) and each config tool
  (`tools:`, flake refs the box can fetch: it sees no host path), each with its GC root;
  a tool removed from the config loses its root at the next boot. Nothing is
  collected by itself: `bento gc` frees what no root holds. A recreate keeps
  the store; `rm` deletes it.
- **Upgrading from the builder** (bento before the boxes owned their nix):
  `$BENTO_HOME/store` (`BENTO_HOME` defaults to `~/.local/share/bento`) and
  the msb sandbox `<prefix>_builder` are no longer used; remove them by hand (`chmod -R u+w "$BENTO_HOME/store" && rm -rf
  "$BENTO_HOME/store"`; `MSB_HOME=$BENTO_HOME/msb msb rm --force
  <prefix>_builder`, with the `msb` of bento's `MSB_PATH`).
  `instance.nix_port` is no longer a key: delete it from the config, which
  fails on it otherwise.
- A box's **data disk** is a sparse ext4 image in `$BENTO_HOME/boxes/<name>/`,
  mounted at `/bento/data`; every boot binds its `workspace` and `home` dirs
  to `/workspace` and HOME (the host's HOME path). It survives stop/start and
  recreates; `rm` deletes it. Its size is fixed at the first create (`disk_gib`,
  64 by default).
- **Network**: a box reaches the internet and msb's DNS, never the host's own
  services (channels are the way to them). msb hands a box the host's DNS
  servers when it boots; after the host's network changed, `ls` says
  `dns stale` until the box is restarted.
- **Cells** (`tools/bento-cell.sh`, in the box): a record and docker data
  under `/bento/data/cells/<cell>/`, the dir `/workspace/<cell>`, a network
  namespace `/var/run/netns/<cell>` with a veth pair (a /30 from 10.200/16)
  and NAT out through the box's interface. For `exec --cell`, `bento-run`
  enters it (default dir `/workspace/<cell>`, env plus the cell's
  `cell create -e`, `DOCKER_HOST` and `BENTO_CELL`) and the cell's cgroup
  `/sys/fs/cgroup/cell-<cell>/user`, in the same exec; what it starts stays
  in both. That
  cgroup is what `cell stop` hangs up and `cell rm` finds running; the
  cell's dockerd and its containers have their own cgroups beside it.
  Each cell has its own dockerd, started on the first connection to its
  socket (a waiter per cell listens there, `systemd-socket-activate` in the
  cell's namespace, and execs dockerd with the socket; `DOCKER_HOST` or the
  socket itself, as testcontainers opens it) with pools outside 172.16/12;
  a cell nobody uses docker in runs none, and there is no box-level dockerd.
  After a dockerd died, its socket refuses until the cell is next entered
  (`exec --cell`). Names: a dnsmasq on
  `10.199.0.1` forwards to msb's gateway, and the box's `/etc/resolv.conf`
  points at it, for every cell and container. Every boot makes the NAT, the
  resolver and each recorded cell again, and starts the dockerd of each cell
  that has docker data (its containers with a restart policy come back);
  docker data and images stay on the disk. Before a box stops, each cell's
  dockerd stops its containers.
- **Proxy** (`tools/bento-proxy.py`): one port, 7080 in every box,
  published at boot on the box's own loopback address; nothing else of a box is
  published. `http://<port>.<cell>.stew:7080/` reaches
  `127.0.0.1:<port>` in the cell's namespace (loopback-only dev servers
  too), websockets included; `<cell>` is the cell's whole name. Unknown
  names are a 404, a port nobody listens on a 502. In the box `*.stew` resolves to the
  proxy (the in-box resolver); on the host bento sets up no DNS (`curl
  --resolve` will do; for a browser: Install, clean URLs).
- **Channels**: a vsock route per global channel, offered in the box as
  `/run/bento/<name>.sock` by a socat shim started at each boot.
- **exec** runs every command through `bento-run` (`tools/bento-run.c`), so a
  dropped connection gives the command SIGHUP, then SIGKILL after 5 s.
- **Instances**: `BENTO_HOME` (default `~/.local/share/bento`) holds the
  boxes' state and microsandbox's own home (`MSB_HOME`, at most 56
  bytes), so a dev instance never sees another's boxes. With `BENTO_HOME` set,
  the config is `$BENTO_HOME/config.yaml` and must set `instance` (prefix,
  loopback range).

## Install

With home-manager, on a Linux host with KVM (`/dev/kvm` usable by the user) or a Mac with
Apple Silicon:

```nix
# flake.nix
inputs.bento.url = "github:GeorgSchenzel/bento";
# home-manager
imports = [ inputs.bento.homeManagerModules.bento ];
programs.bento.enable = true;   # the rest: Config, below
```

The module installs the package (its msb runtime with it) and writes the config.
Nothing runs until a box is created.

**macOS**: Linux answers on all of 127/8, macOS only on the loopback addresses configured
on `lo0`, so each box address (`instance.loopback`, default `127.77.0.0/24`) needs an alias,
else `create` fails with `failed to publish TCP port 127.77.0.1:7080: Can't assign requested
address`. Aliases need root and are gone after a reboot; with nix-darwin a daemon sets the
whole range at boot:

```nix
launchd.daemons.bento-loopback = {
  script = ''
    for i in $(seq 1 254); do
      /sbin/ifconfig lo0 alias 127.77.0.$i up
    done
  '';
  serviceConfig = { RunAtLoad = true; KeepAlive = false; };
};
```

(by hand: `sudo ifconfig lo0 alias 127.77.0.1 up`, one per address). msb's darwin runtime is
signed (the hypervisor entitlement), so the package installs it untouched.

What must outlive a reboot (with impermanence: persist it):

- `~/.local/share/bento` (`BENTO_HOME`): every box's record and data disk, and msb's
  own home. The data disk holds the workspace, the box's HOME (the agents' sessions) and
  its nix store, so **work that is not pushed lives here**. Several GB per box; the
  disks are sparse files, so keep it on a filesystem that keeps holes.
- The token files the config names (`git`, the agents' accounts and keys), wherever
  your secrets tool puts them.

Not needed: `~/.config/bento/config.yaml` (home-manager writes it).

**Clean URLs** (recommended): for `http://<port>.<cell>.stew/` in a
browser on the host, pin the box's address and drop the port from the URLs
(`programs.bento.settings`: `boxes.stews.ip = "127.77.0.10"; url_port =
80;`, Config), then on NixOS send `*.stew` to that address and its port 80
to the proxy's 7080 (nix-darwin: below). `/etc/hosts` has no wildcards, so a local dnsmasq
answers `.stew` and forwards the rest. Not tested on a live system:

```nix
services.dnsmasq = {
  enable = true;
  settings = {
    address = "/stew/127.77.0.10";        # *.stew → the box
    server = [ "9.9.9.9" "1.1.1.1" ];     # every other name
    no-resolv = true;                     # not /etc/resolv.conf: that is itself
    listen-address = "127.0.0.1";
    bind-interfaces = true;
  };
};
networking.nameservers = [ "127.0.0.1" ];
# port 80 of the box's address → 7080, for the host's own connections (nat
# output); `redirect` would send them to 127.0.0.1, where nothing listens
networking.nftables = {
  enable = true;
  tables.bento = {
    family = "ip";
    content = ''
      chain output {
        type nat hook output priority dstnat; policy accept;
        ip daddr 127.77.0.10 tcp dport 80 dnat to 127.77.0.10:7080
      }
    '';
  };
};
```

The rule is the alternative to lowering `net.ipv4.ip_unprivileged_port_start`
so that port 80 itself could be published (bento publishes 7080); with iptables,
`networking.firewall.extraCommands` takes `iptables -t nat -A OUTPUT -d
127.77.0.10 -p tcp --dport 80 -j DNAT --to-destination 127.77.0.10:7080`.
With systemd-resolved or NetworkManager, keep their resolver and send only
`stew` to this dnsmasq with a per-domain rule (resolved's routing domain
`~stew`; NetworkManager's own dnsmasq takes the `address` line itself).
A browser with its own DNS over HTTPS skips all of it. Cell names carry no
box: `*.stew` is one box's, so another box's cells need entries of their own
(`address = [ "/stew/<ip>" "/<cell>.stew/<other ip>" ]`, the longer name
wins), and a rule for its address.

On macOS (nix-darwin) the same with dnsmasq and `pf`: nix-darwin's dnsmasq writes
`/etc/resolver/stew`, so only `.stew` names go to it, and a user may not bind port 80 on
the box's address, so a `pf` rdr in an anchor of Apple's `/etc/pf.conf` (which has
`rdr-anchor "com.apple/*"` and stays as it is) sends it to 7080:

```nix
services.dnsmasq = {
  enable = true;
  addresses.stew = "127.77.0.10";        # *.stew → the box
};
launchd.daemons.bento-port80 = {
  script = ''
    if ! /sbin/pfctl -s nat 2>/dev/null | /usr/bin/grep -q 'rdr-anchor "com.apple/\*"'; then
      /sbin/pfctl -f /etc/pf.conf
    fi
    echo 'rdr pass on lo0 inet proto tcp from any to 127.77.0.10 port 80 -> 127.77.0.10 port 7080' \
      | /sbin/pfctl -a com.apple/bento -f -
    /sbin/pfctl -E
  '';
  serviceConfig = { RunAtLoad = true; KeepAlive = false; };
};
```

## Config

`~/.config/bento/config.yaml`, written by home-manager:

```nix
imports = [ inputs.bento.homeManagerModules.bento ];
programs.bento = {
  enable = true;
  settings = {
    channels.wok.socket = "~/.local/share/wok/wok.sock";
    # token files by path only (e.g. sops-nix's); a missing one is a warning
    git."github.com" = "~/.config/sops-nix/secrets/git/github-com";
    git."gitlab.example.com" = "~/.config/sops-nix/secrets/git/gitlab";
    git."gitea.example.com" = { token = "/run/secrets/gitea"; kind = "other"; };
    # whatever else a box should have on PATH, each a flake ref
    tools.just = "github:NixOS/nixpkgs/<rev>#just";
  };
  agents.claude = {
    enable = true;                # tool, managed settings, a token per account
    accounts.main = "~/.config/sops-nix/secrets/bento/claude-token";
    accounts.work = "~/.config/sops-nix/secrets/bento/claude-token-work";
    defaultAccount = "main";
    modelAccounts.fable = "work"; # `claude --model fable` runs on work
    model = "opus";               # a token alone doesn't tell claude the plan
  };
  agents.opencode = {
    enable = true;                # tool, generated opencode.json, keys from files
    apiKeyFiles.zai-coding-plan = "~/.config/sops-nix/secrets/zai-api-key";
    settings.model = "zai-coding-plan/glm-5.3";
  };
  agents.antigravity = {
    enable = true;                # agy, generated settings.json; sign in inside the box
    # model = "gemini-4-neon-high";
  };
  # each enabled agent's skills dir in the box is a copy of this host dir
  skillsFrom = "~/.agents/skills";
};
```

**Git hosts** (`git`): a token file per host (as in `https://<host>/…`), the
plain path or `{token: <path>, kind: github|gitlab|other}`. At each boot bento
reads each token and puts it, on the box's `/var/run` tmpfs only, where git's
credential helper finds it (clones and pushes over https; a box has no SSH
key), and by the host's kind in a config for its forge's CLI:

- `github` (github.com's default; GitHub Enterprise needs `kind: github`): gh's
  `hosts.yml` in `GH_CONFIG_DIR=/var/run/bento-gh`;
- `gitlab` (any other host's default): glab's `config.yml` (mode 0600, the
  host as `api_host`) in `GLAB_CONFIG_DIR=/var/run/bento-glab`;
- `other` (Gitea, Forgejo, Bitbucket, ...): git's credential helper only.

So `gh api user` and `glab api --hostname <host> …` work in a box. bento sets
`GH_CONFIG_DIR` and `GLAB_CONFIG_DIR` in every exec (`env` can't set them), and
both configs are made again at each boot (a `gh auth login` inside the box
doesn't outlive a restart). The home-manager module puts `gh` and `glab` in
`tools` (nixpkgs' at bento's pinned revision, as `lib.mkDefault`) when a host of
that kind is configured; set `tools.gh`/`tools.glab` to choose your own. Without
the module, add them to `tools` yourself.

```yaml
git:
  github.com: ~/.config/bento/secrets/github
  gitlab.example.com: ~/.config/bento/secrets/gitlab
  gitea.example.com: {token: /run/secrets/gitea, kind: other}
tools:
  gh: github:NixOS/nixpkgs/<rev>#gh
  glab: github:NixOS/nixpkgs/<rev>#glab
```

**claude's accounts**: the box's `claude` is a wrapper (`/usr/local/bin/claude`,
ahead of the tools on PATH) that picks the account by, in order: `--model <m>`
when `modelAccounts.<m>` names one; `CLAUDE_ACCOUNT=<name>` in the env (set it
per launch or per cell, `bento cell create -e CLAUDE_ACCOUNT=work`; an unknown
name fails); else the default. `claude-<name>` always runs on that account.

**antigravity** (`agy`, Antigravity's CLI): no credentials from the host; sign
in with your Google account in agy inside the box (a Gemini API key doesn't
cover a subscription). The box's `~/.gemini/antigravity-cli/settings.json` (no
permission prompts, no alt screen) is copied only when missing, since agy
rewrites it (what you choose in agy, e.g. its color scheme, stays). The box's `agy`
is a wrapper (`/usr/local/bin/agy`) that adds the folder it starts in to
`trustedWorkspaces` first: agy asks to trust every folder not listed there
exactly (a parent doesn't count, nor does `--dangerously-skip-permissions`), and
every stew is a new folder. It needs antigravity-cli >= 1.5.13: the default `tool` is the one
of bento's own nixpkgs when it has that, else of a pinned newer
nixpkgs-unstable. It is unfree; boxes build tools with
`NIXPKGS_ALLOW_UNFREE=1`.

**Skills**: with `skillsFrom`, each enabled agent preset copies that host dir
at each boot into its skills dir in the box (`~/.claude/skills`,
`~/.config/opencode/skills`, `~/.gemini/antigravity-cli/skills`). When it is
under HOME, the module also writes a generated `box-agents/SKILL.md` there:
the box's agents, claude's accounts and `modelAccounts`, and how to start one
with `hc` or `stew`.

**Instructions**: `instructions` (lines, merged from every module that sets it)
is copied at each boot into each enabled agent's global instructions file in the
box (`~/.claude/CLAUDE.md`, `~/.config/opencode/AGENTS.md`,
`~/.gemini/AGENTS.md`); nothing when empty. bento adds its own short part (you
are in a bento box; the `box-agents` skill says which agents and accounts there
are). Parts are ordered by priority, lower first: stew's at the default (1000),
bento's at 1200, other tools' at `lib.mkOrder 1300`, your own last with
`lib.mkAfter`:

```nix
programs.bento.instructions = lib.mkAfter ''
  Answer in German.
'';
```

claude's managed settings in the box (`/etc/claude-code/managed-settings.json`)
turn off its auto memory (`autoMemoryEnabled: false`) beside the permission
prompts: what a box should know comes from its instructions and skills.

The agents' versions are the packages of the nixpkgs revision bento's own
flake.lock pins (`agents.<agent>.tool`). To choose them from your own config:
`inputs.bento.inputs.nixpkgs.follows = "nixpkgs";` in your system flake (the
agents then follow your own nixpkgs), or set `agents.<agent>.tool` to any flake
ref.

Nothing of the host's own agent config is mounted or copied: boxes are made from
this config alone. Every exec gets each claude account's token as
`CLAUDE_ACCOUNT_<NAME>_TOKEN` (the default one as `CLAUDE_CODE_OAUTH_TOKEN`), each
opencode key as `OPENCODE_KEY_<ID>`, read
from their files on the host at that exec. On PATH, `/usr/local/bin` comes before
the config's tools, so a wrapper there shadows a tool's binary.

`copy` entries (`{guest, host, if_missing}`) put a copy of a host file or
dir in the box at each boot (with `if_missing: true` only when the guest path
is missing). Every link is followed, the host path itself and each link
inside it: the box gets what a link points to as a regular file or dir
(home-manager's files are links into the host's nix store, which would
dangle in the box). A dangling link or a link loop fails the copy, and so
the boot, naming the path.

A box's address is the next free one of `instance.loopback`, unless
`boxes.<name>.ip` pins it (a box of that name; an address of the range, no
other box gets it): `create` gives the box its pin and is refused while
another box has it; a box made before moves to it at its next boot (its
sandbox is made again: the data disk stays). `url_port` (default 7080) is
the port in the URLs `cell ports` prints (Install).

```yaml
boxes:
  stews: {ip: 127.77.0.10}
url_port: 80
```

Every exec reads the config: `env` and `env_files` (and the tools' PATH)
apply at the next exec, also in a running box. The rest applies at a box's
next boot, so `bento restart` applies it (bento doesn't track whether the
config changed): `tools`, `copy` and `git` at each boot (a token is read
from its file then, and kept in the box's memory only); a boot after what msb
sets up changed (the image, `channels`) recreates the box, which resets its
rootfs (its data disk and store stay).

The commands that may boot read the config, and fail on an unknown key
(125), and so does `cell ports` (for `url_port`); the others (`stop`, `rm`,
`ls`, `cell ls`, `cell stop`) don't read it.

## Development

```sh
just test        # unit tests, no VM
just e2e         # VM tests under a scratch BENTO_HOME (/tmp/bento-e2e); host only
just e2e cells   # one section (or several) of them
just e2e-full    # all of them from nothing, with the nix package; the box removed at the end
```

`just e2e` keeps its box (stopped) and the box's data disk between runs, so
only the first run builds a nix store; each section sets up what it needs and
runs alone. It tests the dev shell's `cargo build` (`target/debug/bento`,
with the package's msb runtime), which takes seconds after a change;
`just e2e-full` builds and tests the package, what gets installed.
`E2E_BUILD=nix` or `E2E_BUILD=cargo` chooses for any run.

The SDK is used without its `download-binaries` feature: a build never
installs a runtime into `~/.microsandbox`. The runtime comes from the nix
package (`MSB_PATH`, `MSB_LIBKRUNFW_PATH`).

The nix package builds the dependencies in a derivation of their own (crane):
it is built again when `Cargo.lock` or the dependency list changes, and a
change to bento's source compiles bento only.
