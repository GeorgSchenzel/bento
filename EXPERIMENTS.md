# Experiments

## 1. Writable per-box `/nix` over a shared read-only store — 2026-10-05

**Question:** can each box layer a writable `/nix` (ad-hoc `nix-shell` / `nix env -i`)
over a shared, read-only store dir volume, using in-guest overlayfs?

**Verdict: works**, with one exact recipe and three real constraints.

Environment: msb 0.6.15 (libkrun), guest kernel 6.12.99 aarch64, nix 2.35.2,
host macOS / APFS. Probes: `examples/probe-overlay.rs`, `examples/probe-db.rs`
(`BENTO_PROBE_STORE=<case-sensitive dir> cargo run --example probe-overlay`).

### Findings

1. **The store volume must be case-sensitive.** Default (case-insensitive) APFS
   silently corrupts stores: ncurses terminfo ships both `a/` and `A/`; copying
   the store fails with EEXIST or merges directories. On darwin, bento must
   keep the store on a sparse "Case-sensitive APFS" image (`hdiutil`).
2. **overlayfs upper only works on tmpfs.** The msb rootfs is itself an overlay
   (erofs + ext4 upper) → kernel rejects it as upperdir; msb named volumes are
   virtiofs → also rejected. tmpfs works. Consequence: the per-box layer is
   RAM-backed and ephemeral per boot — matches the intended "ad-hoc installs
   are ephemeral, durable changes go through devenv.nix + builder" semantics.
3. **Kernel copy-up from a virtiofs lower is broken.** Modifying a lower file
   in place copy-ups it **zero-filled** (right size, all nulls) —
   `/nix/var/nix/db/db.sqlite` turned to garbage on first nix write. Reads
   through the overlay and fresh writes are fine; only in-place modification
   triggers it. Worth reporting upstream (msb fs server / virtiofs config).
4. **`userxattr` is required** (plain overlay mount over virtiofs lower fails).
5. Bonus: default egress allows substitution — cache.nixos.org worked with no
   network configuration.

### Working recipe (PID 1)

```sh
mount -t tmpfs tmpfs /upper
mkdir -p /upper/u/var/nix /upper/w
cp -a /nix-ro/var/nix/db /upper/u/var/nix/   # avoids copy-up: nix's only
                                             # in-place writes are the db files
mount -t overlay overlay \
  -o lowerdir=/nix-ro,upperdir=/upper/u,workdir=/upper/w,userxattr /nix
```

Measured: `nix-shell -p hello` substituted 406 store paths into the upper and
ran; the shared store was byte-identical before/after (58,124 files).

### Design implications for bento

- base image ships `util-linux` + `coreutils` (the probe bootstrapped them via
  in-band `nix-build`; the real image must not)
- store volume: bento manages a case-sensitive sparse image on darwin hosts
- boxes mount the store ro; writes go to the tmpfs overlay only
- never modify lower files in place (copy-up bug); the db pre-copy covers
  nix's entire in-place write set

## 2. Port exposure / guest IP / reverse proxy — 2026-10-05

**Question:** per-sandbox published ports, direct guest-IP reachability from
the host, conflict behavior, lifecycle across stop/start — what should
bento's `ports:` config rely on?

**Verdict: published ports work well; guest IPs are not host-routable; ports
do not survive stop→start; conflicts are silent.**

Environment: msb 0.6.15 (libkrun), node:alpine guest, host macOS.
Probe: `examples/probe-ports.rs`.

### Findings

1. **`.port(host, guest)` works, repeatable, TCP.** Two mappings verified with
   distinguishing responses. Default bind is `127.0.0.1` (`port_bind` exists
   for other addresses; UDP via `port_udp`). Host processes reach the guest —
   so reverse proxying (caddy/nginx on host → `127.0.0.1:<port>`) is trivially
   feasible.
2. **Guest IP not routable from host.** Each sandbox gets a deterministic
   `172.16.0.0/12` address (e.g. `172.16.0.234/30` on eth0, derived from its
   sandbox slot), but the host cannot open TCP connections to it — the
   userspace stack exposes ingress only through published ports.
