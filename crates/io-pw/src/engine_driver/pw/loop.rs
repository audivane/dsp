//! PipeWire thread: main loop, startup sync, teardown and reconnect.

use super::super::{EngineDriverConfig, PwMsg, SendRawStream, SharedEngineState, scaled_quantum};
use super::session::{OnCoreDoneCb, PwSession, clear_graph_state};
use crate::clock::EventFd;
use crate::error::{PwError, Result};
use pipewire as pw;
use pw::spa::utils::result::AsyncSeq;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

enum TeardownAction {
    Disconnect {
        ack_tx: mpsc::SyncSender<Result<()>>,
    },
    Reconnect {
        config: Box<EngineDriverConfig>,
        last_rate: u32,
        dsp_prod: rtrb::Producer<f32>,
        direct_prod: rtrb::Producer<f32>,
        reply_tx: mpsc::SyncSender<Result<SendRawStream>>,
    },
    ReconnectTimedOut {
        reply_tx: mpsc::SyncSender<Result<SendRawStream>>,
    },
    Stop,
}

struct PendingTeardown {
    session: PwSession,
    sync_seq: Option<AsyncSeq>,
    acknowledged: bool,
    action: TeardownAction,
}

struct PendingReconnectSync {
    raw: SendRawStream,
    reply_tx: mpsc::SyncSender<Result<SendRawStream>>,
}

struct PwLoopState {
    session: Option<PwSession>,
    teardown: Option<PendingTeardown>,
    reconnect_sync: Option<PendingReconnectSync>,
    deadline: Option<Instant>,
}

impl PwLoopState {
    fn wait_for_teardown(
        &mut self,
        session: PwSession,
        sync_seq: Option<AsyncSeq>,
        action: TeardownAction,
    ) {
        // A failed sync call can precede delivery of the core error.
        let wait = if sync_seq.is_some() { 600 } else { 100 };
        self.teardown = Some(PendingTeardown {
            session,
            sync_seq,
            acknowledged: false,
            action,
        });
        self.deadline = Some(Instant::now() + Duration::from_millis(wait));
    }

    fn reconnect_timeout_teardown(&mut self) -> Option<&mut PendingTeardown> {
        self.teardown
            .as_mut()
            .filter(|td| matches!(td.action, TeardownAction::ReconnectTimedOut { .. }))
    }
}

