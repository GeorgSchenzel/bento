{ pkgs, ... }:

{
  # case A: everything baked into the image via `devenv container`
  # (mirrors bento's BOX_NIX: agent tooling lives in the image)
  packages = with pkgs; [
    git
    opencode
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
