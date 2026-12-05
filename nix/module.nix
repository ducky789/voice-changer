{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.vvchanger;
  vvchanger = pkgs.callPackage ./package.nix (
    {
      inherit (cfg) acceleration;
    }
    // lib.optionalAttrs (cfg.cudaArchitectures != null) {
      inherit (cfg) cudaArchitectures;
    }
  );
  open-jtalk-dict = pkgs.callPackage ./open-jtalk-dict.nix { };
  llama-cpp =
    {
      cuda = pkgs.llama-cpp-cuda;
      vulkan = pkgs.llama-cpp-vulkan;
    }
    .${cfg.acceleration} or pkgs.llama-cpp;
  kokoro-en = pkgs.callPackage ./kokoro.nix { };
  # Irodori-TTS runtime: its CUDA build is unchecked upstream, so NVIDIA
  # runs the Vulkan one.
  speech-cpp = pkgs.callPackage ./speech-cpp.nix {
    acceleration = if cfg.acceleration == null then null else "vulkan";
  };
  vvchanger-full = pkgs.callPackage ./full.nix {
    inherit
      vvchanger
      open-jtalk-dict
      llama-cpp
      kokoro-en
      speech-cpp
      ;
  };
in
{
  options.services.vvchanger = {
    enable = lib.mkEnableOption ''
      the vvc TUI voice changer. Requires allowing the unfree VOICEVOX
      packages (voicevox-core, voicevox-models, voicevox-onnxruntime) and,
      for `acceleration = "cuda"`, the CUDA packages
    '';

    acceleration = lib.mkOption {
      type = lib.types.nullOr (
        lib.types.enum [
          "cuda"
          "vulkan"
        ]
      );
      default = null;
      example = "cuda";
      description = ''
        Run whisper on the GPU: `"cuda"` for NVIDIA, `"vulkan"` for any GPU
        with a Vulkan driver. `null` runs it on the CPU.
      '';
    };

    cudaArchitectures = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "75";
      description = ''
        CUDA architectures to compile whisper for (`"75"` = GTX 16xx /
        RTX 20xx, `"86"` = RTX 30xx, `"89"` = RTX 40xx, `"120"` = RTX 50xx).
        `null` follows nixpkgs' `cudaCapabilities`, which builds many
        architectures and takes much longer.
      '';
    };

    package = lib.mkOption {
      type = lib.types.package;
      default = vvchanger-full;
      defaultText = lib.literalMD "vvc with VOICEVOX CORE, built for `acceleration`";
      description = "The vvc package to install.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    # The GPU builds look for the driver under /run/opengl-driver.
    hardware.graphics.enable = lib.mkIf (cfg.acceleration != null) (lib.mkDefault true);
  };
}
