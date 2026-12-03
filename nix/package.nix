# vvc without VOICEVOX CORE. VOICEVOX CORE is loaded at runtime from
# $VVCHANGER_VOICEVOX_CORE (see full.nix); whisper.cpp is compiled in.
{
  lib,
  stdenv,
  rustPlatform,
  pkg-config,
  cmake,
  alsa-lib,
}:

let
  cargoToml = lib.importTOML ../Cargo.toml;
in
rustPlatform.buildRustPackage {
  pname = "vvchanger";
  inherit (cargoToml.package) version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [
    pkg-config
    cmake
    rustPlatform.bindgenHook
  ];
  buildInputs = [ alsa-lib ];

  # cmake is only used by the whisper.cpp build script, not for this package.
  dontUseCmakeConfigure = true;

  env = lib.optionalAttrs stdenv.hostPlatform.isx86_64 (import ./ggml-flags.nix);

  meta = {
    description = "TUI voice changer: whisper.cpp speech recognition to VOICEVOX re-synthesis";
    license = lib.licenses.mit;
    mainProgram = "vvc";
    platforms = lib.platforms.linux;
  };
}
