use super::harness::{BuilderProcHarness, temp_engine_dir, test_cfg};
use crate::engine::*;
use audivane_protocol::ipc::FollowerConfig;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

const FOLLOWER: &str = "hw:CARD=USB,DEV=0";
const SECOND_MASTER: &str = "hw:CARD=USB,DEV=1";
const REPLACEMENT: &str = "hw:CARD=audivane_test_follower_absent,DEV=0";
const RATE: u32 = 48_000;

struct AlignmentHarness {
    state: BuilderState,
    tee: tee::TeeRt,
    clock: Arc<AtomicU64>,
}

impl AlignmentHarness {
    fn new(store: clocks::ClockStore) -> Self {
        let mut cfg = test_cfg();
        // Let the cache supply the initial alignment, with no positive floor.
        cfg.quantum = audivane_protocol::ipc::MAX_QUANTUM;
        let mut state = BuilderProcHarness::new(cfg).state;
        state.followers = follower_host(Arc::clone(&state.rate_plan)).with_clock_store(store);
        let (host, tee) = tee::TeeHost::pair(2);
        state.tee = host;
        let clock = Arc::new(AtomicU64::new(0));
        let now = Arc::clone(&clock);
        let start = state.align_t0;
        state.clock = Arc::new(move || start + Duration::from_secs(now.load(Ordering::Relaxed)));
        let mut h = Self { state, tee, clock };
        h.add_idle_follower(FOLLOWER);
        h.tick(0);
        h
    }

    fn add_idle_follower(&mut self, device: &str) {
        let cfg = &mut self.state.cfg;
        cfg.outputs.followers.push(FollowerConfig::new(device));
        self.state.tee.add_follower(device, cfg).unwrap();
        self.state.followers.insert_idle(device, cfg);
        self.state.sync_followers(None);
        self.tee.poll_cmds(RATE);
    }

    fn tick(&mut self, seconds: u64) {
        self.clock.store(seconds, Ordering::Relaxed);
        self.state.tick_followers();
        self.tee.poll_cmds(RATE);
    }

    fn request_shrink(&mut self, need_ms: f64) {
        // Feed the settled need while using the real reaper and tee for the
        // command and acknowledgement. A measurement keeps the command pending.
        for seconds in 3..=33 {
            self.state
                .align
                .note_need(f64::from(seconds), Some(need_ms));
        }
        self.tee.set_measuring(true);
        self.tick(33);
        self.assert_applied(38);
    }

    fn finish_measurement(&mut self) {
        self.tee.set_measuring(false);
        self.tee.poll_cmds(RATE);
    }

    fn assert_applied(&self, ms: u32) {
        assert_eq!(self.state.tee.applied_alignment_ms(), f64::from(ms));
        assert_eq!(self.tee.delay_frames(), (ms * (RATE / 1_000)) as usize);
    }
}

fn seeded_store() -> clocks::ClockStore {
    let mut store = clocks::ClockStore::in_memory();
    store.note_alignment(&test_cfg().device, 38.0);
    store
}

#[test]
fn positive_startup_estimate_takes_priority_over_the_cache() {
    let mut alignment = follower::AlignControl::default();
    assert_eq!(alignment.floor(0.0, Some(9.0)), Some(12.0));
    assert_eq!(alignment.restore(0.0, || Some(38.0)), None);
    assert_eq!(alignment.ms, 12.0);
}

#[test]
fn shrink_to_zero_stays_applied_across_reaper_ticks() {
    let mut h = AlignmentHarness::new(seeded_store());
    h.assert_applied(38);
    h.request_shrink(-11.2);
    assert_eq!(h.state.align.pending, Some(0.0));
    assert_eq!(h.state.followers.remembered_alignment(), Some(38.0));

    h.finish_measurement();
    for seconds in 34..=42 {
        h.tick(seconds);
        h.assert_applied(0);
        assert_eq!(h.state.align.ms, 0.0);
        assert_eq!(h.state.align.pending, None);
    }
    assert_eq!(h.state.align.need_ms, -11.2);
    assert_eq!(h.state.followers.remembered_alignment(), None);
}

