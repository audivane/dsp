//! FFT polyphase primary followed by a short rational bridge.

use crate::chain::MAX_CHANNELS;
use crate::upsampling::presets::UpsamplerRuntime;
use crate::upsampling::rational::RationalResampler;
use crate::upsampling::resample::Upsampler;
use audivane_protocol::RateRatio;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Bridge {
    pub rung: u32,
    pub intermediate_rate: u32,
    pub ratio: RateRatio,
    /// Delay at the intermediate rate.
    pub delay: usize,
}

impl Bridge {
    pub fn new(source: u32, outer: RateRatio, rung: u32) -> Option<Self> {
        let ratio = audivane_protocol::ratio::fractional_bridge(source, outer, rung)?;
        let delay = match (ratio.up, rung) {
            (1, _) => 0,
            (_, 4) => 17,
            (_, 8) => 12,
            _ => 10,
        };
        Some(Self {
            rung,
            intermediate_rate: source * rung,
            ratio,
            delay,
        })
    }

    pub fn taps(self) -> usize {
        2 * self.delay * self.ratio.up as usize + 1
    }

    pub fn branch_taps(self) -> usize {
        2 * self.delay + 1
    }

    pub fn wire(self) -> audivane_protocol::design::FractionalBridge {
        audivane_protocol::design::FractionalBridge {
            intermediate_rate: self.intermediate_rate,
            ratio: self.ratio,
            taps: self.taps() as u32,
            delay_intermediate_frames: self.delay as u32,
        }
    }

    pub fn kernel(self) -> Vec<f64> {
        let l = self.ratio.up as usize;
        let centre = self.delay * l;
        let mut taps = crate::math::window::kaiser(self.taps(), 26.0);
        for i in 0..centre {
            let offset = centre - i;
            let value = if offset.is_multiple_of(l) {
                0.0
            } else {
                let arg = std::f64::consts::PI * offset as f64 / l as f64;
                taps[i] * arg.sin() / arg
            };
            taps[i] = value;
            taps[2 * centre - i] = value;
        }
        taps[centre] = 1.0;
        taps
    }
}

pub(crate) struct Staged {
    outer: RateRatio,
    bridge: Bridge,
    primary: Upsampler,
    final_stage: RationalResampler,
    scratch: Vec<Vec<f64>>,
    latency: f64,
    span: usize,
}

impl Staged {
    pub(crate) fn new(
        outer: RateRatio,
        bridge: Bridge,
        primary: Upsampler,
        primary_delay: f64,
        taps: &[f64],
        channels: usize,
        max_block: usize,
    ) -> Self {
        let block = max_block.max(1) * bridge.rung as usize;
        let fifo = primary.block_latency_out_frames();
        let mut final_stage = RationalResampler::from_kernel(
            taps,
            bridge.ratio,
            (bridge.delay * bridge.ratio.up as usize) as f64,
            channels,
            block,
        );
        final_stage.configure_bridge(machine_rates().bridge_profile.optimized);
        let latency = (fifo as f64 + primary_delay + bridge.delay as f64) * bridge.ratio.as_f64();
        let span = ((fifo + primary.kernel_taps() - 1) * bridge.ratio.up as usize + taps.len())
            .div_ceil(bridge.ratio.down as usize);
        Self {
            outer,
            bridge,
            primary,
            final_stage,
            scratch: vec![vec![0.0; block]; channels],
            latency,
            span,
        }
    }
}

impl UpsamplerRuntime for Staged {
    fn ratio(&self) -> RateRatio {
        self.outer
    }

    fn fractional_rung(&self) -> Option<u32> {
        Some(self.bridge.rung)
    }

    fn output_frames(&self, n_in: usize) -> usize {
        self.final_stage
            .output_frames(n_in * self.bridge.rung as usize)
    }