impl PendingTeardown {
    fn supersede_reconnect_timeout(&mut self, action: TeardownAction) {
        // The fences still apply when another command arrives during cleanup.
        if let TeardownAction::ReconnectTimedOut { reply_tx } =
            std::mem::replace(&mut self.action, action)
        {
            let _ = reply_tx.send(Err(connection_lost()));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_pw_loop(
    config: EngineDriverConfig,
    init_rate: u32,
    init_quantum: u32,
    shared: Arc<SharedEngineState>,
    cmd_efd: Arc<EventFd>,
    data_efd: Arc<EventFd>,
    _ctrl_efd: Arc<EventFd>,
    dsp_prod: rtrb::Producer<f32>,
    direct_prod: rtrb::Producer<f32>,
    pw_rx: pw::channel::Receiver<PwMsg>,
    ready_tx: mpsc::SyncSender<Result<SendRawStream>>,
) {
    pw::init();

    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => {
            let _ = ready_tx.send(Err(PwError::PipeWire(e)));
            return;
        }
    };

    let state: Rc<RefCell<PwLoopState>> = Rc::new(RefCell::new(PwLoopState {
        session: None,
        teardown: None,
        reconnect_sync: None,
        deadline: None,
    }));

    let on_core_done: OnCoreDoneCb = Rc::new({
        let state = Rc::downgrade(&state);
        move |seq| {
            if let Some(state) = state.upgrade()
                && let Some(td) = state.borrow_mut().teardown.as_mut()
                && !td.session.is_dead()
                && td.sync_seq == Some(seq)
            {
                td.acknowledged = true;
            }
        }
    });

    let _fallback_timer = mainloop.loop_().add_timer({
        let st_rc = Rc::clone(&state);
        let mainloop = mainloop.clone();
        let on_done = Rc::clone(&on_core_done);
        let shared = Arc::clone(&shared);
        let cmd_efd = Arc::clone(&cmd_efd);
        let data_efd = Arc::clone(&data_efd);
        move |_exp| {
            on_fallback_timer(&st_rc, &mainloop, &on_done, &shared, &cmd_efd, &data_efd);
        }
    });
    let _ = _fallback_timer.update_timer(
        Some(Duration::from_millis(100)),
        Some(Duration::from_millis(100)),
    );

    let (init_session, raw_stream) = match PwSession::create(
        &mainloop,
        &config,
        init_rate,
        init_quantum,
        &shared,
        &cmd_efd,
        &data_efd,
        dsp_prod,
        direct_prod,
        Rc::clone(&on_core_done),
    ) {
        Ok(v) => v,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    state.borrow_mut().session = Some(init_session);

    wait_initial_sync(&state, &mainloop);
    if state
        .borrow()
        .session
        .as_ref()
        .is_some_and(|sess| sess.is_dead())
    {
        let _ = ready_tx.send(Err(connection_lost()));
        return;
    }
    let _ = ready_tx.send(Ok(raw_stream));

    let _rx_guard = pw_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let st_rc = Rc::clone(&state);
        let shared = Arc::clone(&shared);
        let cmd_efd = Arc::clone(&cmd_efd);
        let data_efd = Arc::clone(&data_efd);
        let on_done = Rc::clone(&on_core_done);
        move |msg| {
            handle_pw_msg(
                msg, &st_rc, &mainloop, &on_done, &shared, &cmd_efd, &data_efd,
            );
        }
    });

    mainloop.run();

    shutdown(&state);
}

// ------------------------------------------------------ PipeWire loop phases

/// Finish a session's teardown and do what it was for.
fn complete_teardown(
    st_rc: &Rc<RefCell<PwLoopState>>,
    mainloop: &pw::main_loop::MainLoopRc,
    on_done: &OnCoreDoneCb,
    timed_out: bool,
    shared: &Arc<SharedEngineState>,
    cmd_efd: &Arc<EventFd>,
    data_efd: &Arc<EventFd>,
) {
    let taken = {
        let mut st = st_rc.borrow_mut();
        st.deadline = None;
        st.teardown.take()
    };
    let Some(td) = taken else {
        return;
    };
    let dead = td.session.is_dead();
    if timed_out && !dead {
        log::error!(
            "PipeWire teardown sync timed out; preserving settings-restore.json for crash recovery"
        );
    }
    td.session.finish_teardown(!timed_out);
    match td.action {
        TeardownAction::Disconnect { ack_tx } => {
            let res = if timed_out && !dead {
                Err(PwError::Init(
                    "PipeWire teardown acknowledgement timed out".into(),
                ))
            } else {
                Ok(())
            };
            let _ = ack_tx.send(res);
        }
        TeardownAction::Reconnect {
            config,
            last_rate,
            dsp_prod,
            direct_prod,
            reply_tx,
        } => create_session_and_reply(
            st_rc,
            mainloop,
            on_done,
            shared,
            cmd_efd,
            data_efd,
            config,
            last_rate,
            dsp_prod,
            direct_prod,
            reply_tx,
        ),
        TeardownAction::ReconnectTimedOut { reply_tx } => {
            let _ = reply_tx.send(Err(PwError::Init(
                "PipeWire reconnect did not register both sinks".into(),
            )));
        }
        TeardownAction::Stop => {
            mainloop.quit();
        }
    }
}

/// The 100 ms timer: poll the rate recheck, and finish what a deadline
/// holds up.
#[allow(clippy::too_many_arguments)]
fn on_fallback_timer(
    st_rc: &Rc<RefCell<PwLoopState>>,
    mainloop: &pw::main_loop::MainLoopRc,
    on_done: &OnCoreDoneCb,
    shared: &Arc<SharedEngineState>,
    cmd_efd: &Arc<EventFd>,
    data_efd: &Arc<EventFd>,
) {
    let mut st = st_rc.borrow_mut();
    let expired = st.deadline.is_some_and(|d| Instant::now() >= d);
    if let Some(td) = st.teardown.as_ref() {
        // A settings proxy bound during teardown can deliver its snapshot
        // and enqueue recovery writes after the teardown sync was sent.
        let acknowledged = td.acknowledged && !td.session.has_pending_startup_sync();
        if acknowledged || td.session.is_dead() || expired {
            drop(st);
            complete_teardown(
                st_rc,
                mainloop,
                on_done,
                !acknowledged,
                shared,
                cmd_efd,
                data_efd,
            );
            return;
        }
    }
    if let Some(sess) = st.session.as_ref()
        && !sess.is_dead()
    {
        let mut tracker = sess.tracker.borrow_mut();
        tracker.poll_rate_recheck();
        tracker.reconcile_latency(Instant::now());
    }
    if st.reconnect_sync.is_none() {
        return;
    }
    let Some(sess) = st.session.as_ref() else {
        return;
    };
    let ready = sess.startup_synced()
        && [&shared.dsp_node_id, &shared.direct_node_id]
            .iter()
            .all(|id| id.load(Ordering::Acquire) != pw::constants::ID_ANY);
    let dead = sess.is_dead();
    if !dead && !expired && !ready {
        return;
    }
    st.deadline = None;
    let rc = st
        .reconnect_sync
        .take()
        .expect("pending PipeWire connection");
    if dead {
        clear_graph_state(shared);
        st.session.take();
        let _ = rc.reply_tx.send(Err(connection_lost()));
    } else if !ready {
        let sess = st.session.take().expect("timed-out PipeWire session");
        drop(st);
        let sync_seq = sess.begin_teardown();
        st_rc.borrow_mut().wait_for_teardown(
            sess,
            sync_seq,
            TeardownAction::ReconnectTimedOut {
                reply_tx: rc.reply_tx,
            },
        );
    } else {
        let _ = rc.reply_tx.send(Ok(rc.raw));
    }
}

fn connection_lost() -> PwError {
    PwError::Init("PipeWire connection lost".into())
}

/// Wait for initial metadata snapshot + core.sync barrier before advertising
/// readiness, so originals + settings-restore.json are captured cleanly.
fn wait_initial_sync(state: &Rc<RefCell<PwLoopState>>, mainloop: &pw::main_loop::MainLoopRc) {
    let sync_deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < sync_deadline {
        let done = state
            .borrow()
            .session
            .as_ref()
            .is_some_and(|s| s.startup_synced() || s.is_dead());
        if done {
            break;
        }
        mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(20)));
    }
}

