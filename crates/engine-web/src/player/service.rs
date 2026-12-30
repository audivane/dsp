//! The wasi local player: a control thread owning the queue and the second
//! shared-memory ring channel (`audivane::player_ready`), and a feed thread
//! decoding the active track with `web-decode` into the software DSP
//! endpoint exactly like a desktop player app (`SoftCore::global().writer(EP_DSP)`
//! with `write_paced`).
//!
//! Pause ends the stream so the endpoint goes idle (the existing tail flush
//! and fade); resume/seek/manual skips begin a new stream `seq`; an automatic
//! next track with the same source rate and channel count continues the same
//! stream without ending it (gapless), otherwise the old stream ends and a
//! new one begins at the new rate.
//!
//! Channel conversion is in [`super::feed`]: mono is duplicated to stereo,
//! stereo passes through, more than two channels are downmixed by averaging
//! even-indexed channels into left and odd-indexed channels into right.

use super::feed::{PumpOutcome, Sink, StreamTimeline, Transition, pump_track, transition};
use super::model::{
    Command, CoverWire, Queue, StateEvent, StateWire, Track, base64_encode, frame_seconds,
    seek_frame,
};
use super::render;
use super::source::Mixer;
use audivane_dsp_daemon::control::player_source::{self, LocalPlayer};
use audivane_io_win::endpoint::EP_DSP;
use audivane_io_win::soft::{SoftCore, SoftWriter};
use audivane_platform::transport::{Listener, Stream, player_listener};
use audivane_web_decode::{Decoder, open};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const FRAME_SECONDS_REPORTED: Duration = Duration::from_millis(100);

/// Handle to the running local player; stops its threads on shutdown/drop.
pub struct PlayerHandle {
    shutdown: Arc<AtomicBool>,
    shared: Arc<FeedShared>,
    join: Option<JoinHandle<()>>,
}

impl PlayerHandle {
    pub fn shutdown(mut self) {
        self.signal();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    fn signal(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.shared.interrupt.fetch_add(1, Ordering::AcqRel);
        self.shared.cv.notify_all();
    }
}

impl Drop for PlayerHandle {
    fn drop(&mut self) {
        self.signal();
        if let Some(join) = self.join.take()
            && !thread::panicking()
        {
            let _ = join.join();
        }
    }
}

/// Start the local player control and feed threads. The control thread
/// publishes the player channel table once through `audivane::player_ready`.
pub fn start() -> PlayerHandle {
    let shutdown = Arc::new(AtomicBool::new(false));
    let (events, events_rx) = mpsc::channel();
    let shared = Arc::new(FeedShared {
        desired: Mutex::new(FeedDesired {
            job: None,
            epoch: 0,
        }),
        cv: Condvar::new(),
        interrupt: AtomicU64::new(0),
        position_frames: AtomicU64::new(0),
        written_end_frame: AtomicU64::new(0),
        buffering: AtomicBool::new(false),
        shutdown: Arc::clone(&shutdown),
        events,
    });
    let control_shared = Arc::clone(&shared);
    let control_shutdown = Arc::clone(&shutdown);
    let join = thread::Builder::new()
        .name("player-ctrl".into())
        .spawn(move || run_control(control_shared, events_rx, control_shutdown))
        .ok();
    if join.is_none() {
        log::error!("player: control thread failed to start");
    }
    PlayerHandle {
        shutdown,
        shared,
        join,
    }
}

#[derive(Clone, Debug)]
struct Job {
    stems: Mixer,
    generation: u64,
    path: String,
    start_frame: u64,
    force_new_stream: bool,
}

struct FeedDesired {
    job: Option<Job>,
    epoch: u64,
}

#[derive(Debug)]
enum FeedEvent {
    Ended { generation: u64 },
    Error { generation: u64, message: String },
}

enum PlayerEvent {
    Connected(Stream),
    Disconnected,
    Line(String),
    Feed(FeedEvent),
    RenderFinished,
}

struct RenderJob {
    id: String,
    cancel: Arc<AtomicBool>,
    join: JoinHandle<Result<(), String>>,
}

struct FeedShared {
    desired: Mutex<FeedDesired>,
    cv: Condvar,
    /// Bumped whenever the desired job changes; `write_paced`'s stop
    /// predicate watches it so pause/seek/skip interrupt within 2 ms.
    interrupt: AtomicU64,
    position_frames: AtomicU64,
    written_end_frame: AtomicU64,
    buffering: AtomicBool,
    shutdown: Arc<AtomicBool>,
    events: Sender<PlayerEvent>,
}

fn set_desired(shared: &FeedShared, job: Option<Job>) -> u64 {
    let epoch = {
        let mut desired = shared.desired.lock().unwrap_or_else(|e| e.into_inner());
        desired.job = job;
        desired.epoch = desired.epoch.wrapping_add(1);
        desired.epoch
    };
    shared.interrupt.store(epoch, Ordering::Release);
    shared.cv.notify_all();
    epoch
}

fn wait_desired(shared: &FeedShared, timeout: Duration) {
    let guard = shared.desired.lock().unwrap_or_else(|e| e.into_inner());
    let _ = shared.cv.wait_timeout(guard, timeout);
}

fn update_position(core: &SoftCore, shared: &FeedShared, timeline: &StreamTimeline) {
    let stats = core.stats(EP_DSP);
    let queued = stats.written.saturating_sub(stats.consumed);
    let position = timeline.heard_position(queued, stats.in_flight);
    shared.position_frames.store(position, Ordering::Relaxed);
    shared
        .written_end_frame
        .store(timeline.end_frame(), Ordering::Relaxed);
}

struct SoftSink {
    writer: SoftWriter,
}

impl Sink for SoftSink {
    fn begin(&mut self, rate: u32, timeout: Duration) -> bool {
        self.writer.begin(rate, timeout)
    }

