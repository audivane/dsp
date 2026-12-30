//! Symphonia 0.6.1 rounds CodecDelay to track ticks, omits DiscardPadding
//! and reports no frame count. Index Opus block headers (not the audio) to
//! retain exact sample positions even in files without cues.
use super::DecodeError;
use std::io::{BufReader, Read, Seek, SeekFrom};
use symphonia::core::{
    io::MediaSourceStream,
    packet::Packet,
    units::{Duration, Timestamp},
};

/// Upper bound on indexed Opus packets (~24 MiB of `Block` entries, >5.5 hours
/// at 20 ms/packet) so adversarial fixed-laced files cannot exhaust WASM memory.
const MAX_INDEX_BLOCKS: usize = 1_000_000;
const MAX_PACKET_BYTES: u64 = 16_777_216;

struct Block {
    start: u64,
    offset: u64,
    len: u32,
    trim: u32,
}

pub(super) struct OpusIndex {
    source: BufReader<MediaSourceStream<'static>>,
    blocks: Vec<Block>,
    next: usize,
    pub frames: u64,
}

struct GroupState {
    end: u64,
    first_block: usize,
    last_duration: u64,
    discard: Option<u64>,
}

const INVALID: DecodeError = DecodeError::Malformed("invalid Matroska block");

fn byte(r: &mut impl Read) -> Result<u8, DecodeError> {
    let mut buf = [0];
    r.read_exact(&mut buf)?;
    Ok(buf[0])
}

fn vint(r: &mut impl Read, id: bool) -> Result<(u64, u32), DecodeError> {
    let first = byte(r)?;
    if first == 0 {
        return Err(INVALID);
    }
    let more = first.leading_zeros();
    let mut value = u64::from(if id { first } else { first ^ (0x80 >> more) });
    for _ in 0..more {
        value = value << 8 | u64::from(byte(r)?);
    }
    Ok((value, 7 * (more + 1)))
}

fn is_unknown_size(value: u64, bits: u32) -> bool {
    value == (1u64 << bits) - 1
}

fn read_signed_be(r: &mut impl Read, size: usize) -> Result<i64, DecodeError> {
    if !(1..=8).contains(&size) {
        return Err(INVALID);
    }
    let mut raw = [0u8; 8];
    r.read_exact(&mut raw[8 - size..])?;
    if raw[8 - size] & 0x80 != 0 {
        raw[..8 - size].fill(0xff);
    }
    Ok(i64::from_be_bytes(raw))
}

// RFC 6716 section 3.1, durations in 48 kHz samples.
fn duration(r: &mut impl Read) -> Result<u64, DecodeError> {
    let toc = byte(r)?;
    let config = toc >> 3;
    let frames = match config {
        0..=11 => [480, 960, 1920, 2880][usize::from(config % 4)],
        12..=15 => 480 << (config % 2),
        _ => 120 << (config % 4),
    };
    let count = match toc & 3 {
        0 => 1,
        3 => u64::from(byte(r)? & 63),
        _ => 2,
    };
    let total = frames * count;
    if !(120..=5760).contains(&total) {
        return Err(INVALID);
    }
    Ok(total)
}

// Matroska lacing stores the last packet size implicitly. Xiph uses
// byte sums, EBML uses a first size followed by biased signed deltas.
fn lace_sizes(
    r: &mut (impl Read + Seek),
    flags: u8,
    end: u64,
    sizes: &mut [u64; 256],
) -> Result<usize, DecodeError> {
    let mode = flags & 6;
    let count = if mode == 0 {
        1
    } else {
        usize::from(byte(r)?) + 1
    };
    if mode == 4 {
        let bytes = end.checked_sub(r.stream_position()?).ok_or(INVALID)?;
        if !bytes.is_multiple_of(count as u64) {
            return Err(INVALID);
        }
        sizes[..count].fill(bytes / count as u64);
        return Ok(count);
    }
    let mut total = 0u64;
    for i in 0..count - 1 {
        let size = if mode == 2 {
            let mut size = 0;
            loop {
                let b = byte(r)?;
                size += u64::from(b);
                if b != 255 {
                    break;
                }
                if r.stream_position()? >= end {
                    return Err(INVALID);
                }
            }
            size
        } else {
            let (value, bits) = vint(r, false)?;
            if i == 0 {
                value
            } else {
                let bias = (1 << (bits - 1)) - 1;
                sizes[i - 1]
                    .checked_add(value)
                    .and_then(|n| n.checked_sub(bias))
                    .ok_or(INVALID)?
            }
        };
        sizes[i] = size;
        total = total.checked_add(size).ok_or(INVALID)?;
    }
    sizes[count - 1] = end
        .checked_sub(r.stream_position()?)
        .and_then(|n| n.checked_sub(total))
        .ok_or(INVALID)?;
    Ok(count)
}

