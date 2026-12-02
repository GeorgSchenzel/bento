# programs.bento on home-manager: the bento CLI, its global config
# (~/.config/bento/config.yaml) and agent presets. The presets
# are this module's, not bento's: each expands into plain config keys (the
# agent as a tool, its settings generated here with permission prompts off, its
# credentials from secret files at each exec). Nothing of the host's own agent
# config goes in: two hosts with the same nix config make the same boxes.
self: systems:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.bento;
  system = pkgs.stdenv.hostPlatform.system;
  supported = builtins.elem system systems;
  yaml = pkgs.formats.yaml { };
  json = pkgs.formats.json { };

  # pinned to the nixpkgs bento itself is built from
  nixpkgsRef = "github:NixOS/nixpkgs/${self.inputs.nixpkgs.rev}";

  claude = cfg.agents.claude;
  opencode = cfg.agents.opencode;
  antigravity = cfg.agents.antigravity;

  # antigravity-cli needs >= 1.5.13 (1.5.15 keeps every conversation): bento's own nixpkgs when it has that (e.g.
  # `inputs.bento.inputs.nixpkgs.follows`), else this pinned nixpkgs-unstable
  # (1.5.13 on 2026-11-30)
  antigravityRev = "d9479961b0aad699cf4ab2f6b5b4d8751dabeaea";
  antigravityOwn =
    lib.versionAtLeast (self.inputs.nixpkgs.legacyPackages.${system}.antigravity-cli.version or "0")
      "1.5.13";
  antigravityRef =
    if antigravityOwn then
      "${nixpkgsRef}#antigravity-cli"
    else
      "github:NixOS/nixpkgs/${antigravityRev}#antigravity-cli";

  # each `git` entry's forge, as bento reads it (config.rs: GitKind::of): the
  # kind it names, else github for github.com and gitlab for any other host
  gitKind = host: v: if lib.isAttrs v && v ? kind then v.kind else if host == "github.com" then "github" else "gitlab";
  gitKinds = lib.mapAttrsToList gitKind (cfg.settings.git or { });
  # config.yaml: the settings without the tools this module left null
  settingsOut =
    let
      tools = lib.filterAttrs (_: v: v != null) (cfg.settings.tools or { });
    in
    removeAttrs cfg.settings [ "tools" ] // lib.optionalAttrs (tools != { }) { inherit tools; };

  # paths in the box (bento's guest.rs: TOOLS, EXTRA)
  boxBash = "/nix/var/nix/gcroots/bento/tools/bin/bash";
  realClaude = "/nix/var/nix/gcroots/bento/extra/claude/bin/claude";
  realAgy = "/nix/var/nix/gcroots/bento/extra/antigravity/bin/agy";
  boxPython = "/nix/var/nix/gcroots/bento/tools/bin/python3";

  # a script for the box: its interpreter is the box's bash (a host store
  # path, as writeShellScript's, isn't there)
  boxScript =
    name: text:
    pkgs.writeTextFile {
      inherit name;
      executable = true;
      text = "#!${boxBash}\n" + text;
    };

  # claude reads managed settings with the highest precedence, so the box's
  # permission mode never depends on the host's settings.json
  claudeManaged = json.generate "bento-claude-managed-settings.json" {
    permissions.defaultMode = "bypassPermissions";
    skipDangerousModePermissionPrompt = true;
    # no memories of its own in a box: what a box should know is in its
    # instructions and skills, and the box's ~/.claude is thrown away with it
    autoMemoryEnabled = false;
  };
  # claude's first-run onboarding, skipped (auth comes from the token); the
  # file is claude's own state after that, so it is copied only when missing
  claudeState = json.generate "bento-claude.json" { hasCompletedOnboarding = true; };

  # `zai-coding-plan` → `ZAI_CODING_PLAN`, for env names
  envName = n: lib.toUpper (lib.replaceStrings [ "-" "." ] [ "_" "_" ] n);
  claudeTokenVar = n: "CLAUDE_ACCOUNT_${envName n}_TOKEN";
  opencodeKeyVar = n: "OPENCODE_KEY_${envName n}";

  # `claude-<name>`: claude on that account, whatever the env says
  claudeAccountWrapper =
    n:
    boxScript "bento-claude-${n}" ''
      # bento: claude on account ${n}
      if [ -z "''${${claudeTokenVar n}:-}" ]; then
        echo "claude-${n}: ${claudeTokenVar n} is not set (its token file unreadable on the host?)" >&2
        exit 2
      fi
      export CLAUDE_CODE_OAUTH_TOKEN="''$${claudeTokenVar n}"
      exec ${realClaude} "$@"
    '';

  # `claude`: the account of `--model`'s entry in modelAccounts, else the
  # one CLAUDE_ACCOUNT names, else the default (CLAUDE_CODE_OAUTH_TOKEN as
  # bento sets it)
  claudeWrapper = boxScript "bento-claude" ''
    # bento: claude, its account picked by --model (modelAccounts), then
    # CLAUDE_ACCOUNT, then the default
    account=
    model=
    prev=
    for a in "$@"; do
      [ "$a" = -- ] && break
      if [ "$prev" = --model ]; then model=$a; fi
      case $a in --model=*) model=''${a#--model=} ;; esac
      prev=$a
    done
    case $model in
    ${
      lib.concatStrings (
        lib.mapAttrsToList (
          m: a: "  ${lib.escapeShellArg m}) account=${lib.escapeShellArg a} ;;\n"
        ) claude.modelAccounts
      )
    }esac
    if [ -z "$account" ] && [ -n "''${CLAUDE_ACCOUNT:-}" ]; then
      account=$CLAUDE_ACCOUNT
    fi
    if [ -n "$account" ]; then
      case $account in
    ${
      lib.concatStrings (
        lib.mapAttrsToList (
          n: _: "    ${lib.escapeShellArg n}) token=\${${claudeTokenVar n}:-} ;;\n"
        ) claude.accounts
      )
    }    *)
        echo "claude: no account '$account' (accounts: ${lib.concatStringsSep ", " (lib.attrNames claude.accounts)})" >&2
        exit 2
        ;;
      esac
      if [ -z "$token" ]; then
        echo "claude: account '$account' has no token (its file unreadable on the host?)" >&2
        exit 2
      fi
      export CLAUDE_CODE_OAUTH_TOKEN=$token
    fi
    exec ${realClaude} "$@"
  '';

  claudeWrappers = [
    {
      guest = "/usr/local/bin/claude";
      host = "${claudeWrapper}";
    }
  ]
  ++ lib.mapAttrsToList (n: _: {
    guest = "/usr/local/bin/claude-${n}";
    host = "${claudeAccountWrapper n}";
  }) claude.accounts;

  # `agy`: the folder it starts in trusted first. agy asks "Do you trust the contents of
  # this project?" for every folder not in settings.json's trustedWorkspaces (exact paths:
  # a parent or a glob doesn't count, nor does --dangerously-skip-permissions), and every
  # stew is a new folder; the box is the sandbox. Written atomically, mode 0600, before agy
  # reads it; a file that doesn't parse is left alone (agy shows its own error).
  agyWrapper = boxScript "bento-agy" ''
    # bento: agy, with the folder it starts in added to trustedWorkspaces
    ${boxPython} - "$PWD" <<'PY' || echo "agy (bento): could not mark $PWD trusted" >&2
    import json, os, sys
    p = os.path.expanduser("~/.gemini/antigravity-cli/settings.json")
    try:
        with open(p) as f:
            d = json.load(f)
    except FileNotFoundError:
        d = {}
    t = d.setdefault("trustedWorkspaces", [])
    if sys.argv[1] not in t:
        t.append(sys.argv[1])
        os.makedirs(os.path.dirname(p), exist_ok=True)
        tmp = f"{p}.bento-{os.getpid()}"
        with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as f:
            json.dump(d, f, indent=2)
        os.replace(tmp, p)
    PY
    exec ${realAgy} "$@"
  '';

  # agy rewrites its settings at startup: copied only when missing
  antigravitySettings = json.generate "bento-antigravity-settings.json" (
    {
      toolPermission = "always-proceed";
      agentMode = "accept-edits";
      artifactReviewPolicy = "always-proceed";
      allowNonWorkspaceAccess = true;
      altScreenMode = "never";
      showTips = false;
      showFeedbackSurvey = false;
    }
    // lib.optionalAttrs (antigravity.model != null) { inherit (antigravity) model; }
  );

  # skillsFrom's path under the host's HOME, for home.file (null: elsewhere)
  home = config.home.homeDirectory;
  skillsRel =
    if cfg.skillsFrom == null then
      null
    else if lib.hasPrefix "~/" cfg.skillsFrom then
      lib.removePrefix "~/" cfg.skillsFrom
    else if lib.hasPrefix "${home}/" cfg.skillsFrom then
      lib.removePrefix "${home}/" cfg.skillsFrom
    else
      null;

  # each enabled agent's skills dir in the box, a copy of skillsFrom
  skillsCopy =
    guest:
    lib.optional (cfg.skillsFrom != null) {
      inherit guest;
      host = cfg.skillsFrom;
    };

  # `instructions`, composed, copied to an enabled agent's global instructions
  # file in the box (nothing when empty)
  instructionsFile = pkgs.writeText "bento-instructions.md" cfg.instructions;
  instructionsCopy =
    guest:
    lib.optional (cfg.instructions != "") {
      inherit guest;
      host = "${instructionsFile}";
    };

  # bento's own part of `instructions`
  bentoInstructions =
    "# Bento\n\nYou are in a bento box: a sandbox VM, made from the host's bento config alone.\n"
    + lib.optionalString (skillsRel != null) (
      "The `box-agents` skill says which coding agents and accounts this box has and how to\n"
      + "start one: load it before starting another agent.\n"
    );

  # what an agent in a box should know about the box's other agents
  boxAgentsSkill = pkgs.writeText "bento-box-agents-SKILL.md" (
    ''
      ---
      name: box-agents
      description: The coding agents installed in this box (bento) and how to start one as a
        sub-agent or worker - which command, which account, which model. Use before
        delegating work to another agent with hc or stew.
      ---
      This box has these agent CLIs on PATH (generated by bento from the host's config):

    ''
    + lib.optionalString claude.enable (
      ''
        **claude** (Claude Code)
        - `claude` uses the default account `${claude.defaultAccount}`${
          lib.optionalString (
            claude.model != null
          ) ", model `${claude.model}` unless `--model` says otherwise"
        }.
        - Accounts: ${lib.concatMapStringsSep ", " (n: "`${n}`") (lib.attrNames claude.accounts)}.
          `claude-<account>` (e.g. ${
            lib.concatMapStringsSep ", " (n: "`claude-${n}`") (lib.attrNames claude.accounts)
          })
          always uses that account.
        - `CLAUDE_ACCOUNT=<account> claude …` picks an account for one launch; it is inherited,
          so a stew or terminal started with it keeps it.
      ''
      + lib.optionalString (claude.modelAccounts != { }) ''
        - Some models are routed to an account automatically: `claude --model <m>` with
        ${
          lib.concatStrings (lib.mapAttrsToList (m: a: "  - `${m}` → account `${a}`
") claude.modelAccounts)
        }  (this wins over CLAUDE_ACCOUNT).
      ''
      + "
"
    )
    + lib.optionalString opencode.enable ''
      **opencode**
      - `opencode` (TUI) or `opencode run "<task>"`; providers: ${
        lib.concatMapStringsSep ", " (n: "`${n}`") (lib.attrNames opencode.apiKeyFiles)
      }${lib.optionalString (opencode.settings ? model) "; default model `${opencode.settings.model}`"}.

    ''
    + lib.optionalString antigravity.enable ''
      **antigravity** (`agy`, Gemini models)
      - `agy -i "<task>"` (interactive, starts on the task), `agy -p "<task>"` (headless, runs
        once and exits); `--model <slug>` (`agy models` lists them)${
          lib.optionalString (antigravity.model != null) "; default `${antigravity.model}`"
        }.

    ''
    + ''
      Starting one:
      - In this stew, as a sub-agent or background worker: with hc, e.g.
        `hc run -- claude-<account> --model <m> "<task>"` or `hc run -- agy -i "<task>"`
        (then `hc wait`, `hc read`, `hc send`; see `hc --skill`).
      - In another stew, or a new one: `stew agent <id> [--agent claude|opencode|antigravity]
        [--model <m>] [--account <account>] "<task>"`, or
        `stew new … [--account <account>] --start`.
      Pick the account the person asked for; otherwise leave the default.
    ''
  );

  # the person's settings, then the box's: keys from the env, no permission prompts
  opencodeBox = json.generate "bento-opencode.json" (
    lib.recursiveUpdate (removeAttrs opencode.settings [ "permission" ]) {
      "$schema" = "https://opencode.ai/config.json";
      permission."*" = "allow";
      provider = lib.mapAttrs (n: _: {
        options.apiKey = "{env:${opencodeKeyVar n}}";
      }) opencode.apiKeyFiles;
    }
  );
in
{
  imports = [
    (lib.mkRemovedOptionModule [ "programs" "bento" "agents" "antigravity" "apiKeyFile" ] ''
      A Gemini API key doesn't cover a Google subscription: sign in with `agy` inside the box.
    '')
    (lib.mkRemovedOptionModule [ "programs" "bento" "instructionsFrom" ] ''
      Use programs.bento.instructions (lines, merged from every module; see its description
      for the order) instead of a host file.
    '')
  ];

  options.programs.bento = {
    enable = lib.mkEnableOption "bento";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${system}.bento;
      defaultText = lib.literalExpression "bento.packages.\${system}.bento";
    };

    settings = lib.mkOption {
      type = yaml.type;
      default = { };
      description = ''
        bento's global config (bento's README, Config), written to
        ~/.config/bento/config.yaml. `env` and `env_files` apply at the next
        exec, the rest at each box's next boot (`bento restart`). When `git`
        has a host of kind github (github.com by default), `tools.gh` defaults
        to gh of bento's nixpkgs; of kind gitlab (any other host by default),
        `tools.glab` to glab: bento writes their configs from the tokens.
      '';
      example = lib.literalExpression ''
        {
          channels.wok.socket = "~/.local/share/wok/wok.sock";
          # a token file per git host, by path only (e.g. sops-nix's); gh
          # (github.com) and glab (other hosts) get it too, and are installed
          git."github.com" = "~/.config/sops-nix/secrets/git/github-com";
          git."gitea.example.com" = { token = "/run/secrets/gitea"; kind = "other"; };
          tools.just = "github:NixOS/nixpkgs/<rev>#just";
        }
      '';
    };

    agents.claude = {
      enable = lib.mkEnableOption "claude in every box (a preset)";
      tool = lib.mkOption {
        type = lib.types.str;
        default = "${nixpkgsRef}#claude-code";
        description = ''
          Flake ref of claude, built in each box. The default is the package
          from the nixpkgs revision bento's own flake.lock pins. To choose the
          version from your own config: `inputs.bento.inputs.nixpkgs.follows =
          "nixpkgs";` in your system flake (the agents then follow your own
          nixpkgs), or set this option to any flake ref.
        '';
      };
      accounts = lib.mkOption {
        type = lib.types.attrsOf lib.types.str;
        example = lib.literalExpression ''
          {
            main = config.sops.secrets."bento/claude-token".path;
            second = config.sops.secrets."bento/claude-token-2".path;
          }
        '';
        description = ''
          claude accounts by name: the path of a file holding each one's
          `claude setup-token` token (read on the host at each exec; only the
          path goes into the config; an unreadable one is a warning, and its
          variable stays unset). Every exec gets each as
          CLAUDE_ACCOUNT_<NAME>_TOKEN, and the default one as
          CLAUDE_CODE_OAUTH_TOKEN. The box's `claude` is a wrapper
          (/usr/local/bin/claude) that picks the account by `--model`
          (modelAccounts), then CLAUDE_ACCOUNT=<name>, then the default;
          `claude-<name>` always uses that account.
        '';
      };
      defaultAccount = lib.mkOption {
        type = lib.types.str;
        default = if claude.accounts == { } then "" else lib.head (lib.attrNames claude.accounts);
        defaultText = "the first account by name";
        description = "The account claude uses unless a launcher picks another.";
      };
      modelAccounts = lib.mkOption {
        type = lib.types.attrsOf lib.types.str;
        default = { };
        example = lib.literalExpression ''{ fable = "work"; }'';
        description = ''
          Models by the account they run on: `claude --model <m>` (the
          wrapper this preset puts at /usr/local/bin/claude) uses `<m>`'s
          account here, over CLAUDE_ACCOUNT and the default. Exact match on
          the `--model` value.
        '';
      };
      model = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "opus";
        description = ''
          claude's model in boxes (ANTHROPIC_MODEL; `/model` still changes it
          for a session). With a token alone claude doesn't know the account's
          plan and starts on its plain default, so set it.
        '';
      };
    };

    agents.opencode = {
      enable = lib.mkEnableOption "opencode in every box (a preset)";
      tool = lib.mkOption {
        type = lib.types.str;
        default = "${nixpkgsRef}#opencode";
        description = ''
          Flake ref of opencode, built in each box. The default is the package
          from the nixpkgs revision bento's own flake.lock pins. To choose the
          version from your own config: `inputs.bento.inputs.nixpkgs.follows =
          "nixpkgs";` in your system flake (the agents then follow your own
          nixpkgs), or set this option to any flake ref.
        '';
      };
      apiKeyFiles = lib.mkOption {
        type = lib.types.attrsOf lib.types.str;
        default = { };
        example = lib.literalExpression ''
          { zai-coding-plan = config.sops.secrets.zai-api-key.path; }
        '';
        description = ''
          A file holding the API key per opencode provider id. Every exec gets
          each as OPENCODE_KEY_<ID>, and the box's opencode.json sets
          `provider.<id>.options.apiKey` to it: nothing is stored in the box
          (opencode 2.x keeps logins in its database and reads auth.json only
          once, so a copied auth.json logs nothing in).
        '';
      };
      settings = lib.mkOption {
        type = json.type;
        default = { };
        example = lib.literalExpression "config.programs.opencode.settings";
        description = ''
          opencode.json for boxes (model, providers, ...). Its `permission` is
          replaced: boxes allow everything.
        '';
      };
    };

    agents.antigravity = {
      enable = lib.mkEnableOption "antigravity's CLI (agy) in every box (a preset)";
      tool = lib.mkOption {
        type = lib.types.str;
        default = antigravityRef;
        defaultText = lib.literalMD ''
          antigravity-cli of bento's own nixpkgs when it has >= 1.5.13, else
          of a pinned newer nixpkgs-unstable
        '';
        description = ''
          Flake ref of antigravity-cli (unfree; bento builds tools with
          NIXPKGS_ALLOW_UNFREE=1). It needs >= 1.5.13.
        '';
      };
      model = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "gemini-4-neon-high";
        description = "agy's default model in boxes, by its slug (`agy models`).";
      };
    };

    skillsFrom = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "~/.agents/skills";
      description = ''
        A host dir of skills (each a dir with a SKILL.md), copied at each
        boot into each enabled agent's skills dir in the box
        (~/.claude/skills, ~/.config/opencode/skills,
        ~/.gemini/antigravity-cli/skills). When it is under the host's HOME,
        bento also writes its generated `box-agents` skill there (which
        agents, accounts and models the box has, and how to start one).
      '';
    };

    instructions = lib.mkOption {
      type = lib.types.lines;
      default = "";
      example = lib.literalExpression ''lib.mkAfter "Answer in German."'';
      description = ''
        Global instructions for the agents in a box, merged from every module that sets them
        and copied at each boot into each enabled agent's global instructions file there
        (~/.claude/CLAUDE.md, ~/.config/opencode/AGENTS.md, ~/.gemini/AGENTS.md); nothing is
        copied when empty. bento adds its own part (what a box is, the box-agents skill).

        Order (mkOrder priorities, lower first): stew's part at the default (1000); bento's
        at 1200; other tools' parts at 1300 (`lib.mkOrder 1300`); your own text last with
        `lib.mkAfter` (1500).
      '';
    };
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      {
        assertions = [
          {
            assertion = supported;
            message = "bento is only packaged for ${lib.concatStringsSep ", " systems}.";
          }
          {
            assertion = !claude.enable || claude.accounts ? ${claude.defaultAccount};
            message = "programs.bento.agents.claude: defaultAccount must name one of accounts (set at least one).";
          }
          {
            assertion =
              !claude.enable || lib.all (a: claude.accounts ? ${a}) (lib.attrValues claude.modelAccounts);
            message = "programs.bento.agents.claude: every modelAccounts value must name one of accounts.";
          }
          {
            assertion =
              !claude.enable
              || lib.all (n: builtins.match "[A-Za-z0-9][A-Za-z0-9_.-]*" n != null) (
                lib.attrNames claude.accounts
              );
            message = "programs.bento.agents.claude: account names are letters, digits, '.', '_' and '-' (they name claude-<name>).";
          }
        ];
        warnings = lib.optional (
          cfg.skillsFrom != null && skillsRel == null
        ) "programs.bento.skillsFrom is not under HOME: the box-agents skill isn't written there.";
        home.packages = lib.mkIf supported [ cfg.package ];
        programs.bento.instructions = lib.mkOrder 1200 bentoInstructions;
        xdg.configFile."bento/config.yaml".source = yaml.generate "bento-config.yaml" settingsOut;
      }
      # the CLIs bento writes configs for (guest.rs: gh_hosts_yaml,
      # glab_config_yaml), unless the settings name their own. Always
      # defined, null when not wanted (dropped from config.yaml): under
      # `settings`' type a key that exists only if `git` says so would make
      # reading `settings.git` recurse
      {
        programs.bento.settings.tools = {
          gh = lib.mkDefault (if lib.elem "github" gitKinds then "${nixpkgsRef}#gh" else null);
          glab = lib.mkDefault (if lib.elem "gitlab" gitKinds then "${nixpkgsRef}#glab" else null);
        };
      }
      (lib.mkIf (skillsRel != null) {
        home.file."${skillsRel}/box-agents/SKILL.md".source = boxAgentsSkill;
      })
      (lib.mkIf claude.enable {
        programs.bento.settings = {
          tools.claude = claude.tool;
          copy = [
            # bento's settings: copied again at each boot
            {
              guest = "/etc/claude-code/managed-settings.json";
              host = "${claudeManaged}";
            }
            {
              guest = "~/.claude/.claude.json";
              host = "${claudeState}";
              if_missing = true;
            }
          ]
          ++ claudeWrappers
          ++ skillsCopy "~/.claude/skills"
          ++ instructionsCopy "~/.claude/CLAUDE.md";
          env = {
            CLAUDE_CONFIG_DIR = "${config.home.homeDirectory}/.claude";
            # the "trust this folder" prompt, which the permission mode doesn't cover
            CLAUDE_CODE_SANDBOXED = "1";
            CLAUDE_CODE_NO_FLICKER = "1";
          }
          // lib.optionalAttrs (claude.model != null) { ANTHROPIC_MODEL = claude.model; };
          # (no default account is an assertion, not an eval error here)
          env_files =
            lib.optionalAttrs (claude.accounts ? ${claude.defaultAccount}) {
              CLAUDE_CODE_OAUTH_TOKEN = claude.accounts.${claude.defaultAccount};
            }
            // lib.mapAttrs' (n: f: lib.nameValuePair (claudeTokenVar n) f) claude.accounts;
        };
      })
      (lib.mkIf opencode.enable {
        programs.bento.settings = {
          tools.opencode = opencode.tool;
          copy = [
            {
              guest = "/etc/opencode-bento/opencode.json";
              host = "${opencodeBox}";
            }
          ]
          ++ skillsCopy "~/.config/opencode/skills"
          ++ instructionsCopy "~/.config/opencode/AGENTS.md";
          env.OPENCODE_CONFIG = "/etc/opencode-bento/opencode.json";
          env_files = lib.mapAttrs' (n: f: lib.nameValuePair (opencodeKeyVar n) f) opencode.apiKeyFiles;
        };
      })
      (lib.mkIf antigravity.enable {
        programs.bento.settings = {
          tools.antigravity = antigravity.tool;
          copy = [
            {
              guest = "~/.gemini/antigravity-cli/settings.json";
              host = "${antigravitySettings}";
              if_missing = true;
            }
            {
              guest = "/usr/local/bin/agy";
              host = "${agyWrapper}";
            }
          ]
          ++ skillsCopy "~/.gemini/antigravity-cli/skills"
          ++ instructionsCopy "~/.gemini/AGENTS.md";
          env.AGY_CLI_DISABLE_AUTO_UPDATE = "true";
        };
      })
    ]
  );
}
