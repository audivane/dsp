//! Impulse response WAV loader (`hound`) with offline arbitrary-rate
//! resampling (`audivane_dsp_core::upsampling::resample::resample_ir`, the filter kept) and per-rate cache.

use crate::api::EngineError;
use audivane_dsp_brir::Angles;
use audivane_dsp_core::convolution::matrix::ConvIrs;
use audivane_dsp_core::convolution::safety::RowGain;
use audivane_dsp_core::stereo::binaural::BinauralSet;
use audivane_dsp_core::upsampling::resample::resample_ir;
use audivane_protocol::ipc::RpcError;
use audivane_protocol::{CalibrationIrLead, CrossfeedConfig};
use hound::{SampleFormat, WavReader};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

#[derive(Debug, PartialEq)]
pub(crate) struct DecodedIr {
    pub native_rate: u32,
    pub channels: Vec<Vec<f64>>,
    pub digest: String,
}

/// The decoded WAV inputs used by a chain build. Keep these independently
/// of the cache so validation and failed edits cannot replace the baseline.
#[derive(Debug, Default)]
pub struct ConvolutionSources(Vec<(PathBuf, Arc<DecodedIr>)>);

impl ConvolutionSources {
    /// Compare against a cache refreshed for this reload.
    pub(super) fn matches(&self, cache: &mut IrCache) -> bool {
        self.0.iter().all(|(path, before)| {
            let mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
            cache
                .decoded_ir(path, mtime)
                .is_ok_and(|now| now == *before)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    path: PathBuf,
    mtime: Option<SystemTime>,
    target_rate: u32,
    lead: Option<CalibrationIrLead>,
}

/// Off-RT impulse response loader and per-rate resampled cache.
#[derive(Debug, Default)]
pub struct IrCache {
    decoded: HashMap<(PathBuf, Option<SystemTime>), Arc<DecodedIr>>,
    resampled: HashMap<CacheKey, Arc<Vec<Vec<f64>>>>,
    build_sources: Option<ConvolutionSources>,
    /// Measured binaural sets, at the file's own rate (the stage resamples).
    brir: Vec<Arc<BrirEntry>>,
    pub(super) failed_profile: Option<ProfileFile>,
    #[cfg(not(target_family = "wasm"))]
    pub(super) speakers: [Option<Box<super::speaker::Prepared>>; 2],
    /// The convolution guards' row gains of recent combined convolutions
    /// (chain A's and B's): an edit elsewhere does not redo them.
    row_gains: Vec<Arc<RowGainsEntry>>,
}

/// A memo of one loaded binaural set.
#[derive(Debug)]
struct BrirEntry {
    path: PathBuf,
    mtime: Option<SystemTime>,
    azimuth_bits: u64,
    elevation_bits: u64,
    set: BinauralSet,
}

/// The file as it was just before a failed load. Watching the metadata lets
/// startup retry after a restore or completed copy without polling the decoder.
#[derive(Debug)]
pub(super) struct ProfileFile {
    path: PathBuf,
    stamp: Option<(u64, Option<SystemTime>)>,
}

impl ProfileFile {
    #[cfg(not(target_family = "wasm"))]
    pub(super) fn at(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            stamp: Self::stamp(path),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(super) fn current(&self, path: &Path) -> bool {
        self.path == path && self.stamp.is_some() && self.stamp == Self::stamp(path)
    }

    fn stamp(path: &Path) -> Option<(u64, Option<SystemTime>)> {
        let metadata = std::fs::metadata(path).ok()?;
        metadata
            .is_file()
            .then(|| (metadata.len(), metadata.modified().ok()))
    }

    pub(super) fn changed(&self) -> bool {
        Self::stamp(&self.path).is_some_and(|stamp| Some(stamp) != self.stamp)
    }
}

/// How many binaural sets [`IrCache`] keeps.
const BRIR_KEPT: usize = 4;

/// A memo of [`audivane_dsp_core::convolution::safety::row_gains`].
#[derive(Debug)]
struct RowGainsEntry {
    irs: ConvIrs,
    rate: u32,
    below_hz: f64,
    gains: Vec<RowGain>,
}

/// How many combined convolutions [`IrCache::row_gains`] keeps.
const ROW_GAINS_KEPT: usize = 4;

impl IrCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// A private cache for an edit. The audio data is shared until a new
    /// file is loaded, so capturing it copies no impulse responses.
    pub(super) fn for_edit(&self) -> Self {
        Self {
            decoded: self.decoded.clone(),
            resampled: self.resampled.clone(),
            brir: self.brir.clone(),
            row_gains: self.row_gains.clone(),
            ..Self::default()
        }
    }

    /// Clear all cached IRs (e.g. if path or gain/convolution settings are reset).
    pub fn clear(&mut self) {
        #[cfg(not(target_family = "wasm"))]
        {
            self.speakers = Default::default();
        }
        self.refresh_convolution();
        self.brir.clear();
        self.row_gains.clear();
    }

    /// An explicit reload rereads convolution files even if mtime is unchanged.
    pub(super) fn refresh_convolution(&mut self) {
        self.decoded.clear();
        self.resampled.clear();
    }

    pub(super) fn capture_convolution<T, E>(
        &mut self,
        build: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<(T, ConvolutionSources), E> {
        self.build_sources = Some(ConvolutionSources::default());
        let result = build(self);
        let sources = self
            .build_sources
            .take()
            .expect("capturing convolution inputs");
        result.map(|built| (built, sources))
    }

    /// The guards' gains of each output row of `irs` at `rate`
    /// ([`audivane_dsp_core::convolution::safety::row_gains`]), memoised.
    pub fn row_gains(
        &mut self,
        irs: &ConvIrs,
        rate: u32,
        channels: usize,
        below_hz: f64,
    ) -> Vec<RowGain> {
        if let Some(hit) = self
            .row_gains
            .iter()
            .find(|e| e.rate == rate && e.below_hz == below_hz && e.irs == *irs)
        {
            return hit.gains.clone();
        }
        let gains = audivane_dsp_core::convolution::safety::row_gains(
            irs,
            f64::from(rate),
            channels,
            below_hz,
        );
        if self.row_gains.len() >= ROW_GAINS_KEPT {
            self.row_gains.remove(0);
        }
        self.row_gains.push(Arc::new(RowGainsEntry {
            irs: irs.clone(),
            rate,
            below_hz,
            gains: gains.clone(),
        }));
        gains
    }

    /// The measured binaural set a `binaural` crossfeed config asks for, at
    /// the file's own rate (the stage resamples it), memoised by path, mtime
    /// and speaker angles. `None` when the config is not binaural; an error
    /// when it is and the file cannot be read.
    pub fn brir_for(
        &mut self,
        crossfeed: Option<&CrossfeedConfig>,
    ) -> Result<Option<BinauralSet>, EngineError> {
        let Some(cfg) = crossfeed.filter(|c| c.wants_binaural()) else {
            return Ok(None);
        };
        if cfg.binaural_path.as_os_str().is_empty() {
            return Err(EngineError::new(
                RpcError::INVALID_PARAMS,
                "the binaural crossfeed mode needs a file (binaural_path)",
            ));
        }
        let stamp = ProfileFile::stamp(&cfg.binaural_path);
        let mtime = stamp.and_then(|(_, modified)| modified);
        let (az, el) = (
            cfg.speaker_azimuth_deg.to_bits(),
            cfg.speaker_elevation_deg.to_bits(),
        );
        if let Some(hit) = self.brir.iter().find(|e| {
            e.path == cfg.binaural_path
                && e.mtime == mtime
                && e.azimuth_bits == az
                && e.elevation_bits == el
        }) {
            return Ok(Some(hit.set.clone()));
        }
        let set = audivane_dsp_brir::load(
            &cfg.binaural_path,
            Angles {
                azimuth_deg: cfg.speaker_azimuth_deg,
                elevation_deg: cfg.speaker_elevation_deg,
            },
        )
        .map_err(|e| {
            self.failed_profile = Some(ProfileFile {
                path: cfg.binaural_path.clone(),
                stamp,
            });
            EngineError::new(RpcError::INVALID_PARAMS, e.to_string())
        })?;
        if self.brir.len() >= BRIR_KEPT {
            self.brir.remove(0);
        }
        self.brir.push(Arc::new(BrirEntry {
            path: cfg.binaural_path.clone(),
            mtime,
            azimuth_bits: az,
            elevation_bits: el,
            set: set.clone(),
        }));
        Ok(Some(set))
    }

    /// Load a WAV impulse response from `path`, resample cleanly to `target_rate`
    /// if its file sample rate differs, and cache per `(path, mtime, target_rate)`.
    pub fn load_for_rate(
        &mut self,
        path: &Path,
        target_rate: u32,
    ) -> Result<Vec<Vec<f64>>, EngineError> {
        self.load_with_lead(path, target_rate, None, None)
    }

    pub(crate) fn load_with_lead(
        &mut self,
        path: &Path,
        target_rate: u32,
        lead: Option<CalibrationIrLead>,
        digest: Option<&str>,
    ) -> Result<Vec<Vec<f64>>, EngineError> {
        let mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        let rate_key = CacheKey {
            path: path.to_path_buf(),
            mtime,
            target_rate,
            lead,
        };
        let raw = self.decoded_ir(path, mtime)?;
        if lead.is_some_and(|lead| lead.frames > 0) {
            check_lead_source(path, &raw, digest)?;
        }
        if let Some(sources) = &mut self.build_sources
            && !sources
                .0
                .iter()
                .any(|(seen, ir)| seen == path && Arc::ptr_eq(ir, &raw))
        {
            sources.0.push((path.to_path_buf(), Arc::clone(&raw)));
        }
        if let Some(hit) = self.resampled.get(&rate_key) {
            return Ok((**hit).clone());
        }

        let start = match lead {
            Some(lead) => lead
                .frames_exact(raw.native_rate)
                .filter(|&start| raw.channels.iter().all(|ch| start < ch.len()))
                .ok_or_else(|| {
                    EngineError::new(
                        RpcError::INVALID_PARAMS,
                        format!(
                            "IR '{}' no longer fits the calibration lead. Reload the bundle.",
                            path.display()
                        ),
                    )
                })?,
            None => 0,
        };
        let out_chans = raw
            .channels
            .iter()
            .map(|ch| resample_ir(&ch[start..], raw.native_rate, target_rate))
            .collect::<Vec<_>>();

        self.resampled.insert(rate_key, Arc::new(out_chans.clone()));
        Ok(out_chans)
    }

    fn decoded_ir(
        &mut self,
        path: &Path,
        mtime: Option<SystemTime>,
    ) -> Result<Arc<DecodedIr>, EngineError> {
        let key = (path.to_path_buf(), mtime);
        if let Some(ir) = self.decoded.get(&key) {
            return Ok(Arc::clone(ir));
        }
        let ir = Arc::new(decode_wav_ir(path)?);
        self.decoded.insert(key, Arc::clone(&ir));
        Ok(ir)
    }
}

pub(crate) fn check_lead_source(
    path: &Path,
    raw: &DecodedIr,
    digest: Option<&str>,
) -> Result<(), EngineError> {
    if digest != Some(raw.digest.as_str()) {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            format!(
                "IR '{}' differs from the source of the calibration lead. Reload the bundle.",
                path.display(),
            ),
        ));
    }
    Ok(())
}

pub(crate) fn decode_wav_ir(path: &Path) -> Result<DecodedIr, EngineError> {
    let mut reader = WavReader::open(path).map_err(|e| {
        EngineError::new(
            RpcError::INVALID_PARAMS,
            format!("failed to open IR '{}': {e}", path.display()),
        )
    })?;
    let spec = reader.spec();
    let ch_count = spec.channels as usize;
    if ch_count == 0 {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            format!("IR '{}' has 0 channels", path.display()),
        ));
    }
    if spec.sample_rate == 0 {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            format!("IR '{}' has 0 Hz sample rate", path.display()),
        ));
    }

    let mut channels = vec![Vec::<f64>::new(); ch_count];
    match spec.sample_format {
        SampleFormat::Float => {
            for (idx, sample) in reader.samples::<f32>().enumerate() {
                let s = sample.map_err(|e| {
                    EngineError::new(
                        RpcError::INVALID_PARAMS,
                        format!("failed reading float IR '{}': {e}", path.display()),
                    )
                })?;
                channels[idx % ch_count].push(f64::from(s));
            }
        }
        SampleFormat::Int => {
            let bits = spec.bits_per_sample.clamp(1, 32);
            let denom = if bits == 32 {
                2_147_483_648.0_f64
            } else {
                f64::from(1u32 << (bits - 1))
            };
            for (idx, sample) in reader.samples::<i32>().enumerate() {
                let s = sample.map_err(|e| {
                    EngineError::new(
                        RpcError::INVALID_PARAMS,
                        format!("failed reading int IR '{}': {e}", path.display()),
                    )
                })?;
                channels[idx % ch_count].push(f64::from(s) / denom);
            }
        }
    }

    if channels.iter().any(Vec::is_empty) {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            format!("IR '{}' is empty", path.display()),
        ));
    }

    let mut hash = Sha256::new();
    hash.update(spec.sample_rate.to_le_bytes());
    hash.update(spec.channels.to_le_bytes());
    for channel in &channels {
        hash.update((channel.len() as u64).to_le_bytes());
        for sample in channel {
            hash.update(sample.to_bits().to_le_bytes());
        }
    }
    Ok(DecodedIr {
        native_rate: spec.sample_rate,
        channels,
        digest: format!("{:x}", hash.finalize()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hound::{WavSpec, WavWriter};

    #[test]
    fn loads_and_resamples_wav_ir_with_rate_cache() {
        let dir = std::env::temp_dir().join(format!(
            "audivane_ir_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("ir48.wav");

        let spec = WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: SampleFormat::Float,
        };
        {
            let mut w = WavWriter::create(&wav_path, spec).unwrap();
            for i in 0..240 {
                w.write_sample(if i == 100 { 1.0f32 } else { 0.0f32 })
                    .unwrap();
            }
            w.finalize().unwrap();
        }

        let mut cache = IrCache::new();
        let ir48 = cache.load_for_rate(&wav_path, 48_000).unwrap();
        assert_eq!(ir48.len(), 1);
        assert_eq!(ir48[0].len(), 240);
        assert!((ir48[0][100] - 1.0).abs() < 1e-12);

        let ir44 = cache.load_for_rate(&wav_path, 44_100).unwrap();
        assert_eq!(ir44.len(), 1);
        let expected_len = ((240u128 * 44_100 + 24_000) / 48_000) as usize;
        assert_eq!(ir44[0].len(), expected_len);
        // Cached second fetch matches identically.
        let ir44_again = cache.load_for_rate(&wav_path, 44_100).unwrap();
        assert_eq!(ir44, ir44_again);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// |H(f)| of `h` at `rate`.
    fn mag(h: &[f64], rate: f64, f: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (n, x) in h.iter().enumerate() {
            let w = 2.0 * std::f64::consts::PI * f * n as f64 / rate;
            re += x * w.cos();
            im -= x * w.sin();
        }
        re.hypot(im)
    }

    /// An IR used at another rate keeps its frequency response: its DC
    /// gain (the taps' sum) and its gain in the band, not its sample values
    /// (a 48 kHz impulse becomes two 96 kHz frames' worth of filter).
    #[test]
    fn a_resampled_ir_keeps_its_gain() {
        let dir = std::env::temp_dir().join(format!(
            "audivane_ir_gain_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ir.wav");
        // +10 dB at DC and in the band: a short smooth pulse summing to 3.16.
        let g = 10f64.powf(10.0 / 20.0);
        let taps: Vec<f64> = (0..9)
            .map(|k| (std::f64::consts::PI * (k as f64 + 1.0) / 10.0).sin())
            .collect();
        let sum: f64 = taps.iter().sum();
        let spec = WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: SampleFormat::Float,
        };
        let mut w = WavWriter::create(&path, spec).unwrap();
        for i in 0..512 {
            let x = if (100..109).contains(&i) {
                g * taps[i - 100] / sum
            } else {
                0.0
            };
            w.write_sample(x as f32).unwrap();
        }
        w.finalize().unwrap();
        let mut cache = IrCache::new();
        let h48 = cache.load_for_rate(&path, 48_000).unwrap().remove(0);
        for rate in [44_100u32, 96_000, 192_000] {
            let h = cache.load_for_rate(&path, rate).unwrap().remove(0);
            let r = f64::from(rate);
            let dc = 20.0 * h.iter().sum::<f64>().abs().log10();
            assert!((dc - 10.0).abs() < 0.01, "{rate} Hz: DC {dc:+.3} dB");
            for f in [100.0, 1000.0, 5000.0] {
                let want = 20.0 * mag(&h48, 48_000.0, f).log10();
                let got = 20.0 * mag(&h, r, f).log10();
                assert!(
                    (got - want).abs() < 0.01,
                    "{rate} Hz at {f} Hz: {got:+.3} vs {want:+.3} dB"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
