{
  description = "bento: local VM sandboxes for agents, on microsandbox";

  # Used to build the bento package. The dev shell is devenv's (devenv.nix).
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs, ... }:
    let
      # Linux for now; macOS (Apple Silicon) is for later
      packageSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs packageSystems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          bento = pkgs.callPackage ./nix/package.nix { };
          default = self.packages.${system}.bento;
        }
      );

      overlays.default = final: _prev: { bento = final.callPackage ./nix/package.nix { }; };

      homeManagerModules.bento = import ./nix/home-manager.nix self packageSystems;
    };
}
