# The bento CLI, on Linux and Apple Silicon macOS.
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
      os = "linux";
      arch = "aarch64";
      bundleHash = "sha256-YzGynmE7OBthjXlp4kvT/MPRN+uvL5WwKdOLl+8wJ7k=";
    };
    x86_64-linux = {
      os = "linux";
      arch = "x86_64";
      bundleHash = "sha256-quK+xkiJDuiieP4GCYHCstrTEzAlKYYLDZJOxIet0S0=";
    };
    # Apple Silicon: msb is signed (ad hoc) with the hypervisor entitlement
    # and links system frameworks only, so it is installed untouched
    aarch64-darwin = {
      os = "darwin";
      arch = "aarch64";
      bundleHash = "sha256-ed/vedmTPwKYlruWGi6o9Yf1MV49QNx0NDXYUHoE2TA=";
    };
  };
  target = targets.${stdenv.hostPlatform.system};
  libkrunfwFile =
    if stdenv.hostPlatform.isDarwin then
      "libkrunfw.${lib.versions.major libkrunfwVersion}.dylib"
    else
      "libkrunfw.so.${libkrunfwVersion}";

  runtimeBundle = fetchurl {
    url = "${release}/microsandbox-${target.os}-${target.arch}.tar.gz";
    hash = target.bundleHash;
  };

  runtime = stdenv.mkDerivation {
    pname = "microsandbox-runtime";
    version = msbVersion;
    src = runtimeBundle;
    sourceRoot = ".";
    nativeBuildInputs = lib.optionals stdenv.hostPlatform.isLinux [ autoPatchelfHook ];
    buildInputs = lib.optionals stdenv.hostPlatform.isLinux [ stdenv.cc.cc.lib ];
    dontStrip = true; # libkrunfw carries the guest kernel
    # on darwin any rewrite of msb would void its signature and entitlements
    dontFixup = stdenv.hostPlatform.isDarwin;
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
        --set-default MSB_LIBKRUNFW_PATH ${runtime}/lib/${libkrunfwFile}
    '';

    passthru = { inherit runtime; };

    meta = {
      description = "Local VM sandboxes for agents, on microsandbox";
      mainProgram = "bento";
      platforms = lib.attrNames targets;
    };
  }
)