fn finalize_group(
    group: GroupState,
    blocks: &mut [Block],
    frames: &mut u64,
) -> Result<(), DecodeError> {
    if let Some(trim) = group.discard
        && blocks.len() > group.first_block
    {
        if trim > group.last_duration {
            return Err(INVALID);
        }
        let last = blocks.last_mut().ok_or(INVALID)?;
        last.trim = u32::try_from(trim).map_err(|_| INVALID)?;
        *frames = frames.checked_sub(trim).ok_or(INVALID)?;
    }
    Ok(())
}

impl OpusIndex {
    pub fn read(
        source: MediaSourceStream<'static>,
        track: u32,
        len: u64,
    ) -> Result<Self, DecodeError> {
        let mut r = BufReader::with_capacity(65536, source);
        let (blocks, frames) = index_opus_blocks(&mut r, track, len, MAX_INDEX_BLOCKS)?;
        Ok(Self {
            source: r,
            blocks,
            next: 0,
            frames,
        })
    }

    pub fn seek(&mut self, frame: u64) {
        self.next = self
            .blocks
            .partition_point(|b| b.start <= frame)
            .saturating_sub(1);
    }

    /// Returns the next packet and the number of trailing 48 kHz samples to
    /// discard from that packet (`DiscardPadding`).
    pub fn packet(&mut self, track: u32) -> Result<Option<(Packet, usize)>, DecodeError> {
        let Some(block) = self.blocks.get(self.next) else {
            return Ok(None);
        };
        let skip = block.offset as i128 - self.source.stream_position()? as i128;
        self.source
            .seek_relative(i64::try_from(skip).map_err(|_| INVALID)?)?;
        let byte_len = block.len as usize;
        let mut data = Vec::new();
        data.try_reserve_exact(byte_len)
            .map_err(|_| DecodeError::Limit("Matroska packet allocation failed"))?;
        data.resize(byte_len, 0);
        self.source.read_exact(&mut data)?;
        let trim = block.trim as usize;
        let start = block.start;
        self.next += 1;
        Ok(Some((
            Packet::new(track, Timestamp::new(start as i64), Duration::ZERO, data),
            trim,
        )))
    }
}