    fn process(&mut self, input: &[&[f64]], output: &mut [&mut [f64]]) {
        assert_eq!(input.len(), self.scratch.len());
        assert_eq!(output.len(), self.scratch.len());
        let Some(first) = input.first() else { return };
        let frames = first.len() * self.bridge.rung as usize;
        let mut written: [&mut [f64]; MAX_CHANNELS] = std::array::from_fn(|_| &mut [][..]);
        for (slot, channel) in written.iter_mut().zip(&mut self.scratch) {
            *slot = &mut channel[..frames];
        }
        self.primary.process(input, &mut written[..input.len()]);
        let mut readable: [&[f64]; MAX_CHANNELS] = [&[]; MAX_CHANNELS];
        for (slot, channel) in readable.iter_mut().zip(&self.scratch) {
            *slot = &channel[..frames];
        }
        self.final_stage.process(&readable[..input.len()], output);
    }

    fn reset(&mut self) {
        self.reset_to(0);
    }

    fn reset_to(&mut self, pos: u64) {
        self.primary.reset();
        let modulus = u64::from(self.bridge.ratio.down);
        let intermediate = ((pos % modulus) * u64::from(self.bridge.rung)) % modulus;
        self.final_stage.reset_to(intermediate);
    }

    fn latency_out_frames(&self) -> usize {
        self.latency.round() as usize
    }

    fn latency_out_exact(&self) -> f64 {
        self.latency
    }

    fn scale_output(&mut self, gain: f64) {
        self.final_stage.scale_output(gain);
    }

    fn impulse_span_out_frames(&self) -> usize {
        self.span
    }

    fn split_channels(&mut self) -> Option<Vec<Box<dyn UpsamplerRuntime>>> {
        let scratch = std::mem::take(&mut self.scratch);
        Some(
            self.primary
                .split_channels()
                .into_iter()
                .zip(self.final_stage.split_channels())
                .zip(scratch)
                .map(|((primary, final_stage), scratch)| {
                    Box::new(Self {
                        outer: self.outer,
                        bridge: self.bridge,
                        primary,
                        final_stage,
                        scratch: vec![scratch],
                        latency: self.latency,
                        span: self.span,
                    }) as Box<dyn UpsamplerRuntime>
                })
                .collect(),
        )
    }
}

use super::paths::{self, general, standard};
use super::{
    BuildContext, DesignError, FilterDesign, Grid, KernelDesign, Phase, Plan, Prepared, budget,
};
use crate::upsampling::cpu_bench::KernelRates;
use std::sync::OnceLock;

static MACHINE: OnceLock<KernelRates> = OnceLock::new();

/// Set the daemon's settled rates before validating playback configurations.
pub fn set_machine_rates(rates: &KernelRates) {
    let _ = MACHINE.set(rates.clone());
}

fn machine_rates() -> &'static KernelRates {
    static FLOOR: OnceLock<KernelRates> = OnceLock::new();
    MACHINE
        .get()
        .unwrap_or_else(|| FLOOR.get_or_init(KernelRates::floor))
}

#[derive(Clone, Copy)]
enum Recipe {
    Legacy(paths::fir::Recipe),
    General(general::General),
    Standard(standard::UpsamplerDesign),
}

#[derive(Clone, Copy)]
struct Candidate {
    plan: Plan,
    primary: Option<(Grid, Recipe)>,
}

