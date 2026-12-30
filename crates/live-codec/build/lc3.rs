use flate2::read::GzDecoder;
use std::{fs::File, path::Path};
use tar::Archive;

const SOURCE: &str = "vendor/liblc3-1.1.3.tar.gz";

pub fn build(out: &Path) {
    println!("cargo:rerun-if-changed={SOURCE}");
    println!("cargo:rerun-if-changed=src/lc3_bridge.c");
    Archive::new(GzDecoder::new(File::open(SOURCE).unwrap()))
        .unpack(out)
        .unwrap();

    let src = out.join("liblc3-1.1.3");
    let mut build = super::compiler();
    build
        .std("c11")
        .define("LC3_PLUS", "0")
        .define("LC3_PLUS_HR", "0")
        .include(src.join("include"))
        .file("src/lc3_bridge.c");
    if !build.get_compiler().is_like_msvc() {
        build
            .flag("-fvisibility=hidden")
            .flag("-fno-strict-aliasing")
            .flag_if_supported(format!("-ffile-prefix-map={}=/lc3", out.display()));
    }
    // Upstream src/meson.build, excluding tools and language bindings.
    for name in [
        "attdet", "bits", "bwdet", "energy", "lc3", "ltpf", "mdct", "plc", "sns", "spec", "tables",
        "tns",
    ] {
        build.file(src.join("src").join(format!("{name}.c")));
    }
    build.compile("audivane_lc3");
}
