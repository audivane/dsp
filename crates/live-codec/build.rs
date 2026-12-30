// The same pinned source tree ships with the ABX browser encoder. Use the
// upstream scalar floating-point source lists on every architecture.
use flate2::read::GzDecoder;
use std::{env, fs, path::PathBuf};
use tar::Archive;

const SOURCE: &str = "vendor/opus-1.3.1.tar.gz";
const ROOT: &str = "opus-e85ed7726db5d677c9c0677298ea0cb9c65bdd23";

#[path = "build/lc3.rs"]
mod lc3;

#[path = "build/sbc.rs"]
mod sbc;

#[path = "build/aptx.rs"]
mod aptx;

#[path = "build/ldac.rs"]
mod ldac;

fn compiler() -> cc::Build {
    let mut build = cc::Build::new();
    if env::var("CARGO_CFG_TARGET_OS").unwrap() == "wasi" {
        println!("cargo:rerun-if-env-changed=WASI_SDK_PATH");
        if let Some(sdk) = env::var_os("WASI_SDK_PATH") {
            let bin = PathBuf::from(sdk).join("bin");
            build
                .compiler(bin.join("clang"))
                .archiver(bin.join("llvm-ar"));
        }
        if env::var("TARGET").unwrap() == "wasm32-wasip1-threads" {
            build.flag("-pthread");
        }
    }
    build.warnings(false).opt_level(3);
    build
}

fn main() {
    for file in [SOURCE, "src/bridge.c", "src/custom_support.h"] {
        println!("cargo:rerun-if-changed={file}");
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    Archive::new(GzDecoder::new(fs::File::open(SOURCE).unwrap()))
        .unpack(&out)
        .unwrap();
    let src = out.join(ROOT);
    lc3::build(&out);
    ldac::build(&out);
    aptx::build(&out);
    sbc::build(&out);
    let mut build = compiler();
    build
        .define("OPUS_BUILD", None)
        .define("CUSTOM_SUPPORT", None)
        .include("src")
        .file("src/bridge.c");
    if build.get_compiler().is_like_msvc() {
        build.define("USE_ALLOCA", None);
    } else {
        build
            .define("VAR_ARRAYS", None)
            .flag("-fvisibility=hidden")
            .flag_if_supported(format!("-ffile-prefix-map={}=/opus", out.display()));
    }
    for dir in [".", "include", "celt", "silk", "silk/float"] {
        build.include(src.join(dir));
    }
    for family in ["opus", "celt", "silk"] {
        let make = fs::read_to_string(src.join(format!("{family}_sources.mk"))).unwrap();
        let key = format!("{}_SOURCES", family.to_uppercase());
        let mut selected = false;
        for line in make.lines() {
            if let Some((name, _)) = line.split_once('=') {
                selected = name.trim() == key || name.trim() == format!("{key}_FLOAT");
            } else if selected {
                let file = line.trim_end_matches('\\').trim();
                if file.ends_with(".c") {
                    build.file(src.join(file));
                }
            }
        }
    }
    build.compile("audivane_opus");
}