fn primary_candidate(
    k: &KernelDesign,
    outer: &BuildContext,
    bridge: Bridge,
    search: bool,
) -> Result<Candidate, DesignError> {
    let grid = Grid::primary(outer.source_rate, outer.ratio, bridge.rung);
    let cx = BuildContext {
        ratio: grid.ratio,
        ..*outer
    };
    let (mut plan, recipe) = if super::on_combos(k) {
        let auto = general::automatic(k);
        let recipe_design = if standard::combos::legacy(k) {
            k.clone()
        } else {
            standard::combos::other(k)?;
            standard::combos::twin(k)
        };
        let (r, workspace) = standard::primary_recipe(&recipe_design, &cx, &grid, search)?;
        standard::check_design(&r)?;
        let mut plan = if standard::combos::legacy(k) {
            standard::check_budget(k, r.taps, &cx)?;
            standard::plan(k, r.taps, budget::standard_priced_taps(k, &r), &cx)
        } else {
            standard::combos::budgets(k, r.taps, &cx)?;
            standard::combos::plan(k, &r, &cx, !auto || search)
        };
        plan.grid_taps_exact &= !auto || search;
        plan.workspace_bytes = plan.workspace_bytes.max(workspace);
        (plan, Recipe::Standard(r))
    } else if general::legacy(k) {
        if grid.decimating && matches!(k.shape, super::Shape::Lanczos { .. }) {
            return Err(DesignError::Unsupported(
                "Lanczos needs an output rate at or above the source rate".into(),
            ));
        }
        let r = paths::recipe(k, cx.source_rate, &grid)?;
        let taps = r.taps * grid.up;
        let mixed = matches!(k.phase, Phase::Intermediate { .. });
        budget::check_kernel_taps(taps, cx.ratio, mixed)?;
        if k.phase != Phase::Linear {
            budget::check_cepstral(taps, cx.ratio)?;
        }
        (
            super::kernel_plan(k, if mixed { 4 * taps } else { taps }, &cx),
            Recipe::Legacy(r),
        )
    } else {
        let auto = general::automatic(k);
        let taps = if auto && search {
            Some(super::search::search_grid(k, &cx, grid)?)
        } else {
            None
        };
        let r = general::recipe(k, cx.source_rate, &grid, taps)?;
        let plan = general::admit(k, &r, &cx, !auto || search)?;
        (plan, Recipe::General(r))
    };
    let budget::Callback::Polyphase { taps, .. } = plan.callback else {
        unreachable!("the primary has an integer polyphase callback");
    };
    let block = cx.max_block.max(1) * grid.up;
    let channels = cx.channels as u64;
    let bridge_memory = (bridge.branch_taps() * bridge.ratio.up as usize) as u64
        + channels * (2 * block + bridge.branch_taps() - 1) as u64;
    plan.resident_bytes += 8 * bridge_memory;
    plan.workspace_bytes += 8 * bridge.taps() as u64;
    plan.macs_per_second = if bridge.ratio.up == 1 {
        0.0
    } else {
        f64::from(bridge.intermediate_rate)
            * bridge.ratio.as_f64()
            * bridge.branch_taps() as f64
            * outer.pipelines.max(1) as f64
    };
    plan.callback = budget::Callback::Staged { taps, bridge };
    plan.bridge = Some(bridge);
    Ok(Candidate {
        plan: plan.check_workspace(&cx)?,
        primary: Some((grid, recipe)),
    })
}

fn direct_candidate(
    d: &FilterDesign,
    cx: &BuildContext,
    search: bool,
) -> Result<Candidate, DesignError> {
    if !audivane_protocol::ratio::direct_rational_geometry(cx.ratio) {
        return Err(DesignError::Ratio {
            ratio: cx.ratio,
            need: "direct terms up to 4096 or an eligible FFT primary",
        });
    }
    if let Some(k) = super::standard(d) {
        use audivane_protocol::CutoffMode;
        let cfg = standard::legacy_config_for(k, cx.source_rate, cx.ratio)?;
        if cfg.cutoff_mode == CutoffMode::NyquistStop {
            crate::upsampling::resample::nyquist_stop_check_for(
                cfg.window,
                cfg.manual_taps_for(cx.ratio),
                standard::design_ratio(cx.ratio),
                cfg.kaiser_beta,
            )
            .map_err(|e| DesignError::Claim(e.to_string()))?;
        }
        if search && cfg.auto_taps.is_some() {
            let lower = super::auto::automatic_taps_lower_bound(&cfg, cx.ratio).map_err(|e| {
                DesignError::Band(crate::upsampling::resample::BandError::Automatic(e))
            })?;
            let growth = if matches!(k.phase, Phase::Intermediate { mix, .. } if mix > 0.0 && mix < 1.0)
            {
                4
            } else {
                1
            };
            budget::check_rational(
                lower * growth,
                cx.ratio,
                cx.source_rate,
                budget::MAX_RATIONAL_GRID_TAPS,
                cx.pipelines,
            )?;
        }
    }
    let plan = if search {
        super::searched_single(d, cx)?
    } else {
        super::feasibility_single(d, cx)?
    };
    Ok(Candidate {
        plan,
        primary: None,
    })
}

