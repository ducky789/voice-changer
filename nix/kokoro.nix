# Kokoro-82M v0.19 (English, 11 voices) as packaged for sherpa-onnx:
# model.onnx, voices.bin, tokens.txt and espeak-ng-data.
{ lib, fetchzip }:

fetchzip {
  pname = "kokoro-en";
  version = "0.19";
  url = "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-en-v0_19.tar.bz2";
  hash = "sha256-Kjq29Rtn34qzkR06zG0JHR3P/eQdDUC6NPKn/WKqJs4=";

  meta = {
    description = "Kokoro-82M English text-to-speech model for sherpa-onnx";
    homepage = "https://huggingface.co/hexgrad/Kokoro-82M";
    license = lib.licenses.asl20;
  };
}