fn handle_pw_msg(
    msg: PwMsg,
    st_rc: &Rc<RefCell<PwLoopState>>,
    mainloop: &pw::main_loop::MainLoopRc,
    on_done: &OnCoreDoneCb,
    shared: &Arc<SharedEngineState>,
    cmd_efd: &Arc<EventFd>,
    data_efd: &Arc<EventFd>,
) {
    match msg {
        PwMsg::ApplyRatePolicy { policy, last_rate } => {
            apply_rate_policy(st_rc, shared, policy, last_rate)
        }
        PwMsg::SinkVolume { follow_changed } => {
            if let Some(ref s) = st_rc.borrow().session
                && !s.is_dead()
            {
                s.apply_sink_volume(follow_changed);
            }
        }
        PwMsg::DisconnectAndRestore { ack_tx } => {
            if let Some(td) = st_rc.borrow_mut().reconnect_timeout_teardown() {
                td.supersede_reconnect_timeout(TeardownAction::Disconnect { ack_tx });
                return;
            }
            let prev = cancel_pending_reconnect(st_rc);
            if let Some(sess) = prev {
                if sess.is_dead() {
                    let _ = ack_tx.send(Ok(()));
                    return;
                }
                let sync_seq = sess.begin_teardown();
                st_rc.borrow_mut().wait_for_teardown(
                    sess,
                    sync_seq,
                    TeardownAction::Disconnect { ack_tx },
                );
            } else {
                let _ = ack_tx.send(Ok(()));
            }
        }
        PwMsg::Reconnect {
            config,
            last_rate,
            dsp_prod,
            direct_prod,
            reply_tx,
        } => {
            if let Some(td) = st_rc.borrow_mut().reconnect_timeout_teardown() {
                td.supersede_reconnect_timeout(TeardownAction::Reconnect {
                    config,
                    last_rate,
                    dsp_prod,
                    direct_prod,
                    reply_tx,
                });
                return;
            }
            if let Some(old) = cancel_pending_reconnect(st_rc).filter(|old| !old.is_dead()) {
                let sync_seq = old.begin_teardown();
                if sync_seq.is_some() {
                    st_rc.borrow_mut().wait_for_teardown(
                        old,
                        sync_seq,
                        TeardownAction::Reconnect {
                            config,
                            last_rate,
                            dsp_prod,
                            direct_prod,
                            reply_tx,
                        },
                    );
                    return;
                }
            }

            create_session_and_reply(
                st_rc,
                mainloop,
                on_done,
                shared,
                cmd_efd,
                data_efd,
                config,
                last_rate,
                dsp_prod,
                direct_prod,
                reply_tx,
            );
        }
        PwMsg::Stop => {
            if let Some(td) = st_rc.borrow_mut().reconnect_timeout_teardown() {
                td.supersede_reconnect_timeout(TeardownAction::Stop);
                return;
            }
            let prev = cancel_pending_reconnect(st_rc);
            if let Some(sess) = prev
                && !sess.is_dead()
            {
                let sync_seq = sess.begin_teardown();
                if sync_seq.is_some() {
                    st_rc
                        .borrow_mut()
                        .wait_for_teardown(sess, sync_seq, TeardownAction::Stop);
                } else {
                    mainloop.quit();
                }
            } else {
                mainloop.quit();
            }
        }
    }
}

