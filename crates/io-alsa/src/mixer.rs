//! ALSA simple mixer selection and hardware playback volume/mute control.
//!
//! Runs strictly off the real-time thread: inspects the card of the configured
//! `hw:` device, picks the preferred playback volume control with a valid dB
//! range, and applies dB volume (plus playback switch mute when available).

use crate::error::Result;
use crate::reserve::card_index_from_device;
use alsa::mixer::{Mixer, Selem, SelemChannelId, SelemId};
use audivane_protocol::ipc::{VOLUME_MAX_DB, VOLUME_MIN_DB};

/// Simple mixer element names tried in priority order before falling back to
/// a card's sole playback-volume element.
pub const PREFERRED_PLAYBACK_CONTROLS: &[&str] = &["Master", "PCM", "Headphone", "Speaker"];

/// Metadata for a simple mixer element needed to select a hardware volume control.
#[derive(Clone, Debug, PartialEq)]
pub struct MixerElementCandidate {
    pub name: String,
    pub index: u32,
    pub has_playback_volume: bool,
    pub has_playback_switch: bool,
    pub db_range: Option<(f64, f64)>,
}

impl MixerElementCandidate {
    pub fn is_eligible(&self) -> bool {
        self.has_playback_volume
            && self
                .db_range
                .is_some_and(|(min, max)| min.is_finite() && max.is_finite() && min < max)
    }
}

/// Result of attempting to apply playback volume/mute to a card's ALSA mixer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MixerApplyOutcome {
    /// True when an ALSA playback volume element in dB was found and set.
    pub hardware_volume: bool,
    /// True when the chosen element also has a playback switch and it was set.
    pub hardware_mute: bool,
    /// Effective volume in dB (clamped/quantized to hardware range if hardware).
    pub volume_db: f64,
    pub min_db: f64,
    pub max_db: f64,
}

impl MixerApplyOutcome {
    pub fn digital(volume_db: f64) -> Self {
        Self {
            hardware_volume: false,
            hardware_mute: false,
            volume_db,
            min_db: VOLUME_MIN_DB,
            max_db: VOLUME_MAX_DB,
        }
    }
}

/// Pure mixer-element selection on a slice of candidates:
/// 1. Try `Master`, `PCM`, `Headphone`, `Speaker` in order (lowest mixer index first).
/// 2. Otherwise, if there is exactly one element with playback volume in dB, use it.
/// 3. Otherwise, return `None` (caller falls back to digital volume).
pub fn select_playback_element(candidates: &[MixerElementCandidate]) -> Option<usize> {
    for &preferred in PREFERRED_PLAYBACK_CONTROLS {
        if let Some((idx, _)) = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| c.is_eligible() && c.name == preferred)
            .min_by_key(|(_, c)| c.index)
        {
            return Some(idx);
        }
    }

    let mut eligible = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.is_eligible());
    let (only_idx, _) = eligible.next()?;
    if eligible.next().is_some() {
        return None;
    }
    Some(only_idx)
}

fn inspect_selem(selem: &Selem<'_>) -> Option<(SelemId, MixerElementCandidate)> {
    let id = selem.get_id();
    let name = id.get_name().ok()?.to_string();
    let index = id.get_index();
    let has_playback_volume = selem.has_playback_volume();
    let has_playback_switch = selem.has_playback_switch();

    let db_range = if has_playback_volume {
        let (_, max_mb) = selem.get_playback_db_range();
        let (vmin, vmax) = selem.get_playback_volume_range();
        // The floor is the quietest audible step: a mute step at the bottom
        // (a TLV with the mute flag) is not part of the range, so levels below
        // the lowest real step go to digital attenuation, never to silence.
        let lowest = audible_vmin(vmin, vmax, |raw| {
            selem.ask_playback_vol_db(raw).ok().map(|m| m.0)
        });
        match lowest.and_then(|v| selem.ask_playback_vol_db(v).ok()) {
            Some(min_mb) if min_mb.0 < max_mb.0 => {
                Some(((min_mb.0 as f64) / 100.0, (max_mb.0 as f64) / 100.0))
            }
            _ => None,
        }
    } else {
        None
    };

    Some((
        id,
        MixerElementCandidate {
            name,
            index,
            has_playback_volume,
            has_playback_switch,
            db_range,
        },
    ))
}

fn first_playback_channel(selem: &Selem<'_>) -> SelemChannelId {
    for ch in SelemChannelId::all() {
        if selem.has_playback_channel(*ch) {
            return *ch;
        }
    }
    SelemChannelId::FrontLeft
}

