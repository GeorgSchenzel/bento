{
  # Embedded into the bento binary and built by the builder VM into the GC
  # root /nix/var/nix/gcroots/bento/tools; every box gets its bin/ on PATH.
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
          bento-dockerd = script "bento-dockerd" "${pkgs.python3}/bin/python3" ./bento-dockerd.py;
          # its own python (bento.yaml is YAML): the box's python3 stays plain
          bento-proxy =
            script "bento-proxy" "${pkgs.python3.withPackages (ps: [ ps.pyyaml ])}/bin/python3"
              ./bento-proxy.py;
        in
        {
          default = pkgs.buildEnv {
            name = "bento-tools";
            # agents and other extra tools come from the config's `tools`
            paths = with pkgs; [
              bento-run
              bento-cell # cells: namespaces, NAT, the resolver
              bento-dockerd # a cell's docker socket, dockerd on first use
              bento-proxy # the box's HTTP proxy to its cells
              bashInteractive # bento's scripts and `enter`
              coreutils
              findutils
              gnugrep
              gnused
              gnutar # cp and copy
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
              socat # channel shims and nix forwarding
              ncurses # terminfo for the host's TERM
              iproute2 # cells' namespaces and veths
              nftables # cells' NAT
              dnsmasq # the in-box resolver
            ];
          };
        }
      );
    };
}