fn index_opus_blocks<R: Read + Seek>(
    r: &mut R,
    track: u32,
    len: u64,
    max_blocks: usize,
) -> Result<(Vec<Block>, u64), DecodeError> {
    r.seek(SeekFrom::Start(0))?;
    let mut blocks: Vec<Block> = Vec::new();
    let mut frames = 0u64;
    let mut seen_segment = false;
    let mut segment_end: Option<u64> = None;
    let mut in_cluster = false;
    let mut cluster_end: Option<u64> = None;
    let mut group: Option<GroupState> = None;
    let mut sizes = [0u64; 256];

    while r.stream_position()? < len {
        let elem_start = r.stream_position()?;
        if let Some(g) = group.as_ref()
            && elem_start >= g.end
        {
            let finished = group.take().unwrap();
            finalize_group(finished, &mut blocks, &mut frames)?;
        }
        if let Some(c_end) = cluster_end
            && elem_start >= c_end
        {
            in_cluster = false;
            cluster_end = None;
        }
        if let Some(s_end) = segment_end
            && elem_start >= s_end
        {
            break;
        }

        let id = vint(r, true)?.0;
        let (size, size_bits) = vint(r, false)?;
        let unknown = is_unknown_size(size, size_bits);
        let pos = r.stream_position()?;

        if id == 0x18538067 {
            // Segment: index only the first Segment so unrelated segments
            // sharing a track number are never concatenated.
            if let Some(finished) = group.take() {
                finalize_group(finished, &mut blocks, &mut frames)?;
            }
            if seen_segment {
                break;
            }
            seen_segment = true;
            in_cluster = false;
            cluster_end = None;
            segment_end = if unknown {
                None
            } else {
                Some(pos.checked_add(size).filter(|&e| e <= len).ok_or(INVALID)?)
            };
            continue;
        }

        if id == 0x1f43b675
            && seen_segment
            && group.is_none()
            && (!in_cluster || cluster_end.is_none())
        {
            // Cluster inside the active Segment (may be unknown-size; an
            // unknown-size Cluster ends when the next top-level Cluster begins).
            let parent_end = segment_end.unwrap_or(len);
            in_cluster = true;
            cluster_end = if unknown {
                None
            } else {
                Some(
                    pos.checked_add(size)
                        .filter(|&e| e <= parent_end)
                        .ok_or(INVALID)?,
                )
            };
            continue;
        }

        if unknown {
            return Err(INVALID);
        }

        let parent_end = if let Some(g) = group.as_ref() {
            g.end
        } else if in_cluster {
            cluster_end.or(segment_end).unwrap_or(len)
        } else if seen_segment {
            segment_end.unwrap_or(len)
        } else {
            len
        };
        let end = pos
            .checked_add(size)
            .filter(|&e| e <= parent_end)
            .ok_or(INVALID)?;

        match id {
            0xa0 if in_cluster && group.is_none() => {
                // BlockGroup
                group = Some(GroupState {
                    end,
                    first_block: blocks.len(),
                    last_duration: 0,
                    discard: None,
                });
                continue;
            }
            0xa1 if group.is_some() => {
                if vint(r, false)?.0 == u64::from(track) {
                    let last_dur = index_laced_block(
                        r,
                        end,
                        &mut sizes,
                        &mut blocks,
                        &mut frames,
                        max_blocks,
                    )?;
                    if let Some(g) = group.as_mut() {
                        g.last_duration = last_dur;
                    }
                }
            }
            0xa3 if in_cluster && group.is_none() => {
                if vint(r, false)?.0 == u64::from(track) {
                    let _ = index_laced_block(
                        r,
                        end,
                        &mut sizes,
                        &mut blocks,
                        &mut frames,
                        max_blocks,
                    )?;
                }
            }
            0x75a2 if group.is_some() => {
                let ns = read_signed_be(r, size as usize)?;
                if ns < 0 {
                    return Err(DecodeError::Unsupported("negative Matroska DiscardPadding"));
                }
                let trim = ((ns as u128 * 48_000 + 500_000_000) / 1_000_000_000) as u64;
                if let Some(g) = group.as_mut() {
                    g.discard = Some(trim);
                }
            }
            _ => {}
        }

        let skip = end.checked_sub(r.stream_position()?).ok_or(INVALID)?;
        r.seek(SeekFrom::Current(i64::try_from(skip).map_err(|_| INVALID)?))?;
        if let Some(g) = group.as_ref()
            && end >= g.end
        {
            let finished = group.take().unwrap();
            finalize_group(finished, &mut blocks, &mut frames)?;
        }
    }

    if let Some(finished) = group.take() {
        finalize_group(finished, &mut blocks, &mut frames)?;
    }

    Ok((blocks, frames))
}

