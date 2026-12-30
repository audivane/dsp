//! Desktop-local file deck. Only the native picker supplies a path. The
//! immutable decoded track remains alive until its last reader exits.
mod delivery;
#[path = "render/level.rs"]
mod level;
mod media;
pub mod physical;
mod render;
mod whole;

use audivane_protocol::{ChainConfig, ipc::EngineConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tempfile::TempDir;

const CLOCK: u64 = 48000;
const FRAME_BYTES: u64 = 8; // both stereo samples per frame
pub type Result<T> = std::result::Result<T, String>;

// Keep packaged tools together. An incomplete installation must not silently
// mix in binaries from PATH. Unbundled development builds can still use PATH.
fn tool(name: &str) -> std::process::Command {
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin) = exe.parent()
        && let Some(prefix) = bin.parent()
    {
        let dir = if bin.ends_with(".local/lib/audivane-dsp") {
            bin.join("codecs")
        } else {
            prefix.join("lib/audivane-dsp/codecs")
        };
        if dir.is_dir() {
            return std::process::Command::new(dir.join(name));
        }
    }
    std::process::Command::new(name)
}

#[derive(Default)]
pub struct Deck(Mutex<State>);
#[derive(Default)]
struct State {
    track: Option<Arc<Track>>,
    job: Option<(String, Arc<AtomicBool>)>,
}
pub struct Job {
    deck: Arc<Deck>,
    owner: String,
    cancel: Arc<AtomicBool>,
}
struct Track {
    level: level::Level,
    _dir: TempDir,
    owner: String,
    pcm: PathBuf,
    rate: u32,
    frames: u64,
    digest: String,
}

#[derive(Serialize)]
pub struct Overview {
    name: String,
    rate: u32,
    frames: u64,
    digest: String,
    peaks: Vec<f32>,
    codecs: Vec<String>,
    rendered: bool,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum PathMode {
    Original,
    Studio,
    Room,
    Headphones,
    Destination,
}
#[derive(Deserialize)]
pub struct Side {
    mode: PathMode,
    stages: Vec<media::Stage>,
}
#[derive(Deserialize)]
pub struct Pair {
    start: u64,
    frames: usize,
    a: Side,
    b: Side,
}
#[derive(Deserialize)]
pub struct Export {
    #[serde(default)]
    match_level: bool,
    #[serde(default)]
    stages: Vec<media::Stage>,
    pub format: String,
    physical: Option<audivane_protocol::SpeakerConfig>,
    physical_design: Option<physical::Selection>,
    trim_db: f64,
    dither: bool,
    tail: bool,
    mode: PathMode,
}

fn io(err: std::io::Error) -> String {
    err.to_string()
}
fn check(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err("Cancelled".into())
    } else {
        Ok(())
    }
}

impl Deck {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub fn start(self: &Arc<Self>, owner: String) -> Result<Job> {
        let mut s = self.lock();
        if s.job
            .as_ref()
            .is_some_and(|(_, flag)| !flag.load(Ordering::Relaxed))
        {
            return Err("A file job is still running.".into());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        s.job = Some((owner.clone(), cancel.clone()));
        Ok(Job {
            deck: self.clone(),
            owner,
            cancel,
        })
    }
    pub fn cancel(&self, owner: &str) {
        if let Some((id, flag)) = &self.lock().job
            && owner == id
        {
            flag.store(true, Ordering::Relaxed);
        }
    }
    pub fn close(&self, owner: Option<&str>) {
        let mut s = self.lock();
        if let Some((id, flag)) = &s.job
            && owner.is_none_or(|o| o == id)
        {
            flag.store(true, Ordering::Relaxed);
        }
        if s.track
            .as_ref()
            .is_some_and(|t| owner.is_none_or(|o| o == t.owner))
        {
            s.track = None;
        }
    }
    fn track(&self, owner: &str, digest: &str) -> Result<Arc<Track>> {
        self.lock()
            .track
            .as_ref()
            .filter(|t| t.owner == owner && t.digest == digest)
            .cloned()
            .ok_or_else(|| "File changed. Open it again.".into())
    }
    pub fn read(&self, owner: &str, digest: &str, start: u64, frames: u32) -> Result<Vec<u8>> {
        let track = self.track(owner, digest)?;
        if frames == 0 || frames > track.rate * 2 || start >= track.frames {
            return Err("Invalid audio range".into());
        }
        let mut pcm = File::open(&track.pcm).map_err(io)?;
        pcm.seek(SeekFrom::Start(start * FRAME_BYTES)).map_err(io)?;
        let mut bytes =
            vec![0; ((track.frames - start).min(u64::from(frames)) * FRAME_BYTES) as usize];
        pcm.read_exact(&mut bytes).map_err(io)?;
        Ok(bytes)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let mut state = self.deck.lock();
        if state
            .job
            .as_ref()
            .is_some_and(|(_, flag)| Arc::ptr_eq(flag, &self.cancel))
        {
            state.job = None;
        }
    }
}

impl Job {
    pub fn open(&self, input: &Path) -> Result<Overview> {
        check(&self.cancel)?;
        let dir = tempfile::tempdir().map_err(io)?;
        let pcm = dir.path().join("source.f32le");
        let (rate, frames) = media::decode(input, &pcm, &self.cancel)?;
        if frames == 0 || rate == 0 {
            return Err("The track is empty.".into());
        }
        let (peaks, digest, level) = overview(&pcm, rate, frames, &self.cancel)?;
        let name = input
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let info = Overview {
            name,
            rate,
            frames,
            digest: digest.clone(),
            peaks,
            codecs: media::codecs(&self.cancel)?,
            rendered: delivery::marked(input),
        };
        let mut state = self.deck.lock();
        check(&self.cancel)?;
        state.track = Some(Arc::new(Track {
            level,
            _dir: dir,
            owner: self.owner.clone(),
            pcm,
            rate,
            frames,
            digest,
        }));
        Ok(info)
    }

