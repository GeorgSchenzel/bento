//! What runs inside a box: bento's paths, its env, the tools flake's files
//! (the scripts of a boot among them) and the arguments of the boot script.
//! Pure: everything here is a string, tested on the host.

use std::path::Path;

use crate::config::{Config, GitKind};

/// The embedded tools' GC root (built in the box, see tools/bootstrap.sh).
pub const TOOLS: &str = "/nix/var/nix/gcroots/bento/tools";
/// The config's tools, one GC root each.
pub const EXTRA: &str = "/nix/var/nix/gcroots/bento/extra";
/// The tools' bin dir by the name a booted box has for it: a link on the
/// /var/run tmpfs, made as the last step of a boot. What bento runs by this
/// name msb doesn't find in a box that hasn't booted (exec::NotBooted).
pub const BOOTED: &str = "/var/run/bento";
/// The command wrapper every `exec` runs through (tools/bento-run.c).
pub const RUN: &str = "/var/run/bento/bento-run";
pub const BASH: &str = "/nix/var/nix/gcroots/bento/tools/bin/bash";
/// The port of the box's HTTP proxy to its cells (bento-cell's PROXY_PORT),
/// published on the box's loopback address: each box has its own address,
/// so every box can use the same port.
pub const PROXY_PORT: u16 = 7080;
/// Cells in the box (tools/bento-cell.sh).
pub const CELL_TOOL: &str = "/nix/var/nix/gcroots/bento/tools/bin/bento-cell";

/// The data disk, as msb mounts it; its subdirs are bound at boot.
pub const DATA: &str = "/bento/data";
/// The git tokens, one file per host, named after it: put there at each boot
/// (on the /var/run tmpfs: never on a disk), read by GIT_HELPER.
pub const GIT: &str = "/var/run/bento-git";
/// gh's config dir (GH_CONFIG_DIR): its hosts.yml, made at each boot from
/// the `git` hosts of kind github, beside GIT on the tmpfs.
pub const GH_CONFIG: &str = "/var/run/bento-gh";
/// glab's config dir (GLAB_CONFIG_DIR): its config.yml, made at each boot
/// from the `git` hosts of kind gitlab, beside GIT on the tmpfs.
pub const GLAB_CONFIG: &str = "/var/run/bento-glab";
/// git's credential helper in a box (tools/git-credential.sh).
pub const GIT_HELPER: &str = "/nix/var/nix/gcroots/bento/tools/bin/bento-git-credential";
/// The box's own nix-daemon (bootstrap.sh starts it).
pub const NIX_SOCK: &str = "/nix/var/nix/daemon-socket/socket";
/// The image's own programs: before the first boot's tools exist, they are
/// all there is.
pub const IMAGE_BIN: &str = "/nix/var/nix/profiles/default/bin";
/// Where the tools flake's files are written at each boot: the flake that
/// bootstrap.sh builds, and the scripts bento runs from there.
pub const FLAKE_DIR: &str = "/bento/flake";
pub const GITCONFIG: &str = "/etc/bento/gitconfig";
pub const WORKSPACE: &str = "/workspace";

/// A cell's dir.
pub fn cell_dir(cell: &str) -> String {
    format!("{WORKSPACE}/{cell}")
}

