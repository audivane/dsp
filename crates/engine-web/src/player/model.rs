//! Queue, control protocol and position mapping for the in-page local
//! player. Pure: no wasi, threads or audio endpoint here, so the queue,
//! repeat/shuffle and seek rules run in native tests.

use audivane_web_decode::{AudioInfo, CoverArt, Format};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One track in the queue, read from the file's own tags and header.
#[derive(Clone, Debug)]
pub struct Track {
    pub path: String,
    pub file_name: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<String>,
    pub format: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub bit_depth: Option<u16>,
    pub duration: Option<f64>,
    pub frame_count: Option<u64>,
    pub cover: Option<CoverArt>,
}

impl Track {
    /// Build a queue entry from the decoder's header and tags.
    pub fn from_info(path: &str, info: AudioInfo) -> Self {
        Self::from_info_named(path, None, info)
    }

    /// Build a queue entry from the decoder's header and tags, using the
    /// picked file's display name instead of the mounted path's name.
    pub fn from_info_named(path: &str, display_name: Option<&str>, info: AudioInfo) -> Self {
        let track = info
            .tags
            .track_text
            .or_else(|| info.tags.track.map(|n| n.to_string()));
        Self {
            path: path.to_string(),
            file_name: picked_file_name(path, display_name),
            title: info.tags.title,
            artist: info.tags.artist,
            album: info.tags.album,
            track,
            format: format_name(info.format).to_string(),
            sample_rate: info.sample_rate,
            channels: info.channels,
            bit_depth: info.bits_per_sample,
            duration: info.duration_seconds,
            frame_count: info.frame_count,
            cover: info.cover_art,
        }
    }

    /// A placeholder for a file whose tags could not be read; playing it
    /// opens the file again and reports the decoder error.
    pub fn from_failed(path: &str) -> Self {
        Self::from_failed_named(path, None)
    }

    /// A failed-to-open placeholder with an optional picked display name.
    pub fn from_failed_named(path: &str, display_name: Option<&str>) -> Self {
        let file_name = picked_file_name(path, display_name);
        let format = file_name
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_uppercase())
            .filter(|ext| !ext.is_empty())
            .unwrap_or_default();
        Self {
            path: path.to_string(),
            file_name,
            title: None,
            artist: None,
            album: None,
            track: None,
            format,
            sample_rate: 0,
            channels: 0,
            bit_depth: None,
            duration: None,
            frame_count: None,
            cover: None,
        }
    }

    /// Title reported to now playing and stream facts when the file has no
    /// title tag: the picked filename's stem, else the path's stem.
    pub fn fallback_title(&self) -> String {
        file_stem_from_path(&self.file_name)
    }

    pub fn wire(&self) -> TrackWire {
        TrackWire {
            path: self.path.clone(),
            file_name: self.file_name.clone(),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            track: self.track.clone(),
            format: self.format.clone(),
            sample_rate: self.sample_rate,
            channels: self.channels,
            bit_depth: self.bit_depth,
            duration: self.duration,
            cover_url: None,
        }
    }
}

pub fn file_name_from_path(path: &str) -> String {
    path.rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
        .to_string()
}

fn picked_file_name(path: &str, display_name: Option<&str>) -> String {
    display_name
        .map(file_name_from_path)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| file_name_from_path(path))
}

/// A path's or filename's stem: its basename without the final extension.
pub fn file_stem_from_path(path: &str) -> String {
    let name = file_name_from_path(path);
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_string(),
        _ => name,
    }
}

fn format_name(format: Format) -> &'static str {
    match format {
        Format::Wav => "WAV",
        Format::Flac => "FLAC",
        Format::Aiff => "AIFF",
        Format::Alac => "ALAC",
        Format::Mp3 => "MP3",
        Format::Aac => "AAC",
        Format::Vorbis => "VORBIS",
        Format::Opus => "OPUS",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

/// One queue entry on the wire, matching `PlayerTrack` in the TS contract.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackWire {
    pub path: String,
    pub file_name: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<String>,
    pub format: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub bit_depth: Option<u16>,
    pub duration: Option<f64>,
    pub cover_url: Option<String>,
}

/// The player state event payload, matching `PlayerState` in the TS contract.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StateWire {
    pub queue: Vec<TrackWire>,
    pub index: i64,
    pub playing: bool,
    pub position: f64,
    pub buffering: bool,
    pub buffering_progress: Option<f32>,
    pub repeat: RepeatMode,
    pub shuffle: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverWire {
    pub mime_type: Option<String>,
    pub data: String,
}

/// One newline-delimited state event. `full` events may carry newly added
/// cover art bytes; position updates (`full: false`) never repeat them.
#[derive(Debug, Serialize)]
pub struct StateEvent<'a> {
    pub event: &'static str,
    pub full: bool,
    pub state: &'a StateWire,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub covers: Option<BTreeMap<String, CoverWire>>,
}