/// Run `read` on the volume element [`apply_playback_volume`] uses on the
/// card of `device`; `Ok(None)` when no element qualifies.
fn with_playback_element<T>(
    device: &str,
    read: impl FnOnce(&Selem<'_>, &MixerElementCandidate) -> Result<Option<T>>,
) -> Result<Option<T>> {
    with_playback_element_at(card_index_from_device(device)?, &|| true, read)
}

fn check_mixer_identity(allowed: &impl Fn() -> bool) -> Result<()> {
    if allowed() {
        Ok(())
    } else {
        Err(crate::AlsaError::MixerIdentityChanged)
    }
}

fn with_playback_element_at<T>(
    card: u32,
    allowed: &impl Fn() -> bool,
    read: impl FnOnce(&Selem<'_>, &MixerElementCandidate) -> Result<Option<T>>,
) -> Result<Option<T>> {
    check_mixer_identity(allowed)?;
    let mixer = Mixer::new(&format!("hw:{card}"), false)?;
    check_mixer_identity(allowed)?;
    let mut ids = Vec::new();
    let mut candidates = Vec::new();
    for elem in mixer.iter() {
        let Some(selem) = Selem::new(elem) else {
            continue;
        };
        if let Some((id, cand)) = inspect_selem(&selem) {
            ids.push(id);
            candidates.push(cand);
        }
    }
    let Some(chosen) = select_playback_element(&candidates) else {
        return Ok(None);
    };
    let Some(selem) = mixer.find_selem(&ids[chosen]) else {
        return Ok(None);
    };
    check_mixer_identity(allowed)?;
    read(&selem, &candidates[chosen])
}

/// The playback switch of the volume element [`apply_playback_volume`]
/// uses on the card of `device`: `Some(true)` on, `Some(false)` muted,
/// `None` when that element has no switch (or no element qualifies).
///
/// Must NEVER be called on the real-time audio thread.
pub fn playback_switch(device: &str) -> Result<Option<bool>> {
    with_playback_element(device, |selem, cand| {
        if !cand.has_playback_switch {
            return Ok(None);
        }
        let ch = first_playback_channel(selem);
        Ok(Some(selem.get_playback_switch(ch)? != 0))
    })
}

/// The level, dB, of the volume element [`apply_playback_volume`] uses on
/// the card of `device`: its quietest playback channel (an unlinked
/// control can hold its channels apart), clamped to its range, or `None`
/// when no element qualifies. A caller that only lowers the card writes
/// nothing when this is at or below its target: its write sets every
/// channel and would raise that one.
///
/// Must NEVER be called on the real-time audio thread.
pub fn playback_level(device: &str) -> Result<Option<f64>> {
    Ok(playback_volume(device)?.map(|v| v.level_db))
}

/// The volume element [`apply_playback_volume`] uses: its name, its
/// audible range and its level ([`playback_level`]), dB.
#[derive(Clone, Debug, PartialEq)]
pub struct PlaybackVolume {
    pub control: String,
    pub level_db: f64,
    pub min_db: f64,
    pub max_db: f64,
}

/// The volume element [`apply_playback_volume`] uses on the card of
/// `device`, read in one go, or `None` when no element qualifies.
///
/// Must NEVER be called on the real-time audio thread.
pub fn playback_volume(device: &str) -> Result<Option<PlaybackVolume>> {
    playback_volume_at(card_index_from_device(device)?, || true)
}

/// Read the volume of a resolved card, rechecking its identity on the
/// opened mixer before reading.
pub fn playback_volume_at(card: u32, allowed: impl Fn() -> bool) -> Result<Option<PlaybackVolume>> {
    with_playback_element_at(card, &allowed, |selem, cand| {
        let Some(range) = cand.db_range else {
            return Ok(None);
        };
        Ok(quietest_playback_mb(selem)?.map(|mb| PlaybackVolume {
            control: cand.name.clone(),
            level_db: (mb as f64 / 100.0).clamp(range.0, range.1),
            min_db: range.0,
            max_db: range.1,
        }))
    })
}

fn quietest_playback_mb(selem: &Selem<'_>) -> Result<Option<i64>> {
    let mut quietest = None;
    for ch in SelemChannelId::all() {
        if selem.has_playback_channel(*ch) {
            let mb = selem.get_playback_vol_db(*ch)?.0;
            quietest = Some(quietest.map_or(mb, |prev: i64| prev.min(mb)));
        }
    }
    Ok(quietest)
}

/// One playback channel of the volume element [`apply_playback_volume`]
/// uses: its level (clamped to the control's range) and its switch (`None`:
/// the element has none).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaybackChannel {
    pub level_db: f64,
    pub switch_on: Option<bool>,
}

/// Every playback channel of the volume element [`apply_playback_volume`]
/// uses on the card of `device` (an unlinked control can hold them apart),
/// or `None` when no element qualifies.
///
/// Must NEVER be called on the real-time audio thread.
pub fn playback_channels(device: &str) -> Result<Option<Vec<PlaybackChannel>>> {
    with_playback_element(device, |selem, cand| {
        let Some((min_db, max_db)) = cand.db_range else {
            return Ok(None);
        };
        let mut channels = Vec::new();
        for ch in SelemChannelId::all() {
            if selem.has_playback_channel(*ch) {
                let level_db =
                    (selem.get_playback_vol_db(*ch)?.0 as f64 / 100.0).clamp(min_db, max_db);
                let switch_on = if cand.has_playback_switch {
                    Some(selem.get_playback_switch(*ch)? != 0)
                } else {
                    None
                };
                channels.push(PlaybackChannel {
                    level_db,
                    switch_on,
                });
            }
        }
        Ok(Some(channels))
    })
}

/// The loudest step in `vmin..=vmax` whose level (`db_of`, millibels,
/// non-decreasing in the step) is at or below `target_mb`, or `vmin` when
/// none is. ALSA's own dB write cannot be asked for this: the alsa crate's
/// `Round::Floor` is 0, which alsa-lib takes as "nearest", so a write would
/// land up to half a step above the target. A step whose level cannot be
/// read counts as above it.
/// ALSA's level for a mute step (`SND_CTL_TLV_DB_GAIN_MUTE`, millibels).
const MUTE_MB: i64 = -9_999_999;

/// The lowest step of `vmin..vmax` that is audible: `vmin`, or `vmin + 1`
/// when `vmin` is a mute step. `None` when the levels can't be read or no
/// audible step is below `vmax`.
fn audible_vmin(vmin: i64, vmax: i64, db_of: impl Fn(i64) -> Option<i64>) -> Option<i64> {
    let lowest = if db_of(vmin)? <= MUTE_MB {
        vmin + 1
    } else {
        vmin
    };
    (lowest < vmax && db_of(lowest).is_some()).then_some(lowest)
}

fn floor_step(target_mb: i64, vmin: i64, vmax: i64, db_of: impl Fn(i64) -> Option<i64>) -> i64 {
    let at_or_below = |raw| db_of(raw).is_some_and(|mb| mb <= target_mb);
    if !at_or_below(vmin) {
        return vmin;
    }
    // Invariant: `lo` is at or below the target; everything above `hi` is not.
    let (mut lo, mut hi) = (vmin, vmax);
    while lo < hi {
        let mid = lo + (hi - lo + 1) / 2;
        if at_or_below(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// The next distinct audible dB level in the requested direction.
fn adjacent_step(
    current_mb: i64,
    up: bool,
    vmin: i64,
    vmax: i64,
    db_of: impl Fn(i64) -> Option<i64>,
) -> Option<i64> {
    if up {
        let ceiling = floor_step(current_mb, vmin, vmax, &db_of);
        if db_of(ceiling)? > current_mb {
            return Some(ceiling);
        }
        (ceiling < vmax).then_some(ceiling + 1)
    } else if db_of(vmin)? < current_mb {
        Some(floor_step(current_mb.saturating_sub(1), vmin, vmax, db_of))
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PlaybackVolumeChange {
    Level(f64),
    Step { up: bool },
}

/// Inspect the ALSA mixer on the card of `device` and, if a suitable playback
/// volume control exists, apply `volume_db` (clamped to the control's range,
/// so `f64::INFINITY` means "its maximum") and, when `muted` is `Some`, set
/// its playback switch if it has one. `None` leaves the switch alone
/// (`hardware_mute` is then false: the caller mutes digitally).
///
/// Must NEVER be called on the real-time audio thread.
pub fn apply_playback_volume(
    device: &str,
    volume_db: f64,
    muted: Option<bool>,
) -> Result<MixerApplyOutcome> {
    Ok(change_playback_volume_at(
        card_index_from_device(device)?,
        PlaybackVolumeChange::Level(volume_db),
        muted,
        || true,
    )?
    .unwrap_or_else(|| MixerApplyOutcome::digital(volume_db)))
}

/// Change the level on a resolved card, rechecking its identity on the
/// opened mixer before touching the mixer controls.
pub fn change_playback_volume_at(
    card: u32,
    change: PlaybackVolumeChange,
    muted: Option<bool>,
    allowed: impl Fn() -> bool,
) -> Result<Option<MixerApplyOutcome>> {
    with_playback_element_at(card, &allowed, |selem, cand| {
        let (min_db, max_db) = cand.db_range.expect("eligible candidate has db_range");
        let (vmin, vmax) = selem.get_playback_volume_range();
        let db_of = |raw| selem.ask_playback_vol_db(raw).ok().map(|mb| mb.0);
        // Never write a mute step: the range's floor is the lowest audible one.
        let Some(vmin) = audible_vmin(vmin, vmax, db_of) else {
            return Ok(None);
        };
        let (raw, target_db) = match change {
            PlaybackVolumeChange::Level(db) => {
                let target = db.clamp(min_db, max_db);
                let target_mb = (target * 100.0).round() as i64;
                (Some(floor_step(target_mb, vmin, vmax, db_of)), target)
            }
            PlaybackVolumeChange::Step { up } => {
                let Some(current) = quietest_playback_mb(selem)? else {
                    return Ok(None);
                };
                (
                    adjacent_step(current, up, vmin, vmax, db_of),
                    current as f64 / 100.0,
                )
            }
        };
        if let Some(raw) = raw {
            check_mixer_identity(&allowed)?;
            selem.set_playback_volume_all(raw)?;
        }

        let ch = first_playback_channel(selem);
        let applied_db = selem
            .get_playback_vol_db(ch)
            .map(|mb| ((mb.0 as f64) / 100.0).clamp(min_db, max_db))
            .unwrap_or(target_db);

        let hardware_mute = match muted {
            Some(muted) if cand.has_playback_switch => {
                check_mixer_identity(&allowed)?;
                selem.set_playback_switch_all(if muted { 0 } else { 1 })?;
                true
            }
            _ => false,
        };

        Ok(Some(MixerApplyOutcome {
            hardware_volume: true,
            hardware_mute,
            volume_db: applied_db,
            min_db,
            max_db,
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_select_distinct_audible_steps_on_a_coarse_mixer() {
        let steps = [MUTE_MB, -6000, -3000, -3000, -1200, -700, 0];
        let db_of = |raw| steps.get(raw as usize).copied();
        let vmin = audible_vmin(0, 6, db_of).unwrap();
        assert_eq!(adjacent_step(-3000, true, vmin, 6, db_of), Some(4));
        assert_eq!(adjacent_step(-3000, false, vmin, 6, db_of), Some(1));
        assert_eq!(adjacent_step(-6000, false, vmin, 6, db_of), None);
        assert_eq!(adjacent_step(0, true, vmin, 6, db_of), None);
        assert_eq!(adjacent_step(MUTE_MB, true, vmin, 6, db_of), Some(1));
        assert_eq!(adjacent_step(MUTE_MB, false, vmin, 6, db_of), None);
    }

    #[test]
    fn a_write_rounds_down_to_a_card_step() {
        let db_of = |raw: i64| Some(raw * 50 - 6000);
        for (target_mb, raw) in [
            (0, 120),
            (-20, 119),
            (-30, 119),
            (-50, 119),
            (-74, 118),
            (-2010, 79),
            (-5960, 0),
            (-6000, 0),
            (-9000, 0),
        ] {
            assert_eq!(floor_step(target_mb, 0, 120, db_of), raw, "{target_mb}");
        }
        // A mute step at the bottom is left out of the range: the floor is
        // the lowest audible step, and a target under it stays there (the
        // rest goes digital), never on the mute step.
        let muting = |raw: i64| Some(if raw == 0 { MUTE_MB } else { raw * 100 - 5100 });
        assert_eq!(audible_vmin(0, 51, muting), Some(1));
        assert_eq!(floor_step(-5050, 1, 51, muting), 1);
        assert_eq!(floor_step(-5000, 1, 51, muting), 1);
        assert_eq!(floor_step(-4900, 1, 51, muting), 2);
        assert_eq!(audible_vmin(0, 120, db_of), Some(0));
        // Unreadable steps count as above the target.
        assert_eq!(
            floor_step(-100, 0, 10, |raw| (raw < 5).then_some(raw * 100 - 1000)),
            4
        );
        assert_eq!(floor_step(-100, 0, 10, |_| None), 0);
    }
}
