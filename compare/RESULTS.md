# Image size comparison: devenv-built image vs general-purpose image + runtime devenv

Date: 2026-09-02 · arch: linux/arm64 · devenv 2.2.3+df5c75a · identical lock/tool versions in all cases

Environment under test (both cases): Rust 1.98 stable, Python 3.14.7, PostgreSQL 18.6
(devenv service), git 2.55.0, opencode 1.18.18, ripgrep/fd/fzf/jq.

- **Case A** — image built with devenv (`devenv container copy processes`, bento's flow),
  everything baked in.
- **Case B** — general-purpose image (nix + git + opencode + devenv), project env created
  at runtime via `devenv shell`.
  - *hacky*: `nixos/nix` + `nix profile install` inside a running container
  - *clean*: declarative nix2container image (`compare/case-b-clean/flake.nix`), zero
    install residue
  - *clean-cached*: clean + flake source trees pre-baked

Sizes below are `docker images` SIZE (uncompressed metric; containerd-store
`inspect .Size` = compressed shown alongside where measured).

## Headline results

| image | size (docker) | compressed |
|---|---:|---:|
| **A** devenv-built image | **5.38 GB** | 1.20 GB |
| B hacky: base → +tools → +env | 4.54 → 9.15 GB | 0.92 → 1.97 GB |
| **B clean: base → +tools → +env** | **1.96 → 7.89 GB** | 0.97 → 2.21 GB |
| B clean-cached: base → +env | 2.82 → 8.36 GB | 1.28 → 2.52 GB |

Runtime additions inside the container (plain clean): store du 945M → 5.2G
(+4.26G = 3.55 profile closure + ~0.98 flake source trees + 0.12 nix db/profiles);
docker-commit accounting pushes the layer to +5.93 GB (tar/sparse inflation, ~consistent
with case A's own 1.5 GB gap between image size and profile closure).

## Why "hacky" cost 2.6 extra GB (census, measured step-by-step)

`nix profile install` from flake refs persists **flake-eval residue** in the store:

- pristine nixpkgs tree (491 MB) **plus** a `devenv-nixpkgs-patched` copy (491 MB) —
  fetched + built merely to evaluate `#git`
- devenv repo source (105 MB), misc inputs (~60 MB), glibc-locales etc.
- ~1.2 GB of residue total, on top of ~1.15 GB actual tooling

## Why devenv's own closure is NOT the problem (narinfo-walked)

devenv-wrapped 2.2.3 closure ≈ **0.5 GB**: the binary itself 151 MB, glibc/icu4c/boost/
openssl ~140 MB, cachix 27 MB, nixd 4.4 MB, and the entire "embedded nix" (libnix stack
it links instead of shelling out to the CLI — `devenv-nix-backend`, `nix-*-c` libs)
≈ **25 MB**. There is no "second nix install"; the docs' "install Nix first" is about
the store/daemon, not the CLI. The clean image ships nix 2.34.8 (nixpkgs) alongside
devenv's embedded 2.35.2 libs — 25 MB of overlap, negligible.

## What's inside the project env (case A profile closure, 3.87 GB)

languages proper ≈ 1.0 GiB (rustc 366 + rust-std 155 + cargo 85 + python 227 +
postgres 168 MiB); the rest is linker toolchain (llvm-lib 591 + gcc-wrapper 370),
rust extras (rust-analyzer 408, clippy 383, rustfmt 373), IDE extras on by default
(pyright 505 via `languages.python.lsp.enable = true`; valgrind 449 via
`languages.rust → languages.c`, not toggleable), git 409, opencode 235, utils/libs.

## Storage model: N projects, M worktrees (image per project, instance per worktree)

Per-worktree runtime artifacts (cargo target/ etc, `W`) are model-independent.

| model | storage (docker metric) |
|---|---|
| **A outside** | `5.38·N + W·M` |
| B inside (hacky) | `4.54 + 9.15−4.54 = 4.61·M + W·M` |
| **B inside (clean)** | `1.96 + 5.93·M + W·M` |

Break-even at M = N: hacky needed N ≥ 6; **clean never breaks even** — the per-worktree
addition (5.93 GB, re-fetching ~1 GB of flake sources + closure into each box's private
writable layer) now *exceeds* an entire baked image (5.38 GB). Identical devenvs dedupe
to identical images (content addressing), tilting further toward A. Pre-baking sources
(clean-cached) helps network/first-launch but *increases* on-disk (2.82 GB base) —
storage-negative for a single box, only useful for shared-layer fleets.

**Verdict**: with a cleanly built general-purpose image, bento's outside model dominates
for every N/M where worktrees ≥ projects. The only competitive "inside" architecture is
a **shared persistent /nix/store volume** — measured below (model C).

## Model C: shared store volume + ephemeral boxes (measured)

Setup: docker volume `sc-nix` seeded once from the clean image (945 MB, all tools+db);
every box = fresh container with `-v sc-nix:/nix` + only the devenv files carried in
(ro-mounted, copied to a fresh /workspace per run = new-worktree simulation).

### Storage

| event | volume growth | running total |
|---|---:|---:|
| seed (tools+db) | 0.95 GB | 0.95 GB |
| box 1, project A (cold) | +4.6 GB | 5.57 GB |
| 3× warm boxes, same project | **0 bytes** (du byte-identical) | 5.57 GB |
| box, project B (htop added) | **+6.3 MB** (unique paths only) | 5.57 GB |

For 5–10 projects with similar stacks: **~6–12 GB total**, independent of box count.
Warm boxes perform **zero store writes** → concurrent warm boxes need no locking.

### Spin-up time (fresh box, only devenv files mounted)

| scenario | time |
|---|---:|
| bare container start | 0.3 s |
| cold store (first project ever; substitutes ~4.5 GB) | 86.7 s |
| warm store, fresh workspace (new worktree) | 13–19 s (≈15.7 s devenv-only: eval + profile assembly) |
| warm store, re-used workspace (.devenv kept) | **0.27 s** |
| second project, warm store | 18.2 s |

So a new sandbox costs ~15 s of devenv evaluation the first time its worktree is used,
~0.3 s afterwards; container/VM creation is negligible (msb adds ~1–2 s VM boot).

### Concurrency & msb portability

- In docker (one kernel, one lock domain) concurrent boxes are safe: nix path-locks +
  sqlite serialize writers; and warm boxes write nothing anyway.
- microsandbox: dir volumes are per-VM virtiofs servers → POSIX locks do NOT exclude
  across VMs, and disk volumes are single-writable-attach by design. Port model C as:
  **serialize cold-starts** (host-side lock in bento; the only writing moment) and/or a
  single-owner store sidecar exporting harmonia/nix-serve over HTTP.
- GC: run from a maintenance container while boxes are stopped (cross-container /proc
  invisibility); stale per-box gc-roots accumulate otherwise.

## Repro

- Case A: `compare/case-a/` → `devenv container copy processes --registry oci-archive:<tar>`
  (postgres eval bug fixed upstream by `devenv update` → df5c75a).
- Case B clean: `compare/case-b-clean/` →
  `nix build --accept-flake-config .#packages.aarch64-darwin.generalImage[Cached]`,
  materialize OCI layout with `.bento/size-compare/mkoci.py` (host darwin can't run
  nix2container's custom skopeo), then
  `skopeo copy --policy ... oci:<dir>:<ref> docker-daemon:size-compare:…`.
- Runtime step: `docker run -d … && docker cp compare/case-b/. box:/workspace/ &&
  docker exec box sh -c 'cd /workspace && devenv shell -- true' && docker commit …`

Images kept: `size-compare:case-a`, `:b-tools-hacky`, `:b-final-hacky`,
`:b-tools-clean`, `:b-final-clean`, `:b-tools-clean-cached`, `:b-final-clean-cached`.