fn candidates(
    d: &FilterDesign,
    cx: &BuildContext,
    search: bool,
    rates: &KernelRates,
) -> Result<Vec<Candidate>, DesignError> {
    if !audivane_protocol::ratio::rational_geometry(cx.source_rate, cx.ratio) {
        return Err(DesignError::Ratio {
            ratio: cx.ratio,
            need: "a supported fractional playback geometry",
        });
    }
    super::check::check(d).map_err(DesignError::Field)?;
    super::rates::check(d, cx.ratio)?;
    let FilterDesign::Kernel(k) = d else {
        return Err(DesignError::NotAKernel);
    };
    if k.preserve_samples && cx.ratio.is_decimating() {
        return Err(DesignError::Ratio {
            ratio: cx.ratio,
            need: "an output rate at or above the source rate to preserve samples",
        });
    }
    let mut available = Vec::new();
    let mut failure = match direct_candidate(d, cx, search) {
        Ok(direct) => {
            available.push(direct);
            None
        }
        Err(e) => Some(e),
    };
    let mut primary_failure = None;
    for rung in audivane_protocol::ratio::FRACTIONAL_RUNGS {
        let Some(bridge) = Bridge::new(cx.source_rate, cx.ratio, rung) else {
            continue;
        };
        match primary_candidate(k, cx, bridge, search) {
            Ok(candidate) => available.push(candidate),
            Err(e) => {
                primary_failure.get_or_insert(e);
            }
        }
    }
    let mut priced = available
        .into_iter()
        .map(|c| {
            c.plan
                .callback
                .seconds(rates, cx.source_rate, cx.max_block)
                .map(|cost| (cost, c))
        })
        .collect::<Result<Vec<_>, _>>()?;
    priced.sort_by(|a, b| a.0.total_cmp(&b.0));
    if priced.is_empty() {
        failure = primary_failure.or(failure);
        return Err(failure.unwrap_or(DesignError::Ratio {
            ratio: cx.ratio,
            need: "a fractional playback geometry",
        }));
    }
    Ok(priced.into_iter().map(|(_, c)| c).collect())
}

pub fn plan(
    d: &FilterDesign,
    cx: &BuildContext,
    search: bool,
    rates: Option<&KernelRates>,
) -> Result<Plan, DesignError> {
    let d = d.with_output(&cx.output);
    let rates = match rates {
        Some(rates) => rates,
        None => machine_rates(),
    };
    Ok(candidates(&d, cx, search, rates)?[0].plan)
}

