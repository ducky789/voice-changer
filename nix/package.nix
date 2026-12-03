# vvc without its runtime libraries: VOICEVOX CORE, llama.cpp and
# sherpa-onnx are loaded at runtime from $VVCHANGER_VOICEVOX_CORE,
# $VVCHANGER_LLAMA_CPP and $VVCHANGER_SHERPA_ONNX (see full.nix); whisper.cpp
# is compiled in. Only the headers of llama.cpp and sherpa-onnx are needed
# at build time.
#
# acceleration: null (CPU), "cuda" (NVIDIA) or "vulkan" (any Vulkan GPU).
{
  lib,
  stdenv,
  rustPlatform,
  pkg-config,
  cmake,
  alsa-lib,
  pipewire,
  llama-cpp,
  sherpa-onnx,
  autoAddDriverRunpath,
  cudaPackages,
  shaderc,
  spirv-headers,
  vulkan-headers,
  vulkan-loader,
  acceleration ? null,
  # CUDA architectures to compile for, e.g. "75" for a GTX 16xx / RTX 20xx.
  # Defaults to nixpkgs' `cudaCapabilities` (many architectures, slow build).
  cudaArchitectures ? cudaPackages.flags.cmakeCudaArchitecturesString,
}:

assert lib.elem acceleration [
  null
  "cuda"
  "vulkan"
];

let
  cargoToml = lib.importTOML ../Cargo.toml;
  cuda = acceleration == "cuda";
  vulkan = acceleration == "vulkan";
in
rustPlatform.buildRustPackage {
  pname = "vvchanger" + lib.optionalString (acceleration != null) "-${acceleration}";
  inherit (cargoToml.package) version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../build.rs
      ../src
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;

  buildFeatures = lib.optional (acceleration != null) acceleration;

  nativeBuildInputs = [
    pkg-config
    cmake
    rustPlatform.bindgenHook
  ]
  ++ lib.optionals cuda [ cudaPackages.cuda_nvcc ]
  # Lets the binary find the host's GPU driver (libcuda, Vulkan ICDs)
  # under /run/opengl-driver on NixOS.
  ++ lib.optionals (cuda || vulkan) [ autoAddDriverRunpath ]
  ++ lib.optionals vulkan [ shaderc ];

  buildInputs = [
    alsa-lib
    pipewire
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

  # cmake is only used by the whisper.cpp build script, not for this package.
  dontUseCmakeConfigure = true;

  # whisper-rs-sys always links -lculibos, which CUDA 13 no longer ships.
  # Nothing in it is needed with the shared CUDA runtime: link an empty one.
  preBuild = lib.optionalString cuda ''
    if [ ! -e "${lib.getLib cudaPackages.cuda_cudart}/lib/libculibos.a" ]; then
      mkdir -p "$NIX_BUILD_TOP/culibos"
      ar rc "$NIX_BUILD_TOP/culibos/libculibos.a"
      export NIX_LDFLAGS="$NIX_LDFLAGS -L$NIX_BUILD_TOP/culibos"
    fi
  '';

  env = {
    # build.rs generates the llama.cpp struct layouts from this header.
    VVCHANGER_LLAMA_INCLUDE = "${lib.getDev llama-cpp}/include";
    VVCHANGER_SHERPA_INCLUDE = "${lib.getDev sherpa-onnx}/include";
  }
  // lib.optionalAttrs stdenv.hostPlatform.isx86_64 (import ./ggml-flags.nix)
    // lib.optionalAttrs cuda {
      CMAKE_CUDA_ARCHITECTURES = cudaArchitectures;
      # whisper-rs-sys links libcuda; use the stub at build time; the real
      # driver library is found at runtime through the driver runpath.
      NIX_LDFLAGS = "-L${lib.getLib cudaPackages.cuda_cudart}/lib/stubs";
    };

  meta = {
    description =
      "TUI voice changer: whisper.cpp speech recognition to VOICEVOX re-synthesis"
      + lib.optionalString cuda " (CUDA)"
      + lib.optionalString vulkan " (Vulkan)";
    license = lib.licenses.mit;
    mainProgram = "vvc";
    platforms = lib.platforms.linux;
  };
}
