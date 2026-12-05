//! Binaural impulse response loading for the crossfeed's `binaural` mode.
//!
//! Two file families, both read here (off the audio thread, at chain build):
//!
//! - **SOFA** (AES69, netCDF4/HDF5), read with the pure-Rust
//!   [`hdf5_reader`] (no libhdf5). Conventions handled:
//!   `SimpleFreeFieldHRIR` (a grid of source positions, one HRIR pair each),
//!   `SingleRoomSRIR` (a grid of source positions, exactly two receivers: the
//!   two ears) and `MultiSpeakerBRIR` (several emitters, one head orientation
//!   each; the two speakers are the emitters nearest the requested angles, the
//!   measurement is the listener facing front). The measurement nearest each
//!   requested speaker angle is used; the positions used and their angular
//!   distance are reported.
//! - **HeSuVi / Impulcifer WAV**: a 14-channel HeSuVi `hesuvi.wav` (the order
//!   HeSuVi documents: FL-L, FL-R, SL-L, SL-R, BL-L, BL-R, FC-L, FR-R, FR-L,
//!   SR-R, SR-L, BR-R, BR-L, FC-R) or Impulcifer's 16-channel `hrir.wav`
//!   (FL-L, FL-R, FR-L, FR-R, FC-L, FC-R, LFE-L, LFE-R, BL-L, BL-R, BR-L,
//!   BR-R, SL-L, SL-R, SR-L, SR-R). Only the front left/right pair is used for
//!   stereo; the other speakers' responses are ignored.
//!
//! The result is a [`BinauralSet`] at the file's rate; dsp-core resamples it
//! to the stream rate (the same `resample_ir` as the convolution IRs) and
//! applies the level rule. No headphone compensation is applied in this step.
//!
//! Refused, with the reason: a set whose left and right speakers both pick
//! the same measurement (the image would collapse to mono), a pick more than
//! [`MAX_PICK_DEG`] from the angle asked for, a `SingleRoomSRIR` without
//! exactly two receivers (its two ears would be a guess), and a response with
//! a non-finite tap (a NaN or an infinity would poison the stage's output).

use audivane_dsp_core::binaural::{BinauralPosition, BinauralSet};
use hdf5_reader::dataset::{SliceInfo, SliceInfoElem};
use hdf5_reader::{Attribute, Datatype, Hdf5File};
use hound::{SampleFormat, WavReader};
use std::fmt;
use std::path::{Path, PathBuf};

/// The most a chosen position may miss the angle asked for, degrees: past
/// it the set has nothing like a pair of speakers at that angle.
pub const MAX_PICK_DEG: f64 = 15.0;

/// Which speaker angles to pick from a set, degrees. The left speaker is at
/// `+azimuth` (SOFA azimuths run counterclockwise from the front).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Angles {
    pub azimuth_deg: f64,
    pub elevation_deg: f64,
}

impl Default for Angles {
    fn default() -> Self {
        Self {
            azimuth_deg: 30.0,
            elevation_deg: 0.0,
        }
    }
}

/// Why a file could not be loaded.
#[derive(Clone, Debug, PartialEq)]
pub struct BrirError {
    pub path: PathBuf,
    pub message: String,
}

impl BrirError {
    fn new(path: &Path, message: impl Into<String>) -> Self {
        Self {
            path: path.to_path_buf(),
            message: message.into(),
        }
    }
}

impl fmt::Display for BrirError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for BrirError {}

pub type Result<T> = std::result::Result<T, BrirError>;

/// Load the four responses at `angles` from a SOFA file or a HeSuVi /
/// Impulcifer WAV. Off the audio thread.
pub fn load(path: &Path, angles: Angles) -> Result<BinauralSet> {
    if !angles.azimuth_deg.is_finite() || angles.azimuth_deg <= 0.0 {
        return Err(BrirError::new(
            path,
            "the speaker azimuth must be positive (each side of the centre)",
        ));
    }
    if !angles.elevation_deg.is_finite() {
        return Err(BrirError::new(path, "the speaker elevation must be finite"));
    }
    let mut head = [0u8; 8];
    let file = std::fs::File::open(path)
        .map_err(|e| BrirError::new(path, format!("could not open the file: {e}")))?;
    use std::io::Read;
    let mut file = file;
    let n = file
        .read(&mut head)
        .map_err(|e| BrirError::new(path, format!("could not read the file: {e}")))?;
    if n >= 8 && head == [0x89, b'H', b'D', b'F', 0x0D, 0x0A, 0x1A, 0x0A] {
        return load_sofa(path, angles);
    }
    if n >= 4 && &head[..4] == b"RIFF" {
        return load_wav(path, angles);
    }
    Err(BrirError::new(
        path,
        "not a SOFA (HDF5) or WAV file; expected one of those",
    ))
}