pub(crate) fn prepare(d: &FilterDesign, cx: &BuildContext) -> Result<Prepared, DesignError> {
    let d = d.with_output(&cx.output);
    let mut failure = None;
    for candidate in candidates(&d, cx, true, machine_rates())? {
        let result = match candidate.primary {
            None => super::prepare_single(&d, cx),
            Some((grid, recipe)) => prepare_primary(&d, cx, candidate.plan, grid, recipe),
        };
        match result {
            Ok(prepared) => return Ok(prepared),
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    Err(failure.expect("nonempty candidate list"))
}

/// Force a primary rung for comparisons in the release qualification.
#[cfg(feature = "qualification")]
pub fn prepare_at_rung(
    d: &FilterDesign,
    cx: &BuildContext,
    rung: u32,
) -> Result<Prepared, DesignError> {
    let d = d.with_output(&cx.output);
    super::check::check(&d).map_err(DesignError::Field)?;
    super::rates::check(&d, cx.ratio)?;
    let FilterDesign::Kernel(k) = &d else {
        return Err(DesignError::NotAKernel);
    };
    let bridge = Bridge::new(cx.source_rate, cx.ratio, rung).ok_or(DesignError::Ratio {
        ratio: cx.ratio,
        need: "a supported primary at this rung",
    })?;
    if k.preserve_samples && cx.ratio.is_decimating() {
        return Err(DesignError::Ratio {
            ratio: cx.ratio,
            need: "an output rate at or above the source rate to preserve samples",
        });
    }
    let candidate = primary_candidate(k, cx, bridge, true)?;
    let (grid, recipe) = candidate.primary.expect("a primary candidate");
    prepare_primary(&d, cx, candidate.plan, grid, recipe)
}

fn prepare_primary(
    d: &FilterDesign,
    outer: &BuildContext,
    mut plan: Plan,
    grid: Grid,
    recipe: Recipe,
) -> Result<Prepared, DesignError> {
    let FilterDesign::Kernel(k) = d else {
        return Err(DesignError::NotAKernel);
    };
    let cx = BuildContext {
        ratio: grid.ratio,
        ..*outer
    };
    let mut kernel = match recipe {
        Recipe::Legacy(r) => paths::kernel(k, &r, &grid)?,
        Recipe::General(mut r) => general::claimed(k, &mut r, &grid)?,
        Recipe::Standard(r) if standard::combos::legacy(k) => standard::kernel(&r, grid.ratio)?,
        Recipe::Standard(r) => {
            let kernel = standard::combos::kernel(k, &r, grid.ratio)?;
            let band_rate = super::band_rate(cx.source_rate, outer.ratio);
            if let Some(claim) = standard::combos::claim_of(k, &r, band_rate)? {
                super::claim::verify(&kernel, &claim, &grid)?;
            }
            kernel
        }
    };
    budget::check_kernel_taps(kernel.taps.len(), grid.ratio, false)?;
    let safety = super::safety::check_kernel(d, k, &kernel, &cx)?;
    if k.phase == Phase::Linear {
        kernel.delay_exact = (kernel.taps.len() - 1) as f64 * 0.5;
    }
    let bridge = plan.bridge.expect("primary candidate has a bridge");
    let bridge_taps = bridge.kernel();
    let safety = super::safety::check_composed(d, k, &kernel, bridge, &bridge_taps, outer, safety)?;
    plan.resident_bytes = plan.resident_bytes - budget::kernel_resident(plan.grid_taps, &cx)
        + budget::kernel_resident(kernel.taps.len(), &cx);
    plan.grid_taps = kernel.taps.len();
    plan.grid_taps_exact = true;
    plan.callback = budget::Callback::Staged {
        taps: plan.grid_taps,
        bridge,
    };
    Ok(Prepared {
        design: d.clone(),
        source_rate: outer.source_rate,
        ratio: outer.ratio,
        plan,
        kernel: Some(kernel),
        bridge_taps: Some(bridge_taps),
        safety,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::{CutoffMode, OutputConfig, TapsUnit};

    fn context(source_rate: u32, output: u32) -> BuildContext {
        BuildContext {
            source_rate,
            ratio: RateRatio::from_rates(source_rate, output),
            channels: 2,
            max_block: 128,
            pipelines: 4,
            output: OutputConfig::default(),
            workspace: budget::DESIGN_WORKSPACE_FLOOR,
        }
    }

    fn manual(taps: usize, preserve_samples: bool, cutoff_mode: CutoffMode) -> FilterDesign {
        let config = standard::ManualConfig {
            taps,
            taps_unit: TapsUnit::Output,
            preserve_samples,
            cutoff_mode,
            ..Default::default()
        };
        super::super::Named::of(&config.into_upsampler_config().unwrap())
            .unwrap()
            .design
    }

    fn forced(d: &FilterDesign, cx: &BuildContext, rung: u32) -> Prepared {
        let d = d.with_output(&cx.output);
        let FilterDesign::Kernel(k) = &d else {
            unreachable!()
        };
        let bridge = Bridge::new(cx.source_rate, cx.ratio, rung).unwrap();
        let candidate = primary_candidate(k, cx, bridge, true).unwrap();
        let (grid, recipe) = candidate.primary.unwrap();
        prepare_primary(&d, cx, candidate.plan, grid, recipe).unwrap()
    }

    #[cfg(feature = "qualification")]
    #[test]
    fn the_long_bridge_safety_fft_can_fit_between_powers_of_two() {
        use audivane_protocol::design::{
            ArithmeticPath, Cutoff, Length, Sampling, Shape, Stepped, Window,
        };

        let mut cx = context(44_100, 48_000);
        cx.max_block = 512;
        let FilterDesign::Kernel(mut kernel) = super::super::catalogue::recommended() else {
            unreachable!()
        };
        kernel.numerics.path = ArithmeticPath::Fir;
        kernel.shape = Shape::WindowedSinc {
            window: Window::Dpss {
                nw: Some(8.0),
                sampling: Sampling::Symmetric,
            },
            length: Length::PerInput(Stepped::Fixed(524_288)),
            cutoff: Cutoff::Fraction(Stepped::Fixed(0.95)),
        };
        let design = FilterDesign::Kernel(kernel);
        let limited = BuildContext {
            workspace: 5 << 28,
            ..cx
        };
        let Err(error) = prepare_at_rung(&design, &limited, 16) else {
            panic!("workspace refusal");
        };
        assert!(
            error.to_string().contains("fractional bridge safety FFT"),
            "{error}"
        );
        let prepared = prepare_at_rung(&design, &cx, 16).unwrap();
        assert_eq!(prepared.plan.grid_taps, budget::MAX_KERNEL_TAPS);
        assert!(!prepared.safety.nfft.is_power_of_two());
        assert!(prepared.safety.boost_bound_db <= 1.0);
    }

    #[test]
    fn bridge_has_exact_intermediate_sample_instants() {
        for rung in audivane_protocol::ratio::FRACTIONAL_RUNGS {
            let ratio = RateRatio::from_rates(44_100, 3_072_000);
            let g = Bridge::new(44_100, ratio, rung).unwrap();
            let h = g.kernel();
            let stride = g.ratio.up as usize;
            assert_eq!(h.len(), g.taps());
            for (i, &v) in h.iter().step_by(stride).enumerate() {
                assert_eq!(v, f64::from(u8::from(i == g.delay)));
            }
            let response = |f: f64| {
                let df = f / (f64::from(g.intermediate_rate) * stride as f64);
                h.iter()
                    .enumerate()
                    .map(|(i, &h)| {
                        h * (std::f64::consts::TAU
                            * df
                            * (i as f64 - g.delay as f64 * stride as f64))
                            .cos()
                    })
                    .sum::<f64>()
                    / stride as f64
            };
            for i in 0..=16 {
                let f = 44_100.0 * f64::from(i) / 16.0;
                assert!((response(f) - 1.0).abs() < 1e-11, "{g:?} at {f}");
                let stop = f64::from(g.intermediate_rate) - 44_100.0 + 977.0 * f64::from(i);
                assert!(
                    response(stop).abs() < 10f64.powf(-235.0 / 20.0),
                    "{g:?} at {stop}"
                );
            }
        }
    }

    #[test]
    fn stage_counts_reset_and_split_on_every_external_phase() {
        let d = manual(256, false, CutoffMode::Fraction);
        for (source, output, rung) in [
            (44_100, 3_072_000, 16),
            (96_000, 44_100, 4),
            (192_000, 48_000, 4),
        ] {
            let cx = context(source, output);
            let prepared = forced(&d, &cx, rung);
            let mut whole = super::super::build(&prepared, &cx, 0.0).unwrap().unwrap();
            let mut split = super::super::build(&prepared, &cx, 0.0).unwrap().unwrap();
            let mut split = split.split_channels().unwrap();
            let ratio = cx.ratio;
            let a: [f64; 128] = std::array::from_fn(|i| (i as f64 / 17.0).sin());
            let b = a.map(|v| -0.4 * v);
            let max = ratio.max_frames_out(cx.max_block);
            let mut x = vec![0.0; max];
            let mut y = x.clone();
            let mut z = x.clone();
            for p in 0..u64::from(ratio.down) {
                let p = p + (u64::MAX / 2 / u64::from(ratio.down)) * u64::from(ratio.down);
                whole.reset_to(p);
                split.iter_mut().for_each(|lane| lane.reset_to(p));
                let mut pos = p;
                for n in [0, 1, 2, 1, 113, 0, 128, 79] {
                    let count = ratio.frames_out(pos, n);
                    assert_eq!(whole.output_frames(n), count);
                    whole.process(&[&a[..n], &b[..n]], &mut [&mut x[..count], &mut y[..count]]);
                    for (lane, (input, expected)) in split.iter_mut().zip([(&a, &x), (&b, &y)]) {
                        assert_eq!(lane.output_frames(n), count);
                        lane.process(&[&input[..n]], &mut [&mut z[..count]]);
                        assert_eq!(&z[..count], &expected[..count]);
                    }
                    pos += n as u64;
                }
            }
            let bridge = prepared.plan.bridge.unwrap();
            let length = prepared.plan.grid_taps;
            let latency =
                (cx.max_block * rung as usize + bridge.delay) as f64 + (length - 1) as f64 / 2.0;
            assert_eq!(whole.latency_out_exact(), latency * bridge.ratio.as_f64());
        }
    }

    #[test]
    fn external_cutoff_and_length_stay_on_their_physical_grid() {
        let d = manual(320, false, CutoffMode::NyquistStop);
        let cx = context(96_000, 44_100);
        for rung in [4, 8, 16] {
            let p = forced(&d, &cx, rung);
            assert_eq!(
                p.plan.grid_taps,
                (320.0 * f64::from(96_000 * rung) / 44_100.0).round() as usize
            );
            let h = p.kernel.unwrap().taps;
            let f = 22_050.0 / f64::from(96_000 * rung);
            let center = (h.len() - 1) as f64 / 2.0;
            let at_nyquist = h
                .iter()
                .enumerate()
                .map(|(i, &h)| h * (std::f64::consts::TAU * f * (i as f64 - center)).cos())
                .sum::<f64>()
                / f64::from(rung);
            assert!(
                at_nyquist.abs() < 10f64.powf(-130.0 / 20.0),
                "{rung}: {at_nyquist}"
            );
        }
    }
    #[test]
    fn a_staged_decimator_keeps_passband_tones_and_rejects_a_fold() {
        let d = manual(1024, false, CutoffMode::NyquistStop);
        let cx = context(96_000, 44_100);
        let prepared = forced(&d, &cx, 4);
        let mut rt = super::super::build(&prepared, &cx, 0.0).unwrap().unwrap();
        let mut x = [0.0; 128];
        let mut a = [0.0; 60];
        let mut b = [0.0; 60];
        let mut rms = |frequency: f64| {
            rt.reset();
            let mut power = 0.0;
            let mut count = 0;
            for block in 0..128 {
                for (i, x) in x.iter_mut().enumerate() {
                    let t = (block * 128 + i) as f64 / 96_000.0;
                    *x = (std::f64::consts::TAU * frequency * t).sin();
                }
                let frames = rt.output_frames(x.len());
                rt.process(&[&x, &x], &mut [&mut a[..frames], &mut b[..frames]]);
                if block >= 64 {
                    power += a[..frames].iter().map(|x| x * x).sum::<f64>();
                    count += frames;
                }
            }
            (power / f64::from(count as u32)).sqrt()
        };
        assert!((rms(19_000.0) - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-3);
        assert!(rms(24_000.0) < 1e-7);
    }

    #[test]
    fn preserved_samples_survive_at_coincident_output_instants() {
        let cx = context(44_100, 48_000);
        let d = manual(1201, true, CutoffMode::Fraction);
        let prepared = forced(&d, &cx, 4);
        let bridge = prepared.plan.bridge.unwrap();
        let mut rt = super::super::build(&prepared, &cx, 0.0).unwrap().unwrap();
        let l = bridge.ratio.up as usize;
        let m = bridge.ratio.down as usize;
        let delay = (cx.max_block * 4 + prepared.kernel.unwrap().delay + bridge.delay) * l;
        let input_at = (0..m)
            .find(|i| (i * 4 * l + delay).is_multiple_of(m))
            .unwrap();
        let output_at = (input_at * 4 * l + delay) / m;
        let mut seen = 0;
        let mut found = false;
        for block in 0..12 {
            let mut x = [0.0; 128];
            if input_at / 128 == block {
                x[input_at % 128] = 0.375;
            }
            let mut a = vec![0.0; rt.output_frames(x.len())];
            let mut b = a.clone();
            rt.process(&[&x, &x], &mut [&mut a, &mut b]);
            if output_at >= seen && output_at < seen + a.len() {
                assert!((a[output_at - seen] - 0.375).abs() < 2e-14);
                found = true;
            }
            seen += a.len();
        }
        assert!(found);
    }

    #[test]
    fn a_fixed_duration_over_the_primary_ceiling_is_refused() {
        let cx = context(44_100, 48_000);
        let d = manual(budget::MAX_KERNEL_TAPS, false, CutoffMode::Fraction);
        assert!(matches!(
            plan(&d, &cx, true, None),
            Err(DesignError::Budget(_))
        ));
    }
}
