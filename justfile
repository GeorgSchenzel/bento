# Unit tests (no VM needed), in the devenv shell.
test:
    devenv shell -- cargo test

# bento's VM tests under a scratch BENTO_HOME (/tmp/bento-e2e), against the
# box the last run left there; `just e2e cells proxy` runs those sections
# only. Tests the dev shell's `cargo build`. Runs on the host, never in a box;
# see e2e/run.sh.
e2e *sections:
    e2e/run.sh {{sections}}

# The same from nothing, with the nix package (`nix build .#bento`): the box
# is made again (its nix store, a few GB) and removed at the end.
e2e-full:
    e2e/run.sh full