/// The native sample rate and response length (taps) of a SOFA or WAV file,
/// from its header only: what the CPU admission prices. For a SOFA file the
/// `Data.IR` time dimension (N); for a WAV its frame count.
pub fn taps(path: &Path) -> Result<(u32, usize)> {
    let mut head = [0u8; 8];
    let mut file = std::fs::File::open(path)
        .map_err(|e| BrirError::new(path, format!("could not open the file: {e}")))?;
    use std::io::Read;
    let n = file
        .read(&mut head)
        .map_err(|e| BrirError::new(path, format!("could not read the file: {e}")))?;
    if n >= 8 && head == [0x89, b'H', b'D', b'F', 0x0D, 0x0A, 0x1A, 0x0A] {
        let hdf = Hdf5File::open(path)
            .map_err(|e| BrirError::new(path, format!("could not open the SOFA file: {e}")))?;
        let root = hdf
            .root_group()
            .map_err(|e| BrirError::new(path, format!("could not read the SOFA root: {e}")))?;
        let ctx = Context {
            path,
            file: hdf,
            root,
        };
        let shape = ctx.ir_shape()?;
        let taps = *shape.last().unwrap_or(&0) as usize;
        let rate = ctx.sampling_rate()?;
        return Ok((rate, taps));
    }
    if n >= 4 && &head[..4] == b"RIFF" {
        let reader = WavReader::open(path)
            .map_err(|e| BrirError::new(path, format!("could not open the WAV: {e}")))?;
        let spec = reader.spec();
        let frames = reader.duration() as usize;
        return Ok((spec.sample_rate, frames));
    }
    Err(BrirError::new(
        path,
        "not a SOFA (HDF5) or WAV file; expected one of those",
    ))
}

// ---------------------------------------------------------------- SOFA

fn load_sofa(path: &Path, angles: Angles) -> Result<BinauralSet> {
    let file = Hdf5File::open(path)
        .map_err(|e| BrirError::new(path, format!("could not open the SOFA file: {e}")))?;
    let root = file
        .root_group()
        .map_err(|e| BrirError::new(path, format!("could not read the SOFA root: {e}")))?;
    let ctx = Context { path, file, root };
    let convention = ctx
        .root_attr("SOFAConventions")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match convention.as_str() {
        "simplefreefieldhrir" => ctx.simple_free_field_hrir(angles),
        "singleroomsrir" => ctx.single_room_srir(angles),
        "multispeakerbrir" => ctx.multi_speaker_brir(angles),
        "" => Err(BrirError::new(
            path,
            "the SOFA file has no SOFAConventions attribute",
        )),
        other => Err(BrirError::new(
            path,
            format!(
                "the SOFA convention '{other}' is not supported (SimpleFreeFieldHRIR, \
                 SingleRoomSRIR and MultiSpeakerBRIR are)"
            ),
        )),
    }
}

struct Context<'a> {
    path: &'a Path,
    file: Hdf5File,
    root: hdf5_reader::group::Group,
}

