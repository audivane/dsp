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
mod tests;
