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
        kokoro-en = pkgs.callPackage ./nix/kokoro.nix { };
        # Irodori-TTS runtime (a child process). It has no checked CUDA
        # build; the NVIDIA driver runs its Vulkan build.
        speech-cpp = pkgs.callPackage ./nix/speech-cpp.nix { };
        speech-cpp-vulkan = pkgs.callPackage ./nix/speech-cpp.nix { acceleration = "vulkan"; };
        withRuntime =
          vvchanger: llama-cpp: speech-cpp:
          pkgs.callPackage ./nix/full.nix {
            inherit
              vvchanger
              open-jtalk-dict
              llama-cpp
              kokoro-en
              speech-cpp
              ;
          };

        # whisper on the CPU / NVIDIA CUDA / any Vulkan GPU, without VOICEVOX.
        vvchanger = pkgs.callPackage ./nix/package.nix { };
        vvchanger-cuda-unwrapped = pkgs.callPackage ./nix/package.nix { acceleration = "cuda"; };
        vvchanger-vulkan-unwrapped = pkgs.callPackage ./nix/package.nix { acceleration = "vulkan"; };

        # The same with VOICEVOX CORE and llama.cpp: these are what you run.
        vvchanger-full = withRuntime vvchanger pkgs.llama-cpp speech-cpp;
        vvchanger-cuda = withRuntime vvchanger-cuda-unwrapped pkgs.llama-cpp-cuda speech-cpp-vulkan;
        vvchanger-vulkan = withRuntime vvchanger-vulkan-unwrapped pkgs.llama-cpp-vulkan speech-cpp-vulkan;
        default = vvchanger-full;
      };
    in
    {
      packages = forAllSystems (pkgs: removeAttrs (mkPackages pkgs) [ "withRuntime" ]);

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
            pipewire
            cmake
            rustPlatform.bindgenHook
          ];
          env = ggmlEnv pkgs;
          VVCHANGER_VOICEVOX_CORE = "${pkgs.voicevox-core.wrapped}";
          VVCHANGER_OPEN_JTALK_DICT = "${self.packages.${pkgs.stdenv.hostPlatform.system}.open-jtalk-dict}";
          VVCHANGER_LLAMA_INCLUDE = "${pkgs.llama-cpp.dev}/include";
          VVCHANGER_LLAMA_CPP = "${pkgs.llama-cpp}";
          VVCHANGER_SHERPA_INCLUDE = "${pkgs.sherpa-onnx}/include";
          VVCHANGER_SHERPA_ONNX = "${pkgs.sherpa-onnx}";
          VVCHANGER_KOKORO = "${self.packages.${pkgs.stdenv.hostPlatform.system}.kokoro-en}";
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