impl Context<'_> {
    /// The file's bytes, for variable-length string attributes (materialised
    /// only when one is met).
    fn text(&self, attr: Option<Attribute>) -> Option<String> {
        let attr = attr?;
        if let Some(v) = attr.decoded_strings.as_ref()
            && let Some(first) = v.first()
        {
            return Some(first.clone());
        }
        if let Ok(s) = attr.read_string() {
            return Some(s);
        }
        if let Ok(data) = self.root.file_data()
            && let Ok(s) = attr.read_vlen_string(&data, self.root.offset_size())
        {
            return Some(s);
        }
        // Fixed-size byte strings whose padding the reader leaves on.
        let raw = attr.raw_data;
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        Some(String::from_utf8_lossy(&raw[..end]).trim().to_string())
    }

    fn root_attr(&self, name: &str) -> Option<String> {
        self.text(self.root.attribute(name).ok())
    }

    fn ds_attr(&self, ds: &str, name: &str) -> Option<String> {
        let d = self.file.dataset(ds).ok()?;
        self.text(d.attribute(name).ok())
    }

    fn dataset(&self, name: &str) -> Result<hdf5_reader::dataset::Dataset> {
        self.file.dataset(name).map_err(|e| {
            BrirError::new(
                self.path,
                format!("the SOFA file has no dataset '{name}': {e}"),
            )
        })
    }

    /// `Data.IR`'s shape as `[M, R, N]` or `[M, R, E, N]`.
    fn ir_shape(&self) -> Result<Vec<u64>> {
        let d = self.dataset("Data.IR")?;
        if d.ndim() != 3 && d.ndim() != 4 {
            return Err(BrirError::new(
                self.path,
                format!(
                    "Data.IR has {} dimensions; expected 3 (M, R, N) or 4 (M, R, E, N)",
                    d.ndim()
                ),
            ));
        }
        Ok(d.shape().to_vec())
    }

    fn sampling_rate(&self) -> Result<u32> {
        let rate = match self.dataset("Data.SamplingRate") {
            Ok(d) => {
                let v = read_floats(self.path, &d, SliceInfo::all(d.ndim()))?;
                v.first().copied().unwrap_or(0.0)
            }
            Err(_) => {
                // Some writers put it on Data.IR instead.
                let d = self.dataset("Data.IR")?;
                match d.attribute("SamplingRate") {
                    Ok(a) => a.read_scalar::<f64>().unwrap_or(0.0),
                    Err(_) => 0.0,
                }
            }
        };
        if !rate.is_finite() || rate <= 0.0 || rate > 1_000_000.0 {
            return Err(BrirError::new(
                self.path,
                format!("the SOFA file's sampling rate is not usable ({rate})"),
            ));
        }
        Ok(rate.round() as u32)
    }

    /// `(coordinate type, positions)` of a 3-column dataset (one row per
    /// measurement, receiver or emitter): `(N, 3)` or `(N, 3, 1)`.
    fn positions(&self, name: &str) -> Result<(Coord, Vec<[f64; 3]>)> {
        let d = self.dataset(name)?;
        let dims: Vec<usize> = d.shape().iter().map(|&s| s as usize).collect();
        if dims.len() < 2 || dims[1] != 3 {
            return Err(BrirError::new(
                self.path,
                format!("'{name}' does not have three coordinates per row"),
            ));
        }
        let rows = dims[0];
        let stride = dims[2..].iter().product::<usize>().max(1);
        let ty = self
            .ds_attr(name, "Type")
            .or_else(|| self.root_attr(&format!("{name}:Type")))
            .unwrap_or_else(|| "cartesian".into());
        let coord = Coord::of(&ty);
        let all = read_floats(self.path, &d, SliceInfo::all(d.ndim()))?;
        let mut positions = Vec::with_capacity(rows);
        for r in 0..rows {
            let base = r * 3 * stride;
            if base + 2 * stride >= all.len() {
                break;
            }
            positions.push([all[base], all[base + stride], all[base + 2 * stride]]);
        }
        Ok((coord, positions))
    }

    /// The listener's position, if the file carries one (all other
    /// positions are in the same coordinate system).
    fn listener_position(&self) -> Option<[f64; 3]> {
        self.positions("ListenerPosition")
            .ok()
            .and_then(|(_, v)| v.first().copied())
    }

    fn receiver_ears(&self, receivers: usize) -> Result<(usize, usize)> {
        if receivers < 2 {
            return Err(BrirError::new(
                self.path,
                format!("the file has {receivers} receivers; binaural needs two ears"),
            ));
        }
        match self.positions("ReceiverPosition") {
            Ok((coord, rows)) if rows.len() >= receivers => {
                // SOFA +y is the listener's left; the ears are the extremes.
                let origin = self.listener_position().unwrap_or([0.0; 3]);
                let y = |i: usize| match coord {
                    Coord::Cartesian => rows[i][1] - origin[1],
                    Coord::Spherical => {
                        let [az, el, _] = rows[i];
                        el.to_radians().cos() * az.to_radians().sin()
                    }
                };
                let (mut l, mut r) = (0, 0);
                for i in 1..receivers {
                    if y(i) > y(l) {
                        l = i;
                    }
                    if y(i) < y(r) {
                        r = i;
                    }
                }
                if y(l) <= y(r) {
                    return Err(BrirError::new(
                        self.path,
                        "the receiver positions do not place two ears left and right",
                    ));
                }
                Ok((l, r))
            }
            _ => Ok((0, 1)),
        }
    }

    /// The four IRs `[LL, LR, RL, RR]` for measurements `(m_left, m_right)`,
    /// ears `(ear_left, ear_right)` and, for a 4-D `Data.IR`, emitter
    /// `(e_left, e_right)`.
    fn irs(
        &self,
        m: (usize, usize),
        ears: (usize, usize),
        emitters: Option<(usize, usize)>,
    ) -> [Vec<f64>; 4] {
        let (el, er) = emitters.unwrap_or((0, 0));
        [
            self.read_ir(m.0, ears.0, el),
            self.read_ir(m.0, ears.1, el),
            self.read_ir(m.1, ears.0, er),
            self.read_ir(m.1, ears.1, er),
        ]
    }

    fn read_ir(&self, m: usize, ear: usize, e: usize) -> Vec<f64> {
        match self.dataset("Data.IR").map(|d| d.ndim()) {
            Ok(4) => self.read_ir_4d(m, ear, e).unwrap_or_default(),
            _ => self.read_ir_3d(m, ear).unwrap_or_default(),
        }
    }

    fn read_ir_3d(&self, m: usize, ear: usize) -> Result<Vec<f64>> {
        let d = self.dataset("Data.IR")?;
        self.read_ir_slice(
            &d,
            vec![
                SliceInfoElem::Index(m as u64),
                SliceInfoElem::Index(ear as u64),
                SliceInfoElem::Slice {
                    start: 0,
                    end: u64::MAX,
                    step: 1,
                },
            ],
        )
    }

    fn read_ir_4d(&self, m: usize, ear: usize, e: usize) -> Result<Vec<f64>> {
        let d = self.dataset("Data.IR")?;
        // MultiSpeakerBRIR's Data.IR is (M, R, E, N).
        self.read_ir_slice(
            &d,
            vec![
                SliceInfoElem::Index(m as u64),
                SliceInfoElem::Index(ear as u64),
                SliceInfoElem::Index(e as u64),
                SliceInfoElem::Slice {
                    start: 0,
                    end: u64::MAX,
                    step: 1,
                },
            ],
        )
    }

    fn read_ir_slice(
        &self,
        d: &hdf5_reader::dataset::Dataset,
        selections: Vec<SliceInfoElem>,
    ) -> Result<Vec<f64>> {
        let sel = SliceInfo { selections };
        read_floats(self.path, d, sel)
    }

    /// `Data.Delay` for `(measurement, ear, emitter)`, in seconds: the
    /// convention stores samples, a `Units` attribute may say seconds.
    fn delay_seconds(&self, m: usize, ear: usize, e: usize) -> f64 {
        let Ok(d) = self.dataset("Data.Delay") else {
            return 0.0;
        };
        let Ok(v) = read_floats(self.path, &d, SliceInfo::all(d.ndim())) else {
            return 0.0;
        };
        let shape: Vec<usize> = d.shape().iter().map(|&s| s as usize).collect();
        let val = match shape.as_slice() {
            [] => v.first().copied().unwrap_or(0.0),
            [_] => v[0],
            [mm, rr] => v[(m.min(*mm - 1)) * *rr + ear.min(*rr - 1)],
            [mm, rr, ee] => v[((m.min(*mm - 1)) * *rr + ear.min(*rr - 1)) * *ee + e.min(*ee - 1)],
            _ => 0.0,
        };
        // The convention states samples; some writers add a Units
        // attribute with seconds.
        let units = self
            .ds_attr("Data.Delay", "Units")
            .unwrap_or_else(|| "samples".into())
            .to_ascii_lowercase();
        if units.starts_with("second") {
            val
        } else {
            let rate = self.sampling_rate().unwrap_or(48_000);
            val / f64::from(rate)
        }
    }

    /// Shift each IR by its file delay, so the four keep their relative
    /// timing when the file stores the onset separately.
    fn apply_delays(
        &self,
        irs: &mut [Vec<f64>; 4],
        m: (usize, usize),
        ears: (usize, usize),
        emitters: Option<(usize, usize)>,
        rate: u32,
    ) {
        let ms = [m.0, m.0, m.1, m.1];
        let es = [ears.0, ears.1, ears.0, ears.1];
        let em = [
            emitters.map_or(0, |e| e.0),
            emitters.map_or(0, |e| e.0),
            emitters.map_or(0, |e| e.1),
            emitters.map_or(0, |e| e.1),
        ];
        for i in 0..4 {
            let seconds = self.delay_seconds(ms[i], es[i], em[i]);
            if seconds <= 0.0 || !seconds.is_finite() {
                continue;
            }
            let samples = (seconds * f64::from(rate)).round() as usize;
            if samples == 0 || samples > 1 << 20 {
                continue;
            }
            let mut shifted = vec![0.0; samples + irs[i].len()];
            shifted[samples..].copy_from_slice(&irs[i]);
            irs[i] = shifted;
        }
    }

    fn simple_free_field_hrir(&self, angles: Angles) -> Result<BinauralSet> {
        let shape = self.ir_shape()?;
        if shape.len() != 3 {
            return Err(BrirError::new(
                self.path,
                "SimpleFreeFieldHRIR expects Data.IR as (M, R, N)",
            ));
        }
        let (m, receivers, _n) = (shape[0] as usize, shape[1] as usize, shape[2]);
        let (coord, sources) = self.positions("SourcePosition")?;
        if sources.len() < m {
            return Err(BrirError::new(
                self.path,
                "SourcePosition has fewer rows than Data.IR's measurements",
            ));
        }
        let (left, right) = self.pick_pair(&sources[..m], coord, angles)?;
        let ears = self.receiver_ears(receivers)?;
        let mut irs = self.irs((left.index, right.index), ears, None);
        let rate = self.sampling_rate()?;
        if irs.iter().any(Vec::is_empty) {
            return Err(BrirError::new(
                self.path,
                "the selected HRIRs are empty; check the file's Data.IR",
            ));
        }
        self.apply_delays(&mut irs, (left.index, right.index), ears, None, rate);
        Ok(BinauralSet {
            irs,
            sample_rate: rate,
            left: left.position(angles.azimuth_deg, angles.elevation_deg),
            right: right.position(-angles.azimuth_deg, angles.elevation_deg),
            source: "SOFA SimpleFreeFieldHRIR".into(),
            note: None,
        })
    }

    fn single_room_srir(&self, angles: Angles) -> Result<BinauralSet> {
        let shape = self.ir_shape()?;
        if shape.len() != 3 {
            return Err(BrirError::new(
                self.path,
                "SingleRoomSRIR expects Data.IR as (M, R, N)",
            ));
        }
        let (m, receivers, _n) = (shape[0] as usize, shape[1] as usize, shape[2]);
        // Two ears, two receivers: with more the two ears would be a guess
        // (a microphone array, say), and the responses are not an HRTF pair.
        if receivers != 2 {
            return Err(BrirError::new(
                self.path,
                format!(
                    "the file has {receivers} receivers; SingleRoomSRIR is accepted with \
                     exactly 2 (one per ear). Convert it or use a SimpleFreeFieldHRIR file"
                ),
            ));
        }
        let (coord, sources) = self.positions("SourcePosition")?;
        if sources.len() < m {
            return Err(BrirError::new(
                self.path,
                "SourcePosition has fewer rows than Data.IR's measurements",
            ));
        }
        let (left, right) = self.pick_pair(&sources[..m], coord, angles)?;
        let ears = self.receiver_ears(receivers)?;
        let mut irs = self.irs((left.index, right.index), ears, None);
        let rate = self.sampling_rate()?;
        if irs.iter().any(Vec::is_empty) {
            return Err(BrirError::new(
                self.path,
                "the selected responses are empty; check the file's Data.IR",
            ));
        }
        self.apply_delays(&mut irs, (left.index, right.index), ears, None, rate);
        Ok(BinauralSet {
            irs,
            sample_rate: rate,
            left: left.position(angles.azimuth_deg, angles.elevation_deg),
            right: right.position(-angles.azimuth_deg, angles.elevation_deg),
            source: "SOFA SingleRoomSRIR".into(),
            // Two receivers: the ears are the file's own two.
            note: None,
        })
    }

    fn multi_speaker_brir(&self, angles: Angles) -> Result<BinauralSet> {
        let shape = self.ir_shape()?;
        if shape.len() != 4 {
            return Err(BrirError::new(
                self.path,
                "MultiSpeakerBRIR expects Data.IR as (M, R, E, N)",
            ));
        }
        // MultiSpeakerBRIR's Data.IR is (M, R, E, N).
        let (m, receivers, emitters, _n) = (
            shape[0] as usize,
            shape[1] as usize,
            shape[2] as usize,
            shape[3],
        );
        if emitters < 2 {
            return Err(BrirError::new(
                self.path,
                format!(
                    "the file has {emitters} emitter(s); a stereo pair needs two. Use a \
                     MultiSpeakerBRIR set with both loudspeakers in one file"
                ),
            ));
        }
        let (coord, positions) = self.positions("EmitterPosition")?;
        let (left, right) =
            self.pick_pair(&positions[..emitters.min(positions.len())], coord, angles)?;
        let ears = self.receiver_ears(receivers)?;
        // The listener faces front: the measurement nearest 0 degrees of
        // head orientation (or the only one).
        let (m_index, m_note) = if m > 1 {
            match self.positions("ListenerView") {
                Ok((lcoord, views)) if views.len() >= m => {
                    let target = [1.0, 0.0, 0.0];
                    let pick = nearest(&views[..m], lcoord, target);
                    let (index, distance) = (pick.index, pick.distance_deg);
                    (
                        index,
                        Some(format!(
                            "listener facing front: measurement {index} (within {distance:.1}°)"
                        )),
                    )
                }
                _ => (0, Some("measurement 0 (no ListenerView)".into())),
            }
        } else {
            (0, None)
        };
        let mut irs = self.irs((m_index, m_index), ears, Some((left.index, right.index)));
        let rate = self.sampling_rate()?;
        if irs.iter().any(Vec::is_empty) {
            return Err(BrirError::new(
                self.path,
                "the selected responses are empty; check the file's Data.IR",
            ));
        }
        self.apply_delays(
            &mut irs,
            (m_index, m_index),
            ears,
            Some((left.index, right.index)),
            rate,
        );
        Ok(BinauralSet {
            irs,
            sample_rate: rate,
            left: left.position(angles.azimuth_deg, angles.elevation_deg),
            right: right.position(-angles.azimuth_deg, angles.elevation_deg),
            source: "SOFA MultiSpeakerBRIR".into(),
            note: m_note,
        })
    }

    /// The nearest position to each requested angle. Refused when both
    /// resolve to the same measurement (the image would collapse to mono)
    /// or when either misses its angle by more than [`MAX_PICK_DEG`] (the
    /// set has nothing near the angle asked for).
    fn pick_pair(
        &self,
        positions: &[[f64; 3]],
        coord: Coord,
        angles: Angles,
    ) -> Result<(Pick, Pick)> {
        if positions.is_empty() {
            return Err(BrirError::new(self.path, "the file has no positions"));
        }
        // Positions are in the listener's coordinate system; a non-zero
        // ListenerPosition translates them (SOFA files usually keep it at
        // the origin, but a room measurement need not).
        let origin = self.listener_position().filter(|o| *o != [0.0; 3]);
        let (relative, kind): (Vec<[f64; 3]>, Coord) = match origin {
            Some(o) => (
                positions
                    .iter()
                    .map(|p| {
                        let c = to_cartesian(*p, coord);
                        [c[0] - o[0], c[1] - o[1], c[2] - o[2]]
                    })
                    .collect(),
                Coord::Cartesian,
            ),
            None => (positions.to_vec(), coord),
        };
        let left_target = direction(angles.azimuth_deg, angles.elevation_deg);
        let right_target = direction(-angles.azimuth_deg, angles.elevation_deg);
        let left = nearest(&relative, kind, left_target);
        let right = nearest(&relative, kind, right_target);
        if left.index == right.index {
            let (az, el, _) = left.position;
            return Err(BrirError::new(
                self.path,
                format!(
                    "the left and right speakers both pick the same position ({az:+.1}°, \
                     {el:+.1}°): the image would collapse to mono. Use a set measured on both \
                     sides of the head, or ask for its own angles (speaker_azimuth_deg)"
                ),
            ));
        }
        for (who, pick, asked) in [
            ("left", left, angles.azimuth_deg),
            ("right", right, -angles.azimuth_deg),
        ] {
            if !pick.distance_deg.is_finite() || pick.distance_deg > MAX_PICK_DEG {
                let (az, el, _) = pick.position;
                return Err(BrirError::new(
                    self.path,
                    format!(
                        "the nearest {who} speaker is {az:+.1}°, {el:+.1}°, {:.1}° from the \
                         {asked:+.1}° asked for (at most {MAX_PICK_DEG:.0}° is accepted): the \
                         set has no measurement near that angle, check speaker_azimuth_deg and \
                         speaker_elevation_deg",
                        pick.distance_deg
                    ),
                ));
            }
        }
        Ok((left, right))
    }
}

