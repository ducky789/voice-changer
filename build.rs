//! Generates the llama.cpp type definitions (parameter structs, batch, chat
//! message) from the `llama.h` of the llama.cpp build that is loaded at
//! runtime, so the struct layouts always match that library.
//!
//! The header directory comes from `VVCHANGER_LLAMA_INCLUDE` (set by the Nix
//! package and dev shell to nixpkgs' `llama-cpp.dev`).

use std::path::PathBuf;

const ENV_INCLUDE: &str = "VVCHANGER_LLAMA_INCLUDE";

fn main() {
    println!("cargo:rerun-if-env-changed={ENV_INCLUDE}");
    let include = std::env::var(ENV_INCLUDE).unwrap_or_else(|_| {
        panic!(
            "{ENV_INCLUDE} is not set: point it at the include directory of llama.cpp \
             (e.g. nixpkgs llama-cpp.dev/include, or use `nix develop`)"
        )
    });
    let header = PathBuf::from(&include).join("llama.h");
    println!("cargo:rerun-if-changed={}", header.display());

    bindgen::Builder::default()
        .header(header.to_string_lossy())
        .clang_arg(format!("-I{include}"))
        // Types only: the functions are resolved with dlopen (src/translate.rs).
        .allowlist_type(
            "llama_(model_params|context_params|batch|chat_message|sampler_chain_params)",
        )
        .allowlist_type("llama_token|llama_pos|llama_seq_id")
        .allowlist_type("ggml_log_level|ggml_log_callback")
        .derive_default(false)
        .layout_tests(false)
        .generate()
        .expect("failed to generate llama.cpp bindings")
        .write_to_file(PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("llama_types.rs"))
        .expect("failed to write llama.cpp bindings");
}
