{ pkgs, ... }:

{
  packages = with pkgs; [
    coreutils
    findutils
    gnugrep
    gnused
    git
    curl
    cacert
    procps
  ];

  languages.rust = {
    enable = true;
    channel = "stable";
  };

  # the unit tests run tools/bento-proxy.py
  languages.python.enable = true;

  env.SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
}
