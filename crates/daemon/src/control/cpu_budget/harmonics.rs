//! Callback envelopes for complete Harmonics graphs, including their
//! output-clock and solver-clock rate conversions.

mod probe;

use super::cost::CALLBACK_COST_MARGIN;
use audivane_dsp_core::{
    chain::workers::LanePool,
    chain::{HarmonicsPrice, SwapLoad},
    upsampling::design::budget::CallbackPeriod,
};
use audivane_protocol::{CircuitSolverRate, HarmonicsConfig, RateRatio};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Add the two sides' measured contributions after the legacy design
/// admission. Follower workers may fall back inline, and do not split
/// the internals of a shared Harmonics stage.
pub(crate) fn add_prices(
    load: &mut SwapLoad,
    graphs: [Option<&HarmonicsConfig>; 2],
    source_rate: u32,
    ratio: RateRatio,
    callback: CallbackPeriod,
    capacity: usize,
    follower: bool,
) {
    load.inline_floor = follower;
    let rate = ratio.output_rate(source_rate).unwrap_or(source_rate);
    let chunk = callback.max_input_frames.min(capacity.max(1));
    let chunks = callback.max_input_frames.div_ceil(chunk);
    let frames = ratio.max_frames_out(chunk);
    let scale = CALLBACK_COST_MARGIN * f64::from(source_rate) * 1e-6
        / callback.deadline_input_frames
        * chunks as f64;
    for (side, config) in graphs.into_iter().enumerate() {
        let Some(config) = config.filter(|config| config.enabled && !config.devices.is_empty())
        else {
            continue;
        };
        load.high_solver_pinned |= config.active_circuits().any(|(_, circuit)| {
            matches!(
                circuit.solver_rate,
                CircuitSolverRate::High | CircuitSolverRate::Highest
            )
        });
        let (key, config) = probe::effective(config);
        let block = frames.clamp(8, 256).next_power_of_two();
        let clocks = cache().request(
            Key {
                graph: key,
                rate,
                block,
            },
            config,
        );
        let [inline, worker] = clocks.map(|micros| HarmonicsPrice {
            micros,
            share_per_microsecond: scale * frames.div_ceil(block) as f64,
        });
        load.worker[side] = Some(if follower { inline.clone() } else { worker });
        load.inline[side] = Some(inline);
    }
}

#[derive(PartialEq, Eq)]
struct Key {
    graph: String,
    rate: u32,
    block: usize,
}

type Clocks = [Arc<AtomicU64>; 2];

struct Entry {
    key: Key,
    waiting: Option<HarmonicsConfig>,
    probing: bool,
    clocks: Clocks,
}

fn unknown(clocks: &Clocks) -> bool {
    clocks
        .iter()
        .any(|clock| f64::from_bits(clock.load(Ordering::Relaxed)).is_nan())
}

#[cfg(test)]
static SEEDED: Mutex<Vec<(String, f64)>> = Mutex::new(Vec::new());

#[cfg(test)]
fn seeded(graph: &str) -> Option<f64> {
    SEEDED
        .lock()
        .unwrap()
        .iter()
        .find(|(seeded, _)| seeded == graph)
        .map(|&(_, micros)| micros)
}

#[cfg(not(test))]
fn seeded(_: &str) -> Option<f64> {
    None
}

/// Tests: price every request for this graph at `micros` without a probe.
#[cfg(test)]
pub(crate) fn seed_price(config: &HarmonicsConfig, micros: f64) {
    SEEDED
        .lock()
        .unwrap()
        .push((probe::effective(config).0, micros));
}

#[derive(Default)]
struct Probes {
    entries: Mutex<VecDeque<Entry>>,
    queued: Condvar,
}

fn cache() -> &'static Probes {
    static CACHE: OnceLock<Probes> = OnceLock::new();
    static WORKER: OnceLock<()> = OnceLock::new();
    let cache = CACHE.get_or_init(Probes::default);
    WORKER.get_or_init(|| {
        if let Err(error) = std::thread::Builder::new()
            .name("avdsp-harmonics-price".into())
            .spawn(move || cache.run())
        {
            log::warn!("could not start Harmonics CPU probes: {error}");
        }
    });
    cache
}

