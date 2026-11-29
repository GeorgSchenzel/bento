# The bento CLI, on Linux (macOS is for later).
{
  lib,
  stdenv,
  craneLib,
  fetchurl,
  makeWrapper,
  autoPatchelfHook,
  git,
}:
let
  # bento depends on the SDK without its `download-binaries` feature, so its
  # build downloads nothing and never installs a runtime into MSB_HOME (by
  # default ~/.microsandbox). The runtime (msb + libkrunfw; msb carries the
  # guest agent) comes from the release bundle, patched for NixOS, and
  # bento finds it through MSB_PATH and MSB_LIBKRUNFW_PATH.
  # Keep in sync with the microsandbox dependency in Cargo.toml: bumping it
  # requires new hashes below.
  msbVersion = "0.8.3";
  libkrunfwVersion = "5.6.1";
  release = "https://github.com/superradcompany/microsandbox/releases/download/v${msbVersion}";

  targets = {
    aarch64-linux = {
      arch = "aarch64";
      bundleHash = "sha256-YzGynmE7OBthjXlp4kvT/MPRN+uvL5WwKdOLl+8wJ7k=";
    };
    x86_64-linux = {
      arch = "x86_64";
      bundleHash = "sha256-quK+xkiJDuiieP4GCYHCstrTEzAlKYYLDZJOxIet0S0=";
    };
  };
  target = targets.${stdenv.hostPlatform.system};

  runtimeBundle = fetchurl {
    url = "${release}/microsandbox-linux-${target.arch}.tar.gz";
    hash = target.bundleHash;
  };

  runtime = stdenv.mkDerivation {
    pname = "microsandbox-runtime";
    version = msbVersion;
    src = runtimeBundle;
    sourceRoot = ".";
    nativeBuildInputs = [ autoPatchelfHook ];
    buildInputs = [ stdenv.cc.cc.lib ];
    dontStrip = true; # libkrunfw carries the guest kernel
    installPhase = ''
      mkdir -p $out/bin $out/lib
      cp msb $out/bin/
      cp libkrunfw* $out/lib/
    '';
  };

  # The dependencies are a derivation of their own (crane): it is built from
  # Cargo.toml's dependency list and Cargo.lock alone, so a change to bento's
  # source compiles bento only.
  common = {
    # guest.rs embeds the tools flake and its files (bento-run.c, the cell
    # scripts)
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../Cargo.toml
        ../Cargo.lock
        ../src
        ../tools
      ];
    };
    strictDeps = true;

    # the unit tests need no VM; the VM tests are `just e2e`
    doCheck = false;

    # never let a build script touch a real msb home. The same path in both
    # derivations: the SDK's build script runs again when MSB_HOME changes,
    # and the SDK would be compiled a second time.
    preBuild = ''
      export MSB_HOME=$NIX_BUILD_TOP/msb-home
      mkdir -p $MSB_HOME
    '';
  };
in
craneLib.buildPackage (
  common
  // {
    # no `cargo check` before the build: nothing here uses its artifacts
    cargoArtifacts = craneLib.buildDepsOnly (common // { cargoCheckCommand = "true"; });

    nativeBuildInputs = [ makeWrapper ];

    # git: the host's identity for the boxes' git config
    postInstall = ''
      wrapProgram $out/bin/bento \
        --prefix PATH : ${lib.makeBinPath [ git ]} \
        --set-default MSB_PATH ${runtime}/bin/msb \
        --set-default MSB_LIBKRUNFW_PATH ${runtime}/lib/libkrunfw.so.${libkrunfwVersion}
    '';

    passthru = { inherit runtime; };

    meta = {
      description = "Local VM sandboxes for agents, on microsandbox";
      mainProgram = "bento";
      platforms = lib.attrNames targets;
    };
  }
)
