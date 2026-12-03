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

      # VOICEVOX's voice models and its ONNX Runtime build are unfree, and so
      # is the CUDA toolkit used by the CUDA build.
      unfree = [
        "voicevox-core"
        "voicevox-models"
        "voicevox-onnxruntime"
      ];
      isUnfreeCuda =
        pkg: lib.any (l: (l.shortName or "") == "CUDA EULA") (lib.toList (pkg.meta.license or [ ]));
      allowUnfreePredicate = pkg: builtins.elem (lib.getName pkg) unfree || isUnfreeCuda pkg;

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
        open-jtalk-dict = pkgs.callPackage ./nix/open-jtalk-dict.nix { };
        withVoicevox = vvchanger: pkgs.callPackage ./nix/full.nix { inherit vvchanger open-jtalk-dict; };

        # whisper on the CPU / NVIDIA CUDA / any Vulkan GPU, without VOICEVOX.
        vvchanger = pkgs.callPackage ./nix/package.nix { };
        vvchanger-cuda-unwrapped = pkgs.callPackage ./nix/package.nix { acceleration = "cuda"; };
        vvchanger-vulkan-unwrapped = pkgs.callPackage ./nix/package.nix { acceleration = "vulkan"; };

        # The same with VOICEVOX CORE: these are what you run.
        vvchanger-full = withVoicevox vvchanger;
        vvchanger-cuda = withVoicevox vvchanger-cuda-unwrapped;
        vvchanger-vulkan = withVoicevox vvchanger-vulkan-unwrapped;
        default = vvchanger-full;
      };
    in
    {
      packages = forAllSystems (pkgs: removeAttrs (mkPackages pkgs) [ "withVoicevox" ]);

      apps = forAllSystems (
        pkgs:
        let
          p = self.packages.${pkgs.stdenv.hostPlatform.system};
          app = pkg: desc: {
            type = "app";
            program = lib.getExe pkg;
            meta.description = desc;
          };
        in
        {
          default = app p.vvchanger-full "Run vvc (whisper on the CPU)";
          cuda = app p.vvchanger-cuda "Run vvc with whisper on an NVIDIA GPU (CUDA)";
          vulkan = app p.vvchanger-vulkan "Run vvc with whisper on a Vulkan GPU";
        }
      );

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