    pub fn pair(&self, digest: &str, pair: Pair, config: &EngineConfig) -> Result<Vec<u8>> {
        let track = self.deck.track(&self.owner, digest)?;
        let total = track.frames * CLOCK / u64::from(track.rate);
        if !(24000..=1440000).contains(&pair.frames)
            || pair.start > total
            || pair.frames as u64 > total - pair.start
        {
            return Err("Choose 0.5 to 30 seconds within the track.".into());
        }
        if config.chain.codec.is_some_and(|c| c.enabled)
            && [&pair.a, &pair.b]
                .iter()
                .any(|s| s.mode != PathMode::Original && !s.stages.is_empty())
        {
            return Err("Turn off live codec before adding a codec to a DSP comparison.".into());
        }
        let work = tempfile::tempdir().map_err(io)?;
        let mut raw = Vec::with_capacity(pair.frames * 16);
        let first = (pair.start / CLOCK).saturating_sub(1);
        let end = (pair.start + pair.frames as u64).div_ceil(CLOCK) + 1;
        let same = pair.a.mode == pair.b.mode;
        let mut rendered = None;
        for side in [pair.a, pair.b] {
            check(&self.cancel)?;
            let (pcm, rate) = if side.mode == PathMode::Original {
                (track.pcm.clone(), track.rate)
            } else if let Some((mode, ref path, rate)) = rendered
                && mode == side.mode
            {
                (PathBuf::clone(path), rate)
            } else {
                let path = work.path().join(format!("{:?}.raw", side.mode));
                // Carry nonlinear state from frame zero. Only the selected
                // window and one second of converter context go to disk.
                let rate = process(
                    &track,
                    &path,
                    config,
                    side.mode,
                    false,
                    render::Scope {
                        window: Some((first, end)),
                        ..Default::default()
                    },
                    &self.cancel,
                )?;
                rendered = Some((side.mode, path.clone(), rate));
                (path, rate)
            };
            let samples = media::passage(
                &pcm,
                rate,
                if side.mode == PathMode::Original {
                    pair.start
                } else {
                    pair.start - first * CLOCK
                },
                pair.frames,
                &side.stages,
                &self.cancel,
            )?;
            if !same && side.mode != PathMode::Original {
                std::fs::remove_file(&pcm).map_err(io)?;
            }
            if samples.len() != 2 * pair.frames {
                return Err("Inconsistent passage length".into());
            }
            for sample in samples {
                raw.extend_from_slice(&sample.to_le_bytes());
            }
        }
        check(&self.cancel)?;
        Ok(raw)
    }

