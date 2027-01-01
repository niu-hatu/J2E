//! Generate the embedded-asset table for `--features bundle`.
//!
//! With the feature enabled, the runtime model files and onnxruntime.dll are embedded in the exe.
//! They are read from `J2E_BUNDLE_DIR` (an asset root containing `models\` and `bin\onnxruntime.dll`),
//! falling back to `%LOCALAPPDATA%\J2E`. Without the feature the bundle is empty and the exe uses
//! external assets as before.
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::{env, fs};

use flate2::Compression;
use flate2::write::DeflateEncoder;

const FILES: &[&str] = &[
    "bin/onnxruntime.dll",
    "models/ja.tzf",
    "models/en-es-it-pt.tzf",
    "models/silero_vad.onnx",
    "models/tinylid.bin",
    "models/campplus_zh_en.onnx",
    "models/zeropoint-mt-ja-en-0.06b/config.json",
    "models/zeropoint-mt-ja-en-0.06b/tokenizer_src.json",
    "models/zeropoint-mt-ja-en-0.06b/tgt_pieces.json",
    "models/zeropoint-mt-ja-en-0.06b/encoder_int8.onnx",
    "models/zeropoint-mt-ja-en-0.06b/decoder_int8.onnx",
    "models/zeropoint-mt-en-ja-0.06b/config.json",
    "models/zeropoint-mt-en-ja-0.06b/tokenizer_src.json",
    "models/zeropoint-mt-en-ja-0.06b/tgt_pieces.json",
    "models/zeropoint-mt-en-ja-0.06b/encoder_int8.onnx",
    "models/zeropoint-mt-en-ja-0.06b/decoder_int8.onnx",
];

fn fnv(mut h: u64, data: &[u8]) -> u64 {
    for &b in data {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    h
}

fn main() {
    println!("cargo:rerun-if-env-changed=J2E_BUNDLE_DIR");
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let mut generated = String::new();

    if env::var_os("CARGO_FEATURE_BUNDLE").is_none() {
        generated.push_str(
            "pub const BUNDLED: bool = false;\n\
             pub const BUNDLE_VERSION: &str = \"\";\n\
             pub static BUNDLED_FILES: &[Bundled] = &[];\n",
        );
    } else {
        let root = env::var_os("J2E_BUNDLE_DIR")
            .map(PathBuf::from)
            .or_else(|| env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("J2E")))
            .unwrap_or_default();
        let mut entries = String::new();
        let mut hash = 0xcbf29ce484222325u64;
        let mut total: u64 = 0;
        let mut packed_total: u64 = 0;
        for (i, rel) in FILES.iter().enumerate() {
            let path = root.join(rel);
            if !path.is_file() {
                panic!(
                    "bundle feature: missing {} (set J2E_BUNDLE_DIR to an asset root with models/ and bin/onnxruntime.dll)",
                    path.display()
                );
            }
            println!("cargo:rerun-if-changed={}", path.display());
            let data = fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            total += data.len() as u64;
            hash = fnv(hash, rel.as_bytes());
            hash = fnv(hash, &(data.len() as u64).to_le_bytes());
            hash = fnv(hash, &data);
            // Deflate the asset in the bundle when it actually saves space. The runtime extracts
            // the compressed bytes once and verifies the original length before writing.
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(6));
            enc.write_all(&data).unwrap();
            let comp = enc.finish().unwrap();
            if comp.len() + 16 < data.len() {
                let packed = out.join(format!("bundle-{i}.deflate"));
                fs::write(&packed, &comp).unwrap_or_else(|e| panic!("write {}: {e}", packed.display()));
                packed_total += comp.len() as u64;
                writeln!(
                    entries,
                    "    Bundled {{ rel: {:?}, data: include_bytes!({:?}), raw_len: {}, deflate: true }},",
                    rel,
                    packed.to_string_lossy(),
                    data.len()
                )
                .unwrap();
            } else {
                packed_total += data.len() as u64;
                writeln!(
                    entries,
                    "    Bundled {{ rel: {:?}, data: include_bytes!({:?}), raw_len: {}, deflate: false }},",
                    rel,
                    path.to_string_lossy(),
                    data.len()
                )
                .unwrap();
            }
        }
        writeln!(generated, "pub const BUNDLED: bool = true;").unwrap();
        writeln!(generated, "pub const BUNDLE_VERSION: &str = \"{hash:016x}-{total}\";").unwrap();
        writeln!(generated, "pub static BUNDLED_FILES: &[Bundled] = &[").unwrap();
        generated.push_str(&entries);
        generated.push_str("];\n");
        eprintln!(
            "j2e bundle: {} files, raw {:.1} MB -> packed {:.1} MB",
            FILES.len(),
            total as f64 / 1_048_576.0,
            packed_total as f64 / 1_048_576.0
        );
    }
    fs::write(out.join("bundle.rs"), generated).expect("write bundle.rs");
}
