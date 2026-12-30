use std::path::Path;

pub fn build(_out: &Path) {
    let src = Path::new("vendor/ldac");
    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed=src/ldac_bridge.c");
    let mut build = super::compiler();
    build.std("c11").include(src).file("src/ldac_bridge.c");
    if !build.get_compiler().is_like_msvc() {
        build.flag("-fvisibility=hidden");
    }
    for unit in [
        "bit_allocation",
        "huffCodes",
        "imdct",
        "libldacdec",
        "spectrum",
    ] {
        build.file(src.join("dec").join(format!("{unit}.c")));
    }
    build.compile("audivane_ldac");
}
