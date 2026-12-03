# CMake flags for the whisper.cpp (ggml) build on x86_64.
# whisper-rs-sys forwards GGML_* environment variables to CMake.
{
  GGML_NATIVE = "OFF";
  GGML_AVX = "ON";
  GGML_AVX2 = "ON";
  GGML_FMA = "ON";
  GGML_F16C = "ON";
  GGML_BMI2 = "ON";
}