3. **Port conflicts are silent, first-sandbox-wins.** Creating a second
   sandbox publishing an already-bound host port succeeds without error; the
   contested port keeps answering the first sandbox, and the second sandbox's
   mapping silently does nothing (its other, unique ports work). Removal of
   the second sandbox changes nothing for the first.
4. **Stop→start does not rebind ports.** After stop, published ports close
   (good); after `start_detached`, the guest is back and healthy (shell
   responds) but its published ports are **gone** until the sandbox is
   recreated.

### Design implications for bento

- `bento.yaml ports:` → `.port()` at create; changing ports means recreate —
  consistent with the existing replace-on-`bento start` flow.
- bento must pre-flight host ports itself (bind probe before create) and fail
  loudly, because msb silently lets the second sandbox lose.
- `bento start` should **recreate** rather than start a stopped sandbox when
  ports are declared (current `ensure_running` start-path would resurrect a
  box with dead ports).

### 2b. Two boxes, same guest port, host reverse proxy — the actual use case

**Question:** two sandboxes (e.g. two worktree boxes) both serving the app on
guest 8080 — how do host/browser requests reach the right one?

**Model validated:** bento allocates a distinct *host* port per sandbox for
the shared guest port; a host reverse proxy routes by Host header to
`127.0.0.1:<host port>`. Probe: `examples/probe-proxy.rs`.

```
box-a (guest 8080)  <-.port(hA)-  127.0.0.1:hA  <-.
box-b (guest 8080)  <-.port(hB)-  127.0.0.1:hB  <-- host proxy: a.x.test -> hA,
                                                        b.x.test -> hB, else 404
```

- both boxes answered simultaneously through their own host port ✓
- proxy routing by Host header worked, unknown hosts got 404 ✓
- unprivileged bind of 127.0.0.1:80 on macOS: **not allowed** — the proxy
  needs either privileges/auth-bind or a high port (e.g. `8080`) with URLs
  like `http://<name>.bento.localhost:8080` (`*.localhost` resolves to
  loopback without /etc/hosts edits)

**Design implications for bento:** a per-host port registry keyed by
(sandbox, guest port) that assigns stable ports across recreates (so proxy
config doesn't churn), refreshed on start/stop; proxy can be user-managed
caddy with a generated snippet, or a small embedded router as in the probe;
worktree boxes get routes for free (`<worktree>.<project>.bento.localhost`).

### 2c. Same port, per-box loopback IP (`.port_bind`) — 2026-10-05

**Question:** instead of distinct host *ports*, give each box its own host
*IP* (127.0.0.2, 127.0.0.3, …) so every box keeps the same port number —
`.port_bind(ip, 8080, 8080)`.

Probe: `examples/probe-ipbind.rs`.

- **macOS requires lo0 aliases for 127/8 binds.** Despite lo0's /8 netmask,
  binding `127.0.0.2` fails (`EADDRNOTAVAIL`) unless an alias exists; a
  pre-existing alias (127.75.201.73) binds fine. On Linux hosts 127/8 is
  bindable with zero setup. Alias creation needs `sudo ifconfig lo0 alias …`
  (one-time per IP; a LaunchDaemon is needed to survive reboots).
- **Same port on two IPs works**: two boxes published as `127.0.0.1:18080`
  and `127.75.201.73:18080` answered simultaneously, each to its own tag.
- **Nonexistent bind IP is a silent failure**: msb accepts `port_bind` to an
  IP that doesn't exist host-side, create succeeds, the port is just dead.
  Same pre-flight requirement as host-port conflicts: bento must probe the
  bind itself and fail loudly (naming the exact `ifconfig` command).

**Design implications for bento:** prefer `.port_bind(ip, port, port)` —
uniform, prod-parity URLs (`http://127.0.0.N:8080`), one registry of
(sandbox → loopback IP); allocate freely on Linux, verify/manage aliases on
macOS with a clear privileged-setup story.

### 2d. Confirmation on the dedicated alias range — 2026-10-05

Aliases created manually (`sudo ifconfig lo0 alias 127.77.0.{5,6} up` — the
flow `bento setup` will automate + persist via LaunchDaemon). Two boxes, both
`.port_bind(<ip>, 8080, 8080)`:

- `http://127.77.0.5:8080` → box A ✓
- `http://127.77.0.6:8080` → box B ✓ — simultaneously, same port, prod-parity
  URLs, no proxy involved.

Probe: `examples/probe-ipbind.rs` (IPs overridable via `BENTO_PROBE_IP_A/B`;
fails loudly with the exact `ifconfig` command when an alias is missing —
the pre-flight behavior bento itself will have).

## 3. Shared *writable* `/nix` across boxes — 2026-10-12

**Question:** msb directory volumes can be mounted rw into several sandboxes
at once (docs: named volumes). Can boxes share one writable `/nix` directly?

**Verdict: not directly — the store corrupts within seconds. A single
nix-daemon owning the store, with boxes mounting it ro and talking to the
daemon over TCP, works cleanly.**

Environment: msb 0.6.15 (libkrun), nixos/nix image, store on a
case-sensitive APFS sparse image, each scenario on an APFS clone (`cp -c`)
of the same pristine seed. Probes: `examples/probe-sharedlock.rs`,
`examples/probe-sharedstore.rs`
(`BENTO_PROBE_STORE=<case-sensitive dir> cargo run --example probe-sharedstore [naive-wal|naive-nowal|daemon]`).

### 3a. Locks do not cross VM boundaries

msb's virtiofs server does not implement `getlk`/`setlk`/`setlkw` (ENOSYS,
"TODO: support this" in `msb_krun_devices/src/virtio/fs/filesystem.rs`) and
never negotiates `POSIX_LOCKS`/`FLOCK_LOCKS`, so each guest kernel arbitrates
locks locally. Measured with box A holding exclusive locks:

| contender | `fcntl` (lockf) | `flock` |
|---|---|---|
| 2nd process in box A (control) | refused (EAGAIN) | refused (EAGAIN) |
| box B, same dir volume | **acquired** | **acquired** |
| host | **acquired** | **acquired** |

### 3b. Two boxes writing one store rw (no daemon)

Workload per box, concurrently: `nix-store -r` of hello/figlet/ripgrep/jq
(same set in both boxes) while doing 150× `nix-store --add`.

- **WAL (nix default):** db destroyed in 14 s — `database disk image is
  malformed`, `disk I/O error`; ~half the adds failed; nothing realised;
  host `integrity_check`: btree errors. WAL's mmapped `-shm` can't be
  coherent across guests anyway.
- **`use-sqlite-wal = false`** (db first switched to `journal_mode=DELETE`;
  a seeded WAL-mode db otherwise can't be opened at all with this setting):
  all adds "succeeded", but **both realises failed** — the per-path locks
  didn't exclude, both boxes unpacked the same dependency
  (`creating directory …gcc-16.2.0-libgcc: File exists`) — and the host found
  **index corruption** (`row 142 missing from index
  sqlite_autoindex_ValidPaths_1`). Silent corruption, worse than loud.

### 3c. Store box with nix-daemon, clients ro + `NIX_REMOTE` — works

```
store box: /nix rw  ── nix-daemon ── socat TCP-LISTEN:17777 ──.port(17777)
box A/B:   /nix ro  ── NIX_REMOTE=unix:///tmp/nix.sock
                       socat UNIX-LISTEN → host.microsandbox.internal:17777
```

(clients need the `Host` network profile; socat is substituted by the store
box before the daemon starts, and reaches clients through the ro mount.)

- same workload: **0 failed adds, both realises rc=0, hello runs in both
  boxes immediately after realise** (no virtiofs visibility lag observed)
- verifier: `nix-store --verify --check-contents` clean, all 300 added paths
  valid, host `integrity_check` = ok; 124 → 442 valid paths
- clients can't write `/nix` (ro mount enforced); same 16–17 s wall time as
  the broken runs — the daemon adds no measurable overhead here

### Design implications for bento

- never mount the shared store rw into more than one box; the RESULTS.md
  model-C note ("locks do not exclude across VMs") is now confirmed
- shared-write model = **one store sandbox per host** (nix-daemon, owns the
  case-sensitive store volume rw) + boxes mount it ro with `NIX_REMOTE`
  pointing at it. Ad-hoc `nix-shell` in any box then lands in the shared
  store and is deduped across boxes — replaces Experiment 1's tmpfs overlay
  (and its copy-up workaround) if ephemeral installs aren't required
- the TCP hop is unauthenticated: bind the published port to loopback (or a
  bento-only alias IP) and restrict client egress to the Host group+port;
  `ssh-ng://` is the authenticated alternative
- open: GC policy (gc roots for clients live in the daemon's store box;
  `nix-store -r` without `--add-root` leaves results collectable), daemon
  restart/health handling, cold-start throughput with many clients

## 4. devenv through the store-box daemon — 2026-10-12

**Question:** devenv 2.x links nix as a library instead of shelling out to
the CLI. Does it honor `NIX_REMOTE` in a box whose `/nix` is a ro mount of
the shared store (Experiment 3c topology)?

**Verdict: yes — devenv evaluates, substitutes and builds through the
daemon, with `/nix` read-only in the client.** Probe:
`examples/probe-devenv-daemon.rs` (project: `compare/case-b`, Rust + Python +
Postgres; devenv 2.2.3+df5c75a substituted into the store by the store box).

| step | time | result |
|---|---:|---|
| A cold (empty store for this project, ~4.5 GB substituted) | 278 s | rustc 1.98 / Python 3.14.7 / pg 18.6 in shell |
| A again, same workspace | **0.42 s** | ok |
| B fresh workspace, warm store | 51 s | ok |
| A + B fresh workspaces, concurrently | 31 s wall (30 s / 31 s) | both ok |

Store after: host `integrity_check` ok, 5.6 GB. Docker comparison
(RESULTS.md model C): cold 87 s, warm fresh 13–19 s, reuse 0.27 s — the warm
fresh-workspace path is ~2–3× slower here; not yet broken down (eval reads
over virtiofs vs daemon round-trips).

### Pitfall found on the way: msb bind mounts have a 4 GiB write quota

The first two cold runs failed with `No space left on device` while the host
volume had 31 GB free. msb caps the *guest-added bytes* of every bind mount
at `DEFAULT_BIND_QUOTA_MIB` = 4096 (`microsandbox/lib/sandbox/config.rs:35`,
"so a sandbox cannot fill the host disk through a mount"); the guest's
`statfs` reports baseline + quota as the filesystem size. Baseline is taken
at the guest's first write, so a re-run on a partly-filled store succeeded —
which made the failure look flaky. Near the limit msb re-walks the whole
subtree to recount, so a store at the edge also gets very slow (one run took
16 min). Fix: `.bind(path).quota(<MiB>)`.

### GC roots point into the clients (as predicted)

devenv registers indirect roots (`gcroots/auto` → `/ws/<ws>/.devenv/gc/shell`
etc.). The daemon sees all 12 of them as **dangling**, since the targets
live in the client VMs — so GC on the store box would not protect any live
env. bento needs its own roots on the store side (e.g. a per-box profile
pointing at the devenv shell output), and GC must ignore the auto roots.

### Design implications for bento

- devenv-through-daemon is viable; boxes need no writable `/nix` and no nix
  config beyond `NIX_REMOTE` (+ the socket forwarder)
- **every writable bind mount bento creates needs an explicit quota** — this
  includes today's project/worktree mount (`src/main.rs:555`) and box-local
  overlay dirs (`src/main.rs:574`): a `cargo build` in a box will hit
  ENOSPC after 4 GiB of growth
- store box: quota sized to the store volume (or very large); clients mount
  it ro, so their quota is irrelevant
- guest writes to a bind mount showed up on the host with a delay of
  seconds (observed on the `/out` log dir); don't treat host-side file
  presence as a sync signal from a running box
