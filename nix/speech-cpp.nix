# speech.cpp: a ggml runtime for speech models. vvc runs its `speech worker`
# as a child process for Irodori-TTS v4.1 (JSON Lines on stdin/stdout), so
# its ggml never meets whisper.cpp's or llama.cpp's in one process.
#
# The program fetches models with the curl program, which the wrapper puts
# on PATH. The upstream build has no install rules; the program links
# ggml statically, so it is the only file installed.
#
# acceleration: null (CPU) or "vulkan" (the backends upstream checks).
{
  lib,
  stdenv,
  fetchFromGitHub,
  cmake,
  ninja,
  makeWrapper,
  curl,
  autoAddDriverRunpath,
  shaderc,
  spirv-headers,
  vulkan-headers,
  vulkan-loader,
  acceleration ? null,
}:

assert lib.elem acceleration [
  null
  "vulkan"
];

let
  vulkan = acceleration == "vulkan";
in
stdenv.mkDerivation (finalAttrs: {
  pname = "speech-cpp" + lib.optionalString vulkan "-vulkan";
  version = "0.12.0";

  src = fetchFromGitHub {
    owner = "nyosegawa";
    repo = "speech.cpp";
    tag = "v${finalAttrs.version}";
    fetchSubmodules = true;
    hash = "sha256-cNbQbNuIG2gEByZnGwKka1V92r8p4Ol2eN4J80/5RFM=";
  };

  nativeBuildInputs = [
    cmake
    ninja
    makeWrapper
  ]
  ++ lib.optionals vulkan [
    autoAddDriverRunpath
    shaderc
  ];

  buildInputs = lib.optionals vulkan [
    spirv-headers
    vulkan-headers
    vulkan-loader
  ];

  cmakeFlags = [
    "-DGGML_VULKAN=${if vulkan then "ON" else "OFF"}"
    # Nix's compiler wrapper drops -march=native: name the features.
    "-DGGML_NATIVE=OFF"
  ]
  ++ lib.optionals stdenv.hostPlatform.isx86_64 [
    "-DGGML_AVX=ON"
    "-DGGML_AVX2=ON"
    "-DGGML_FMA=ON"
    "-DGGML_F16C=ON"
    "-DGGML_BMI2=ON"
  ];

  # ggml-vulkan includes <spirv/unified1/spirv.hpp> without asking CMake
  # for spirv-headers.
  env.NIX_CFLAGS_COMPILE = lib.optionalString vulkan "-I${spirv-headers}/include";

  # Only the program is needed, not the checks and the shared library.
  ninjaFlags = [ "speech" ];

  installPhase = ''
    runHook preInstall
    install -Dm755 speech $out/bin/speech
    runHook postInstall
  '';

  postFixup = ''
    wrapProgram $out/bin/speech --prefix PATH : ${lib.makeBinPath [ curl ]}
  '';

  meta = {
    description = "Speech synthesis and recognition on ggml (used for Irodori-TTS v4.1)";
    homepage = "https://github.com/nyosegawa/speech.cpp";
    license = lib.licenses.mit;
    mainProgram = "speech";
    platforms = lib.platforms.linux;
  };
})
