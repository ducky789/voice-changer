# vvc with VOICEVOX CORE: the wrapper points the program at the nixpkgs
# VOICEVOX CORE build (library, ONNX Runtime and voice models) and the
# Open JTalk dictionary. VOICEVOX's models are unfree.
{
  symlinkJoin,
  makeWrapper,
  vvchanger,
  voicevox-core,
  open-jtalk-dict,
}:

symlinkJoin {
  pname = "${vvchanger.pname}-full";
  inherit (vvchanger) version;
  paths = [ vvchanger ];
  nativeBuildInputs = [ makeWrapper ];

  postBuild = ''
    wrapProgram $out/bin/vvc \
      --set-default VVCHANGER_VOICEVOX_CORE ${voicevox-core.wrapped} \
      --set-default VVCHANGER_OPEN_JTALK_DICT ${open-jtalk-dict}
  '';

  meta = vvchanger.meta // {
    description = vvchanger.meta.description + " (with VOICEVOX CORE)";
  };
}
