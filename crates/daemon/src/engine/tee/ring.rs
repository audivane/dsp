//! The tee ring: each follower's single-producer, single-consumer ring of
//! the source frames, with their source index.

use super::limits::{MAX_BLOCK_FRAMES, MAX_GRAPH_RATE, MAX_LAG_MS, max_align_frames, ms_frames};

/// Discontinuities a tee ring can flag before its reader catches up.
const MARKS: usize = 64;

/// Frames a follower's ring holds: the largest alignment and lateness, a
/// master block and four follower periods of 8192, at [`MAX_GRAPH_RATE`]
/// for the alignment and the lateness (fixed at construction).
pub fn ring_frames() -> usize {
    max_align_frames(MAX_GRAPH_RATE)
        + ms_frames(MAX_LAG_MS, MAX_GRAPH_RATE)
        + MAX_BLOCK_FRAMES
        + 4 * 8192
}

// ---------------------------------------------------------------------------
// The tee ring.

/// Where the reader's index jumps: the frame `at` of the sample stream
/// carries source index `index`.
#[derive(Clone, Copy, Debug)]
struct TeeMark {
    at: u64,
    index: u64,
}

/// The master's end of a follower's ring (RT, the processor).
pub struct TeeWriter {
    samples: rtrb::Producer<f64>,
    marks: rtrb::Producer<TeeMark>,
    channels: usize,
    /// Frames pushed into the sample stream.
    written: u64,
    /// The index the next frame carries when it follows on (`None`: the
    /// next write starts with a mark).
    next_index: Option<u64>,
}

/// The follower's end of its ring.
pub struct TeeReader {
    samples: rtrb::Consumer<f64>,
    marks: rtrb::Consumer<TeeMark>,
    channels: usize,
    /// Frames taken from the sample stream.
    read: u64,
    /// The index of the next frame (`None` before the first mark).
    index: Option<u64>,
    /// A gap was crossed and not yet reported with frames.
    gap: bool,
}

/// One read from a tee ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TeeChunk {
    /// The source index of the first frame read.
    pub index: u64,
    /// Frames read (contiguous source frames).
    pub frames: usize,
    /// Frames were dropped before these (the follower resyncs by index).
    pub gap: bool,
}

/// A ring for `channels` channels holding `frames` source frames
/// (allocates: off the RT thread).
pub fn tee_ring(channels: usize, frames: usize) -> (TeeWriter, TeeReader) {
    let channels = channels.max(1);
    let (sp, sc) = rtrb::RingBuffer::new(frames.max(1) * channels);
    let (mp, mc) = rtrb::RingBuffer::new(MARKS);
    (
        TeeWriter {
            samples: sp,
            marks: mp,
            channels,
            written: 0,
            next_index: None,
        },
        TeeReader {
            samples: sc,
            marks: mc,
            channels,
            read: 0,
            index: None,
            gap: false,
        },
    )
}

impl TeeWriter {
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Append `block` (interleaved, this ring's channel count) carrying
    /// source indices from `index`. Never waits: when the ring has no room
    /// for the whole block, the block is dropped. Returns whether it was written.
    pub fn write(&mut self, index: u64, block: &[f32]) -> bool {
        let ch = self.channels;
        let frames = block.len() / ch;
        if frames == 0 {
            return true;
        }
        let need_mark = self.next_index != Some(index);
        if self.samples.slots() < frames * ch || (need_mark && self.marks.slots() == 0) {
            self.next_index = None;
            return false;
        }
        if need_mark {
            // The mark goes first: a reader that sees these frames sees it.
            let _ = self.marks.push(TeeMark {
                at: self.written,
                index,
            });
        }
        if let Ok(chunk) = self.samples.write_chunk_uninit(frames * ch) {
            chunk.fill_from_iter(block[..frames * ch].iter().map(|&x| f64::from(x)));
        }
        self.written += frames as u64;
        self.next_index = Some(index + frames as u64);
        true
    }
}

impl TeeReader {
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Frames waiting in the ring.
    pub fn available(&self) -> usize {
        self.samples.slots() / self.channels
    }

    /// Take the marks due at the reader's position.
    fn take_marks(&mut self) {
        while let Ok(m) = self.marks.peek() {
            if m.at != self.read {
                break;
            }
            let m = *m;
            let _ = self.marks.pop();
            if self.index.is_some_and(|i| i != m.index) {
                self.gap = true;
            }
            self.index = Some(m.index);
        }
    }

    /// Read up to `out[c].len()` contiguous source frames into the planar
    /// `out` (one slice per channel, at least this ring's channel count;
    /// the shortest sets the count). `None` when nothing is waiting.
    pub fn read(&mut self, out: &mut [&mut [f64]]) -> Option<TeeChunk> {
        let ch = self.channels;
        if out.len() < ch {
            return None;
        }
        // The samples first, then the marks: a mark is pushed before its
        // frames, so every mark among the frames seen is seen too.
        let avail = self.samples.slots() / ch;
        self.take_marks();
        let index = self.index?;
        let mut frames = avail.min(out[..ch].iter().map(|o| o.len()).min().unwrap_or(0));
        if let Ok(m) = self.marks.peek() {
            frames = frames.min((m.at - self.read) as usize);
        }
        if frames == 0 {
            return None;
        }
        let chunk = self.samples.read_chunk(frames * ch).ok()?;
        let (a, b) = chunk.as_slices();
        for (i, &x) in a.iter().chain(b.iter()).enumerate() {
            out[i % ch][i / ch] = x;
        }
        chunk.commit_all();
        self.read += frames as u64;
        self.index = Some(index + frames as u64);
        let gap = std::mem::take(&mut self.gap);
        Some(TeeChunk { index, frames, gap })
    }
}
