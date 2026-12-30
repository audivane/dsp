//! Where the playing Harmonics amp clips on the volume, for the volume
//! slider's marker (`VolumeStatus::amp_clip_db`). Informational: nothing
//! holds the volume there. Measuring renders a copy of the path (about a
//! second of audio, hundreds of ms), so one background thread does it, off
//! the builder, per side's Harmonics config, and remembers each result.

use audivane_dsp_core::harmonics::Harmonics;
use audivane_protocol::ipc::EngineConfig;
use audivane_protocol::{AmpProtection, HarmonicsConfig};
use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

/// Each side's clip point, dB (A, B), and the request they answer: what
/// the mirror reports.
#[derive(Debug, Default)]
pub(crate) struct ClipState {
    /// The newest request; a result for an older one is dropped.
    pub(crate) wanted: u64,
    pub(crate) clips: [Option<f64>; 2],
    /// The volume covers the learned virtual DAC headroom: every playing
    /// Harmonics side has its volume digital (before its Source point).
    /// Elsewhere the headroom is a cut at the Source that stays, so the
    /// amp clips that much higher on the volume.
    pub(crate) gives_back: bool,
}

pub(crate) type AmpClips = Arc<Mutex<ClipState>>;

type Job = (u64, u32, [Option<HarmonicsConfig>; 2]);

/// Results remembered at most (then forgotten all at once).
const KEEP: usize = 64;

/// The measuring thread's handle: [`AmpClipProber::request`] the sides'
/// configs; results land in the shared [`AmpClips`].
pub(crate) struct AmpClipProber {
    tx: Option<mpsc::Sender<Job>>,
    clips: AmpClips,
    last: (u32, [Option<HarmonicsConfig>; 2]),
}

impl AmpClipProber {
    pub(crate) fn new(clips: AmpClips) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        let shared = Arc::clone(&clips);
        let spawned = std::thread::Builder::new()
            .name("avdsp-amp-clip".into())
            .spawn(move || run(&rx, &shared));
        if let Err(e) = &spawned {
            log::warn!("amp clip marker: no measuring thread: {e}");
        }
        Self {
            tx: spawned.ok().map(|_| tx),
            clips,
            last: (0, [None, None]),
        }
    }

    /// Measure the clip of `cfg`'s playing sides (chain A, and chain B with
    /// A/B on) when they changed. Never blocks.
    pub(crate) fn request(&mut self, cfg: &EngineConfig, rate: u32) {
        // With the volume after the path the amp runs at a fixed drive: it
        // has no clip point on the volume.
        let side = |h: Option<&HarmonicsConfig>| {
            h.filter(|h| rate > 0 && cfg.dsp_enabled && h.is_active() && h.volume_inside())
                .map(|h| {
                    // The clip point on the knob does not depend on the level
                    // built at or on protection: one result for all of them.
                    let mut h = h.clone();
                    h.volume_db = None;
                    h.post_gain_db = 0.0;
                    h.amp_protection = AmpProtection::Off;
                    h
                })
        };
        let sides = [
            side(cfg.chain.harmonics.as_ref()),
            side(cfg.ab.as_ref().and_then(|ab| ab.chain_b.harmonics.as_ref())),
        ];
        let gives_back = [
            cfg.chain.harmonics.as_ref(),
            cfg.ab.as_ref().and_then(|ab| ab.chain_b.harmonics.as_ref()),
        ]
        .into_iter()
        .flatten()
        .filter(|h| cfg.dsp_enabled && h.is_active())
        .all(|h| h.volume_position.is_digital());
        self.clips
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gives_back = gives_back;
        if rate == self.last.0 && sides == self.last.1 {
            return;
        }
        self.last = (rate, sides.clone());
        // The old sides' points go at once; a result still being measured
        // for them is dropped when it lands.
        let wanted = {
            let mut state = self.clips.lock().unwrap_or_else(|e| e.into_inner());
            state.wanted += 1;
            state.clips = [None, None];
            state.wanted
        };
        if let Some(tx) = &self.tx {
            let _ = tx.send((wanted, rate, sides));
        }
    }
}

/// The marker for an amp clipping at `clip` dB on the volume with `h` dB of
/// learned virtual DAC headroom. With the volume digital (`gives_back`) the
/// volume covers the headroom while it is at least that far down, so only a
/// clip point in the top `h` dB of travel moves (by `h`); with the volume
/// after the Source point the headroom is a cut that stays, so every clip
/// point moves up by `h`. At or above `max_db`, no marker.
pub(crate) fn clip_marker(clip: f64, h: f64, gives_back: bool, max_db: f64) -> Option<f64> {
    let at = if h > 0.0 && (!gives_back || clip > -h) {
        clip + h
    } else {
        clip
    };
    (at < max_db).then_some(at)
}