fn probe_worker() -> Option<Arc<LanePool>> {
    if crate::engine::workers::planned_lanes() <= 1 {
        return None;
    }
    let pool = LanePool::spawn(1, |_| ()).ok()?;
    if !pool.wait_started(Duration::from_secs(1)) {
        return None;
    }
    pool.set_min_wait(Duration::from_millis(25));
    Some(pool)
}

impl Probes {
    fn request(&self, key: Key, config: HarmonicsConfig) -> Clocks {
        const ENTRIES: usize = 64;
        let mut entries = self.entries.lock().unwrap();
        let entry = if let Some(i) = entries.iter().position(|entry| entry.key == key) {
            let mut entry = entries.remove(i).unwrap();
            // An earlier probe ran out of time: try again now that the
            // price is wanted.
            if entry.waiting.is_none() && !entry.probing && unknown(&entry.clocks) {
                entry.waiting = Some(config);
            }
            entry
        } else {
            if entries.len() == ENTRIES {
                entries.pop_front();
            }
            let seeded = seeded(&key.graph);
            let micros = seeded.unwrap_or(f64::NAN);
            Entry {
                key,
                waiting: seeded.is_none().then_some(config),
                probing: false,
                clocks: std::array::from_fn(|_| Arc::new(AtomicU64::new(micros.to_bits()))),
            }
        };
        let clocks = entry.clocks.clone();
        entries.push_back(entry);
        self.queued.notify_one();
        clocks
    }

