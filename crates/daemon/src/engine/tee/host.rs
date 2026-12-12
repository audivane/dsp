//! The control side of the tee: builds rings and the delay line off the RT
//! thread, keeps the per-device slots, and frees what the RT side retires.

use super::align::AlignDelay;
use super::limits::{MAX_ALIGN_MS, MAX_GRAPH_RATE, MAX_LEAD_MS, max_align_frames, max_comp_frames};
use super::ring::{TeeReader, TeeWriter, ring_frames, tee_ring};
use super::rt::{
    DelayChanges, Output, QUEUE_LEN, SHRINK_ACCEPTED, TeeCmd, TeeRetired, TeeRt, TeeShared,
    Topology,
};
use audivane_protocol::ipc::EngineConfig;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

/// A follower's per-device slot (control side).
pub struct FollowerSlot {
    /// Each attachment gets a new ID, even on the same device.
    id: u64,
    /// A fresh writer until its first publication. Removing the slot
    /// before publication drops the unsent writer here on control.
    writer: Option<Box<TeeWriter>>,
    /// The follower's end of the tee until its thread takes it.
    pub reader: Option<TeeReader>,
}

/// Every follower, keyed by device.
#[derive(Default)]
pub struct FollowerSlots {
    by_device: BTreeMap<String, FollowerSlot>,
}

impl FollowerSlots {
    pub fn len(&self) -> usize {
        self.by_device.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_device.is_empty()
    }

    pub fn get(&self, device: &str) -> Option<&FollowerSlot> {
        self.by_device.get(device)
    }

    pub fn get_mut(&mut self, device: &str) -> Option<&mut FollowerSlot> {
        self.by_device.get_mut(device)
    }

    pub fn devices(&self) -> impl Iterator<Item = &str> {
        self.by_device.keys().map(String::as_str)
    }
}

/// The control side of the tee: builds rings and the delay line off the
/// RT thread, keeps the per-device slots, and frees what the RT side
/// retires.
pub struct TeeHost {
    tx: Option<rtrb::Producer<TeeCmd>>,
    recycle: Option<rtrb::Consumer<TeeRetired>>,
    channels: usize,
    shared: TeeShared,
    slots: FollowerSlots,
    next_id: u64,
    batch_depth: usize,
    topology_dirty: bool,
    /// Whether the last topology in FIFO order needs a delay line.
    submitted_active: bool,
    pending: DelayChanges,
    delay_reset: u64,
    next_shrink_ticket: u64,
    shrink: Option<(u64, f64)>,
}

impl TeeHost {
    /// A host whose commands go nowhere (tests, and no tee).
    pub fn detached() -> Self {
        Self {
            tx: None,
            recycle: None,
            channels: 2,
            shared: TeeShared::default(),
            slots: FollowerSlots::default(),
            next_id: 0,
            batch_depth: 0,
            topology_dirty: false,
            submitted_active: false,
            pending: DelayChanges::default(),
            delay_reset: 0,
            next_shrink_ticket: 1,
            shrink: None,
        }
    }

    /// A host and the processor's slot it drives, for `channels` channels.
    pub fn pair(channels: usize) -> (Self, TeeRt) {
        let (tx, rx) = rtrb::RingBuffer::new(QUEUE_LEN);
        let (rtx, rrx) = rtrb::RingBuffer::new(QUEUE_LEN);
        let host = Self {
            tx: Some(tx),
            recycle: Some(rrx),
            channels: channels.max(1),
            ..Self::detached()
        };
        let rt = TeeRt::new(rx, rtx, host.shared.clone());
        (host, rt)
    }

    pub fn shared(&self) -> &TeeShared {
        &self.shared
    }

    pub fn slots(&self) -> &FollowerSlots {
        &self.slots
    }

    pub fn slots_mut(&mut self) -> &mut FollowerSlots {
        &mut self.slots
    }

    /// Publish the whole group and its starting alignment together.
    pub(crate) fn begin_batch(&mut self) {
        self.batch_depth += 1;
    }

    pub(crate) fn end_batch(&mut self) {
        self.batch_depth -= 1;
        self.flush();
    }

    /// Whether the idle driver needs waking to consume queued changes.
    pub fn has_pending_commands(&self) -> bool {
        self.tx.as_ref().is_some_and(|tx| {
            self.topology_dirty || !self.pending.is_empty() || tx.slots() < tx.buffer().capacity()
        })
    }

    fn flush(&mut self) {
        if self.batch_depth != 0 || (!self.topology_dirty && self.pending.is_empty()) {
            return;
        }
        let Some(tx) = &mut self.tx else {
            return;
        };
        // Reserve before taking any writers. While full, edits coalesce in
        // the slots and pending controls relative to the last submission.
        let Ok(entry) = tx.write_chunk_uninit(1) else {
            return;
        };
        let topology = self.topology_dirty.then(|| {
            let mut rows: Box<[_]> = self
                .slots
                .by_device
                .values_mut()
                .map(|slot| Output {
                    id: slot.id,
                    writer: slot.writer.take(),
                })
                .collect();
            rows.sort_unstable_by_key(|row| row.id);
            let delay = (!self.submitted_active && !rows.is_empty()).then(|| {
                Box::new(AlignDelay::new(
                    self.channels,
                    max_align_frames(MAX_GRAPH_RATE) + max_comp_frames(MAX_GRAPH_RATE),
                ))
            });
            self.submitted_active = !rows.is_empty();
            self.topology_dirty = false;
            Topology {
                outputs: rows,
                delay,
            }
        });
        entry.fill_from_iter([TeeCmd {
            topology,
            changes: std::mem::take(&mut self.pending),
        }]);
    }

