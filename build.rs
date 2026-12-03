//! Generates the type definitions (parameter and config structs) of the C
//! libraries that vvc loads at runtime with `dlopen`, from the headers of
//! the same builds, so the struct layouts always match those libraries:
//!
//! - llama.cpp (`llama.h`, from `VVCHANGER_LLAMA_INCLUDE`): translation
//! - sherpa-onnx (`sherpa-onnx/c-api/c-api.h`, from
//!   `VVCHANGER_SHERPA_INCLUDE`): foreign-language speech synthesis
//!
//! The Nix package and dev shell set both variables.

use std::path::{Path, PathBuf};

fn include_dir(var: &str, what: &str) -> PathBuf {
    println!("cargo:rerun-if-env-changed={var}");
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| {
        panic!(
            "{var} is not set: point it at the include directory of {what} (or use `nix develop`)"
        )
    })
}

fn generate(header: &Path, include: &Path, out: &str, types: &[&str]) {
    println!("cargo:rerun-if-changed={}", header.display());
    let mut b = bindgen::Builder::default()
        .header(header.to_string_lossy())
        .clang_arg(format!("-I{}", include.display()))
        // Types only: the functions are resolved with dlopen.
        .derive_default(true)
        .layout_tests(false);
    for t in types {
        b = b.allowlist_type(t);
    }
    b.generate()
        .unwrap_or_else(|e| panic!("failed to generate bindings for {}: {e}", header.display()))
        .write_to_file(PathBuf::from(std::env::var("OUT_DIR").unwrap()).join(out))
        .expect("failed to write bindings");
}

fn main() {
    let llama = include_dir(
        "VVCHANGER_LLAMA_INCLUDE",
        "llama.cpp (nixpkgs llama-cpp.dev)",
    );
    generate(
        &llama.join("llama.h"),
        &llama,
        "llama_types.rs",
        &[
            "llama_(model_params|context_params|batch|chat_message|sampler_chain_params)",
            "llama_token|llama_pos|llama_seq_id",
            "ggml_log_level|ggml_log_callback",
        ],
    );

    let sherpa = include_dir(
        "VVCHANGER_SHERPA_INCLUDE",
        "sherpa-onnx (nixpkgs sherpa-onnx)",
    );
    generate(
        &sherpa.join("sherpa-onnx/c-api/c-api.h"),
        &sherpa,
        "sherpa_types.rs",
        &["SherpaOnnxOfflineTtsConfig", "SherpaOnnxGeneratedAudio"],
    );
}