    fn end(&mut self) {
        self.writer.end();
    }

    fn write_paced(&mut self, samples: &[f32], target: usize, stop: &dyn Fn() -> bool) -> usize {
        self.writer.write_paced(samples, target, stop)
    }

    fn target_frames(&self, rate: u32) -> usize {
        self.writer.target_frames(rate)
    }
}

fn feed_thread(shared: Arc<FeedShared>) {
    let core = SoftCore::global();
    let mut sink: Option<SoftSink> = None;
    let mut stream: Option<(u32, u16)> = None;
    let mut timeline = StreamTimeline::default();
    let mut handled_epoch: u64 = 0;
    let mut waiting_after: Option<u64> = None;

    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            if let Some(mut s) = sink.take() {
                s.end();
            }
            return;
        }
        let (job, epoch) = {
            let desired = shared.desired.lock().unwrap_or_else(|e| e.into_inner());
            (desired.job.clone(), desired.epoch)
        };
        let Some(job) = job else {
            if let Some(mut s) = sink.take() {
                s.end();
            }
            stream = None;
            handled_epoch = epoch;
            waiting_after = None;
            wait_desired(&shared, Duration::from_millis(20));
            continue;
        };
        if epoch == handled_epoch {
            if waiting_after == Some(job.generation) {
                update_position(&core, &shared, &timeline);
            }
            wait_desired(&shared, Duration::from_millis(10));
            continue;
        }

