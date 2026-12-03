{
  description = "vvc: TUI voice changer (whisper.cpp speech recognition -> VOICEVOX re-synthesis)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];

      # VOICEVOX's voice models and its ONNX Runtime build are unfree.
      unfree = [
        "voicevox-core"
        "voicevox-models"
        "voicevox-onnxruntime"
      ];
      allowUnfreePredicate = pkg: builtins.elem (lib.getName pkg) unfree;

      forAllSystems =
        f:
        lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              config = { inherit allowUnfreePredicate; };
            }
          )
        );

      # Nix's compiler wrapper drops -march=native, so ggml would be built
      # without SIMD. Target x86-64-v3 (AVX2/FMA, Haswell and later) instead.
      ggmlEnv =
        pkgs: nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isx86_64 (import ./nix/ggml-flags.nix);

      mkPackages = pkgs: rec {
        vvchanger = pkgs.callPackage ./nix/package.nix { };
        open-jtalk-dict = pkgs.callPackage ./nix/open-jtalk-dict.nix { };
        vvchanger-full = pkgs.callPackage ./nix/full.nix { inherit vvchanger open-jtalk-dict; };
        default = vvchanger-full;
      };
    in
    {
      packages = forAllSystems mkPackages;

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = lib.getExe self.packages.${pkgs.stdenv.hostPlatform.system}.vvchanger-full;
          meta.description = "Run vvc";
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            clippy
            rustfmt
            rust-analyzer
            pkg-config
            alsa-lib
            cmake
            rustPlatform.bindgenHook
          ];
          env = ggmlEnv pkgs;
          VVCHANGER_VOICEVOX_CORE = "${pkgs.voicevox-core.wrapped}";
          VVCHANGER_OPEN_JTALK_DICT = "${self.packages.${pkgs.stdenv.hostPlatform.system}.open-jtalk-dict}";
        };
      });

      overlays.default = final: _prev: {
        vvchanger = final.callPackage ./nix/package.nix { };
        vvchanger-full = final.callPackage ./nix/full.nix {
          open-jtalk-dict = final.callPackage ./nix/open-jtalk-dict.nix { };
        };
      };

      nixosModules.default = ./nix/module.nix;

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
