{
  description = "vvchanger: TUI voice changer (whisper.cpp speech recognition -> VOICEVOX re-synthesis)";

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
        "voicevox-engine"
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

      mkPackages = pkgs: rec {
        vvchanger = pkgs.callPackage ./nix/package.nix { };
        open-jtalk-dict = pkgs.callPackage ./nix/open-jtalk-dict.nix { };
        vvchanger-full = pkgs.callPackage ./nix/full.nix { inherit vvchanger open-jtalk-dict; };
        whisper = pkgs.callPackage ./nix/whisper-server.nix { };
        default = vvchanger-full;
      };
    in
    {
      packages = forAllSystems mkPackages;

      apps = forAllSystems (
        pkgs:
        let
          p = self.packages.${pkgs.stdenv.hostPlatform.system};
        in
        {
          default = {
            type = "app";
            program = lib.getExe p.vvchanger-full;
            meta.description = "Run vvchanger with embedded VOICEVOX CORE";
          };
          whisper = {
            type = "app";
            program = lib.getExe p.whisper;
            meta.description = "Run whisper-server (downloads the model on first start)";
          };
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
          ];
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