/// bento's own env, set in every process it starts (the names are
/// names::RESERVED_ENV).
pub fn own_env(config: &Config, home: &Path) -> Vec<(String, String)> {
    // /usr/local/bin before the config's tools: a wrapper there (an agent
    // preset's `claude`) shadows the tool's own binary, and execs it by its
    // full path under EXTRA
    let mut path = vec![
        format!("{TOOLS}/bin"),
        "/usr/local/sbin".into(),
        "/usr/local/bin".into(),
    ];
    for (tool, _) in &config.tools {
        path.push(format!("{EXTRA}/{tool}/bin"));
    }
    path.extend(
        [
            "/nix/var/nix/profiles/default/bin",
            "/usr/sbin",
            "/usr/bin",
            "/sbin",
            "/bin",
        ]
        .map(String::from),
    );
    let certs = format!("{TOOLS}/etc/ssl/certs/ca-bundle.crt");
    vec![
        ("PATH".into(), path.join(":")),
        ("HOME".into(), home.display().to_string()),
        ("NIX_REMOTE".into(), format!("unix://{NIX_SOCK}")),
        (
            "NIX_CONFIG".into(),
            "experimental-features = nix-command flakes".into(),
        ),
        ("NIX_SSL_CERT_FILE".into(), certs.clone()),
        ("SSL_CERT_FILE".into(), certs.clone()),
        ("GIT_SSL_CAINFO".into(), certs),
        ("GIT_CONFIG_SYSTEM".into(), GITCONFIG.into()),
        ("GH_CONFIG_DIR".into(), GH_CONFIG.into()),
        ("GLAB_CONFIG_DIR".into(), GLAB_CONFIG.into()),
        // claude allows skipping permissions as root only in a sandbox
        ("IS_SANDBOX".into(), "1".into()),
        ("TERMINFO_DIRS".into(), format!("{TOOLS}/share/terminfo")),
    ]
}

/// Merge env layers, later ones winning, keeping the first position of
/// each name.
pub fn merge_env(layers: &[&[(String, String)]]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for layer in layers {
        for (k, v) in layer.iter() {
            match out.iter_mut().find(|(name, _)| name == k) {
                Some(slot) => slot.1 = v.clone(),
                None => out.push((k.clone(), v.clone())),
            }
        }
    }
    out
}

/// The username a forge expects with a token.
pub fn git_user(kind: GitKind) -> &'static str {
    match kind {
        GitKind::Github => "x-access-token",
        GitKind::Gitlab | GitKind::Other => "oauth2",
    }
}

/// A token as read from its file: without the trailing newline.
pub fn token_text(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .trim_end_matches(['\r', '\n'])
        .to_string()
}

/// gh's hosts.yml for the hosts of kind github (`(host, token)`), None when
/// there are none. Serialized, so no token can break the YAML.
pub fn gh_hosts_yaml(hosts: &[(&str, &str)]) -> Option<String> {
    #[derive(serde::Serialize)]
    struct Host<'a> {
        oauth_token: &'a str,
        git_protocol: &'a str,
    }
    let map: std::collections::BTreeMap<&str, Host> = hosts
        .iter()
        .map(|(h, t)| {
            (
                *h,
                Host {
                    oauth_token: t,
                    git_protocol: "https",
                },
            )
        })
        .collect();
    (!map.is_empty()).then(|| serde_yaml::to_string(&map).expect("hosts.yml"))
}

/// gh's config.yml beside its hosts.yml: says the hosts are in gh's current
/// format. Without it gh migrates hosts.yml to multiple accounts first, asking
/// every host's API for its user, and one it can't reach fails every command.
pub const GH_CONFIG_YML: &str = "version: \"1\"\n";

/// glab's config.yml for the hosts of kind gitlab (`(host, token)`), None
/// when there are none.
pub fn glab_config_yaml(hosts: &[(&str, &str)]) -> Option<String> {
    #[derive(serde::Serialize)]
    struct Host<'a> {
        token: &'a str,
        api_host: &'a str,
        api_protocol: &'a str,
        git_protocol: &'a str,
    }
    #[derive(serde::Serialize)]
    struct File<'a> {
        hosts: std::collections::BTreeMap<&'a str, Host<'a>>,
    }
    let hosts: std::collections::BTreeMap<&str, Host> = hosts
        .iter()
        .map(|(h, t)| {
            let host = Host {
                token: t,
                api_host: h,
                api_protocol: "https",
                git_protocol: "https",
            };
            (*h, host)
        })
        .collect();
    (!hosts.is_empty()).then(|| serde_yaml::to_string(&File { hosts }).expect("config.yml"))
}