        handled_epoch = epoch;
        waiting_after = None;
        let stop = || {
            shared.shutdown.load(Ordering::Acquire)
                || shared.interrupt.load(Ordering::Acquire) != epoch
        };
        let decoder_result = File::open(&job.path)
            .map_err(|err| format!("cannot open {}: {err}", job.path))
            .and_then(|file| open(file, None).map_err(|err| err.to_string()));
        let mut decoder: Decoder = match decoder_result {
            Ok(decoder) => decoder,
            Err(message) => {
                if let Some(mut s) = sink.take() {
                    s.end();
                }
                stream = None;
                shared.buffering.store(false, Ordering::Relaxed);
                let _ = shared.events.send(PlayerEvent::Feed(FeedEvent::Error {
                    generation: job.generation,
                    message,
                }));
                waiting_after = Some(job.generation);
                continue;
            }
        };
        if stop() {
            continue;
        }
        let next_kind = (decoder.sample_rate(), decoder.channels());
        let gapless = matches!(
            transition(stream, next_kind, job.force_new_stream),
            Transition::Gapless
        ) && sink.is_some();
        if gapless {
            timeline.next_track(true, job.start_frame);
            stream = Some(next_kind);
        } else {
            if let Some(mut s) = sink.take() {
                s.end();
            }
            stream = None;
            let writer = loop {
                if stop() {
                    break None;
                }
                if let Some(writer) = core.writer(EP_DSP) {
                    break Some(writer);
                }
                thread::sleep(Duration::from_millis(20));
            };
            let Some(writer) = writer else { continue };
            let mut soft = SoftSink { writer };
            let mut begun = false;
            loop {
                if stop() {
                    break;
                }
                if soft.begin(next_kind.0, Duration::from_millis(200)) {
                    begun = true;
                    break;
                }
            }
            if !begun {
                continue;
            }
            sink = Some(soft);
            stream = Some(next_kind);
            timeline.new_stream(job.start_frame);
        }
        if stop() {
            continue;
        }
        if job.start_frame > 0
            && let Err(err) = decoder.seek(job.start_frame)
        {
            if let Some(mut s) = sink.take() {
                s.end();
            }
            stream = None;
            shared.buffering.store(false, Ordering::Relaxed);
            waiting_after = Some(job.generation);
            let _ = shared.events.send(PlayerEvent::Feed(FeedEvent::Error {
                generation: job.generation,
                message: format!("seek failed: {err}"),
            }));
            continue;
        }
        shared
            .position_frames
            .store(job.start_frame, Ordering::Relaxed);
        shared
            .written_end_frame
            .store(job.start_frame, Ordering::Relaxed);
        shared.buffering.store(true, Ordering::Relaxed);
        let Some(mut soft) = sink.take() else {
            continue;
        };
        let progress_core = Arc::clone(&core);
        let progress_shared = Arc::clone(&shared);
        let outcome = pump_track(
            &mut soft,
            &mut decoder,
            &mut timeline,
            &stop,
            job.stems,
            |timeline| {
                if timeline.track_written > 0 {
                    progress_shared.buffering.store(false, Ordering::Relaxed);
                }
                update_position(&progress_core, &progress_shared, timeline);
            },
        );
        sink = Some(soft);
        match outcome {
            Ok(PumpOutcome::End) => {
                update_position(&core, &shared, &timeline);
                shared.buffering.store(false, Ordering::Relaxed);
                let _ = shared.events.send(PlayerEvent::Feed(FeedEvent::Ended {
                    generation: job.generation,
                }));
                waiting_after = Some(job.generation);
            }
            Ok(PumpOutcome::Interrupted) => {
                // The outer loop handles the new epoch, pause or shutdown.
            }
            Err(err) => {
                if let Some(mut s) = sink.take() {
                    s.end();
                }
                stream = None;
                shared.buffering.store(false, Ordering::Relaxed);
                waiting_after = Some(job.generation);
                let _ = shared.events.send(PlayerEvent::Feed(FeedEvent::Error {
                    generation: job.generation,
                    message: err.to_string(),
                }));
            }
        }
    }
}

