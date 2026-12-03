{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.vvchanger;
  vvchanger = pkgs.callPackage ./package.nix { };
  open-jtalk-dict = pkgs.callPackage ./open-jtalk-dict.nix { };
  vvchanger-full = pkgs.callPackage ./full.nix { inherit vvchanger open-jtalk-dict; };
in
{
  options.services.vvchanger = {
    enable = lib.mkEnableOption ''
      the vvc TUI voice changer. Requires allowing the unfree VOICEVOX
      packages (voicevox-core, voicevox-models, voicevox-onnxruntime)
    '';

    package = lib.mkOption {
      type = lib.types.package;
      default = vvchanger-full;
      defaultText = lib.literalMD "vvc with VOICEVOX CORE and the Open JTalk dictionary";
      description = "The vvc package to install.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
  };
}