    pub fn export(
        &self,
        digest: &str,
        options: Export,
        config: &EngineConfig,
        output: &Path,
    ) -> Result<serde_json::Value> {
        let track = self.deck.track(&self.owner, digest)?;
        if output.exists() {
            return Err("Choose a new filename. Existing files are never replaced.".into());
        }
        check(&self.cancel)?;
        let temp = tempfile::tempdir().map_err(io)?;
        media::validate_stages(&options.stages).map_err(io)?;
        if !options.stages.is_empty()
            && options.mode != PathMode::Original
            && config.chain.codec.is_some_and(|c| c.enabled)
        {
            return Err("Turn off live codec before adding a codec to the render.".into());
        }
        let rendered = temp.path().join("mix.raw");
        // Only an entry in the desktop library can override the saved stage.
        // The choice is local to this export and never updates engine state.
        let match_level = options.match_level && options.physical.is_some();
        let mut snapshot;
        let mut scope = render::Scope::default();
        let config = if let Some(model) = options.physical {
            if !model.enabled || !matches!(options.mode, PathMode::Studio | PathMode::Destination) {
                return Err(
                    "Choose a physical design from the Speaker Lab library for this export.".into(),
                );
            }
            model.validate()?;
            let selection = options
                .physical_design
                .ok_or("Reselect the physical design in Virtual speaker.")?;
            scope.speaker.profile = Some(selection.resolve(
                &model.path,
                &crate::companions::discover().physical,
                &self.cancel,
            )?);
            scope.speaker.design = Some(selection.design);
            snapshot = config.clone();
            snapshot.chain.speaker = Some(model);
            &snapshot
        } else if options.physical_design.is_some() {
            return Err("Choose a physical design before editing it.".into());
        } else {
            config
        };
        let (path, rate) = if options.mode == PathMode::Original {
            (&track.pcm, track.rate)
        } else {
            let rate = process(
                &track,
                &rendered,
                config,
                options.mode,
                options.tail,
                scope,
                &self.cancel,
            )?;
            if match_level {
                let mut file = File::options()
                    .read(true)
                    .write(true)
                    .open(&rendered)
                    .map_err(io)?;
                level::match_source(
                    &mut file,
                    0,
                    track.level,
                    track.rate,
                    rate,
                    &config.chain.limiter,
                    &self.cancel,
                )
                .map_err(io)?;
            }
            (&rendered, rate)
        };
        let encoded = temp.path().join("roundtrip.raw");
        let (path, rate) = if options.stages.is_empty() {
            (path, rate)
        } else {
            whole::process(path, rate, &options.stages, &encoded, &self.cancel).map_err(io)?;
            if match_level {
                let mut file = File::options()
                    .read(true)
                    .write(true)
                    .open(&encoded)
                    .map_err(io)?;
                level::guard_codec(&mut file, &config.chain.limiter, &self.cancel).map_err(io)?;
            }
            (&encoded, CLOCK as u32)
        };
        serde_json::to_value(delivery::save(
            path,
            output,
            rate,
            &options.format,
            options.trim_db,
            options.dither,
            &self.cancel,
        )?)
        .map_err(|e| e.to_string())
    }
}

fn process(
    track: &Track,
    output: &Path,
    config: &EngineConfig,
    mode: PathMode,
    tail: bool,
    scope: render::Scope,
    cancel: &AtomicBool,
) -> Result<u32> {
    if config.stems.enabled || config.varispeed.enabled {
        return Err("Turn off Stems and Varispeed for offline processing.".into());
    }
    let chain = destination(config.chain.clone(), mode)?;
    render::render(
        &track.pcm,
        output,
        track.rate,
        chain,
        config.quantum,
        mode != PathMode::Studio,
        tail,
        &config.volume,
        scope,
        cancel,
    )
}

fn destination(mut chain: ChainConfig, mode: PathMode) -> Result<ChainConfig> {
    if mode == PathMode::Headphones {
        chain.convolution.retain(|c| !c.calibration);
        if !chain.crossfeed.as_ref().is_some_and(|c| c.wants_binaural()) {
            return Err("Enable binaural crossfeed to compare headphones.".into());
        }
    }
    if mode == PathMode::Room {
        if let Some(cf) = chain.crossfeed.as_mut().filter(|c| c.wants_binaural()) {
            cf.mode = audivane_protocol::CrossfeedMode::None;
        }
        let baked = chain
            .speaker
            .as_ref()
            .is_some_and(|s| s.enabled && s.compensated);
        if !baked && !chain.convolution.iter().any(|c| c.enabled && c.calibration) {
            return Err(
                "Enable Roomcal or a compensated Speaker Lab profile to compare speakers.".into(),
            );
        }
    }
    Ok(chain)
}

fn overview(
    path: &Path,
    rate: u32,
    frames: u64,
    cancel: &AtomicBool,
) -> Result<(Vec<f32>, String, level::Level)> {
    let mut level = level::Level::default();
    let mut hash = Sha256::new();
    hash.update(rate.to_le_bytes());
    let mut pcm = File::open(path).map_err(io)?;
    let mut buf = vec![0u8; 262144];
    let mut peaks = vec![0f32; 1024.min(frames as usize)];
    let mut pos = 0;
    let bins = peaks.len() as u64;
    let mut bin = 0;
    let mut next = frames.div_ceil(bins);
    while pos < frames {
        check(cancel)?;
        let n = (frames - pos).min(buf.len() as u64 / FRAME_BYTES) as usize;
        let block = &mut buf[..n * 8];
        pcm.read_exact(block).map_err(io)?;
        hash.update(&*block);
        for frame in block.as_chunks::<8>().0 {
            if pos == next {
                bin += 1;
                next = ((bin as u64 + 1) * frames).div_ceil(bins);
            }
            for bytes in frame.as_chunks::<4>().0 {
                let v = f32::from_le_bytes(*bytes);
                if !v.is_finite() {
                    return Err("The file contains invalid audio samples.".into());
                }
                level.push(v);
                peaks[bin] = peaks[bin].max(v.abs().min(1.0));
            }
            pos += 1;
        }
    }
    Ok((peaks, format!("{:x}", hash.finalize()), level))
}

#[cfg(test)]
mod tests;