/// A value in a git config file: quoted, with `\` and `"` escaped and
/// newlines dropped.
fn git_value(v: &str) -> String {
    let clean: String = v.chars().filter(|c| *c != '\n' && *c != '\r').collect();
    format!("\"{}\"", clean.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The box's system git config: the credential helper (it answers for the
/// hosts that have a token), the username each configured host expects, the
/// host's identity if it has one.
pub fn gitconfig(config: &Config, identity: Option<(&str, &str)>) -> String {
    let mut out = String::new();
    if !config.git.is_empty() {
        out.push_str(&format!(
            "[credential]\n\thelper =\n\thelper = {}\n",
            git_value(GIT_HELPER)
        ));
    }
    for g in &config.git {
        out.push_str(&format!(
            "[credential \"https://{}\"]\n\tusername = {}\n",
            g.host,
            git_user(g.kind)
        ));
    }
    if let Some((name, email)) = identity {
        out.push_str(&format!(
            "[user]\n\tname = {}\n\temail = {}\n",
            git_value(name),
            git_value(email)
        ));
    }
    out
}

/// tools/boot.sh's arguments: the host's HOME, the box's gitconfig, then a
/// name and a vsock port per channel.
pub fn boot_args(config: &Config, home: &Path, identity: Option<(&str, &str)>) -> Vec<String> {
    let mut args = vec![home.display().to_string(), gitconfig(config, identity)];
    for (ch, port) in config.channel_ports() {
        args.extend([ch.name.clone(), port.to_string()]);
    }
    args
}

/// The tools flake's files, written to FLAKE_DIR at each boot.
pub const FLAKE_FILES: &[(&str, &str)] = &[
    ("flake.nix", include_str!("../tools/flake.nix")),
    ("flake.lock", include_str!("../tools/flake.lock")),
    ("bento-run.c", include_str!("../tools/bento-run.c")),
    ("bento-cell.sh", include_str!("../tools/bento-cell.sh")),
    ("bento-proxy.py", include_str!("../tools/bento-proxy.py")),
    ("bootstrap.sh", include_str!("../tools/bootstrap.sh")),
    ("boot.sh", include_str!("../tools/boot.sh")),
    ("copy-in.sh", include_str!("../tools/copy-in.sh")),
    (
        "git-credential.sh",
        include_str!("../tools/git-credential.sh"),
    ),
];

/// The tools flake's fingerprint: bootstrap.sh rebuilds the tools when it changes.
pub fn tools_hash() -> String {
    let files: Vec<&str> = FLAKE_FILES.iter().flat_map(|(n, c)| [*n, *c]).collect();
    crate::util::fingerprint(&files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use std::ffi::OsStr;

    fn cfg() -> Config {
        let inst = crate::instance::Instance::resolve(None, Some(OsStr::new("/home/u"))).unwrap();
        config::parse(
            Some(
                r#"
channels: {wok: {socket: /w.sock}, stew: {socket: /s.sock}}
tools: {claude: github:a/b/c#claude, hc: github:a/hc/d#hc}
git: {github.com: /t1, gitlab.com: /t2, ghe.example.com: {token: /t3, kind: github}}
"#,
            ),
            &inst,
        )
        .unwrap()
    }

    #[test]
    fn path_has_bentos_tools_then_usr_local_then_the_configs() {
        let env = own_env(&cfg(), Path::new("/home/u"));
        let path = &env.iter().find(|(k, _)| k == "PATH").unwrap().1;
        assert!(path.starts_with(&format!(
            "{TOOLS}/bin:/usr/local/sbin:/usr/local/bin:{EXTRA}/claude/bin:{EXTRA}/hc/bin:"
        )));
        assert_eq!(path.matches("/usr/local/bin").count(), 1);
        for (k, _) in &env {
            assert!(crate::names::is_reserved_env(k), "{k} must be reserved");
        }
    }

    #[test]
    fn env_layers_later_wins() {
        let a = vec![("A".to_string(), "1".to_string()), ("B".into(), "1".into())];
        let b = vec![("B".to_string(), "2".to_string()), ("C".into(), "2".into())];
        let c = vec![("A".to_string(), "3".to_string())];
        assert_eq!(
            merge_env(&[&a, &b, &c]),
            vec![
                ("A".to_string(), "3".to_string()),
                ("B".into(), "2".into()),
                ("C".into(), "2".into())
            ]
        );
    }

    #[test]
    fn gitconfig_names_the_helper_and_quotes_the_identity() {
        let g = gitconfig(&cfg(), Some(("A \"b\" \\c\n[core]", "a@b")));
        assert!(g.starts_with(&format!(
            "[credential]\n\thelper =\n\thelper = \"{GIT_HELPER}\"\n"
        )));
        assert!(g.contains("[credential \"https://github.com\"]\n\tusername = x-access-token\n"));
        assert!(g.contains("[credential \"https://gitlab.com\"]\n\tusername = oauth2\n"));
        assert!(
            g.contains("[credential \"https://ghe.example.com\"]\n\tusername = x-access-token\n")
        );
        assert!(g.contains("name = \"A \\\"b\\\" \\\\c[core]\""));
        assert_eq!(g.matches("[core]").count(), 1); // inside a quoted value only
        assert!(!g.contains("\n[core]"));
        // no git hosts: no helper
        assert_eq!(gitconfig(&Config::default(), None), "");
    }

    #[test]
    fn gh_and_glab_configs() {
        assert_eq!(gh_hosts_yaml(&[]), None);
        assert_eq!(glab_config_yaml(&[]), None);
        assert_eq!(
            gh_hosts_yaml(&[("github.com", "ghp_1")]).unwrap(),
            "github.com:\n  oauth_token: ghp_1\n  git_protocol: https\n"
        );
        assert_eq!(
            glab_config_yaml(&[("gitlab.tuwien.ac.at", "glpat-1")]).unwrap(),
            "hosts:\n  gitlab.tuwien.ac.at:\n    token: glpat-1\n    api_host: gitlab.tuwien.ac.at\n    api_protocol: https\n    git_protocol: https\n"
        );
        // a token YAML would read as something else stays a string
        let nasty = "a: b\n- #'\"x";
        let y = glab_config_yaml(&[("h.example:8443", nasty)]).unwrap();
        let v: serde_yaml::Value = serde_yaml::from_str(&y).unwrap();
        assert_eq!(v["hosts"]["h.example:8443"]["token"].as_str(), Some(nasty));
        assert_eq!(
            v["hosts"]["h.example:8443"]["api_host"].as_str(),
            Some("h.example:8443")
        );
        assert_eq!(token_text(b"tok\r\n\n"), "tok");
        assert_eq!(token_text(b"tok"), "tok");
    }

    #[test]
    fn the_git_helper_answers_get_for_a_host_with_a_token() {
        let dir = std::env::temp_dir().join(format!("bento-gh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("git.example.org:8443"), "secret-1\n").unwrap();
        let script = include_str!("../tools/git-credential.sh").replace(GIT, dir.to_str().unwrap());
        let run = |arg: &str, host: &str| {
            use std::io::Write as _;
            let mut c = std::process::Command::new("bash")
                .args(["-c", &script, "bash", arg])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let input = format!("protocol=https\nhost={host}\nusername=oauth2\n\n");
            c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
            String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap()
        };
        assert_eq!(run("get", "git.example.org:8443"), "password=secret-1\n");
        assert_eq!(run("store", "git.example.org:8443"), "");
        for other in ["other.example.org", "../git.example.org:8443", ""] {
            assert_eq!(run("get", other), "", "{other}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn boot_scripts_arguments() {
        assert_eq!(
            boot_args(&cfg(), Path::new("/home/u/it's $(x)"), None)[..1],
            ["/home/u/it's $(x)"]
        );
        // channels by name, their vsock ports in that order
        assert_eq!(
            boot_args(&cfg(), Path::new("/h"), None)[2..],
            ["stew", "6000", "wok", "6001"]
        );
    }

    #[test]
    fn the_scripts_parse() {
        for (name, content) in FLAKE_FILES.iter().filter(|(n, _)| n.ends_with(".sh")) {
            let out = std::process::Command::new("bash")
                .args(["-n", "-c", content])
                .output()
                .unwrap();
            let s = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{name}: {s}");
        }
    }
}
