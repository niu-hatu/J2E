# Third-party components

J2E’s own source is in this repository; the single-file executable bundles the following
third-party components. Their licenses remain with their respective authors.

- **tinyasr** — Apache-2.0. This repository vendors the engine under [vendor/tinyasr](vendor/tinyasr)
  and includes its [LICENSE](vendor/tinyasr/LICENSE). Upstream: https://github.com/dkaraush/tinyasr.
  The bundled `ja.tzf` and `en-es-it-pt.tzf` recognizer models and `tinylid.bin` language-ID model
  are from the tinyasr project. tinyasr’s model card notes training primarily on YODAS v3 (CC BY 3.0).
- **Silero VAD** (`silero_vad.onnx`) — MIT License. https://github.com/snakers4/silero-vad.
- **ONNX Runtime v1.24.4** (`onnxruntime.dll`) — MIT License.
  https://github.com/microsoft/onnxruntime.
- **ZeroPoint-MT-ja-en-0.06B-v0.1** (`encoder_int8.onnx`, `decoder_int8.onnx`, tokenizer and
  target files) — Apache-2.0. Author: Progmate Inc. / ZeroPoint AI.
  https://huggingface.co/ZeroPoint-AI/ZeroPoint-MT-ja-en-0.06B-v0.1.
- **ZeroPoint-MT-en-ja-0.06B-v0.1** (`encoder_int8.onnx`, `decoder_int8.onnx`, tokenizer and
  target files) — Apache-2.0. Author: Progmate Inc. / ZeroPoint AI.
  https://huggingface.co/ZeroPoint-AI/ZeroPoint-MT-en-ja-0.06B-v0.1.
- **CAM++ speaker embedding model** (`campplus_zh_en.onnx`, from
  `3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx`) — Apache-2.0, 3D-Speaker /
  ModelScope `iic/speech_campplus_sv_zh_en_16k-common_advanced`, distributed through
  sherpa-onnx. https://github.com/k2-fsa/sherpa-onnx,
  https://www.modelscope.cn/models/iic/speech_campplus_sv_zh_en_16k-common_advanced.
- **Rust crate dependencies** (ratatui, crossterm, rusqlite, windows, serde_json, unicode-width,
  flate2/miniz_oxide for bundle compression, and transitive crates) retain their respective licenses
  in `j2e/Cargo.lock` and crates.io metadata.

The demo speaker names (Pikachu, Bulbasaur, Charmander, and so on) are display labels only and are
not affiliated with or endorsed by Nintendo, Creatures, or GAME FREAK.
