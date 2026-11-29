{
  description = "bento: local VM sandboxes for agents, on microsandbox";

  # Used to build the bento package. The dev shell is devenv's (devenv.nix).
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  # builds the dependencies apart from bento's own code; it has no inputs
  inputs.crane.url = "github:ipetkov/crane";

  outputs =
    {
      self,
      nixpkgs,
      crane,
      ...
    }:
    let
      package = pkgs: pkgs.callPackage ./nix/package.nix { craneLib = crane.mkLib pkgs; };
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
          bento = package pkgs;
          default = self.packages.${system}.bento;
        }
      );

      overlays.default = final: _prev: { bento = package final; };

      homeManagerModules.bento = import ./nix/home-manager.nix self packageSystems;
    };
}
