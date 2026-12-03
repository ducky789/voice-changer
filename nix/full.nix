# vvc with its runtime libraries: the wrapper points the program at the
# nixpkgs VOICEVOX CORE build (library, ONNX Runtime and voice models), the
# Open JTalk dictionary, llama.cpp (translation) and sherpa-onnx with the
# Kokoro model (English speech). VOICEVOX's models are
# unfree.
{
  symlinkJoin,
  makeWrapper,
  vvchanger,
  voicevox-core,
  open-jtalk-dict,
  # llama.cpp for translation; pass the GPU variant matching vvchanger.
  llama-cpp,
  # Foreign-language speech synthesis.
  sherpa-onnx,
  kokoro-en,
}:

symlinkJoin {
  pname = "${vvchanger.pname}-full";
  inherit (vvchanger) version;
  paths = [ vvchanger ];
  nativeBuildInputs = [ makeWrapper ];

  postBuild = ''
    wrapProgram $out/bin/vvc \
      --set-default VVCHANGER_VOICEVOX_CORE ${voicevox-core.wrapped} \
      --set-default VVCHANGER_OPEN_JTALK_DICT ${open-jtalk-dict} \
      --set-default VVCHANGER_LLAMA_CPP ${llama-cpp} \
      --set-default VVCHANGER_SHERPA_ONNX ${sherpa-onnx} \
      --set-default VVCHANGER_KOKORO ${kokoro-en}
  '';

  meta = vvchanger.meta // {
    description = vvchanger.meta.description + " (with VOICEVOX CORE)";
  };
}