fn cancel_pending_reconnect(st_rc: &Rc<RefCell<PwLoopState>>) -> Option<PwSession> {
    let mut st = st_rc.borrow_mut();
    if let Some(reconnect) = st.reconnect_sync.take() {
        st.deadline = None;
        let _ = reconnect.reply_tx.send(Err(connection_lost()));
    }
    st.session.take()
}

fn apply_rate_policy(
    st_rc: &Rc<RefCell<PwLoopState>>,
    shared: &Arc<SharedEngineState>,
    policy: audivane_protocol::ipc::RatePolicy,
    last_rate: u32,
) {
    if let Some(ref s) = st_rc.borrow().session
        && !s.is_dead()
    {
        let mut t = s.tracker.borrow_mut();
        let rates_changed = t.policy.allowed_rates != policy.allowed_rates
            || t.policy.default_rate != policy.default_rate;
        t.policy = policy.clone();
        t.rate_following_disabled = false;
        if rates_changed {
            t.publish_allowed_rates_on_streams();
        }
        let before = t.forced_rate;
        // Never force a rate outside the (device-restricted) set,
        // and move to a native one (never to a rate the engine
        // bypass resampler converts).
        let follow_rate = if policy.allowed_rates.is_empty() {
            last_rate
        } else {
            let native = shared.sink_policies().map(|p| p.dsp_native);
            crate::rate_arbiter::sink_rate(last_rate, &policy, native.as_ref())
        };
        // With following off this is still the default rate,
        // unless the Direct sink had to open at a native rate.
        t.apply_policy_to_metadata(if policy.follow_source {
            Some(follow_rate)
        } else {
            Some(last_rate)
        });
        if t.forced_rate != before {
            t.arbiter.note_switch(Instant::now());
        }
        // The conflict mode may have changed: decide again.
        t.recompute_routing_and_rate();
    }
}