fn index_laced_block<R: Read + Seek>(
    r: &mut R,
    end: u64,
    sizes: &mut [u64; 256],
    blocks: &mut Vec<Block>,
    frames: &mut u64,
    max_blocks: usize,
) -> Result<u64, DecodeError> {
    let mut header = [0u8; 3];
    r.read_exact(&mut header)?;
    let count = lace_sizes(r, header[2], end, sizes)?;
    let mut last_dur = 0u64;
    for &pkt_len in &sizes[..count] {
        if !(1..=MAX_PACKET_BYTES).contains(&pkt_len) {
            return Err(INVALID);
        }
        if blocks.len() >= max_blocks {
            return Err(DecodeError::Limit("Matroska index exceeds block limit"));
        }
        if blocks.len() == blocks.capacity() {
            blocks
                .try_reserve(1)
                .map_err(|_| DecodeError::Limit("Matroska index allocation failed"))?;
        }
        let offset = r.stream_position()?;
        let pkt_end = offset
            .checked_add(pkt_len)
            .filter(|&e| e <= end)
            .ok_or(INVALID)?;
        let dur = duration(r)?;
        blocks.push(Block {
            start: *frames,
            offset,
            len: pkt_len as u32,
            trim: 0,
        });
        *frames = frames.checked_add(dur).ok_or(INVALID)?;
        last_dur = dur;
        let skip = pkt_end.checked_sub(r.stream_position()?).ok_or(INVALID)?;
        r.seek(SeekFrom::Current(i64::try_from(skip).map_err(|_| INVALID)?))?;
    }
    Ok(last_dur)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn ebml_size(n: usize) -> Vec<u8> {
        if n < 0x7f {
            vec![0x80 | n as u8]
        } else if n < 0x3fff {
            vec![0x40 | ((n >> 8) as u8), (n & 0xff) as u8]
        } else {
            panic!("test helper size too large");
        }
    }

    fn elem(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&ebml_size(body.len()));
        out.extend_from_slice(body);
        out
    }

    // Single-frame 20 ms (960-sample) CELT Opus packet (TOC 0xf8).
    fn opus_20ms_block(track: u8) -> Vec<u8> {
        vec![0x80 | track, 0x00, 0x00, 0x00, 0xf8, 0x00]
    }

    #[test]
    fn matroska_lacing() {
        for (flags, header, expected) in [
            (2, &[2, 255, 1, 20][..], [256, 20, 24]),
            (4, &[2][..], [100, 100, 100]),
            (6, &[2, 0xe4, 0xbd][..], [100, 98, 102]),
        ] {
            let mut sizes = [0; 256];
            let n = lace_sizes(
                &mut Cursor::new(header),
                flags,
                header.len() as u64 + 300,
                &mut sizes,
            )
            .unwrap();
            assert_eq!(sizes[..n], expected);
        }
    }

    #[test]
    fn intermediate_discard_padding_trims_only_its_block() {
        // Two BlockGroups in one Cluster; first trims 5 ms (240 samples).
        let mut bg1_body = elem(&[0xa1], &opus_20ms_block(1));
        let trim_ns: i64 = 5_000_000;
        bg1_body.extend_from_slice(&elem(&[0x75, 0xa2], &trim_ns.to_be_bytes()[4..]));
        let bg1 = elem(&[0xa0], &bg1_body);
        let bg2 = elem(&[0xa0], &elem(&[0xa1], &opus_20ms_block(1)));
        let mut cluster_body = bg1;
        cluster_body.extend_from_slice(&bg2);
        let seg = elem(
            &[0x18, 0x53, 0x80, 0x67],
            &elem(&[0x1f, 0x43, 0xb6, 0x75], &cluster_body),
        );
        let len = seg.len() as u64;
        let (blocks, frames) = index_opus_blocks(&mut Cursor::new(seg), 1, len, 100).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].start, 0);
        assert_eq!(blocks[0].trim, 240);
        assert_eq!(blocks[1].start, 720);
        assert_eq!(blocks[1].trim, 0);
        assert_eq!(frames, 1680);
    }

    #[test]
    fn negative_and_excessive_discard_padding_are_rejected() {
        let mut neg_body = elem(&[0xa1], &opus_20ms_block(1));
        let neg_ns: i64 = -1_000_000;
        neg_body.extend_from_slice(&elem(&[0x75, 0xa2], &neg_ns.to_be_bytes()[4..]));
        let seg = elem(
            &[0x18, 0x53, 0x80, 0x67],
            &elem(&[0x1f, 0x43, 0xb6, 0x75], &elem(&[0xa0], &neg_body)),
        );
        let len = seg.len() as u64;
        assert!(matches!(
            index_opus_blocks(&mut Cursor::new(seg), 1, len, 100),
            Err(DecodeError::Unsupported(_))
        ));

        let mut big_body = elem(&[0xa1], &opus_20ms_block(1));
        let big_ns: i64 = 25_000_000; // > 20 ms block
        big_body.extend_from_slice(&elem(&[0x75, 0xa2], &big_ns.to_be_bytes()[4..]));
        let seg2 = elem(
            &[0x18, 0x53, 0x80, 0x67],
            &elem(&[0x1f, 0x43, 0xb6, 0x75], &elem(&[0xa0], &big_body)),
        );
        let len2 = seg2.len() as u64;
        assert!(matches!(
            index_opus_blocks(&mut Cursor::new(seg2), 1, len2, 100),
            Err(DecodeError::Malformed(_))
        ));
    }

    #[test]
    fn second_segment_and_block_limit_are_enforced() {
        let block = elem(&[0xa3], &opus_20ms_block(1));
        let seg1 = elem(
            &[0x18, 0x53, 0x80, 0x67],
            &elem(&[0x1f, 0x43, 0xb6, 0x75], &block),
        );
        let mut two_segs = seg1.clone();
        two_segs.extend_from_slice(&seg1);
        let len = two_segs.len() as u64;
        let (blocks, frames) = index_opus_blocks(&mut Cursor::new(two_segs), 1, len, 100).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(frames, 960);

        let mut two_blocks = block.clone();
        two_blocks.extend_from_slice(&block);
        let seg_limited = elem(
            &[0x18, 0x53, 0x80, 0x67],
            &elem(&[0x1f, 0x43, 0xb6, 0x75], &two_blocks),
        );
        let lim_len = seg_limited.len() as u64;
        assert!(matches!(
            index_opus_blocks(&mut Cursor::new(seg_limited), 1, lim_len, 1),
            Err(DecodeError::Limit(_))
        ));
    }
}
