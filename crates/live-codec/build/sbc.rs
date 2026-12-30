pub fn build(_out: &std::path::Path) {
    println!("cargo:rerun-if-changed=src/sbc_bridge.c");
    println!("cargo:rerun-if-changed=vendor/sbc");
    let mut build = super::compiler();
    build
        .std("c11")
        .include("vendor/sbc")
        .file("src/sbc_bridge.c");
    if !build.get_compiler().is_like_msvc() {
        build.flag("-fvisibility=hidden");
    }
    build.compile("audivane_sbc");
}
