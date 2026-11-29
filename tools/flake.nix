{
  # Embedded into the bento binary and built in each box, into its store's
  # GC root /nix/var/nix/gcroots/bento/tools; the box gets its bin/ on PATH.
  description = "bento box tools";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      systems = [
        "aarch64-linux"
        "x86_64-linux"
      ];
    in
    {
      packages = nixpkgs.lib.genAttrs systems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          # every `bento exec` runs its command through this (bento-run.c)
          bento-run = pkgs.runCommandCC "bento-run" { } ''
            mkdir -p $out/bin
            $CC -O2 -Wall -o $out/bin/bento-run ${./bento-run.c}
          '';
          # bento's in-box scripts, with their interpreters fixed
          script =
            name: interpreter: src:
            pkgs.runCommand name { } ''
              mkdir -p $out/bin
              { echo "#!${interpreter}"; tail -n +2 ${src}; } > $out/bin/${name}
              chmod 755 $out/bin/${name}
            '';
          bento-cell = script "bento-cell" "${pkgs.bash}/bin/bash" ./bento-cell.sh;
          # each cell's docker socket until its first connection (bento-cell);
          # of systemd only this, which docker's closure has already
          socket-activate = pkgs.runCommand "systemd-socket-activate" { } ''
            mkdir -p $out/bin
            ln -s ${pkgs.systemdMinimal}/bin/systemd-socket-activate $out/bin/
          '';
          bento-proxy = script "bento-proxy" "${pkgs.python3}/bin/python3" ./bento-proxy.py;
          bento-git-credential = script "bento-git-credential" "${pkgs.bash}/bin/bash" ./git-credential.sh;
        in
        {
          default = pkgs.buildEnv {
            name = "bento-tools";
            # agents and other extra tools come from the config's `tools`
            paths = with pkgs; [
              bento-run
              bento-cell # cells: namespaces, NAT, the resolver
              socket-activate # the cells' docker sockets, a dockerd on first use
              bento-proxy # the box's HTTP proxy to its cells
              bento-git-credential # git's credential helper: the tokens of a boot
              bashInteractive # bento's scripts and `enter`
              coreutils
              findutils
              gnugrep
              gnused
              gnutar # copy
              gzip
              procps
              util-linux # mount, findmnt, setsid for the boot script
              cacert # git and nix over https
              devenv
              docker # a dockerd per cell; includes compose and buildx
              git
              just
              python3
              uv
              socat # channel shims
              ncurses # terminfo for the host's TERM
              iproute2 # cells' namespaces and veths, `ss` for their ports
              nftables # cells' NAT
              dnsmasq # the in-box resolver
            ];
          };
        }
      );
    };
}