/// One path in an `add` command: a plain path string (older clients) or a
/// path with the picked file's display name.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum AddPath {
    Plain(String),
    Named {
        path: String,
        #[serde(
            default,
            alias = "fileName",
            alias = "file_name",
            alias = "displayName",
            alias = "display_name"
        )]
        name: Option<String>,
    },
}

impl AddPath {
    pub fn path(&self) -> &str {
        match self {
            Self::Plain(path) | Self::Named { path, .. } => path,
        }
    }

    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Plain(_) => None,
            Self::Named { name, .. } => name.as_deref().filter(|name| !name.is_empty()),
        }
    }
}

/// Newline JSON commands accepted from the page.
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Stems {
        mix: Option<crate::separation::Mix>,
    },
    Render {
        id: String,
        path: String,
    },
    CancelRender {
        id: String,
    },
    Add {
        paths: Vec<AddPath>,
        #[serde(
            default,
            alias = "fileNames",
            alias = "file_names",
            alias = "displayNames",
            alias = "display_names"
        )]
        names: Vec<Option<String>>,
    },
    Remove {
        index: Option<usize>,
    },
    Move {
        from: usize,
        to: usize,
    },
    PlayIndex {
        index: usize,
        position: Option<f64>,
    },
    Play,
    Pause,
    Seek {
        position: f64,
    },
    Next,
    Previous,
    Repeat {
        mode: RepeatMode,
    },
    Shuffle {
        on: bool,
    },
    State,
}

/// Map a seek position in seconds to a frame, clamped to a known length.
/// Unknown-length streams are not clamped.
pub fn seek_frame(seconds: f64, sample_rate: u32, frame_count: Option<u64>) -> u64 {
    if sample_rate == 0 || !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    let scaled = (seconds * f64::from(sample_rate)).round().max(0.0);
    let frame = if scaled >= u64::MAX as f64 {
        u64::MAX
    } else {
        scaled as u64
    };
    match frame_count {
        Some(count) => frame.min(count),
        None => frame,
    }
}

pub fn frame_seconds(frame: u64, sample_rate: u32) -> f64 {
    if sample_rate == 0 {
        0.0
    } else {
        frame as f64 / f64::from(sample_rate)
    }
}

/// Standard base64 with padding, used to carry cover art bytes in JSON.
pub fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Queue order, repeat and shuffle state.
#[derive(Clone, Debug)]
pub struct Queue {
    tracks: Vec<Track>,
    current: Option<usize>,
    repeat: RepeatMode,
    shuffle: bool,
    rng: u64,
    visited: Vec<bool>,
    history: Vec<usize>,
}

impl Default for Queue {
    fn default() -> Self {
        Self::new()
    }
}

