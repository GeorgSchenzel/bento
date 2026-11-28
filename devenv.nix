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

  languages.python = {
    enable = true;
    # pyyaml: the unit tests run tools/bento-proxy.py, which reads bento.yaml
    package = pkgs.python3.withPackages (ps: [ ps.pyyaml ]);
  };

  env.SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
}
