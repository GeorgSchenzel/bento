{ pkgs, ... }:

{
  # case B: git/opencode/devenv are installed in the general-purpose
  # base image (nixos/nix); the devenv shell only adds the project env
  packages = with pkgs; [
    ripgrep
    fd
    fzf
    jq
  ];

  languages.rust = {
    enable = true;
    channel = "stable";
  };

  languages.python.enable = true;

  services.postgres.enable = true;
}
