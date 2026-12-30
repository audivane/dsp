//! Writes the native fixture for the app's measured A/B level offset.
//!
//! Regenerate from the workspace root:
//!   cargo run -q -p audivane-dsp-daemon --example level_offset_fixture

#[path = "../tests/common/level_offset.rs"]
mod level_offset;

fn main() -> std::io::Result<()> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(level_offset::FIXTURE_PATH);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, level_offset::fixture_json())?;
    println!("wrote {}", path.display());
    Ok(())
}