#[allow(clippy::too_many_arguments)]
fn create_session_and_reply(
    st_rc: &Rc<RefCell<PwLoopState>>,
    mainloop: &pw::main_loop::MainLoopRc,
    on_done: &OnCoreDoneCb,
    shared: &Arc<SharedEngineState>,
    cmd_efd: &Arc<EventFd>,
    data_efd: &Arc<EventFd>,
    config: Box<EngineDriverConfig>,
    last_rate: u32,
    dsp_prod: rtrb::Producer<f32>,
    direct_prod: rtrb::Producer<f32>,
    reply_tx: mpsc::SyncSender<Result<SendRawStream>>,
) {
    let q = scaled_quantum(config.quantum, last_rate);
    match PwSession::create(
        mainloop,
        &config,
        last_rate,
        q,
        shared,
        cmd_efd,
        data_efd,
        dsp_prod,
        direct_prod,
        Rc::clone(on_done),
    ) {
        Ok((sess, raw)) => {
            let mut st = st_rc.borrow_mut();
            st.session = Some(sess);
            st.reconnect_sync = Some(PendingReconnectSync { raw, reply_tx });
            st.deadline = Some(Instant::now() + Duration::from_secs(2));
        }
        Err(e) => {
            let _ = reply_tx.send(Err(e));
        }
    }
}

/// Ensure session/restore state is cleaned up even if loop exited early.
fn shutdown(state: &Rc<RefCell<PwLoopState>>) {
    let mut st = state.borrow_mut();
    st.teardown.take();
    if let Some(sess) = st.session.take()
        && !sess.is_dead()
    {
        let _ = sess.begin_teardown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_timeout_restores_clock_policy_before_replying() {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
        let config = EngineDriverConfig::default();
        let shared = Arc::new(SharedEngineState::new(&config));
        let event = Arc::new(EventFd::new().unwrap());
        let dir = std::env::temp_dir().join(format!("audivane-pw-timeout-{}", std::process::id()));
        let journal = dir.join("settings-restore.json");
        let (sess, raw, _peer) = PwSession::local_with_clock_policy(
            &mainloop,
            &config,
            &shared,
            &event,
            journal.clone(),
        );
        // Settings have synced and the DSP sink has registered, but Direct has
        // missed the reconnect deadline.
        shared.dsp_node_id.store(17, Ordering::Release);
        let tracker = Rc::clone(&sess.tracker);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let state = Rc::new(RefCell::new(PwLoopState {
            session: Some(sess),
            teardown: None,
            reconnect_sync: Some(PendingReconnectSync { raw, reply_tx }),
            deadline: Some(Instant::now()),
        }));
        let on_done: OnCoreDoneCb = Rc::new(|_| {});
        let tick = || on_fallback_timer(&state, &mainloop, &on_done, &shared, &event, &event);
        tick();
        assert!(
            !tracker.borrow().meta_tracker.is_dirty(),
            "timeout skipped clock restoration"
        );
        assert_eq!(
            shared.dsp_node_id.load(Ordering::Acquire),
            pw::constants::ID_ANY
        );
        assert!(matches!(
            reply_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert!(journal.is_file());

        // Run the next timer tick after the teardown fence has been acknowledged.
        let mut st = state.borrow_mut();
        let td = st.teardown.as_mut().unwrap();
        assert!(td.sync_seq.is_some());
        td.acknowledged = true;
        drop(st);
        tick();
        assert!(matches!(
            reply_rx.try_recv(),
            Ok(Err(PwError::Init(msg))) if msg == "PipeWire reconnect did not register both sinks"
        ));
        assert!(!journal.exists());
        std::fs::remove_dir(dir).unwrap();
    }
}
