{
  lib,
  rustPlatform,
  pkg-config,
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

  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ alsa-lib ];

  meta = {
    description = "TUI voice changer: speech recognition (whisper.cpp) to VOICEVOX re-synthesis";
    license = lib.licenses.mit;
    mainProgram = "vvchanger";
    platforms = lib.platforms.linux;
  };
}
