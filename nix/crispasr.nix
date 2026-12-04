# CrispASR: a ggml runtime for many speech models. vvc only uses its
# Irodori-TTS backend, loaded at runtime with dlopen through the C ABI in
# include/crispasr_session.h (like llama.cpp and sherpa-onnx).
#
# Its ggml is a fork with its own ABI. llama.cpp's ggml uses the same
# sonames (libggml.so.1, ...), and the dynamic loader would hand the
# already loaded llama.cpp copy to CrispASR, so the ggml libraries are
# renamed to libcrispasr-ggml*.so after the build.
#
# acceleration: null (CPU), "cuda" or "vulkan".
{
  lib,
  stdenv,
  fetchFromGitHub,
  cmake,
  ninja,
  pkg-config,
  patchelf,
  sentencepiece,
  autoAddDriverRunpath,
  cudaPackages,
  shaderc,
  spirv-headers,
  vulkan-headers,
  vulkan-loader,
  acceleration ? null,
  cudaArchitectures ? cudaPackages.flags.cmakeCudaArchitecturesString,
}:

assert lib.elem acceleration [
  null
  "cuda"
  "vulkan"
];

let
  cuda = acceleration == "cuda";
  vulkan = acceleration == "vulkan";
  onOff = b: if b then "ON" else "OFF";
in
stdenv.mkDerivation (finalAttrs: {
  pname = "crispasr" + lib.optionalString (acceleration != null) "-${acceleration}";
  version = "0.8.55";

  src = fetchFromGitHub {
    owner = "CrispStrobe";
    repo = "CrispASR";
    tag = "v${finalAttrs.version}";
    fetchSubmodules = true;
    hash = "sha256-61gMSIAkaWOxGPjhYiBLeLKVgQO+HPcbaANC4GkRUaw=";
  };

  nativeBuildInputs = [
    cmake
    ninja
    pkg-config
    patchelf
  ]
  ++ lib.optionals cuda [ cudaPackages.cuda_nvcc ]
  ++ lib.optionals (cuda || vulkan) [ autoAddDriverRunpath ]
  ++ lib.optionals vulkan [ shaderc ];

  buildInputs = [
    # Exact tokenization for Irodori (the fallback "may produce wrong tokens").
    sentencepiece
  ]
  ++ lib.optionals cuda [
    cudaPackages.cuda_cudart
    cudaPackages.cuda_cccl
    cudaPackages.libcublas
  ]
  ++ lib.optionals vulkan [
    spirv-headers
    vulkan-headers
    vulkan-loader
  ];

  cmakeFlags = [
    (lib.cmakeBool "BUILD_SHARED_LIBS" true)
    (lib.cmakeBool "CRISPASR_BUILD_TESTS" false)
    (lib.cmakeBool "CRISPASR_BUILD_EXAMPLES" false)
    (lib.cmakeBool "CRISPASR_BUILD_SERVER" false)
    (lib.cmakeBool "CRISPASR_OPUS" false)
    (lib.cmakeBool "CRISPASR_AMR" false)
    (lib.cmakeBool "CRISPASR_CURL" false)
    (lib.cmakeBool "CRISPASR_SDL2" false)
    (lib.cmakeBool "CRISPASR_FFMPEG" false)
    "-DGGML_CUDA=${onOff cuda}"
    "-DGGML_VULKAN=${onOff vulkan}"
    # Nix's compiler wrapper drops -march=native: name the features.
    "-DGGML_NATIVE=OFF"
  ]
  ++ lib.optionals stdenv.hostPlatform.isx86_64 [
    "-DGGML_AVX=ON"
    "-DGGML_AVX2=ON"
    "-DGGML_FMA=ON"
    "-DGGML_F16C=ON"
    "-DGGML_BMI2=ON"
  ]
  ++ lib.optionals cuda [ "-DCMAKE_CUDA_ARCHITECTURES=${cudaArchitectures}" ];

  # Rename ggml so it cannot be confused with llama.cpp's (see above).
  postFixup = ''
    cd $out/lib
    for f in libggml*.so.*; do
      [ -L "$f" ] && continue
      soname=$(patchelf --print-soname "$f")
      new=libcrispasr-''${soname#lib}
      for g in $out/lib/*.so*; do
        [ -L "$g" ] || patchelf --replace-needed "$soname" "$new" "$g"
      done
      patchelf --set-soname "$new" "$f"
      mv "$f" "$new"
    done
    find . -name 'libggml*' -type l -delete
  '';

  meta = {
    description = "ggml runtime for speech models (used for Irodori-TTS)";
    homepage = "https://github.com/CrispStrobe/CrispASR";
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
  };
})