/// Publish `out` for request `job`, unless a newer one came in.
fn publish(clips: &AmpClips, job: u64, out: [Option<f64>; 2]) -> bool {
    let mut state = clips.lock().unwrap_or_else(|e| e.into_inner());
    if state.wanted != job {
        return false;
    }
    state.clips = out;
    true
}

fn run(rx: &mpsc::Receiver<Job>, clips: &AmpClips) {
    let mut known: HashMap<(u32, usize, String), Option<f64>> = HashMap::new();
    while let Ok((mut job, mut rate, mut sides)) = rx.recv() {
        // Only the newest request counts.
        while let Ok(newer) = rx.try_recv() {
            (job, rate, sides) = newer;
        }
        // Until measured, a side shows no marker.
        let mut out = [None, None];
        let keys = sides.each_ref().map(|s| {
            let h = s.as_ref()?;
            let channels = h.devices.first()?.channels.count.min(2) as usize;
            Some((rate, channels, serde_json::to_string(h).ok()?))
        });
        for k in 0..2 {
            out[k] = keys[k]
                .as_ref()
                .and_then(|key| known.get(key).copied().flatten());
        }
        if !publish(clips, job, out) {
            continue;
        }
        for k in 0..2 {
            let (Some(h), Some(key)) = (&sides[k], &keys[k]) else {
                continue;
            };
            if known.contains_key(key) {
                continue;
            }
            let clip = Harmonics::try_new(h, f64::from(rate), key.1)
                .ok()
                .and_then(|stage| stage.measure_amp_clip_db());
            if known.len() >= KEEP {
                known.clear();
            }
            known.insert(key.clone(), clip);
            for (side, result) in keys.iter().zip(&mut out) {
                if side.as_ref() == Some(key) {
                    *result = clip;
                }
            }
            if !publish(clips, job, out) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::HarmonicsVolumePosition;

    #[test]
    fn the_marker_moves_by_the_headroom_where_the_volume_cannot_cover_it() {
        // Volume digital: only a clip in the top 4 dB moves.
        assert_eq!(clip_marker(-10.0, 4.0, true, 6.0), Some(-10.0));
        assert_eq!(clip_marker(-2.0, 4.0, true, 6.0), Some(2.0));
        // Volume after the Source point: every clip moves.
        assert_eq!(clip_marker(-10.0, 4.0, false, 6.0), Some(-6.0));
        assert_eq!(clip_marker(3.0, 4.0, false, 6.0), None);
        assert_eq!(clip_marker(-10.0, 0.0, false, 6.0), Some(-10.0));
    }

    #[test]
    fn the_prober_knows_where_the_volume_sits() {
        let clips = AmpClips::default();
        let mut prober = AmpClipProber {
            tx: None,
            clips: Arc::clone(&clips),
            last: (0, [None, None]),
        };
        let mut cfg = EngineConfig::default();
        let mut h = audivane_protocol::harmonics_system("set_amp")
            .unwrap()
            .to_config();
        h.enabled = true;
        for (position, gives_back) in [
            (HarmonicsVolumePosition::Digital, true),
            (HarmonicsVolumePosition::pot(), false),
            (
                HarmonicsVolumePosition::Device {
                    device: "power".into(),
                },
                false,
            ),
            (HarmonicsVolumePosition::AfterHarmonics, false),
        ] {
            h.volume_position = position.clone();
            cfg.chain.harmonics = Some(h.clone());
            prober.request(&cfg, 48_000);
            assert_eq!(clips.lock().unwrap().gives_back, gives_back, "{position:?}");
        }
    }

    #[test]
    fn rate_change_replaces_the_marker_but_compensation_keeps_it() {
        let clips = AmpClips::default();
        let (tx, rx) = mpsc::channel();
        let mut prober = AmpClipProber {
            tx: Some(tx),
            clips: Arc::clone(&clips),
            last: (0, [None, None]),
        };
        let mut cfg = EngineConfig {
            dsp_enabled: true,
            ..Default::default()
        };
        let mut h = audivane_protocol::harmonics_system("tube_pre_ss_power")
            .unwrap()
            .to_config();
        h.enabled = true;
        cfg.chain.harmonics = Some(h);
        prober.request(&cfg, 44_100);
        let (old, rate, _) = rx.try_recv().unwrap();
        assert_eq!(rate, 44_100);
        assert!(publish(&clips, old, [Some(-4.0), None]));
        cfg.chain.harmonics.as_mut().unwrap().post_gain_db = -3.0;
        prober.request(&cfg, 44_100);
        assert!(rx.try_recv().is_err());
        prober.request(&cfg, 48_000);
        assert_eq!(clips.lock().unwrap().clips, [None, None]);
        assert!(!publish(&clips, old, [Some(-4.0), None]));
        drop(prober);
        run(&rx, &clips);
        let db = clips.lock().unwrap().clips[0].unwrap();
        assert!((db - 0.015).abs() < 0.03, "stereo Class AB: {db}");
    }
}