impl Queue {
    pub fn new() -> Self {
        Self {
            tracks: Vec::new(),
            current: None,
            repeat: RepeatMode::Off,
            shuffle: false,
            rng: 0x9e37_79b9_7f4a_7c15,
            visited: Vec::new(),
            history: Vec::new(),
        }
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn current(&self) -> Option<usize> {
        self.current
    }

    pub fn current_track(&self) -> Option<&Track> {
        self.current.and_then(|index| self.tracks.get(index))
    }

    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn add(&mut self, tracks: impl IntoIterator<Item = Track>) {
        self.tracks.extend(tracks);
        self.visited.resize(self.tracks.len(), false);
    }

    pub fn clear(&mut self) {
        self.tracks.clear();
        self.current = None;
        self.visited.clear();
        self.history.clear();
    }

    pub fn set_current(&mut self, index: Option<usize>) {
        match index {
            Some(index) if index < self.tracks.len() => {
                self.current = Some(index);
                if self.shuffle {
                    self.visited.resize(self.tracks.len(), false);
                    self.visited[index] = true;
                }
            }
            None => self.current = None,
            _ => {}
        }
    }

    /// Remove one track, or clear the queue when `index` is `None`. Returns
    /// true when the current track was removed (or the queue was cleared),
    /// so the caller stops the active playback.
    pub fn remove(&mut self, index: Option<usize>) -> bool {
        let Some(index) = index else {
            let had = !self.tracks.is_empty() || self.current.is_some();
            self.clear();
            return had;
        };
        if index >= self.tracks.len() {
            return false;
        }
        let removed_current = self.current == Some(index);
        self.tracks.remove(index);
        self.visited.clear();
        self.history.clear();
        self.current = match self.current {
            Some(current) if current > index => Some(current - 1),
            Some(current) if current == index => None,
            Some(current) if current < self.tracks.len() => Some(current),
            _ => None,
        };
        if self.shuffle {
            self.visited.resize(self.tracks.len(), false);
            if let Some(current) = self.current {
                self.visited[current] = true;
            }
        }
        removed_current
    }

    /// Move a track within the queue, keeping the current track current.
    pub fn move_track(&mut self, from: usize, to: usize) -> bool {
        if from >= self.tracks.len() || to >= self.tracks.len() || from == to {
            return false;
        }
        let track = self.tracks.remove(from);
        self.tracks.insert(to, track);
        if let Some(current) = self.current {
            self.current = Some(if current == from {
                to
            } else if from < current && to >= current {
                current - 1
            } else if from > current && to <= current {
                current + 1
            } else {
                current
            });
        }
        self.visited.clear();
        self.history.clear();
        if self.shuffle {
            self.visited.resize(self.tracks.len(), false);
            if let Some(current) = self.current {
                self.visited[current] = true;
            }
        }
        true
    }

    pub fn set_repeat(&mut self, repeat: RepeatMode) {
        self.repeat = repeat;
    }

    pub fn set_shuffle(&mut self, on: bool) {
        if self.shuffle == on {
            return;
        }
        self.shuffle = on;
        self.visited = vec![false; self.tracks.len()];
        self.history.clear();
        if on && let Some(current) = self.current {
            self.visited[current] = true;
            self.history.push(current);
        }
    }

    fn next_random(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    fn pick_shuffled(&mut self, exclude: Option<usize>) -> Option<usize> {
        let len = self.tracks.len();
        if len == 0 {
            return None;
        }
        if self.visited.len() != len {
            self.visited.resize(len, false);
        }
        let mut candidates: Vec<usize> = (0..len).filter(|&i| !self.visited[i]).collect();
        if candidates.is_empty() {
            return None;
        }
        if candidates.len() > 1
            && let Some(exclude) = exclude
            && let Some(pos) = candidates.iter().position(|&i| i == exclude)
        {
            candidates.remove(pos);
        }
        let choice = (self.next_random() as usize) % candidates.len();
        let picked = candidates[choice];
        self.visited[picked] = true;
        Some(picked)
    }

    fn reset_shuffle_cycle(&mut self) {
        self.visited = vec![false; self.tracks.len()];
    }

    /// Advance when the current track reaches its end: honours repeat one
    /// (same track), repeat all (wrap / new shuffle cycle) and shuffle.
    pub fn advance_auto(&mut self) -> Option<usize> {
        let len = self.tracks.len();
        if len == 0 {
            return None;
        }
        if self.repeat == RepeatMode::One {
            let index = self.current.unwrap_or(0).min(len - 1);
            self.current = Some(index);
            return Some(index);
        }
        if self.shuffle {
            let current = self.current;
            let mut picked = self.pick_shuffled(current);
            if picked.is_none() && self.repeat == RepeatMode::All {
                self.reset_shuffle_cycle();
                if let Some(current) = current {
                    self.visited[current] = true;
                }
                picked = self.pick_shuffled(current);
            }
            let picked = picked?;
            if let Some(current) = current {
                self.history.push(current);
            }
            self.current = Some(picked);
            return Some(picked);
        }
        let next = match self.current {
            Some(current) if current + 1 < len => Some(current + 1),
            Some(_) if self.repeat == RepeatMode::All => Some(0),
            Some(_) => None,
            None => Some(0),
        };
        if let Some(next) = next {
            self.current = Some(next);
        }
        next
    }

    /// The next button: moves forward even with repeat one; wraps when
    /// repeat is all or one, stops at the end when repeat is off.
    pub fn next_manual(&mut self) -> Option<usize> {
        let len = self.tracks.len();
        if len == 0 {
            return None;
        }
        if self.shuffle {
            let current = self.current;
            let picked = self.pick_shuffled(current).or_else(|| {
                self.reset_shuffle_cycle();
                if let Some(current) = current {
                    self.visited[current] = true;
                }
                self.pick_shuffled(current)
            })?;
            if let Some(current) = current {
                self.history.push(current);
            }
            self.current = Some(picked);
            return Some(picked);
        }
        let next = match self.current {
            Some(current) if current + 1 < len => Some(current + 1),
            Some(_) if self.repeat != RepeatMode::Off => Some(0),
            Some(_) => None,
            None => Some(0),
        };
        if let Some(next) = next {
            self.current = Some(next);
        }
        next
    }

    /// The previous button: back one track (restarting the first when
    /// repeat is off); under shuffle it pops the history.
    pub fn previous_manual(&mut self) -> Option<usize> {
        let len = self.tracks.len();
        if len == 0 {
            return None;
        }
        if self.shuffle {
            while let Some(previous) = self.history.pop() {
                if previous < len && self.current != Some(previous) {
                    self.current = Some(previous);
                    return Some(previous);
                }
            }
            let current = self.current.unwrap_or(0).min(len - 1);
            self.current = Some(current);
            return Some(current);
        }
        let current = self.current.unwrap_or(0).min(len - 1);
        let previous = if current > 0 {
            current - 1
        } else if self.repeat != RepeatMode::Off {
            len - 1
        } else {
            0
        };
        self.current = Some(previous);
        Some(previous)
    }
}
