# vvchanger with VOICEVOX CORE embedded: the wrapper points the program at
# the nixpkgs VOICEVOX CORE build (library, ONNX Runtime and voice models)
# and the Open JTalk dictionary. VOICEVOX's models are unfree.
{
  lib,
  symlinkJoin,
  makeWrapper,
  vvchanger,
  voicevox-core,
  open-jtalk-dict,
}:

symlinkJoin {
  pname = "vvchanger-full";
  inherit (vvchanger) version;
  paths = [ vvchanger ];
  nativeBuildInputs = [ makeWrapper ];

  postBuild = ''
    wrapProgram $out/bin/vvchanger \
      --set-default VVCHANGER_VOICEVOX_CORE ${voicevox-core.wrapped} \
      --set-default VVCHANGER_OPEN_JTALK_DICT ${open-jtalk-dict}
  '';

  meta = vvchanger.meta // {
    description = vvchanger.meta.description + " (with embedded VOICEVOX CORE)";
  };
}
