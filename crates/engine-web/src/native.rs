#[path = "../../stems/src/native/kernels.rs"]
pub mod kernels;
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[path = "../../stems/src/native/wasm.rs"]
mod wasm;
#[cfg(target_arch = "x86_64")]
#[path = "../../stems/src/native/x86.rs"]
mod x86;
