//! A tiny, bounded ISO/MP4 box scanner for gapless metadata.
//!
//! Symphonia 0.6.1 decodes AAC and ALAC from MP4 but does not parse edit lists or
//! iTunSMPB, so the encoder delay and the exact playable frame count are not
//! available from its track description. This scanner reads only the handful of
//! small structural atoms needed for that (mvhd, tkhd, mdhd, hdlr, elst, and the
//! freeform iTunSMPB tag). Every size is bounds checked and every loop is bounded,
//! so malformed input simply yields no gapless information.

use std::io::{Read, Seek, SeekFrom};

const MAX_BOX_VISITS: u32 = 100_000;
const MAX_LEAF_BODY: usize = 4096;

#[derive(Clone, Debug, Default)]
pub(crate) struct Mp4Gapless {
    pub movie_timescale: Option<u32>,
    pub tracks: Vec<Mp4TrackGapless>,
    pub global_smpb: Option<Smpb>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Mp4TrackGapless {
    pub track_id: Option<u32>,
    pub handler: Option<[u8; 4]>,
    pub media_timescale: Option<u32>,
    pub edit: Option<Edit>,
    pub smpb: Option<Smpb>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Edit {
    /// Segment duration in movie timescale units.
    pub segment_duration: u64,
    /// Media start time in media timescale units (non-negative).
    pub media_time: i64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Smpb {
    pub priming: u64,
    pub original: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct GaplessFrames {
    /// Raw frames to skip before the first playable sample.
    pub delay_frames: u64,
    /// Exact number of playable frames.
    pub frame_count: u64,
}

struct BoxHeader {
    typ: [u8; 4],
    body_start: u64,
    body_end: u64,
    end: u64,
}

struct Scanner<'a, S> {
    src: &'a mut S,
    budget: u32,
    info: Mp4Gapless,
}

impl<'a, S: Read + Seek> Scanner<'a, S> {
    fn read_box(&mut self, pos: u64, parent_end: u64) -> Option<BoxHeader> {
        if self.budget == 0 {
            return None;
        }
        self.budget -= 1;

        let header_end = pos.checked_add(8)?;
        if header_end > parent_end {
            return None;
        }
        self.src.seek(SeekFrom::Start(pos)).ok()?;
        let mut header = [0u8; 8];
        self.src.read_exact(&mut header).ok()?;

        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let typ = [header[4], header[5], header[6], header[7]];
        let (size, header_len) = match size32 {
            1 => {
                let extended_end = pos.checked_add(16)?;
                if extended_end > parent_end {
                    return None;
                }
                let mut ext = [0u8; 8];
                self.src.read_exact(&mut ext).ok()?;
                (u64::from_be_bytes(ext), 16u64)
            }
            0 => (parent_end.checked_sub(pos)?, 8u64),
            n => (u64::from(n), 8u64),
        };
        if size < header_len {
            return None;
        }
        let end = pos.checked_add(size)?;
        if end > parent_end {
            return None;
        }
        Some(BoxHeader {
            typ,
            body_start: pos + header_len,
            body_end: end,
            end,
        })
    }

    fn read_body(&mut self, start: u64, end: u64, max: usize) -> Option<Vec<u8>> {
        let len = usize::try_from(end.checked_sub(start)?).ok()?;
        if len > max {
            return None;
        }
        let mut buf = vec![0u8; len];
        self.src.seek(SeekFrom::Start(start)).ok()?;
        self.src.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    fn scan_moov(&mut self, start: u64, end: u64) {
        let mut pos = start;
        while pos < end {
            let Some(h) = self.read_box(pos, end) else {
                break;
            };
            match &h.typ {
                b"mvhd" => {
                    if let Some(body) = self.read_body(h.body_start, h.body_end, 256) {
                        self.info.movie_timescale = parse_timescale(&body);
                    }
                }
                b"trak" => {
                    let track = self.scan_trak(h.body_start, h.body_end);
                    self.info.tracks.push(track);
                }
                b"udta" => {
                    if let Some(smpb) = self.scan_udta(h.body_start, h.body_end) {
                        self.info.global_smpb = Some(smpb);
                    }
                }
                _ => {}
            }
            if h.end <= pos {
                break;
            }
            pos = h.end;
        }
    }

    fn scan_trak(&mut self, start: u64, end: u64) -> Mp4TrackGapless {
        let mut track = Mp4TrackGapless::default();
        let mut pos = start;
        while pos < end {
            let Some(h) = self.read_box(pos, end) else {
                break;
            };
            match &h.typ {
                b"tkhd" => {
                    if let Some(body) = self.read_body(h.body_start, h.body_end, 256) {
                        track.track_id = parse_tkhd_id(&body);
                    }
                }
                b"mdia" => self.scan_mdia(h.body_start, h.body_end, &mut track),
                b"edts" => self.scan_edts(h.body_start, h.body_end, &mut track),
                b"udta" => {
                    if let Some(smpb) = self.scan_udta(h.body_start, h.body_end) {
                        track.smpb = Some(smpb);
                    }
                }
                _ => {}
            }
            if h.end <= pos {
                break;
            }
            pos = h.end;
        }
        track
    }

    fn scan_mdia(&mut self, start: u64, end: u64, track: &mut Mp4TrackGapless) {
        let mut pos = start;
        while pos < end {
            let Some(h) = self.read_box(pos, end) else {
                break;
            };
            match &h.typ {
                b"mdhd" => {
                    if let Some(body) = self.read_body(h.body_start, h.body_end, 256) {
                        track.media_timescale = parse_timescale(&body);
                    }
                }
                b"hdlr" => {
                    if let Some(body) = self.read_body(h.body_start, h.body_end, 256)
                        && body.len() >= 12
                    {
                        track.handler = Some([body[8], body[9], body[10], body[11]]);
                    }
                }
                _ => {}
            }
            if h.end <= pos {
                break;
            }
            pos = h.end;
        }
    }

    fn scan_edts(&mut self, start: u64, end: u64, track: &mut Mp4TrackGapless) {
        let mut pos = start;
        while pos < end {
            let Some(h) = self.read_box(pos, end) else {
                break;
            };
            if &h.typ == b"elst"
                && let Some(body) = self.read_body(h.body_start, h.body_end, MAX_LEAF_BODY)
                && let Some(edit) = parse_elst(&body)
            {
                track.edit = Some(edit);
            }
            if h.end <= pos {
                break;
            }
            pos = h.end;
        }
    }

    fn scan_udta(&mut self, start: u64, end: u64) -> Option<Smpb> {
        let mut pos = start;
        while pos < end {
            let Some(h) = self.read_box(pos, end) else {
                break;
            };
            if &h.typ == b"meta" {
                // meta is a FullBox: version and flags precede the child atoms.
                if let Some(smpb) = self.scan_meta(h.body_start.checked_add(4)?, h.body_end) {
                    return Some(smpb);
                }
            }
            if h.end <= pos {
                break;
            }
            pos = h.end;
        }
        None
    }

    fn scan_meta(&mut self, start: u64, end: u64) -> Option<Smpb> {
        if start > end {
            return None;
        }
        let mut pos = start;
        while pos < end {
            let Some(h) = self.read_box(pos, end) else {
                break;
            };
            if &h.typ == b"ilst"
                && let Some(smpb) = self.scan_ilst(h.body_start, h.body_end)
            {
                return Some(smpb);
            }
            if h.end <= pos {
                break;
            }
            pos = h.end;
        }
        None
    }

    fn scan_ilst(&mut self, start: u64, end: u64) -> Option<Smpb> {
        let mut pos = start;
        while pos < end {
            let Some(h) = self.read_box(pos, end) else {
                break;
            };
            if &h.typ == b"----"
                && let Some(body) = self.read_body(h.body_start, h.body_end, MAX_LEAF_BODY)
                && let Some(smpb) = parse_freeform_smpb(&body)
            {
                return Some(smpb);
            }
            if h.end <= pos {
                break;
            }
            pos = h.end;
        }
        None
    }
}

fn parse_timescale(body: &[u8]) -> Option<u32> {
    if body.is_empty() {
        return None;
    }
    let offset = match body[0] {
        0 => 12usize,
        1 => 20usize,
        _ => return None,
    };
    let bytes: [u8; 4] = body.get(offset..offset + 4)?.try_into().ok()?;
    let ts = u32::from_be_bytes(bytes);
    (ts != 0).then_some(ts)
}

fn parse_tkhd_id(body: &[u8]) -> Option<u32> {
    if body.is_empty() {
        return None;
    }
    let offset = match body[0] {
        0 => 12usize,
        1 => 20usize,
        _ => return None,
    };
    let bytes: [u8; 4] = body.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

fn parse_elst(body: &[u8]) -> Option<Edit> {
    let version = *body.first()?;
    let count = u32::from_be_bytes(body.get(4..8)?.try_into().ok()?) as usize;
    let entry_len = if version == 0 { 12 } else { 20 };
    let mut offset = 8usize;
    for _ in 0..count {
        let entry = body.get(offset..offset + entry_len)?;
        offset += entry_len;
        let (segment_duration, media_time) = if version == 0 {
            let seg = u32::from_be_bytes(entry[0..4].try_into().ok()?) as u64;
            let mt = i32::from_be_bytes(entry[4..8].try_into().ok()?) as i64;
            (seg, mt)
        } else {
            let seg = u64::from_be_bytes(entry[0..8].try_into().ok()?);
            let mt = i64::from_be_bytes(entry[8..16].try_into().ok()?);
            (seg, mt)
        };
        // Empty edits have media_time -1; use the first real media edit.
        if media_time >= 0 && segment_duration > 0 {
            return Some(Edit {
                segment_duration,
                media_time,
            });
        }
    }
    None
}

fn parse_freeform_smpb(body: &[u8]) -> Option<Smpb> {
    let mut name: Option<String> = None;
    let mut value: Option<String> = None;
    let mut pos = 0usize;
    while pos + 8 <= body.len() {
        let size = u32::from_be_bytes(body.get(pos..pos + 4)?.try_into().ok()?) as usize;
        let typ = body.get(pos + 4..pos + 8)?;
        if size < 8 || pos.checked_add(size)? > body.len() {
            break;
        }
        let child = body.get(pos + 8..pos + size)?;
        if typ == b"name" {
            let text = strip_fullbox(child);
            name = Some(String::from_utf8_lossy(text).trim_matches('\0').to_string());
        } else if typ == b"data" {
            // data is a FullBox with a 4 byte type indicator and a 4 byte locale.
            let text = child.get(8..).or_else(|| child.get(4..)).unwrap_or(&[]);
            value = Some(String::from_utf8_lossy(text).trim_matches('\0').to_string());
        }
        pos += size;
    }
    if let (Some(name), Some(value)) = (name, value)
        && name.contains("iTunSMPB")
    {
        return parse_itunsmpb(&value);
    }
    None
}

fn strip_fullbox(body: &[u8]) -> &[u8] {
    if body.len() >= 4 { &body[4..] } else { body }
}

fn parse_itunsmpb(text: &str) -> Option<Smpb> {
    let mut tokens = text.split_whitespace();
    let _reserved = tokens.next()?;
    let priming = parse_hex(tokens.next()?)?;
    let _remainder = parse_hex(tokens.next()?)?;
    let original = parse_hex(tokens.next()?)?;
    if original == 0 {
        return None;
    }
    Some(Smpb { priming, original })
}

fn parse_hex(token: &str) -> Option<u64> {
    let token = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
        .unwrap_or(token);
    u64::from_str_radix(token, 16).ok()
}

/// Scan `src` from offset 0. Returns `None` when the source is not an MP4 file
/// or when the scan fails; all errors are deliberately ignored because this is
/// only an enrichment step for gapless metadata.
pub(crate) fn scan<S: Read + Seek>(src: &mut S, len: u64) -> Option<Mp4Gapless> {
    if len < 8 {
        return None;
    }
    let mut scanner = Scanner {
        src,
        budget: MAX_BOX_VISITS,
        info: Mp4Gapless::default(),
    };
    let first = scanner.read_box(0, len)?;
    let plausible = matches!(
        &first.typ,
        b"ftyp" | b"moov" | b"free" | b"wide" | b"skip" | b"mdat" | b"uuid"
    );
    if !plausible {
        return None;
    }

    // Re-run the first box through the top-level loop.
    let mut pos = 0u64;
    let mut saw_moov = false;
    while pos < len && scanner.budget > 0 {
        let Some(h) = scanner.read_box(pos, len) else {
            break;
        };
        if &h.typ == b"moov" {
            saw_moov = true;
            scanner.scan_moov(h.body_start, h.body_end);
        }
        if h.end <= pos {
            break;
        }
        pos = h.end;
    }
    saw_moov.then_some(scanner.info)
}

/// Convert the scanned MP4 track metadata into a frame delay and exact frame
/// count for the selected track. iTunSMPB takes precedence over the edit list
/// because it carries the original sample count directly.
pub(crate) fn gapless_for_track(
    info: &Mp4Gapless,
    track_id: u32,
    sample_rate: u32,
) -> Option<GaplessFrames> {
    let track = info
        .tracks
        .iter()
        .find(|t| t.track_id == Some(track_id))
        .or_else(|| {
            (info.tracks.len() == 1 && info.tracks[0].handler == Some(*b"soun"))
                .then(|| &info.tracks[0])
        });

    if let Some(smpb) = track.and_then(|t| t.smpb).or(info.global_smpb)
        && smpb.original > 0
    {
        return Some(GaplessFrames {
            delay_frames: smpb.priming,
            frame_count: smpb.original,
        });
    }

    let track = track?;
    if track.handler != Some(*b"soun") {
        return None;
    }
    let edit = track.edit?;
    let movie_ts = info.movie_timescale?;
    let media_ts = track.media_timescale.unwrap_or(sample_rate);
    if movie_ts == 0 || media_ts == 0 || sample_rate == 0 {
        return None;
    }

    let delay_frames = scale_round(
        edit.media_time as u128,
        sample_rate as u128,
        media_ts as u128,
    )?;
    let frame_count = scale_round(
        edit.segment_duration as u128,
        sample_rate as u128,
        movie_ts as u128,
    )?;
    if frame_count == 0 {
        return None;
    }
    Some(GaplessFrames {
        delay_frames,
        frame_count,
    })
}

fn scale_round(value: u128, mul: u128, div: u128) -> Option<u64> {
    if div == 0 {
        return None;
    }
    let product = value.checked_mul(mul)?;
    let rounded = product.checked_add(div / 2)?.checked_div(div)?;
    u64::try_from(rounded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
        out.extend_from_slice(typ);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn parses_edit_lists() {
        let mut v0 = vec![0u8; 4];
        v0.extend_from_slice(&1u32.to_be_bytes());
        v0.extend_from_slice(&4800u32.to_be_bytes());
        v0.extend_from_slice(&1024u32.to_be_bytes());
        v0.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        let edit = parse_elst(&v0).unwrap();
        assert_eq!(edit.segment_duration, 4800);
        assert_eq!(edit.media_time, 1024);

        // Leading empty edit with media_time = -1 is skipped.
        let mut two = vec![0u8; 4];
        two.extend_from_slice(&2u32.to_be_bytes());
        two.extend_from_slice(&100u32.to_be_bytes());
        two.extend_from_slice(&(-1i32).to_be_bytes());
        two.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        two.extend_from_slice(&4800u32.to_be_bytes());
        two.extend_from_slice(&0u32.to_be_bytes());
        two.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        let edit = parse_elst(&two).unwrap();
        assert_eq!(edit.segment_duration, 4800);
        assert_eq!(edit.media_time, 0);

        let mut v1 = vec![1u8; 4];
        v1.extend_from_slice(&1u32.to_be_bytes());
        v1.extend_from_slice(&4800u64.to_be_bytes());
        v1.extend_from_slice(&1024i64.to_be_bytes());
        v1.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        let edit = parse_elst(&v1).unwrap();
        assert_eq!(edit.segment_duration, 4800);
        assert_eq!(edit.media_time, 1024);

        assert!(parse_elst(&[]).is_none());
        assert!(parse_elst(&[0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]).is_none());
    }

    #[test]
    fn parses_itunsmpb_freeform() {
        let mean = atom(b"mean", b"\0\0\0\0com.apple.iTunes");
        let name = atom(b"name", b"\0\0\0\0iTunSMPB");
        let mut data_body = b"\0\0\0\x01\0\0\0\0".to_vec();
        data_body.extend_from_slice(
            b" 00000000 00000400 00000140 000012C0 00000000 00000000 00000000 00000000\x00",
        );
        let data = atom(b"data", &data_body);
        let mut freeform = Vec::new();
        freeform.extend_from_slice(&mean);
        freeform.extend_from_slice(&name);
        freeform.extend_from_slice(&data);
        let smpb = parse_freeform_smpb(&freeform).unwrap();
        assert_eq!(smpb.priming, 0x400);
        assert_eq!(smpb.original, 0x12c0);

        assert!(parse_freeform_smpb(&[]).is_none());
        assert!(parse_freeform_smpb(b"\0\0\0\x09name").is_none());
        assert!(parse_itunsmpb("0 400 140").is_none());
        assert!(parse_itunsmpb("0 400 140 0").is_none());
        assert!(parse_itunsmpb("0 zz 140 100").is_none());
    }

    #[test]
    fn parses_timescales_and_track_ids() {
        let mut mvhd0 = vec![0u8; 16];
        mvhd0[12..16].copy_from_slice(&48_000u32.to_be_bytes());
        assert_eq!(parse_timescale(&mvhd0), Some(48_000));

        let mut mvhd1 = vec![1u8; 24];
        mvhd1[20..24].copy_from_slice(&1000u32.to_be_bytes());
        assert_eq!(parse_timescale(&mvhd1), Some(1000));

        let mut tkhd0 = vec![0u8; 16];
        tkhd0[12..16].copy_from_slice(&7u32.to_be_bytes());
        assert_eq!(parse_tkhd_id(&tkhd0), Some(7));

        let mut tkhd1 = vec![1u8; 24];
        tkhd1[20..24].copy_from_slice(&9u32.to_be_bytes());
        assert_eq!(parse_tkhd_id(&tkhd1), Some(9));

        assert!(parse_timescale(&[]).is_none());
        assert!(parse_timescale(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none());
        assert!(parse_tkhd_id(&[0u8; 4]).is_none());
    }
}
