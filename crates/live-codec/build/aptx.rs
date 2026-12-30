pub fn build(_out: &std::path::Path) {
    println!("cargo:rerun-if-changed=vendor/aptx");
    println!("cargo:rerun-if-changed=src/aptx_bridge.c");
    let mut build = super::compiler();
    build
        .std("c11")
        .include("vendor/aptx")
        .file("src/aptx_bridge.c");
    if !build.get_compiler().is_like_msvc() {
        build.flag("-fvisibility=hidden");
    }
    build.compile("audivane_aptx");
}