#[test]
fn positive_shrink_replaces_the_alignment_on_disk_after_acknowledgement() {
    let dir = temp_engine_dir("alignment_clock");
    let file = dir.join("follower-clocks.json");
    let master = test_cfg().device;
    let mut store = clocks::ClockStore::open(file.clone());
    store.note_alignment(&master, 38.0);
    assert!(store.take_save(true).unwrap().write());

    let mut h = AlignmentHarness::new(clocks::ClockStore::open(file.clone()));
    h.request_shrink(7.25);
    assert_eq!(h.state.align.pending, Some(11.0));
    assert_eq!(
        clocks::ClockStore::open(file.clone()).alignment(&master),
        Some(38.0)
    );

    h.finish_measurement();
    h.tick(34);
    h.assert_applied(11);
    assert!(h.state.followers.take_clock_save(false).unwrap().write());
    assert_eq!(
        clocks::ClockStore::open(file.clone()).alignment(&master),
        Some(11.0)
    );
    std::fs::remove_file(file).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn parking_keeps_the_surviving_alignment_and_clears_only_the_departed_readings() {
    use audivane_protocol::ipc::FollowerState as Wire;

    let mut h = AlignmentHarness::new(seeded_store());
    h.add_idle_follower(REPLACEMENT);
    h.request_shrink(7.25);
    assert_eq!(h.state.align.pending, Some(11.0));
    h.state.followers.report_test_slack(FOLLOWER, 30.75);
    h.state.followers.report_test_slack(REPLACEMENT, 1.0);
    h.state
        .followers
        .controls(REPLACEMENT)
        .unwrap()
        .set_lag_ms(9.0);

    let outgoing = h.state.cfg.clone();
    h.state.cfg.outputs.max_followers = 1;
    h.state.cfg.outputs.park_excess();
    h.state.sync_followers(Some(&outgoing));
    h.finish_measurement();
    h.assert_applied(38);
    assert_eq!(h.state.align.pending, None);
    assert!(h.state.align.need_ms.is_nan());
    assert_eq!(h.state.followers.least_slack_ms(), 30.75);
    assert!(h.state.tee.slots().get(REPLACEMENT).is_none());
    let mut edited = h.state.cfg.clone();
    edited.outputs.followers[1].trim_ms = 2.0;
    edited.outputs.followers[1].period_ms = Some(10.0);
    assert!(!builder::follower_paths_differ(&h.state.cfg, &edited));
    h.state.cfg = edited;
    let status = h.state.outputs_status();
    assert_eq!(status.followers.len(), 2);
    assert_eq!(status.followers[0].device, FOLLOWER);
    let parked = &status.followers[1];
    assert_eq!(parked.device, REPLACEMENT);
    assert_eq!(parked.state, Wire::Parked);
    assert_eq!(parked.trim_ms, 2.0);
    assert_eq!(parked.period_ms, Some(10.0));
    assert_eq!(parked.offset_ms, 0.0);
    assert_eq!(parked.level_db, None);
    assert!(parked.need_ms.is_none() && parked.error.is_none());
    assert!(parked.playable_rates.is_empty());

    // A parked tail must not cancel a survivor's next shrink.
    h.request_shrink(7.25);
    assert_eq!(h.state.align.pending, Some(11.0));
    h.state.sync_followers(None);
    assert_eq!(h.state.align.pending, Some(11.0));
    h.finish_measurement();
    h.assert_applied(11);

    let outgoing = h.state.cfg.clone();
    h.state.cfg.outputs.max_followers = 0;
    h.state.cfg.outputs.park_excess();
    h.state.sync_followers(Some(&outgoing));
    h.tee.poll_cmds(RATE);
    h.assert_applied(0);
    assert!(h.state.followers.is_empty());
    assert_eq!(
        h.state.outputs_status(),
        OutputsStatus::from_config(&h.state.cfg.outputs)
    );
}

#[test]
fn readding_the_last_follower_restores_the_same_masters_cache() {
    let mut h = AlignmentHarness::new(seeded_store());
    h.assert_applied(38);

    let outgoing = h.state.cfg.clone();
    h.state.cfg.outputs.followers.clear();
    h.state.sync_followers(Some(&outgoing));
    h.tee.poll_cmds(RATE);
    assert!(h.state.followers.is_empty());
    h.assert_applied(0);

    h.add_idle_follower(FOLLOWER);
    h.tick(1);
    h.assert_applied(38);
}

#[test]
fn yielding_the_group_commits_an_applied_shrink_and_rearms_both_delays() {
    let mut h = AlignmentHarness::new(seeded_store());
    h.request_shrink(7.25);
    h.finish_measurement();
    h.assert_applied(11);
    assert_eq!(h.state.align.pending, Some(11.0));

    h.state.comp.frames = 96;
    h.state.tee.set_comp_frames(96).unwrap();
    h.tee.poll_cmds(RATE);
    assert_eq!(h.tee.comp_frames(), 96);

    h.state.yield_follower_group();
    h.tee.poll_cmds(RATE);
    assert!(h.state.followers.is_empty());
    assert_eq!(h.state.cfg.outputs.followers.len(), 1);
    assert_eq!(h.state.followers.remembered_alignment(), Some(11.0));
    assert_eq!(h.state.align.ms, 0.0);
    assert_eq!(h.state.align.pending, None);
    assert_eq!(h.state.comp.frames, 0);
    assert_eq!(h.tee.comp_frames(), 0);
    h.assert_applied(0);

    assert!(h.state.followers.rearm());
    let cfg = &h.state.cfg;
    h.state.tee.add_follower(FOLLOWER, cfg).unwrap();
    h.state.followers.insert_idle(FOLLOWER, cfg);
    h.state.sync_followers(None);
    h.tee.poll_cmds(RATE);
    h.tick(34);
    h.assert_applied(11);
    assert_eq!(h.state.comp.tick(34.0, Some(96.0), 1024), None);
    let comp = h.state.comp.tick(45.0, Some(96.0), 1024).unwrap();
    h.state.tee.set_comp_frames(comp).unwrap();
    h.tee.poll_cmds(RATE);
    assert_eq!(h.tee.comp_frames(), 96);
}

#[test]
fn master_change_can_restore_at_nonzero_alignment_and_cancels_the_old_shrink() {
    let mut store = seeded_store();
    store.note_alignment(SECOND_MASTER, 56.0);
    let mut h = AlignmentHarness::new(store);
    h.request_shrink(-11.2);

    let outgoing = h.state.cfg.clone();
    h.state.cfg.device = SECOND_MASTER.into();
    h.state.align.forget_need();
    h.state.sync_followers(Some(&outgoing));
    h.finish_measurement();
    h.assert_applied(38);

    h.tick(34);
    h.assert_applied(56);
    assert_eq!(h.state.followers.remembered_alignment(), Some(56.0));
}

#[test]
fn master_change_records_a_committed_shrink_for_the_outgoing_master() {
    let mut store = seeded_store();
    store.note_alignment(SECOND_MASTER, 56.0);
    let mut h = AlignmentHarness::new(store);
    h.request_shrink(-11.2);
    h.finish_measurement();
    h.assert_applied(0);
    assert_eq!(h.state.align.pending, Some(0.0));

    let outgoing = h.state.cfg.clone();
    h.state.cfg.device = SECOND_MASTER.into();
    h.state.sync_followers(Some(&outgoing));
    h.tee.poll_cmds(RATE);
    h.assert_applied(0);
    assert_eq!(h.state.align.ms, 0.0);
    assert_eq!(h.state.followers.remembered_alignment(), Some(56.0));
    h.tick(34);
    h.assert_applied(56);

    let second = std::mem::replace(&mut h.state.cfg, outgoing);
    h.state.sync_followers(Some(&second));
    assert_eq!(h.state.followers.remembered_alignment(), None);
}

#[test]
fn removing_the_last_follower_records_a_committed_shrink_before_the_tee_reset() {
    let mut h = AlignmentHarness::new(seeded_store());
    h.request_shrink(7.25);
    h.finish_measurement();
    h.assert_applied(11);

    h.state.cfg.outputs.followers.clear();
    h.state.remove_follower(FOLLOWER).unwrap();
    h.tee.poll_cmds(RATE);
    h.assert_applied(0);
    assert_eq!(h.state.followers.remembered_alignment(), Some(11.0));

    h.add_idle_follower(FOLLOWER);
    h.tick(34);
    h.assert_applied(11);
}

#[test]
fn replacing_the_only_follower_in_one_edit_starts_from_the_tee_reset() {
    let mut h = AlignmentHarness::new(seeded_store());
    h.assert_applied(38);
    let outgoing = h.state.cfg.clone();
    h.state.cfg.outputs.followers = vec![FollowerConfig::new(REPLACEMENT)];
    h.state.sync_followers(Some(&outgoing));
    h.tee.poll_cmds(RATE);
    h.assert_applied(0);
    assert_eq!(h.state.align.ms, 0.0);
    assert!(h.state.followers.contains(REPLACEMENT));

    h.tick(1);
    h.assert_applied(38);
}

#[test]
fn adding_a_follower_cancels_a_pending_shrink_even_when_the_floor_does_not_raise() {
    let mut h = AlignmentHarness::new(seeded_store());
    h.request_shrink(-11.2);
    assert_eq!(h.state.align.pending, Some(0.0));

    let outgoing = h.state.cfg.clone();
    h.state.cfg.quantum = 1024;
    let mut added = FollowerConfig::new(REPLACEMENT);
    added.period_ms = Some(10.0);
    h.state.cfg.outputs.followers.push(added);
    h.state.sync_followers(Some(&outgoing));

    // The estimate is below the 38 ms already applied. The floor sends no
    // command of its own, so the edit must have invalidated the ticket.
    assert_eq!(h.state.align.pending, None);
    h.finish_measurement();
    h.assert_applied(38);
}

#[test]
fn loss_holds_pending_and_new_shrinks_while_another_follower_plays() {
    let mut h = AlignmentHarness::new(seeded_store());
    h.add_idle_follower(REPLACEMENT);
    h.request_shrink(7.25);
    h.state.followers.report_test_slack(REPLACEMENT, 30.75);
    h.state
        .followers
        .set_test_state(FOLLOWER, follower::FollowerState::Lost);

    h.tick(34);
    assert_eq!(h.state.align.pending, None);
    h.finish_measurement();
    for seconds in 35..=68 {
        h.tick(seconds);
        h.assert_applied(38);
        assert_eq!(h.state.align.pending, None);
    }
    h.state
        .followers
        .set_test_state(FOLLOWER, follower::FollowerState::Opening);
    h.tick(69);
    h.assert_applied(38);
    assert_eq!(h.state.align.pending, None);
    assert_eq!(h.state.followers.remembered_alignment(), Some(38.0));
}

#[test]
fn lost_follower_keeps_its_saved_alignment_if_the_shrink_wins_the_race() {
    let mut h = AlignmentHarness::new(seeded_store());
    h.request_shrink(7.25);
    h.state
        .followers
        .set_test_state(FOLLOWER, follower::FollowerState::Lost);
    h.finish_measurement();
    h.assert_applied(11);

    h.tick(34);
    assert_eq!(h.state.align.ms, 11.0);
    assert_eq!(h.state.followers.remembered_alignment(), Some(38.0));

    h.state.followers.report_test_slack(FOLLOWER, 20.0);
    h.state.followers.report_device_rejoin(FOLLOWER);
    h.tick(35);
    h.assert_applied(38);
}

#[test]
fn reopening_after_device_loss_rearms_the_saved_alignment_once() {
    let mut h = AlignmentHarness::new(seeded_store());
    h.state.followers.note_alignment(56.0);
    h.tick(1);
    h.assert_applied(38);

    h.state.followers.report_device_rejoin(FOLLOWER);
    h.tick(2);
    h.assert_applied(56);

    h.state.followers.note_alignment(74.0);
    h.tick(3);
    h.assert_applied(56);
}

#[test]
fn a_failed_clock_snapshot_keeps_the_latest_state_for_retry() {
    let dir = temp_engine_dir("alignment_clock_retry");
    let parent = dir.join("parent");
    std::fs::write(&parent, "blocks the clock directory").unwrap();
    let file = parent.join("follower-clocks.json");
    let master = test_cfg().device;
    let mut store = clocks::ClockStore::open(file.clone());
    store.note_alignment(&master, 38.0);
    assert!(!store.take_save(true).unwrap().write());
    store.retry_save();
    assert!(store.take_save(false).is_none());

    std::fs::remove_file(&parent).unwrap();
    assert!(store.take_save(true).unwrap().write());
    assert_eq!(
        clocks::ClockStore::open(file).alignment(&master),
        Some(38.0)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fewer_master_periods_raise_the_alignment_floor_with_the_same_follower_buffer() {
    let mut h = AlignmentHarness::new(clocks::ClockStore::in_memory());
    h.state.cfg.quantum = 256;
    let period_ms = 256.0 * 1e3 / f64::from(RATE);
    let expected = |periods| {
        let lead = follower::master_lead_ms(period_ms, periods);
        // The default 5 ms follower request rounds to 256 frames at 48 kHz.
        follower::shrunk_alignment_ms(follower::expected_need_ms(period_ms, 3, lead)).unwrap()
    };
    h.state.floor_alignment(0.0);
    h.tee.poll_cmds(RATE);
    h.assert_applied(expected(3) as u32);

    let old = h.state.cfg.clone();
    h.state.cfg.alsa_periods = 2;
    assert!(builder::follower_paths_differ(&old, &h.state.cfg));
    h.state.invalidate_follower_need();
    h.state.floor_alignment(1.0);
    h.tee.poll_cmds(RATE);
    h.assert_applied(expected(2) as u32);
}

#[test]
fn rounded_down_master_buffer_raises_the_floor_at_the_negotiated_dac_rate() {
    let mut h = AlignmentHarness::new(clocks::ClockStore::in_memory());
    h.state.cfg.quantum = 256;
    h.state.cfg.alsa_periods = 3;
    h.state.landing.ratio = RateRatio::integer(2);
    // At 96 kHz ALSA returns 2.25 periods instead of three. After the
    // wake and late-cycle allowance, 384 DAC frames give 4 ms of lead.
    h.state.landing.key = Some(NegotiatedKey {
        graph_rate: RATE,
        period_out: Some(512),
        buffer_out: Some(1152),
        rates: None,
        refused: Rungs::EMPTY,
        transient: Rungs::EMPTY,
        generation: 0,
        session: 0,
    });
    let expected = |lead| {
        let need = follower::expected_need_ms(256.0 * 1e3 / f64::from(RATE), 3, lead);
        follower::shrunk_alignment_ms(need).unwrap() as u32
    };
    h.state.floor_alignment(0.0);
    h.tee.poll_cmds(RATE);
    h.assert_applied(expected(4.0));

    h.state.awaiting_output = true;
    h.state.landing.key = None;
    h.state.floor_alignment(1.0);
    h.tee.poll_cmds(RATE);
    h.assert_applied(expected(0.0));
}
