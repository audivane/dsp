//! Browser player decoder.
//!
//! Opens any seekable source, reports format and metadata, and streams decoded
//! audio as interleaved `f32` blocks at the file's native sample rate (no
//! resampling). Lossless formats decode bit-exactly. Gapless trimming (encoder
//! delay and padding) is applied for MP3, AAC, Vorbis and Opus. Seeking is
//! sample-accurate: the seek itself positions the container, and decoding drops
//! preroll frames until the requested frame.
//!
//! Symphonia 0.6.1 is pinned with only the codecs and formats needed here. Opus
//! uses the pure Rust symphonia-opus decoder.

mod mkv;
mod mp4;

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};

use std::sync::LazyLock;
use symphonia::core::codecs::audio::{
    AudioCodecId, AudioDecoder as SymphoniaDecoder, AudioDecoderOptions, well_known as codec_ids,
};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::errors::{Error as SymphoniaError, SeekErrorKind};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{
    FormatId, FormatOptions, FormatReader, SeekMode, SeekTo, TrackType, well_known as format_ids,
};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{
    MetadataOptions, RawValue, StandardTag, StandardVisualKey, Tag, Visual,
};
use symphonia::core::packet::Packet;
use symphonia::core::units::{TimeBase, Timestamp};
use symphonia::default::{get_probe, register_enabled_codecs};

static CODECS: LazyLock<CodecRegistry> = LazyLock::new(|| {
    let mut registry = CodecRegistry::new();
    register_enabled_codecs(&mut registry);
    registry.register_audio_decoder::<symphonia_opus::OpusDecoder>();
    registry
});

/// Container and codec family of the opened file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Wav,
    Flac,
    Aiff,
    Alac,
    Mp3,
    Aac,
    Vorbis,
    Opus,
}

impl Format {
    /// Short lowercase name, useful for logs and UI.
    pub const fn name(self) -> &'static str {
        match self {
            Format::Wav => "wav",
            Format::Flac => "flac",
            Format::Aiff => "aiff",
            Format::Alac => "alac",
            Format::Mp3 => "mp3",
            Format::Aac => "aac",
            Format::Vorbis => "vorbis",
            Format::Opus => "opus",
        }
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Text tags the player surfaces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<u32>,
    /// Track number as written in the file (for example "7/12").
    pub track_text: Option<String>,
}

/// Embedded cover art bytes and its declared MIME type, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverArt {
    pub data: Vec<u8>,
    pub mime_type: Option<String>,
}

/// Everything known about the file before decoding starts.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioInfo {
    pub format: Format,
    /// Native sample rate of the file in Hz.
    pub sample_rate: u32,
    /// Channel count. Mono is 1. More than 2 channels are reported as-is.
    pub channels: u16,
    /// Bits per sample for lossless formats, `None` where not meaningful.
    pub bits_per_sample: Option<u16>,
    /// Exact number of playable frames, with gapless delay and padding removed,
    /// or `None` when the container does not declare a length.
    pub frame_count: Option<u64>,
    /// Playable duration in seconds (`frame_count / sample_rate`), or `None`
    /// when the frame count is unknown.
    pub duration_seconds: Option<f64>,
    pub tags: Tags,
    pub cover_art: Option<CoverArt>,
}