fn channel_thread(listener: Listener, tx: Sender<PlayerEvent>, shutdown: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    while !shutdown.load(Ordering::Acquire) {
        let (stream, ()) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        let writer = match stream.try_clone() {
            Ok(writer) => writer,
            Err(_) => continue,
        };
        let _ = writer.set_write_timeout(Some(Duration::from_secs(5)));
        if tx.send(PlayerEvent::Connected(writer)).is_err() {
            return;
        }
        let mut reader = stream;
        let _ = reader.set_read_timeout(Some(Duration::from_millis(100)));
        let mut pending: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    while let Some(pos) = pending.iter().position(|&byte| byte == b'\n') {
                        let line = String::from_utf8_lossy(&pending[..pos]).trim().to_string();
                        pending.drain(..=pos);
                        if !line.is_empty() && tx.send(PlayerEvent::Line(line)).is_err() {
                            return;
                        }
                    }
                    if pending.len() > 1 << 20 {
                        pending.clear();
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(PlayerEvent::Disconnected);
    }
}

struct Control {
    stems: Mixer,
    shared: Arc<FeedShared>,
    queue: Queue,
    playing: bool,
    buffering: bool,
    error: Option<String>,
    next_generation: u64,
    current_generation: u64,
    job_active: bool,
    finished: bool,
    out_stream: Option<Stream>,
    sent_covers: HashSet<String>,
    last_emit: Instant,
    render: Option<RenderJob>,
}

impl Control {
    fn new(shared: Arc<FeedShared>) -> Self {
        Self {
            shared,
            queue: Queue::new(),
            stems: Mixer::default(),
            playing: false,
            buffering: false,
            error: None,
            next_generation: 1,
            current_generation: 0,
            job_active: false,
            finished: false,
            out_stream: None,
            sent_covers: HashSet::new(),
            last_emit: Instant::now(),
            render: None,
        }
    }

    fn position_frames(&self) -> u64 {
        self.shared.position_frames.load(Ordering::Relaxed)
    }

    fn state_wire(&self) -> StateWire {
        let rate = self
            .queue
            .current_track()
            .map(|track| track.sample_rate)
            .unwrap_or(0);
        let seconds = if rate > 0 {
            frame_seconds(self.position_frames(), rate)
        } else {
            0.0
        };
        let position = self
            .queue
            .current_track()
            .and_then(|track| track.duration)
            .map_or(seconds, |duration| seconds.min(duration.max(0.0)));
        let output_buffering = self
            .playing
            .then(audivane_io_web::buffering_progress)
            .flatten();
        StateWire {
            queue: self.queue.tracks().iter().map(Track::wire).collect(),
            index: self.queue.current().map_or(-1, |index| index as i64),
            playing: self.playing,
            position,
            buffering: (self.buffering && self.playing) || output_buffering.is_some(),
            buffering_progress: output_buffering,
            repeat: self.queue.repeat(),
            shuffle: self.queue.shuffle(),
            error: self.error.clone(),
        }
    }

    fn emit(&mut self, full: bool, all_covers: bool) {
        let state = self.state_wire();
        let position = state.position;
        let mut covers = BTreeMap::new();
        if full {
            for track in self.queue.tracks() {
                if let Some(cover) = &track.cover
                    && (all_covers || !self.sent_covers.contains(&track.path))
                {
                    covers.insert(
                        track.path.clone(),
                        CoverWire {
                            mime_type: cover.mime_type.clone(),
                            data: base64_encode(&cover.data),
                        },
                    );
                    self.sent_covers.insert(track.path.clone());
                }
            }
        }
        if let Some(stream) = self.out_stream.as_mut() {
            let event = StateEvent {
                event: "state",
                full,
                state: &state,
                covers: (full && (all_covers || !covers.is_empty())).then_some(covers),
            };
            if let Ok(line) = serde_json::to_string(&event) {
                let _ = stream.write_all(line.as_bytes());
                let _ = stream.write_all(b"\n");
            }
        }
        self.last_emit = Instant::now();
        self.publish_now_playing(position);
    }

    fn publish_now_playing(&self, position: f64) {
        let Some(track) = self.queue.current_track() else {
            player_source::publish(None);
            return;
        };
        let status = if self.playing {
            "Playing"
        } else if self.finished {
            "Stopped"
        } else {
            "Paused"
        };
        player_source::publish(Some(LocalPlayer {
            path: track.path.clone(),
            title: Some(
                track
                    .title
                    .clone()
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| track.fallback_title()),
            ),
            artist: track.artist.clone(),
            album: track.album.clone(),
            status: status.to_string(),
            rate: (track.sample_rate > 0).then_some(track.sample_rate),
            bits: track.bit_depth.map(u32::from),
            channels: (track.channels > 0).then_some(u32::from(track.channels)),
            position,
        }));
    }

    fn stop_playback(&mut self) {
        set_desired(&self.shared, None);
        self.playing = false;
        self.buffering = false;
        self.job_active = false;
        self.shared.buffering.store(false, Ordering::Relaxed);
    }

    fn start_track(&mut self, index: usize, start_frame: u64, force_new_stream: bool) {
        let Some(path) = self
            .queue
            .tracks()
            .get(index)
            .map(|track| track.path.clone())
        else {
            return;
        };
        if self.queue.current() != Some(index) {
            self.queue.set_current(Some(index));
        }
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.current_generation = generation;
        self.error = None;
        self.playing = true;
        self.buffering = true;
        self.job_active = true;
        self.finished = false;
        self.shared
            .position_frames
            .store(start_frame, Ordering::Relaxed);
        self.shared
            .written_end_frame
            .store(start_frame, Ordering::Relaxed);
        self.shared.buffering.store(true, Ordering::Relaxed);
        let job = Job {
            stems: self.stems.clone(),
            generation,
            path,
            start_frame,
            force_new_stream,
        };
        set_desired(&self.shared, Some(job));
    }

    fn end_frame_of_current(&self) -> u64 {
        self.queue
            .current_track()
            .and_then(|track| track.frame_count)
            .unwrap_or_else(|| self.shared.written_end_frame.load(Ordering::Relaxed))
    }

    fn select_without_playing(&mut self, index: usize) {
        if self.playing {
            self.error = None;
            self.start_track(index, 0, true);
            return;
        }
        if self.queue.current() != Some(index) {
            self.queue.set_current(Some(index));
        }
        self.shared.position_frames.store(0, Ordering::Relaxed);
        self.shared.written_end_frame.store(0, Ordering::Relaxed);
        self.error = None;
        self.finished = false;
    }

    fn on_ended(&mut self, generation: u64) {
        if !self.job_active || generation != self.current_generation {
            return;
        }
        match self.queue.advance_auto() {
            Some(index) => {
                self.error = None;
                // Automatic queue advance: gapless when the source rate and
                // channel count match the running stream.
                self.start_track(index, 0, false);
            }
            None => {
                self.playing = false;
                self.buffering = false;
                self.job_active = false;
                self.finished = true;
                set_desired(&self.shared, None);
                self.shared.buffering.store(false, Ordering::Relaxed);
                let end = self.end_frame_of_current();
                self.shared.position_frames.store(end, Ordering::Relaxed);
            }
        }
    }

    fn on_error(&mut self, generation: u64, message: String) {
        if !self.job_active || generation != self.current_generation {
            return;
        }
        self.error = Some(message);
        self.playing = false;
        self.buffering = false;
        self.job_active = false;
        self.finished = false;
        set_desired(&self.shared, None);
        self.shared.buffering.store(false, Ordering::Relaxed);
    }

    fn render_event(&mut self, id: &str, status: &str, message: Option<&str>) {
        if let Some(stream) = self.out_stream.as_mut() {
            let mut event = serde_json::json!({"event":"render", "id":id, "status":status});
            if let Some(message) = message {
                event["message"] = message.into();
            }
            let _ = writeln!(stream, "{event}");
        }
    }

    fn start_render(&mut self, id: String, path: String) {
        if !render::valid_id(&id)
            || !render::music_path(&path)
            || !self.queue.tracks().iter().any(|t| t.path == path)
        {
            self.render_event(
                &id,
                "error",
                Some("Choose an available track in the queue."),
            );
            return;
        }
        if self.render.is_some() {
            self.render_event(&id, "error", Some("Another track is rendering."));
            return;
        }
        let dir = format!("/data/render/{id}");
        let events = self.shared.events.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let join = thread::Builder::new()
            .name("player-render".into())
            .spawn(move || {
                let result = render::run(dir.as_ref(), path.as_ref(), &stop);
                let _ = events.send(PlayerEvent::RenderFinished);
                result
            });
        match join {
            Ok(join) => {
                self.render_event(&id, "started", None);
                self.render = Some(RenderJob { id, cancel, join });
            }
            Err(_) => self.render_event(&id, "error", Some("Could not start the render worker.")),
        }
    }

    fn finish_render(&mut self) {
        let Some(RenderJob { id, cancel, join }) = self.render.take() else {
            return;
        };
        let result = join
            .join()
            .unwrap_or_else(|_| Err("The render worker failed.".into()));
        match result {
            Ok(()) if cancel.load(Ordering::Relaxed) => {
                // Cancellation can arrive after the worker closes the WAV
                // but before this thread handles its completion.
                let _ = std::fs::remove_file(format!("/data/render/{id}/output.wav"));
                self.render_event(&id, "error", Some("Render cancelled."));
            }
            Ok(()) => self.render_event(&id, "done", None),
            Err(message) => self.render_event(&id, "error", Some(&message)),
        }
    }

    fn handle_command(&mut self, line: &str) -> Option<bool> {
        let Ok(command) = serde_json::from_str::<Command>(line) else {
            log::warn!("player: ignored malformed command");
            return None;
        };
        let include_all_covers = matches!(&command, &Command::State);
        match command {
            Command::Stems { mix } => {
                if let Err(err) = self.stems.set(mix) {
                    self.error = Some(err);
                    return Some(false);
                }
                // Gain edits do not change the queue or playback state.
                return None;
            }
            Command::Render { id, path } => self.start_render(id, path),
            Command::CancelRender { id } => {
                if let Some(job) = &self.render
                    && job.id == id
                {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
            Command::Add { paths, names } => {
                for (index, entry) in paths.iter().enumerate() {
                    let path = entry.path();
                    let name = entry
                        .name()
                        .or_else(|| names.get(index).and_then(|name| name.as_deref()));
                    let info = match File::open(path)
                        .map_err(|err| err.to_string())
                        .and_then(|file| open(file, None).map_err(|err| err.to_string()))
                    {
                        Ok(decoder) => Ok(decoder.info().clone()),
                        Err(err) => {
                            log::warn!("player: cannot open {path}: {err}");
                            Err(())
                        }
                    };
                    let track = match (info, name) {
                        (Ok(info), Some(name)) => Track::from_info_named(path, Some(name), info),
                        (Ok(info), None) => Track::from_info(path, info),
                        (Err(()), Some(name)) => Track::from_failed_named(path, Some(name)),
                        (Err(()), None) => Track::from_failed(path),
                    };
                    self.queue.add([track]);
                }
            }
            Command::Remove { index } => match index {
                None => {
                    self.stop_playback();
                    self.queue.remove(None);
                    self.shared.position_frames.store(0, Ordering::Relaxed);
                    self.shared.written_end_frame.store(0, Ordering::Relaxed);
                    self.error = None;
                    self.finished = false;
                    self.sent_covers.clear();
                }
                Some(index) => {
                    let removed_path = self.queue.tracks().get(index).map(|t| t.path.clone());
                    if self.queue.remove(Some(index)) {
                        self.stop_playback();
                        self.shared.position_frames.store(0, Ordering::Relaxed);
                        self.shared.written_end_frame.store(0, Ordering::Relaxed);
                        self.error = None;
                        self.finished = false;
                    }
                    if let Some(path) = removed_path {
                        self.sent_covers.remove(&path);
                    }
                }
            },
            Command::Move { from, to } => {
                self.queue.move_track(from, to);
            }
            Command::PlayIndex { index, position } => {
                if index < self.queue.len() {
                    self.queue.set_current(Some(index));
                    let frame = match position {
                        Some(seconds) => {
                            let track = &self.queue.tracks()[index];
                            seek_frame(seconds, track.sample_rate, track.frame_count)
                        }
                        None => 0,
                    };
                    self.error = None;
                    self.start_track(index, frame, true);
                }
            }
            Command::Play => {
                if !self.playing && !self.queue.is_empty() {
                    let index = match self.queue.current() {
                        Some(index) if index < self.queue.len() => index,
                        _ => {
                            self.queue.set_current(Some(0));
                            0
                        }
                    };
                    let frame = if self.finished {
                        0
                    } else {
                        self.shared.written_end_frame.load(Ordering::Relaxed)
                    };
                    self.finished = false;
                    self.start_track(index, frame, true);
                }
            }
            Command::Pause => {
                if self.playing {
                    self.stop_playback();
                }
            }
            Command::Seek { position } => {
                if let Some(index) = self.queue.current()
                    && let Some(track) = self.queue.tracks().get(index)
                {
                    let rate = track.sample_rate;
                    if rate > 0 {
                        let frame = seek_frame(position, rate, track.frame_count);
                        if self.playing {
                            self.error = None;
                            self.start_track(index, frame, true);
                        } else {
                            self.shared.position_frames.store(frame, Ordering::Relaxed);
                            self.shared
                                .written_end_frame
                                .store(frame, Ordering::Relaxed);
                            self.error = None;
                            self.finished = false;
                        }
                    }
                }
            }
            Command::Next => {
                if let Some(index) = self.queue.next_manual() {
                    self.select_without_playing(index);
                } else if self.playing {
                    self.stop_playback();
                    self.finished = true;
                    let end = self.end_frame_of_current();
                    self.shared.position_frames.store(end, Ordering::Relaxed);
                }
            }
            Command::Previous => {
                if let Some(index) = self.queue.previous_manual() {
                    self.select_without_playing(index);
                }
            }
            Command::Repeat { mode } => {
                self.queue.set_repeat(mode);
            }
            Command::Shuffle { on } => {
                self.queue.set_shuffle(on);
            }
            Command::State => {}
        }
        Some(include_all_covers)
    }
}

fn run_control(
    shared: Arc<FeedShared>,
    events_rx: Receiver<PlayerEvent>,
    shutdown: Arc<AtomicBool>,
) {
    let feed_shared = Arc::clone(&shared);
    let feed_join = thread::Builder::new()
        .name("player-feed".into())
        .spawn(move || feed_thread(feed_shared))
        .ok();
    let listener = player_listener();
    let channel_tx = shared.events.clone();
    let channel_shutdown = Arc::clone(&shutdown);
    let channel_join = thread::Builder::new()
        .name("player-channel".into())
        .spawn(move || channel_thread(listener, channel_tx, channel_shutdown))
        .ok();
    let mut control = Control::new(shared);
    player_source::publish(None);
    while !shutdown.load(Ordering::Acquire) {
        match events_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(PlayerEvent::Connected(stream)) => {
                control.out_stream = Some(stream);
                control.sent_covers.clear();
                control.emit(true, true);
            }
            Ok(PlayerEvent::Disconnected) => {
                control.out_stream = None;
                control.sent_covers.clear();
                if let Some(job) = &control.render {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
            Ok(PlayerEvent::RenderFinished) => control.finish_render(),
            Ok(PlayerEvent::Line(line)) => {
                if let Some(all) = control.handle_command(&line) {
                    control.emit(true, all);
                }
            }
            Ok(PlayerEvent::Feed(event)) => {
                match event {
                    FeedEvent::Ended { generation } => control.on_ended(generation),
                    FeedEvent::Error {
                        generation,
                        message,
                    } => control.on_error(generation, message),
                }
                control.emit(true, false);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        if now.duration_since(control.last_emit) >= FRAME_SECONDS_REPORTED {
            if control.playing || control.job_active {
                control.emit(false, false);
            } else {
                control.last_emit = now;
            }
        }
    }
    shutdown.store(true, Ordering::Release);
    set_desired(&control.shared, None);
    control.stop_playback();
    player_source::publish(None);
    control.out_stream = None;
    if let Some(job) = &control.render {
        job.cancel.store(true, Ordering::Relaxed);
        control.finish_render();
    }
    drop(control);
    if let Some(join) = channel_join {
        let _ = join.join();
    }
    if let Some(join) = feed_join {
        let _ = join.join();
    }
}