    fn run(&self) {
        let worker = probe_worker();
        loop {
            let (rate, block, config, clocks) = {
                let mut entries = self.entries.lock().unwrap();
                loop {
                    if let Some(entry) = entries.iter_mut().rev().find(|e| e.waiting.is_some()) {
                        entry.probing = true;
                        break (
                            entry.key.rate,
                            entry.key.block,
                            entry.waiting.take().unwrap(),
                            entry.clocks.clone(),
                        );
                    }
                    entries = self.queued.wait(entries).unwrap();
                }
            };
            let limit = || Instant::now() + Duration::from_millis(750);
            let retry = match probe::measure(&config, rate, block, None, limit()) {
                Ok(us) => {
                    clocks[0].store(us.to_bits(), Ordering::Relaxed);
                    // Without a worker pool here the inline price stands for
                    // both layouts. A worker run that went late may have
                    // timed silence, so it takes the conservative inline
                    // price too. A timed-out worker run stays unknown.
                    let worker_us = match worker
                        .as_ref()
                        .map(|pool| probe::measure(&config, rate, block, Some(pool), limit()))
                    {
                        None | Some(Err(probe::Missed::Late)) => Some(us),
                        Some(Ok(worker_us)) => Some(worker_us),
                        Some(Err(_)) => None,
                    };
                    if let Some(us) = worker_us {
                        clocks[1].store(us.to_bits(), Ordering::Relaxed);
                    }
                    worker_us.is_none()
                }
                Err(probe::Missed::Unbuildable) => false,
                Err(_) => true,
            };
            let mut entries = self.entries.lock().unwrap();
            if let Some(entry) = entries
                .iter_mut()
                .find(|entry| Arc::ptr_eq(&entry.clocks[0], &clocks[0]))
            {
                entry.probing = false;
                // An unbuildable graph stays unpriced (infinite is unknown
                // to the swap load) without a probe on every request.
                if !retry && entry.waiting.is_none() && unknown(&entry.clocks) {
                    for clock in &entry.clocks {
                        clock.store(f64::INFINITY.to_bits(), Ordering::Relaxed);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stock_cathode_set() -> HarmonicsConfig {
        audivane_protocol::harmonics_system("set_amp_cathode_bias")
            .unwrap()
            .to_config()
    }

    #[test]
    fn only_effective_graph_changes_invalidate_the_price() {
        let mut config = stock_cathode_set();
        let (key, _) = probe::effective(&config);
        config.system = Some("renamed".into());
        config.volume_db = Some(-20.0);
        assert_eq!(probe::effective(&config).0, key);

        config.amp_gain = audivane_protocol::AmpGain::Plus3;
        let (raised, priced_config) = probe::effective(&config);
        assert_ne!(raised, key);
        assert_eq!(priced_config.amp_gain, config.amp_gain);

        config.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::High;
        assert_ne!(probe::effective(&config).0, raised);
    }

    #[test]
    fn probe_preserves_the_gain_that_selects_the_oversampled_clip_core() {
        use audivane_dsp_core::{Stage, harmonics::Harmonics};
        use audivane_protocol::{
            AmpGain, ClipDevice, HarmonicsClip, HarmonicsDevice, HarmonicsInputJack,
            HarmonicsLayer, harmonics_preset,
        };
        let HarmonicsLayer::Chebyshev(mut curve) =
            harmonics_preset("se_triode_high_mu").unwrap().to_layer()
        else {
            panic!("expected a Chebyshev layer");
        };
        curve.enabled = true;
        curve.drive_db = -6.0;
        curve.clip = Some(HarmonicsClip::for_device(ClipDevice::SolidState));
        let mut amp = HarmonicsDevice::fitted_line("amp", vec![HarmonicsLayer::Chebyshev(curve)]);
        amp.inputs[0].nominal_peak_v = 1.0;
        amp.outputs[0].nominal_peak_v = 1.0;
        let load = HarmonicsInputJack {
            nominal_peak_v: 1.0,
            ..HarmonicsInputJack::line()
        };
        let mut config = HarmonicsConfig::linear(vec![amp], load, 1.5);
        config.devices[0].outputs[0].impedance_ohm = 0.0;

        let latency = |config: &HarmonicsConfig| {
            let (_, priced) = probe::effective(config);
            Harmonics::try_new(&priced, 48_000.0, 2)
                .unwrap()
                .latency_frames()
        };
        assert_eq!(latency(&config), 0);
        config.amp_gain = AmpGain::Plus6;
        assert!(latency(&config) > 0);
    }

    #[test]
    fn stock_graph_uses_the_same_probe_on_both_ab_sides() {
        let config = stock_cathode_set();
        let mut load = SwapLoad::default();
        add_prices(
            &mut load,
            [Some(&config); 2],
            48_000,
            RateRatio::ONE,
            CallbackPeriod::for_frames(128),
            128,
            false,
        );

        for [a, b] in [load.inline, load.worker] {
            assert!(Arc::ptr_eq(&a.unwrap().micros, &b.unwrap().micros));
        }
    }

    #[test]
    fn a_pending_price_is_reused_and_updates_the_built_route() {
        let cache = Probes::default();
        let (graph, config) = probe::effective(&stock_cathode_set());
        let key = || Key {
            graph: graph.clone(),
            rate: 48_000,
            block: 128,
        };
        let [inline, _] = cache.request(key(), config.clone());
        let [same, _] = cache.request(key(), config);
        assert!(Arc::ptr_eq(&inline, &same));
        let mut swap = SwapLoad::default();
        swap.inline[0] = Some(HarmonicsPrice {
            micros: inline,
            share_per_microsecond: 0.001,
        });
        assert!(swap.share([false; 2]).is_infinite());
        same.store(620.0_f64.to_bits(), Ordering::Relaxed);
        assert_eq!(swap.share([false; 2]), 0.62);
        swap.inline[1] = swap.inline[0].clone();
        assert_eq!(swap.share([false; 2]), 1.24);
    }

    #[test]
    fn a_probe_that_ran_out_of_time_is_retried_on_the_next_request() {
        let cache = Probes::default();
        let (graph, config) = probe::effective(&stock_cathode_set());
        let key = || Key {
            graph: graph.clone(),
            rate: 48_000,
            block: 128,
        };
        cache.request(key(), config.clone());
        // The worker took the job and gave up without a price.
        cache.entries.lock().unwrap()[0].waiting = None;
        cache.request(key(), config);
        assert!(cache.entries.lock().unwrap()[0].waiting.is_some());
    }
}
