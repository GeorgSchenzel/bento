{
  description = "bento size-compare: clean general-purpose devenv base image";

  inputs = {
    # same pins as compare/*/devenv.lock
    nixpkgs.url = "github:cachix/devenv-nixpkgs/256551e45f6303e142ab4a98be1bf243feb77dc0";
    devenv.url = "github:cachix/devenv/df5c75a82c3ac3d70a13c90fb869b7e44470a118";
    nix2container.url = "github:nlewo/nix2container/76be9608a7f4d6c985d28b0e7be903ae2547df3e";

    # pristine nixpkgs tree behind the devenv-nixpkgs fork (pre-bake variant)
    nixpkgs-src = {
      url = "github:NixOS/nixpkgs/c8f90650c15282fa8656a041bfbbd2403997a9a7";
      flake = false;
    };
    # remaining devenv.yaml inputs of the test project (pre-bake variant)
    rust-overlay.url = "github:oxalica/rust-overlay/494680f9ffa2b4bf9f2df0f442c7096e44adfa00";
    mk-shell-bin.url = "github:rrbutani/nix-mk-shell-bin/ff5d8bd4d68a347be5042e2f16caee391cd75887";
  };

  nixConfig = {
    extra-substituters = [ "https://devenv.cachix.org" ];
    extra-trusted-public-keys = [ "devenv.cachix.org-1:w1cLUi8dv3hnoSPGAuibQv+f9TZLr6cv/Hm9XgU50cw=" ];
  };

  outputs =
    {
      self,
      nixpkgs,
      devenv,
      nix2container,
      nixpkgs-src,
      rust-overlay,
      mk-shell-bin,
    }:
    let
      # contents target linux; the nix2container packing derivations run on
      # the build host (mirrors devenv's containers module)
      system = "aarch64-linux";
      hostSystem = "aarch64-darwin";
      pkgs = import nixpkgs { inherit system; };
      n2c = nix2container.packages.${hostSystem}.nix2container;

      # the cached upstream devenv binary (keep its own inputs: cache hit)
      devenvPkg = devenv.packages.${system}.default;

      profile = pkgs.buildEnv {
        name = "general-profile";
        paths = [
          pkgs.nix
          pkgs.git
          pkgs.opencode
          devenvPkg
          pkgs.bashInteractive
          pkgs.coreutils
          pkgs.cacert
          pkgs.iana-etc
        ];
        pathsToLink = [ "/bin" ];
      };

      rootfs = pkgs.runCommand "general-rootfs" { } ''
        mkdir -p $out/etc/nix $out/tmp $out/root $out/workspace $out/bin
        ln -s ${pkgs.bashInteractive}/bin/sh $out/bin/sh
        ln -s ${pkgs.bashInteractive}/bin/bash $out/bin/bash
        cat > $out/etc/passwd <<EOF
        root:x:0:0:root:/root:/bin/sh
        nobody:x:65534:65534:unprivileged:/:/bin/sh
        nixbld:x:30000:
        nixbld1:x:30001:30000:Nix build user 1:/var/empty:/bin/sh
        nixbld2:x:30002:30000:Nix build user 2:/var/empty:/bin/sh
        nixbld3:x:30003:30000:Nix build user 3:/var/empty:/bin/sh
        nixbld4:x:30004:30000:Nix build user 4:/var/empty:/bin/sh
        nixbld5:x:30005:30000:Nix build user 5:/var/empty:/bin/sh
        nixbld6:x:30006:30000:Nix build user 6:/var/empty:/bin/sh
        nixbld7:x:30007:30000:Nix build user 7:/var/empty:/bin/sh
        nixbld8:x:30008:30000:Nix build user 8:/var/empty:/bin/sh
        nixbld9:x:30009:30000:Nix build user 9:/var/empty:/bin/sh
        nixbld10:x:30010:30000:Nix build user 10:/var/empty:/bin/sh
        EOF
        cat > $out/etc/group <<EOF
        root:x:0:
        nogroup:x:65534:
        nixbld:x:30000:nixbld1,nixbld2,nixbld3,nixbld4,nixbld5,nixbld6,nixbld7,nixbld8,nixbld9,nixbld10
        EOF
        cat > $out/etc/nix/nix.conf <<EOF
        sandbox = false
        build-users-group =
        experimental-features = nix-command flakes
        substituters = https://cache.nixos.org https://devenv.cachix.org
        trusted-public-keys = cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY= devenv.cachix.org-1:w1cLUi8dv3hnoSPGAuibQv+f9TZLr6cv/Hm9XgU50cw=
        EOF
      '';

      mkImage =
        {
          name ? "bento-general",
          extraLayerDeps ? [ ],
        }:
        n2c.buildImage {
          inherit name;
          tag = "latest";
          initializeNixDatabase = true;
          nixUid = 0;
          nixGid = 0;

          copyToRoot = [ rootfs ];

          layers = [
            (n2c.buildLayer {
              deps = [
                profile
                pkgs.nix
                devenvPkg
                pkgs.git
                pkgs.opencode
              ] ++ extraLayerDeps;
            })
          ];

          perms = [
            {
              path = rootfs;
              regex = "/tmp";
              mode = "1777";
              uid = 0;
              gid = 0;
              uname = "root";
              gname = "root";
            }
          ];

          config = {
            Env = [
              "PATH=${profile}/bin:/bin"
              "HOME=/root"
              "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
              "NIX_SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
            ];
            WorkingDir = "/workspace";
            Cmd = [ "${pkgs.coreutils}/bin/sleep" "infinity" ];
          };
        };
    in
    {
      packages.${hostSystem} = {
        # clean base: nix + git + opencode + devenv, zero install residue
        generalImage = mkImage { };

        # same, with the flake source trees the runtime devenv will fetch
        generalImageCached = mkImage {
          extraLayerDeps = [
            nixpkgs-src
            devenv.outPath
            nix2container.outPath
            rust-overlay.outPath
            mk-shell-bin.outPath
          ];
        };
      };
    };
}