    fn drain_retired(&mut self) -> usize {
        let mut n = 0;
        if let Some(rx) = self.recycle.as_mut() {
            while let Ok(r) = rx.pop() {
                drop(r);
                n += 1;
            }
        }
        n
    }

    /// Free retired storage and retry even a final, empty topology.
    pub fn reap(&mut self) -> usize {
        let n = self.drain_retired();
        self.flush();
        n
    }

    /// Add a fresh ring. The follower host owns the chain config.
    pub fn add_follower(&mut self, device: &str, _master: &EngineConfig) -> Result<(), String> {
        self.drain_retired();
        if self.slots.get(device).is_some() {
            return Err(format!("{device} is a follower already"));
        }
        let id = self.next_id;
        self.next_id += 1;
        let (writer, reader) = tee_ring(self.channels, ring_frames());
        self.slots.by_device.insert(
            device.to_string(),
            FollowerSlot {
                id,
                writer: Some(Box::new(writer)),
                reader: Some(reader),
            },
        );
        self.topology_dirty = true;
        self.flush();
        Ok(())
    }

    /// Remove the follower on `device` (and the delay line with the last).
    pub fn remove_follower(&mut self, device: &str) -> Result<(), String> {
        self.drain_retired();
        if self.slots.by_device.remove(device).is_none() {
            return Ok(());
        }
        self.topology_dirty = true;
        if self.slots.is_empty() {
            self.take_shrink(true);
            self.delay_reset = self.delay_reset.wrapping_add(1);
            self.pending = DelayChanges {
                reset: true,
                align_ms: Some(0.0),
                comp_frames: Some(0),
                shrink: None,
            };
        }
        self.flush();
        Ok(())
    }

    /// Changes when removal of the last follower queues an alignment reset.
    pub fn delay_reset(&self) -> u64 {
        self.delay_reset
    }

    /// How long the master holds speed commands back, ms
    /// ([`TeeShared::command_lead_ms`]).
    pub fn set_command_lead_ms(&self, ms: f64) {
        let ms = if ms.is_finite() {
            ms.clamp(0.0, MAX_LEAD_MS)
        } else {
            0.0
        };
        self.shared
            .command_lead_ms
            .store(ms.to_bits(), Ordering::Relaxed);
    }

    /// The master's alignment delay, ms. Returns what applies: at most
    /// [`MAX_ALIGN_MS`] (a follower that needs more plays unaligned) and 0
    /// without followers.
    pub fn set_alignment_ms(&mut self, ms: f64) -> Result<f64, String> {
        let ms = if self.slots.is_empty() || !ms.is_finite() {
            0.0
        } else {
            ms.clamp(0.0, MAX_ALIGN_MS)
        };
        self.take_shrink(true);
        self.pending.align_ms = Some(ms);
        self.flush();
        Ok(ms)
    }

    /// Shrink the master's alignment delay to `ms` at the next silence
    /// while holding the old delay during playback. A later
    /// [`Self::set_alignment_ms`] drops it.
    pub fn shrink_alignment_ms(&mut self, ms: f64) -> Result<(), String> {
        let ms = if !self.slots.is_empty() && ms.is_finite() {
            ms.clamp(0.0, MAX_ALIGN_MS)
        } else {
            return Ok(());
        };
        let ticket = self.next_shrink_ticket;
        self.next_shrink_ticket = if ticket + 1 == SHRINK_ACCEPTED {
            1
        } else {
            ticket + 1
        };
        self.shrink = Some((ticket, ms));
        self.shared.shrink_ticket.store(ticket, Ordering::Release);
        self.pending.shrink = self.shrink;
        self.flush();
        Ok(())
    }

    /// Take a committed shrink, or on a lifecycle change cancel it if RT
    /// has yet to commit. The atomic swap and RT's claim decide which won.
    pub fn take_shrink(&mut self, cancel: bool) -> Option<f64> {
        let (ticket, ms) = self.shrink?;
        let state = if cancel {
            self.shared.shrink_ticket.swap(0, Ordering::AcqRel)
        } else {
            self.shared.shrink_ticket.load(Ordering::Acquire)
        };
        let accepted = state == (ticket | SHRINK_ACCEPTED);
        if accepted || cancel {
            self.shrink = None;
            self.pending.shrink = None;
        }
        accepted.then_some(ms)
    }

    /// The alignment the RT side applies, ms (0 before its first).
    pub fn applied_alignment_ms(&self) -> f64 {
        f64::from_bits(self.shared.align_ms.load(Ordering::Relaxed))
    }

    /// The master's chain compensation, graph frames (0 without followers).
    pub fn set_comp_frames(&mut self, frames: usize) -> Result<(), String> {
        self.pending.comp_frames = Some(if self.slots.is_empty() { 0 } else { frames });
        self.flush();
        Ok(())
    }

    /// Reclaim old rings before the follower host rebuilds its chains.
    pub fn master_config_changed(&mut self, _master: &EngineConfig) {
        self.drain_retired();
    }
}
