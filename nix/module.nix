{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.vvchanger;
  inherit (lib)
    mkEnableOption
    mkIf
    mkOption
    types
    ;

  vvchanger = pkgs.callPackage ./package.nix { };
  open-jtalk-dict = pkgs.callPackage ./open-jtalk-dict.nix { };
  vvchanger-full = pkgs.callPackage ./full.nix { inherit vvchanger open-jtalk-dict; };
  whisperLauncher = pkgs.callPackage ./whisper-server.nix { whisper-cpp = cfg.whisper.package; };
in
{
  options.services.vvchanger = {
    enable = mkEnableOption "the vvchanger TUI voice changer";

    embedVoicevox = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Install the build with VOICEVOX CORE embedded (no VOICEVOX engine
        process needed). Requires allowing the unfree VOICEVOX packages.
      '';
    };

    package = mkOption {
      type = types.package;
      default = if cfg.embedVoicevox then vvchanger-full else vvchanger;
      defaultText = lib.literalMD "vvchanger with VOICEVOX CORE when `embedVoicevox` is true";
      description = "The vvchanger package to install.";
    };

    whisper = {
      enable = mkEnableOption "a whisper-server instance for speech recognition";
      package = mkOption {
        type = types.package;
        default = pkgs.whisper-cpp;
        defaultText = lib.literalExpression "pkgs.whisper-cpp";
        example = lib.literalExpression "pkgs.whisper-cpp.override { cudaSupport = true; }";
        description = "whisper.cpp package providing `whisper-server`.";
      };
      host = mkOption {
        type = types.str;
        default = "127.0.0.1";
        description = "Listen address.";
      };
      port = mkOption {
        type = types.port;
        default = 8178;
        description = "Listen port.";
      };
      model = mkOption {
        type = types.str;
        default = "small";
        example = "large-v3-turbo-q5_0";
        description = "ggml model name, downloaded from Hugging Face on first start.";
      };
      modelFile = mkOption {
        type = types.nullOr types.path;
        default = null;
        description = "Use this model file instead of downloading `model`.";
      };
      language = mkOption {
        type = types.str;
        default = "ja";
        description = "Spoken language.";
      };
      threads = mkOption {
        type = types.ints.positive;
        default = 4;
        description = "Inference threads.";
      };
      extraArgs = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = "Extra arguments for whisper-server.";
      };
    };

    voicevox = {
      enable = mkEnableOption ''
        a VOICEVOX engine HTTP server. Only needed for the `http` backend
        (`embedVoicevox = false` or `voicevox_backend = "http"`)
      '';
      package = mkOption {
        type = types.package;
        default = pkgs.voicevox-engine;
        defaultText = lib.literalExpression "pkgs.voicevox-engine";
        description = "VOICEVOX engine package.";
      };
      host = mkOption {
        type = types.str;
        default = "127.0.0.1";
        description = "Listen address.";
      };
      port = mkOption {
        type = types.port;
        default = 50021;
        description = "Listen port.";
      };
      cpuThreads = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = "Synthesis threads.";
      };
      extraArgs = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "--use_gpu" ];
        description = "Extra arguments for voicevox-engine.";
      };
    };
  };

  config = lib.mkMerge [
    (mkIf cfg.enable {
      environment.systemPackages = [ cfg.package ];
    })

    (mkIf cfg.whisper.enable {
      systemd.services.vvchanger-whisper = {
        description = "whisper-server for vvchanger";
        wantedBy = [ "multi-user.target" ];
        wants = [ "network-online.target" ];
        after = [ "network-online.target" ];
        environment = {
          VVCHANGER_WHISPER_MODEL = cfg.whisper.model;
          VVCHANGER_WHISPER_MODEL_DIR = "/var/lib/vvchanger-whisper";
          VVCHANGER_WHISPER_LANGUAGE = cfg.whisper.language;
          VVCHANGER_WHISPER_THREADS = toString cfg.whisper.threads;
          VVCHANGER_WHISPER_HOST = cfg.whisper.host;
          VVCHANGER_WHISPER_PORT = toString cfg.whisper.port;
        }
        // lib.optionalAttrs (cfg.whisper.modelFile != null) {
          VVCHANGER_WHISPER_MODEL_FILE = toString cfg.whisper.modelFile;
        };
        serviceConfig = {
          ExecStart = lib.escapeShellArgs ([ (lib.getExe whisperLauncher) ] ++ cfg.whisper.extraArgs);
          DynamicUser = true;
          StateDirectory = "vvchanger-whisper";
          Restart = "on-failure";
          RestartSec = 5;
          # Model download can take a while.
          TimeoutStartSec = "infinity";
          NoNewPrivileges = true;
          ProtectSystem = "strict";
          ProtectHome = true;
          PrivateTmp = true;
        };
      };
    })

    (mkIf cfg.voicevox.enable {
      systemd.services.vvchanger-voicevox = {
        description = "VOICEVOX engine for vvchanger";
        wantedBy = [ "multi-user.target" ];
        after = [ "network.target" ];
        environment = {
          HOME = "/var/lib/vvchanger-voicevox";
          XDG_DATA_HOME = "/var/lib/vvchanger-voicevox";
        };
        serviceConfig = {
          ExecStart = lib.escapeShellArgs (
            [
              (lib.getExe cfg.voicevox.package)
              "--host"
              cfg.voicevox.host
              "--port"
              (toString cfg.voicevox.port)
            ]
            ++ lib.optionals (cfg.voicevox.cpuThreads != null) [
              "--cpu_num_threads"
              (toString cfg.voicevox.cpuThreads)
            ]
            ++ cfg.voicevox.extraArgs
          );
          DynamicUser = true;
          StateDirectory = "vvchanger-voicevox";
          Restart = "on-failure";
          RestartSec = 5;
          NoNewPrivileges = true;
          ProtectSystem = "strict";
          ProtectHome = true;
          PrivateTmp = true;
        };
      };
    })
  ];
}