/// Coordinate kind of a SOFA position dataset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coord {
    Cartesian,
    Spherical,
}

impl Coord {
    fn of(text: &str) -> Self {
        if text.trim().to_ascii_lowercase().starts_with("sph") {
            Self::Spherical
        } else {
            Self::Cartesian
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Pick {
    index: usize,
    /// `(azimuth, elevation, radius)`.
    position: (f64, f64, f64),
    distance_deg: f64,
}

impl Pick {
    fn position(self, requested_az: f64, requested_el: f64) -> BinauralPosition {
        let (az, el, r) = self.position;
        BinauralPosition {
            azimuth_deg: az,
            elevation_deg: el,
            requested_azimuth_deg: requested_az,
            requested_elevation_deg: requested_el,
            distance_deg: self.distance_deg,
            distance_m: r,
        }
    }
}

/// Unit vector of a spherical direction (degrees).
fn direction(az_deg: f64, el_deg: f64) -> [f64; 3] {
    let (az, el) = (az_deg.to_radians(), el_deg.to_radians());
    [el.cos() * az.cos(), el.cos() * az.sin(), el.sin()]
}

/// Spherical `(azimuth, elevation, radius)` of a stored position.
fn spherical(pos: [f64; 3], coord: Coord) -> (f64, f64, f64) {
    match coord {
        Coord::Spherical => {
            let az = (pos[0] + 180.0).rem_euclid(360.0) - 180.0;
            (az, pos[1], pos[2])
        }
        Coord::Cartesian => {
            let [x, y, z] = pos;
            let r = (x * x + y * y + z * z).sqrt();
            if r == 0.0 {
                (0.0, 0.0, 0.0)
            } else {
                (
                    y.atan2(x).to_degrees(),
                    (z / r).clamp(-1.0, 1.0).asin().to_degrees(),
                    r,
                )
            }
        }
    }
}

fn unit(pos: [f64; 3], coord: Coord) -> [f64; 3] {
    let (az, el, r) = spherical(pos, coord);
    if coord == Coord::Cartesian && r == 0.0 {
        return [1.0, 0.0, 0.0];
    }
    direction(az, el)
}

/// A stored position as cartesian, for translating by the listener.
fn to_cartesian(pos: [f64; 3], coord: Coord) -> [f64; 3] {
    let (az, el, r) = spherical(pos, coord);
    let u = direction(az, el);
    [r * u[0], r * u[1], r * u[2]]
}

/// The position nearest `target` (a unit vector) and the great-circle
/// distance to it, degrees.
fn nearest(positions: &[[f64; 3]], coord: Coord, target: [f64; 3]) -> Pick {
    let mut best = Pick {
        index: 0,
        position: (0.0, 0.0, 0.0),
        distance_deg: f64::INFINITY,
    };
    for (i, &pos) in positions.iter().enumerate() {
        let u = unit(pos, coord);
        let dot = (u[0] * target[0] + u[1] * target[1] + u[2] * target[2]).clamp(-1.0, 1.0);
        let distance = dot.acos().to_degrees();
        if distance < best.distance_deg {
            best = Pick {
                index: i,
                position: spherical(pos, coord),
                distance_deg: distance,
            };
        }
    }
    best
}

// ---------------------------------------------------------------- WAV

/// HeSuVi's front left speaker is in channels 0 and 1 (left and right ear).
/// The front right speaker is in channels 8 and 7 (left and right ear).
const HESUVI_14: (usize, usize, usize, usize) = (0, 1, 8, 7);
/// Impulcifer's 16-channel `hrir.wav`: FL-L, FL-R, FR-L, FR-R.
const IMPULCIFER_16: (usize, usize, usize, usize) = (0, 1, 2, 3);

fn load_wav(path: &Path, angles: Angles) -> Result<BinauralSet> {
    let mut reader = WavReader::open(path)
        .map_err(|e| BrirError::new(path, format!("could not open the WAV: {e}")))?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    let (order, source) = match channels {
        14 => (HESUVI_14, "HeSuVi 14-channel WAV".to_string()),
        16 => (IMPULCIFER_16, "Impulcifer 16-channel WAV".to_string()),
        n => {
            return Err(BrirError::new(
                path,
                format!(
                    "the WAV has {n} channels; expected 14 (HeSuVi hesuvi.wav) or 16 \
                     (Impulcifer hrir.wav)"
                ),
            ));
        }
    };
    if spec.sample_rate == 0 {
        return Err(BrirError::new(path, "the WAV has a 0 Hz sample rate"));
    }
    let mut all: Vec<Vec<f64>> = vec![Vec::new(); channels];
    match spec.sample_format {
        SampleFormat::Float => {
            for (idx, sample) in reader.samples::<f32>().enumerate() {
                let s = sample
                    .map_err(|e| BrirError::new(path, format!("could not read the WAV: {e}")))?;
                let v = f64::from(s);
                if !v.is_finite() {
                    return Err(BrirError::new(
                        path,
                        format!(
                            "the WAV has a non-finite sample (channel {}, frame {}): a NaN or an \
                             infinity in a response would poison the stage's output",
                            idx % channels,
                            idx / channels
                        ),
                    ));
                }
                all[idx % channels].push(v);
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
                let s = sample
                    .map_err(|e| BrirError::new(path, format!("could not read the WAV: {e}")))?;
                all[idx % channels].push(f64::from(s) / denom);
            }
        }
    }
    if all.iter().any(Vec::is_empty) {
        return Err(BrirError::new(path, "the WAV holds no samples"));
    }
    let irs = [
        all[order.0].clone(),
        all[order.1].clone(),
        all[order.2].clone(),
        all[order.3].clone(),
    ];
    let nominal = |az: f64| BinauralPosition {
        azimuth_deg: az,
        elevation_deg: angles.elevation_deg,
        requested_azimuth_deg: az,
        requested_elevation_deg: angles.elevation_deg,
        distance_deg: 0.0,
        distance_m: 0.0,
    };
    Ok(BinauralSet {
        irs,
        sample_rate: spec.sample_rate,
        left: nominal(angles.azimuth_deg),
        right: nominal(-angles.azimuth_deg),
        source,
        note: Some(
            "a WAV carries no positions: the front left and right pair is used at the \
             requested angles"
                .into(),
        ),
    })
}

// ---------------------------------------------------------------- reading

fn read_floats(
    path: &Path,
    d: &hdf5_reader::dataset::Dataset,
    selection: SliceInfo,
) -> Result<Vec<f64>> {
    let read = |kind: &str| {
        BrirError::new(
            path,
            format!("Data set '{}' is {kind}; expected a float array", d.name()),
        )
    };
    let out: Vec<f64> = match d.dtype() {
        Datatype::FloatingPoint { size: 8, .. } => d
            .read_slice::<f64>(&selection)
            .map_err(|e| BrirError::new(path, format!("could not read '{}': {e}", d.name())))?
            .iter()
            .copied()
            .collect(),
        Datatype::FloatingPoint { size: 4, .. } => d
            .read_slice::<f32>(&selection)
            .map_err(|e| BrirError::new(path, format!("could not read '{}': {e}", d.name())))?
            .iter()
            .map(|&x| f64::from(x))
            .collect(),
        Datatype::FixedPoint {
            size: 4,
            signed: true,
            ..
        } => d
            .read_slice::<i32>(&selection)
            .map_err(|e| BrirError::new(path, format!("could not read '{}': {e}", d.name())))?
            .iter()
            .map(|&x| f64::from(x))
            .collect(),
        Datatype::FixedPoint {
            size: 8,
            signed: true,
            ..
        } => d
            .read_slice::<i64>(&selection)
            .map_err(|e| BrirError::new(path, format!("could not read '{}': {e}", d.name())))?
            .iter()
            .map(|&x| x as f64)
            .collect(),
        other => return Err(read(&format!("{other:?}"))),
    };
    if let Some((i, bad)) = out.iter().enumerate().find(|(_, v)| !v.is_finite()) {
        return Err(BrirError::new(
            path,
            format!(
                "Data set '{}' has a non-finite value ({bad}) at index {i}: a NaN or an \
                 infinity in a response would poison the stage's output",
                d.name()
            ),
        ));
    }
    Ok(out)
}
