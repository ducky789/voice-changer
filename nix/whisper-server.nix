# Runs whisper-server, downloading the ggml model on first start.
# Used by `nix run .#whisper` and by the NixOS module.
{
  lib,
  writeShellApplication,
  whisper-cpp,
  curl,
  coreutils,
}:

writeShellApplication {
  name = "vvchanger-whisper";
  runtimeInputs = [
    whisper-cpp
    curl
    coreutils
  ];
  text = ''
    model_name="''${VVCHANGER_WHISPER_MODEL:-small}"
    model_dir="''${VVCHANGER_WHISPER_MODEL_DIR:-''${XDG_CACHE_HOME:-$HOME/.cache}/vvchanger}"
    model="''${VVCHANGER_WHISPER_MODEL_FILE:-$model_dir/ggml-$model_name.bin}"

    if [ ! -f "$model" ]; then
      mkdir -p "$(dirname "$model")"
      url="https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-$model_name.bin"
      echo "downloading $url" >&2
      curl -fL --retry 3 -o "$model.part" "$url"
      mv "$model.part" "$model"
    fi

    exec whisper-server \
      --model "$model" \
      --language "''${VVCHANGER_WHISPER_LANGUAGE:-ja}" \
      --threads "''${VVCHANGER_WHISPER_THREADS:-4}" \
      --host "''${VVCHANGER_WHISPER_HOST:-127.0.0.1}" \
      --port "''${VVCHANGER_WHISPER_PORT:-8178}" \
      "$@"
  '';
  meta.description = "whisper-server launcher for vvchanger";
  meta.platforms = lib.platforms.linux;
}