#[derive(Debug)]
pub enum DecodeError {
    Io(io::Error),
    Unsupported(&'static str),
    Malformed(&'static str),
    Limit(&'static str),
    Decoder(&'static str),
    Seek(&'static str),
    NoAudioTrack,
    UnsupportedFormat,
    InvalidInput(&'static str),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Io(err) => write!(f, "i/o error: {err}"),
            DecodeError::Unsupported(feature) => write!(f, "unsupported: {feature}"),
            DecodeError::Malformed(what) => write!(f, "malformed input: {what}"),
            DecodeError::Limit(what) => write!(f, "limit reached: {what}"),
            DecodeError::Decoder(what) => write!(f, "decoder error: {what}"),
            DecodeError::Seek(what) => write!(f, "seek error: {what}"),
            DecodeError::NoAudioTrack => f.write_str("no audio track in file"),
            DecodeError::UnsupportedFormat => f.write_str("unsupported audio format"),
            DecodeError::InvalidInput(what) => write!(f, "invalid input: {what}"),
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DecodeError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for DecodeError {
    fn from(err: io::Error) -> Self {
        DecodeError::Io(err)
    }
}

impl From<SymphoniaError> for DecodeError {
    fn from(err: SymphoniaError) -> Self {
        match err {
            SymphoniaError::IoError(err) => DecodeError::Io(err),
            SymphoniaError::DecodeError(what) => DecodeError::Malformed(what),
            SymphoniaError::SeekError(kind) => DecodeError::Seek(seek_kind_text(&kind)),
            SymphoniaError::Unsupported(what) => DecodeError::Unsupported(what),
            SymphoniaError::LimitError(what) => DecodeError::Limit(what),
            SymphoniaError::ResetRequired => DecodeError::Decoder("decoder reset required"),
            _ => DecodeError::Malformed("unknown media error"),
        }
    }
}

fn seek_kind_text(kind: &SeekErrorKind) -> &'static str {
    match kind {
        SeekErrorKind::Unseekable => "source is not seekable",
        SeekErrorKind::ForwardOnly => "source is forward-only",
        SeekErrorKind::OutOfRange => "seek position is out of range",
        SeekErrorKind::InvalidTrack => "invalid track",
        _ => "seek failed",
    }
}

/// Adapts any seekable source to symphonia's `MediaSource`.
///
/// Streaming WAV files declare `u32::MAX` chunk lengths. Symphonia then
/// packets the data as if it reached `u64::MAX` and fails with an unexpected
/// EOF on the last partial packet. The source patches those two length words
/// to the file's real byte length for the demuxer, while `info.frame_count`
/// stays `None` so the player still reports an unknown length.
struct Source<S> {
    inner: S,
    len: Option<u64>,
    pos: u64,
    patches: Vec<(u64, [u8; 4])>,
}

impl<S: Read> Read for Source<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if !self.patches.is_empty() && n > 0 {
            let start = self.pos;
            let end = start + n as u64;
            for &(offset, bytes) in &self.patches {
                if offset >= start && offset < end {
                    let from = (offset - start) as usize;
                    let count = (n - from).min(4);
                    buf[from..from + count].copy_from_slice(&bytes[..count]);
                }
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl<S: Seek> Seek for Source<S> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let at = self.inner.seek(pos)?;
        self.pos = at;
        Ok(at)
    }
}

/// Patch a WAV streaming header (RIFF and data chunk length `u32::MAX`) to
/// the actual byte length. Returns `None` when the header is not a streaming
/// WAV (or its data chunk is not in the read prefix/length does not fit).
fn streaming_wav_patches(prefix: &[u8], len: u64) -> Option<Vec<(u64, [u8; 4])>> {
    if prefix.len() < 12 || &prefix[0..4] != b"RIFF" || &prefix[8..12] != b"WAVE" {
        return None;
    }
    let word = |offset: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            prefix.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let mut patches = Vec::new();
    if word(4)? == u32::MAX {
        let riff = u32::try_from(len.saturating_sub(8)).ok()?;
        patches.push((4u64, riff.to_le_bytes()));
    }
    let mut offset = 12usize;
    while offset.checked_add(8)? <= prefix.len() {
        let id = &prefix[offset..offset + 4];
        let size = word(offset + 4)?;
        if size == u32::MAX {
            if id != b"data" {
                return None;
            }
            let data_start = offset as u64 + 8;
            let bytes = u32::try_from(len.saturating_sub(data_start)).ok()?;
            patches.push((offset as u64 + 4, bytes.to_le_bytes()));
            return Some(patches);
        }
        let advance = 8u64 + u64::from(size) + u64::from(size & 1);
        offset = usize::try_from(offset as u64 + advance).ok()?;
    }
    None
}

impl<S: Read + Seek + Send + Sync> MediaSource for Source<S> {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

enum Reader {
    Container(Box<dyn FormatReader>),
    MatroskaOpus(mkv::OpusIndex),
}

/// Exact sample-position tracking for non-Opus Matroska streams whose container
/// timestamps are commonly rounded to milliseconds.
struct MkvTimeline {
    next_frame: i128,
    /// Unique strictly-increasing `(pts, exact_frame)` pairs recorded while
    /// decoding sequentially, used to jump straight to exact positions on seek.
    checkpoints: Vec<(i64, i128)>,
    last_pts: Option<i64>,
}

const MAX_MKV_CHECKPOINTS: usize = 8192;

impl MkvTimeline {
    fn new() -> Self {
        Self {
            next_frame: 0,
            checkpoints: Vec::new(),
            last_pts: None,
        }
    }

    fn advance(&mut self, pts: i64, decoded_frames: usize) -> i128 {
        let start = self.next_frame;
        if self.last_pts.is_none_or(|prev| pts > prev) {
            self.last_pts = Some(pts);
            if self.checkpoints.len() < MAX_MKV_CHECKPOINTS
                && self
                    .checkpoints
                    .last()
                    .is_none_or(|&(last_p, _)| pts > last_p)
            {
                self.checkpoints.push((pts, start));
            }
        }
        self.next_frame += decoded_frames as i128;
        start
    }

    /// Best known `(pts, exact_frame)` at or before `target_frame`, or `(0, 0)`.
    fn best_before(&self, target_frame: i128) -> (i64, i128) {
        let idx = self
            .checkpoints
            .partition_point(|&(_, frame)| frame <= target_frame);
        if idx == 0 {
            (0, 0)
        } else {
            self.checkpoints[idx - 1]
        }
    }

    fn exact_frame_for_pts(&self, pts: i64) -> Option<i128> {
        if pts == 0 {
            return Some(0);
        }
        self.checkpoints
            .binary_search_by_key(&pts, |&(p, _)| p)
            .ok()
            .map(|i| self.checkpoints[i].1)
    }

    fn reset_to(&mut self, exact_frame: i128) {
        self.next_frame = exact_frame;
        self.last_pts = None;
    }
}

/// Opened audio file with a streaming decoder.
pub struct Decoder {
    reader: Reader,
    decoder: Box<dyn SymphoniaDecoder>,
    pending: Vec<f32>,
    pending_offset: usize,
    channels: u16,
    sample_rate: u32,
    time_base: TimeBase,
    mkv_timeline: Option<MkvTimeline>,
    track_id: u32,
    /// Raw packet-timeline frame at which playable frame 0 starts (encoder delay).
    timeline_start_frames: u64,
    frame_count: Option<u64>,
    position: u64,
    info: AudioInfo,
}

/// Open any seekable source. The extension hint is optional and only helps the
/// prober; format detection still inspects the bytes.
pub fn open<S>(source: S, extension_hint: Option<&str>) -> Result<Decoder, DecodeError>
where
    S: Read + Seek + Send + Sync + 'static,
{
    Decoder::open(source, extension_hint)
}

impl Decoder {
    /// Open any seekable source. The extension hint is optional and only helps
    /// the prober; format detection still inspects the bytes.
    pub fn open<S>(mut source: S, extension_hint: Option<&str>) -> Result<Decoder, DecodeError>
    where
        S: Read + Seek + Send + Sync + 'static,
    {
        let len = source.seek(SeekFrom::End(0)).ok();
        source.seek(SeekFrom::Start(0))?;

        let patches = len
            .map(|len| {
                let mut prefix = vec![0u8; len.min(65536) as usize];
                let mut got = 0usize;
                while got < prefix.len() {
                    match source.read(&mut prefix[got..]) {
                        Ok(0) => break,
                        Ok(n) => got += n,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                prefix.truncate(got);
                streaming_wav_patches(&prefix, len).unwrap_or_default()
            })
            .unwrap_or_default();
        let unknown_wav_length = !patches.is_empty();
        source.seek(SeekFrom::Start(0))?;

        let mp4_info = len.and_then(|len| {
            let scanned = mp4::scan(&mut source, len);
            let _ = source.seek(SeekFrom::Start(0));
            scanned
        });
        source.seek(SeekFrom::Start(0))?;

        let mut hint = Hint::new();
        if let Some(ext) = extension_hint {
            let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if !ext.is_empty() {
                hint.with_extension(&ext);
            }
        }

        let mss = MediaSourceStream::new(
            Box::new(Source {
                inner: source,
                len,
                pos: 0,
                patches,
            }),
            MediaSourceStreamOptions::default(),
        );
        let mut reader: Box<dyn FormatReader> = get_probe().probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )?;

        let container = reader.format_info().format;
        let Some(track) = reader.default_track(TrackType::Audio).cloned() else {
            return Err(DecodeError::NoAudioTrack);
        };
        let Some(mut codec_params) = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .cloned()
        else {
            return Err(DecodeError::NoAudioTrack);
        };

        let format = detect_format(container, codec_params.codec)?;
        if format == Format::Opus {
            codec_params.sample_rate = Some(48000);
            // Symphonia prepends OpusHead to dOps but leaves its fields big endian.
            if container == format_ids::FORMAT_ID_ISOMP4
                && let Some(head) = codec_params.extra_data.as_deref_mut()
                && head.len() >= 19
            {
                head[10..12].reverse();
                head[12..16].reverse();
                head[16..18].reverse();
            }
        }
        let sample_rate = codec_params
            .sample_rate
            .filter(|&rate| rate > 0)
            .ok_or(DecodeError::Unsupported("sample rate is missing"))?;
        let channels_usize = codec_params
            .channels
            .as_ref()
            .map(|channels| channels.count())
            .ok_or(DecodeError::Unsupported("channel layout is missing"))?;
        let channels = u16::try_from(channels_usize)
            .ok()
            .filter(|&channels| channels > 0)
            .ok_or(DecodeError::Unsupported("channel count is not supported"))?;

        let mut time_base = track
            .time_base
            .or_else(|| TimeBase::try_from_recip(sample_rate))
            .ok_or(DecodeError::Unsupported("media timebase is missing"))?;

        let mut timeline_start_frames = 0u64;
        let mut frame_count = if unknown_wav_length {
            None
        } else {
            track.num_frames
        };
        if !unknown_wav_length
            && matches!(format, Format::Aac | Format::Alac)
            && let Some(mp4) = &mp4_info
            && let Some(g) = mp4::gapless_for_track(mp4, track.id, sample_rate)
        {
            timeline_start_frames = g.delay_frames;
            frame_count = Some(g.frame_count);
        }

        let mut bits_per_sample = codec_params
            .bits_per_sample
            .and_then(|bits| u16::try_from(bits).ok());
        if format == Format::Alac && bits_per_sample.is_none() {
            bits_per_sample = alac_bit_depth(codec_params.extra_data.as_deref());
        }
        if matches!(
            format,
            Format::Mp3 | Format::Aac | Format::Vorbis | Format::Opus
        ) {
            bits_per_sample = None;
        }

        let (tags, cover_art) = extract_metadata(reader.as_mut());

        let reader = if container == format_ids::FORMAT_ID_MKV && format == Format::Opus {
            let index = mkv::OpusIndex::read(
                reader.into_inner(),
                track.id,
                len.ok_or(DecodeError::Unsupported("unknown Matroska length"))?,
            )?;
            frame_count = Some(index.frames);
            time_base = TimeBase::try_from_recip(sample_rate).unwrap();
            Reader::MatroskaOpus(index)
        } else {
            Reader::Container(reader)
        };
        if format == Format::Opus {
            // Ogg num_frames is the last granule (already excludes end padding).
            // Matroska and MP4 expose the same pre-skip in OpusHead.
            let head = codec_params
                .extra_data
                .as_deref()
                .and_then(|b| b.get(10..12));
            timeline_start_frames = head
                .map(|b| u64::from(u16::from_le_bytes([b[0], b[1]])))
                .unwrap_or_else(|| u64::from(track.delay.unwrap_or_default()));
            frame_count = frame_count.map(|n| n.saturating_sub(timeline_start_frames));
        }

        let info = AudioInfo {
            format,
            sample_rate,
            channels,
            bits_per_sample,
            frame_count,
            duration_seconds: frame_count.map(|frames| frames as f64 / sample_rate as f64),
            tags,
            cover_art,
        };

        let decoder = CODECS
            .make_audio_decoder(
                &codec_params,
                &AudioDecoderOptions::default().gapless(false),
            )
            .map_err(DecodeError::from)?;

        let track_id = track.id;
        Ok(Decoder {
            reader,
            decoder,
            pending: Vec::new(),
            pending_offset: 0,
            channels,
            sample_rate,
            time_base,
            mkv_timeline: (container == format_ids::FORMAT_ID_MKV && format != Format::Opus)
                .then(MkvTimeline::new),
            track_id,
            timeline_start_frames,
            frame_count,
            position: 0,
            info,
        })
    }

    pub fn info(&self) -> &AudioInfo {
        &self.info
    }

    pub fn format(&self) -> Format {
        self.info.format
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Exact playable frame count after gapless trimming, or `None` when the
    /// stream does not declare a length.
    pub fn frame_count(&self) -> Option<u64> {
        self.frame_count
    }

    /// Next frame position, in playable frames.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Decode into an interleaved `f32` block at the file's native rate.
    ///
    /// `out.len()` must be a multiple of the channel count. Returns the number of
    /// frames written; 0 means end of stream (or a zero-length output slice).
    pub fn decode(&mut self, out: &mut [f32]) -> Result<usize, DecodeError> {
        let channels = self.channels as usize;
        if channels == 0 || !out.len().is_multiple_of(channels) {
            return Err(DecodeError::InvalidInput(
                "output length is not a multiple of the channel count",
            ));
        }
        let max_frames = out.len() / channels;
        let mut written = 0usize;

        while written < max_frames {
            let available = self.pending.len() / channels;
            let remaining_pending = available.saturating_sub(self.pending_offset);
            if remaining_pending == 0 {
                if self.frame_count.is_some_and(|count| self.position >= count) {
                    break;
                }
                self.fill_pending()?;
                if self.pending.is_empty() {
                    break;
                }
                continue;
            }

            let take = remaining_pending.min(max_frames - written);
            let sample_offset = self.pending_offset * channels;
            let sample_count = take * channels;
            let out_offset = written * channels;
            out[out_offset..out_offset + sample_count]
                .copy_from_slice(&self.pending[sample_offset..sample_offset + sample_count]);
            self.pending_offset += take;
            if self.pending_offset >= self.pending.len() / channels {
                self.pending.clear();
                self.pending_offset = 0;
            }
            self.position += take as u64;
            written += take;
        }

        Ok(written)
    }

    /// Sample-accurate seek to a playable frame.
    ///
    /// Seeking to `frame_count()` positions at end of stream and is allowed;
    /// frames past the end return an error. The next `decode` call yields audio
    /// starting exactly at `frame`.
    pub fn seek(&mut self, frame: u64) -> Result<(), DecodeError> {
        if let Some(count) = self.frame_count {
            if frame > count {
                return Err(DecodeError::Seek(
                    "requested frame is past the end of the track",
                ));
            }
            if frame == count {
                self.pending.clear();
                self.pending_offset = 0;
                self.position = frame;
                return Ok(());
            }
        }
        self.pending.clear();
        self.pending_offset = 0;

        let raw_target = frame
            .checked_add(self.timeline_start_frames)
            .ok_or(DecodeError::Seek("seek position is out of range"))?;
        // Lossy decoders keep overlap and bit-reservoir state from earlier packets.
        // Position the container before the target so there is at least one full
        // packet of preroll to rebuild that state; decode drops preroll frames.
        let preroll = match self.info.format {
            Format::Mp3 => 3 * 1152,
            Format::Aac => 2048,
            Format::Vorbis => 8192,
            Format::Opus => 3840, // RFC 7845 section 4.6, 80 ms at 48 kHz
            Format::Wav | Format::Flac | Format::Aiff | Format::Alac => 0,
        };
        let seek_raw_target = raw_target.saturating_sub(preroll);
        let ticks = frames_to_ticks_floor(seek_raw_target, self.sample_rate, self.time_base)
            .ok_or(DecodeError::Seek("seek position is out of range"))?;
        match &mut self.reader {
            Reader::MatroskaOpus(index) => index.seek(seek_raw_target),
            Reader::Container(reader) => {
                if let Some(timeline) = &mut self.mkv_timeline {
                    // Matroska timestamps are commonly rounded to milliseconds, so
                    // reconstructing frame positions from `actual_ts` drifts. Seek
                    // only to verified exact checkpoints (or 0) and let sequential
                    // decoding advance `next_frame` to the exact target sample.
                    // Vorbis alters the first decoded packet length after reset at
                    // block-size transitions, so always replay it from frame 0.
                    let (ckpt_pts, ckpt_frame) = if self.info.format == Format::Vorbis {
                        (0, 0)
                    } else {
                        timeline.best_before(seek_raw_target as i128)
                    };
                    let seeked = reader.seek(
                        SeekMode::Accurate,
                        SeekTo::Timestamp {
                            ts: Timestamp::new(ckpt_pts),
                            track_id: self.track_id,
                        },
                    )?;
                    let landed = seeked.actual_ts.get();
                    if landed == ckpt_pts {
                        timeline.reset_to(ckpt_frame);
                    } else if self.info.format != Format::Vorbis
                        && let Some(exact) = timeline.exact_frame_for_pts(landed)
                    {
                        timeline.reset_to(exact);
                    } else {
                        let back = reader.seek(
                            SeekMode::Accurate,
                            SeekTo::Timestamp {
                                ts: Timestamp::new(0),
                                track_id: self.track_id,
                            },
                        )?;
                        if back.actual_ts.get() != 0 {
                            return Err(DecodeError::Seek(
                                "Matroska stream cannot seek to requested frame without cues",
                            ));
                        }
                        timeline.reset_to(0);
                    }
                } else {
                    reader.seek(
                        SeekMode::Accurate,
                        SeekTo::Timestamp {
                            ts: Timestamp::new(ticks),
                            track_id: self.track_id,
                        },
                    )?;
                }
            }
        }
        self.decoder.reset();
        self.position = frame;
        Ok(())
    }

    fn fill_pending(&mut self) -> Result<(), DecodeError> {
        debug_assert!(self.pending.is_empty());
        while self.frame_count.is_none_or(|count| self.position < count) {
            let next = match &mut self.reader {
                Reader::Container(reader) => reader.next_packet()?.map(|p| (p, 0)),
                Reader::MatroskaOpus(index) => index.packet(self.track_id)?,
            };
            let Some((packet, trim_end)) = next else {
                break;
            };
            if packet.track_id != self.track_id {
                continue;
            }
            if self.decode_packet(&packet, trim_end)? {
                break;
            }
        }
        Ok(())
    }

    /// Decode one packet and copy its playable tail into `pending`.
    /// Returns `true` when `pending` now holds frames.
    fn decode_packet(&mut self, packet: &Packet, trim_end: usize) -> Result<bool, DecodeError> {
        let channels = self.channels as usize;
        let buf = self.decoder.decode(packet).map_err(DecodeError::from)?;
        let raw_n = buf.frames();
        if raw_n == 0 {
            return Ok(false);
        }
        if buf.num_planes() != channels {
            return Err(DecodeError::Decoder("decoder changed the channel count"));
        }
        if trim_end > raw_n {
            return Err(DecodeError::Malformed("DiscardPadding exceeds packet"));
        }
        let n = raw_n - trim_end;

        // Matroska timestamps commonly have millisecond resolution. Advance
        // by decoded frames so rounding never drops samples between packets.
        let raw_start = if let Some(timeline) = &mut self.mkv_timeline {
            timeline.advance(packet.pts.get(), n)
        } else {
            ticks_to_frames_i128(packet.pts.get(), self.sample_rate, self.time_base)
        };
        if n == 0 {
            return Ok(false);
        }
        let playable_start = raw_start - self.timeline_start_frames as i128;
        let position = self.position as i128;
        if playable_start > position {
            return Err(DecodeError::Malformed(
                "packet timestamps are discontinuous",
            ));
        }
        let skip_u128 = (position - playable_start) as u128;
        if skip_u128 >= n as u128 {
            return Ok(false);
        }
        let skip = skip_u128 as usize;
        let available = n - skip;
        let remaining = match self.frame_count {
            Some(count) => count.saturating_sub(self.position).min(usize::MAX as u64) as usize,
            None => usize::MAX,
        };
        let take = available.min(remaining);
        if take == 0 {
            return Ok(false);
        }
        let samples = take
            .checked_mul(channels)
            .ok_or(DecodeError::Limit("decoded block is too large"))?;
        self.pending.resize(samples, 0.0);
        let slice = buf.slice(skip..skip + take);
        slice.copy_to_slice_interleaved(self.pending.as_mut_slice());
        self.pending_offset = 0;
        Ok(true)
    }
}

fn detect_format(container: FormatId, codec: AudioCodecId) -> Result<Format, DecodeError> {
    if container == format_ids::FORMAT_ID_WAVE {
        return Ok(Format::Wav);
    }
    if container == format_ids::FORMAT_ID_AIFF {
        return Ok(Format::Aiff);
    }
    if container == format_ids::FORMAT_ID_FLAC {
        return if codec == codec_ids::CODEC_ID_FLAC {
            Ok(Format::Flac)
        } else {
            Err(DecodeError::UnsupportedFormat)
        };
    }
    if container == format_ids::FORMAT_ID_MP3 {
        return if codec == codec_ids::CODEC_ID_MP3 {
            Ok(Format::Mp3)
        } else {
            Err(DecodeError::UnsupportedFormat)
        };
    }
    if container == format_ids::FORMAT_ID_ADTS {
        return if codec == codec_ids::CODEC_ID_AAC {
            Ok(Format::Aac)
        } else {
            Err(DecodeError::UnsupportedFormat)
        };
    }
    if codec == codec_ids::CODEC_ID_OPUS
        && matches!(
            container,
            format_ids::FORMAT_ID_OGG | format_ids::FORMAT_ID_MKV | format_ids::FORMAT_ID_ISOMP4
        )
    {
        return Ok(Format::Opus);
    }
    if container == format_ids::FORMAT_ID_MKV {
        use codec_ids::*;
        return match codec {
            CODEC_ID_VORBIS => Ok(Format::Vorbis),
            CODEC_ID_AAC => Ok(Format::Aac),
            CODEC_ID_FLAC => Ok(Format::Flac),
            CODEC_ID_MP3 => Ok(Format::Mp3),
            CODEC_ID_PCM_S16BE | CODEC_ID_PCM_S24BE | CODEC_ID_PCM_S32BE | CODEC_ID_PCM_S16LE
            | CODEC_ID_PCM_S24LE | CODEC_ID_PCM_S32LE | CODEC_ID_PCM_F32LE | CODEC_ID_PCM_F64LE => {
                Ok(Format::Wav)
            }
            _ => Err(DecodeError::UnsupportedFormat),
        };
    }
    if container == format_ids::FORMAT_ID_OGG {
        return if codec == codec_ids::CODEC_ID_VORBIS {
            Ok(Format::Vorbis)
        } else {
            Err(DecodeError::UnsupportedFormat)
        };
    }
    if container == format_ids::FORMAT_ID_ISOMP4 {
        if codec == codec_ids::CODEC_ID_AAC {
            return Ok(Format::Aac);
        }
        if codec == codec_ids::CODEC_ID_ALAC {
            return Ok(Format::Alac);
        }
        return Err(DecodeError::UnsupportedFormat);
    }
    Err(DecodeError::UnsupportedFormat)
}

fn alac_bit_depth(extra_data: Option<&[u8]>) -> Option<u16> {
    let mut data = extra_data?;
    if data.len() >= 12 && &data[4..8] == b"frma" {
        data = &data[12..];
    }
    if data.len() >= 12 && &data[4..8] == b"alac" {
        data = &data[12..];
    }
    let depth = *data.get(5)?;
    (depth > 0 && depth <= 32).then_some(u16::from(depth))
}

fn ticks_to_frames_i128(ticks: i64, rate: u32, time_base: TimeBase) -> i128 {
    let numer = ticks as i128 * rate as i128 * time_base.numer.get() as i128;
    let denom = time_base.denom.get() as i128;
    if denom == 0 {
        return 0;
    }
    if numer >= 0 {
        (numer + denom / 2) / denom
    } else {
        -((-numer + denom / 2) / denom)
    }
}

fn frames_to_ticks_floor(frames: u64, rate: u32, time_base: TimeBase) -> Option<i64> {
    let numer = u128::from(frames).checked_mul(u128::from(time_base.denom.get()))?;
    let denom = u128::from(rate).checked_mul(u128::from(time_base.numer.get()))?;
    if denom == 0 {
        return None;
    }
    let ticks = numer / denom;
    i64::try_from(ticks).ok()
}

struct CoverChoice {
    art: CoverArt,
    front: bool,
}

fn extract_metadata(reader: &mut dyn FormatReader) -> (Tags, Option<CoverArt>) {
    let mut revisions = Vec::new();
    {
        let mut meta = reader.metadata();
        loop {
            if let Some(revision) = meta.current() {
                revisions.push(revision.clone());
            }
            if meta.pop().is_none() {
                break;
            }
        }
    }

    let mut tags = Tags::default();
    let mut cover: Option<CoverChoice> = None;
    for revision in &revisions {
        let containers =
            std::iter::once(&revision.media).chain(revision.per_track.iter().map(|t| &t.metadata));
        for container in containers {
            for tag in &container.tags {
                apply_tag(&mut tags, tag);
            }
            for visual in &container.visuals {
                consider_visual(&mut cover, visual);
            }
        }
    }
    (tags, cover.map(|choice| choice.art))
}

fn set_if_missing(slot: &mut Option<String>, value: Option<String>) {
    if slot.is_none()
        && let Some(value) = value
    {
        let trimmed = value.trim_matches('\0').trim();
        if !trimmed.is_empty() {
            *slot = Some(trimmed.to_string());
        }
    }
}

fn apply_tag(tags: &mut Tags, tag: &Tag) {
    if let Some(std) = &tag.std {
        match std {
            StandardTag::TrackTitle(value) => {
                set_if_missing(&mut tags.title, Some(value.as_ref().clone()))
            }
            StandardTag::Artist(value) => {
                set_if_missing(&mut tags.artist, Some(value.as_ref().clone()))
            }
            StandardTag::Album(value) => {
                set_if_missing(&mut tags.album, Some(value.as_ref().clone()))
            }
            StandardTag::TrackNumber(value) => {
                if tags.track.is_none() {
                    tags.track = u32::try_from(*value).ok();
                }
                if tags.track_text.is_none() {
                    tags.track_text = Some(value.to_string());
                }
            }
            _ => {}
        }
    }

    let key = tag.raw.key.to_ascii_lowercase();
    let value = raw_value_to_string(&tag.raw.value);
    match key.as_str() {
        "title" | "tracktitle" | "tit2" | "tt2" | "inam" | "\u{a9}nam" => {
            set_if_missing(&mut tags.title, Some(value));
        }
        "artist" | "tpe1" | "tp1" | "iart" | "\u{a9}art" => {
            set_if_missing(&mut tags.artist, Some(value));
        }
        "album" | "talb" | "ialb" | "\u{a9}alb" => {
            set_if_missing(&mut tags.album, Some(value));
        }
        "track" | "tracknumber" | "trck" | "trkn" | "iprt" => {
            if tags.track.is_none() {
                tags.track = parse_leading_u32(&value);
            }
            let trimmed = value.trim();
            if !trimmed.is_empty() && (tags.track_text.is_none() || trimmed.contains('/')) {
                tags.track_text = Some(trimmed.to_string());
            }
        }
        _ => {}
    }
}

fn raw_value_to_string(value: &RawValue) -> String {
    match value {
        RawValue::String(value) => value.as_ref().clone(),
        RawValue::StringList(values) => values.first().cloned().unwrap_or_default(),
        RawValue::UnsignedInt(value) => value.to_string(),
        RawValue::SignedInt(value) => value.to_string(),
        RawValue::Float(value) => value.to_string(),
        RawValue::Boolean(value) => value.to_string(),
        _ => String::new(),
    }
}

fn parse_leading_u32(value: &str) -> Option<u32> {
    let digits: String = value
        .trim()
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn consider_visual(cover: &mut Option<CoverChoice>, visual: &Visual) {
    if visual.data.is_empty() {
        return;
    }
    let is_front = visual.usage == Some(StandardVisualKey::FrontCover);
    let replace = match cover {
        None => true,
        Some(existing) => is_front && !existing.front,
    };
    if replace {
        *cover = Some(CoverChoice {
            art: CoverArt {
                data: visual.data.to_vec(),
                mime_type: visual.media_type.clone(),
            },
            front: is_front,
        });
    }
}
