//! The control side of the tee: builds rings and the delay line off the RT
//! thread, keeps the per-device slots, and frees what the RT side retires.

use super::align::AlignDelay;
use super::limits::{
    MAX_ALIGN_MS, MAX_FOLLOWERS, MAX_GRAPH_RATE, MAX_LEAD_MS, max_align_frames, max_comp_frames,
};
use super::ring::{TeeReader, ring_frames, tee_ring};
use super::rt::{TeeCmd, TeeRetired, TeeRt, TeeShared};
use audivane_protocol::ipc::EngineConfig;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

/// A follower's per-device slot (control side).
pub struct FollowerSlot {
    /// Index of its ring in the processor (`< MAX_FOLLOWERS`).
    pub slot: usize,
    /// The config its chain instance is built from (v1: the master's).
    pub chain_config: EngineConfig,
    /// Its end of the tee, until its thread takes it (step 4).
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

    /// Refill every slot from the master's config (v1):
    /// a chain edit applies to the master and every follower.
    pub fn fill_from_master(&mut self, master: &EngineConfig) {
        for s in self.by_device.values_mut() {
            s.chain_config = master.clone();
        }
    }

    fn free_slot(&self) -> Option<usize> {
        (0..MAX_FOLLOWERS).find(|i| self.by_device.values().all(|s| s.slot != *i))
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
    delay_installed: bool,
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
            delay_installed: false,
        }
    }

    /// A host and the processor's slot it drives, for `channels` channels.
    pub fn pair(channels: usize) -> (Self, TeeRt) {
        let (tx, rx) = rtrb::RingBuffer::new(16);
        let (rtx, rrx) = rtrb::RingBuffer::new(16);
        let shared = TeeShared::default();
        let rt = TeeRt::new(rx, rtx, shared.clone());
        (
            Self {
                tx: Some(tx),
                recycle: Some(rrx),
                channels: channels.max(1),
                shared,
                slots: FollowerSlots::default(),
                delay_installed: false,
            },
            rt,
        )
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

    fn send(&mut self, cmd: TeeCmd) -> Result<(), String> {
        match self.tx.as_mut() {
            Some(tx) => tx
                .push(cmd)
                .map_err(|_| "tee command queue full".to_string()),
            None => Ok(()),
        }
    }

    /// Free what the RT side retired.
    pub fn reap(&mut self) -> usize {
        let mut n = 0;
        if let Some(rx) = self.recycle.as_mut() {
            while let Ok(r) = rx.pop() {
                drop(r);
                n += 1;
            }
        }
        n
    }

    /// Add a follower on `device` with its chain config slot filled from
    /// `master`: its ring goes to the processor (and the delay line with the
    /// first follower).
    pub fn add_follower(&mut self, device: &str, master: &EngineConfig) -> Result<(), String> {
        self.reap();
        if self.slots.get(device).is_some() {
            return Err(format!("{device} is a follower already"));
        }
        let slot = self
            .slots
            .free_slot()
            .ok_or_else(|| format!("at most {MAX_FOLLOWERS} followers"))?;
        if !self.delay_installed {
            let d = Box::new(AlignDelay::new(
                self.channels,
                max_align_frames(MAX_GRAPH_RATE) + max_comp_frames(MAX_GRAPH_RATE),
            ));
            self.send(TeeCmd::InstallDelay(d))?;
            self.delay_installed = true;
        }
        let (writer, reader) = tee_ring(self.channels, ring_frames());
        self.send(TeeCmd::Attach {
            slot,
            writer: Box::new(writer),
        })?;
        self.slots.by_device.insert(
            device.to_string(),
            FollowerSlot {
                slot,
                chain_config: master.clone(),
                reader: Some(reader),
            },
        );
        Ok(())
    }

    /// Remove the follower on `device` (and the delay line with the last).
    pub fn remove_follower(&mut self, device: &str) -> Result<(), String> {
        self.reap();
        let Some(s) = self.slots.by_device.remove(device) else {
            return Ok(());
        };
        self.send(TeeCmd::Detach { slot: s.slot })?;
        if self.slots.is_empty() && self.delay_installed {
            self.send(TeeCmd::SetAlign {
                ms: 0.0,
                quiet: false,
            })?;
            self.send(TeeCmd::SetComp { frames: 0 })?;
            self.send(TeeCmd::RemoveDelay)?;
            self.delay_installed = false;
        }
        Ok(())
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
        self.send(TeeCmd::SetAlign { ms, quiet: false })?;
        Ok(ms)
    }

    /// Shrink the master's alignment delay to `ms` at the next silence
    /// ([`TeeCmd::SetAlign`] `quiet`): it holds while anything plays. A
    /// later [`Self::set_alignment_ms`] drops it.
    pub fn shrink_alignment_ms(&mut self, ms: f64) -> Result<(), String> {
        let ms = if ms.is_finite() {
            ms.clamp(0.0, MAX_ALIGN_MS)
        } else {
            return Ok(());
        };
        self.send(TeeCmd::SetAlign { ms, quiet: true })
    }

    /// The alignment the RT side applies, ms (0 before its first).
    pub fn applied_alignment_ms(&self) -> f64 {
        f64::from_bits(self.shared.align_ms.load(Ordering::Relaxed))
    }

    /// The master's chain compensation, graph frames ([`TeeCmd::SetComp`];
    /// 0 without followers).
    pub fn set_comp_frames(&mut self, frames: usize) -> Result<(), String> {
        let frames = if self.slots.is_empty() { 0 } else { frames };
        self.send(TeeCmd::SetComp { frames })
    }

    /// A chain edit: every follower's slot follows the master (v1).
    pub fn master_config_changed(&mut self, master: &EngineConfig) {
        self.slots.fill_from_master(master);
    }
}
