//! Stem playback: status, models, precision and the per-stem mix.

use super::crossfeed::WidthShapeArg;
use super::eq::FilterKindArg;
use super::*;
use audivane_protocol::ipc::{
    StemControl, StemCrossfeed, StemDynamics, StemName, StemStereo, StemsEngineKind, StemsFallback,
    StemsImport, StemsLayout, StemsModelInfo, StemsPrecision, StemsState, StemsStatus,
};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StemArg {
    Drums,
    Bass,
    Vocals,
    Guitar,
    Piano,
    Other,
}

impl From<StemArg> for StemName {
    fn from(s: StemArg) -> Self {
        match s {
            StemArg::Drums => Self::Drums,
            StemArg::Bass => Self::Bass,
            StemArg::Vocals => Self::Vocals,
            StemArg::Guitar => Self::Guitar,
            StemArg::Piano => Self::Piano,
            StemArg::Other => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StemCrossfeedArg {
    None,
    Bs2bDefault,
    Bs2bChuMoy,
    Bs2bJanMeier,
    Linkwitz,
}

impl From<StemCrossfeedArg> for StemCrossfeed {
    fn from(c: StemCrossfeedArg) -> Self {
        match c {
            StemCrossfeedArg::None => Self::None,
            StemCrossfeedArg::Bs2bDefault => Self::Bs2bDefault,
            StemCrossfeedArg::Bs2bChuMoy => Self::Bs2bChuMoy,
            StemCrossfeedArg::Bs2bJanMeier => Self::Bs2bJanMeier,
            StemCrossfeedArg::Linkwitz => Self::Linkwitz,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StemsPrecisionArg {
    Auto,
    Full,
    Efficient,
}

impl From<StemsPrecisionArg> for StemsPrecision {
    fn from(p: StemsPrecisionArg) -> Self {
        match p {
            StemsPrecisionArg::Auto => Self::Auto,
            StemsPrecisionArg::Full => Self::Full,
            StemsPrecisionArg::Efficient => Self::Efficient,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StemsLayoutArg {
    Four,
    Six,
}

impl From<StemsLayoutArg> for StemsLayout {
    fn from(l: StemsLayoutArg) -> Self {
        match l {
            StemsLayoutArg::Four => Self::Four,
            StemsLayoutArg::Six => Self::Six,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StemsFallbackArg {
    Dry,
    Silence,
}

impl From<StemsFallbackArg> for StemsFallback {
    fn from(f: StemsFallbackArg) -> Self {
        match f {
            StemsFallbackArg::Dry => Self::Dry,
            StemsFallbackArg::Silence => Self::Silence,
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum StemsCommand {
    /// The stage's state, latency and mix (the default).
    Status,
    /// Turn stem playback on (a model must be chosen).
    On,
    /// Turn stem playback off: the source plays undelayed again.
    Off,
    /// Choose the model (an id from `models`; `none` for none).
    Model { id: String },
    /// How the native engine computes: `auto` (efficient, stepped up if it
    /// falls behind), `full` (reference quality, more CPU) or `efficient`
    /// (8-bit weights, about 3x less CPU). Models on tract run full.
    Precision {
        #[arg(value_enum)]
        precision: StemsPrecisionArg,
    },
    /// Four stems, or six (experimental).
    Layout {
        #[arg(value_enum)]
        layout: StemsLayoutArg,
    },
    /// Set one stem's level or mute (other settings are kept).
    Set {
        #[arg(value_enum)]
        stem: StemArg,
        /// Level, -24 to +6 dB.
        #[arg(long, allow_hyphen_values = true)]
        gain: Option<f64>,
        #[arg(long, conflicts_with = "unmute")]
        mute: bool,
        #[arg(long)]
        unmute: bool,
        /// The layout's bank to edit (default: the current layout).
        #[arg(long, value_enum)]
        bank: Option<StemsLayoutArg>,
    },
    /// Set the residual (the source minus the stems: what no stem carries).
    /// Muting it with other stems leaves only the unmuted stems.
    Residual {
        /// Level, -24 to +6 dB.
        #[arg(long, allow_hyphen_values = true)]
        gain: Option<f64>,
        #[arg(long, conflicts_with = "unmute")]
        mute: bool,
        #[arg(long)]
        unmute: bool,
    },
    /// What plays while the stems are missing: `dry` (the source) or
    /// `silence`.
    Fallback {
        #[arg(value_enum)]
        fallback: StemsFallbackArg,
    },
    /// Add an EQ band to a stem (up to 4; ±12 dB, 20 Hz to 20 kHz).
    EqAdd {
        #[arg(value_enum)]
        stem: StemArg,
        #[arg(long = "kind", alias = "type", value_enum, default_value_t = FilterKindArg::Peaking)]
        kind: FilterKindArg,
        #[arg(long)]
        freq: f64,
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        gain: f64,
        #[arg(long, default_value_t = std::f64::consts::FRAC_1_SQRT_2)]
        q: f64,
        #[arg(long, value_enum)]
        bank: Option<StemsLayoutArg>,
    },
    /// Set one stem's stereo controls: width, pan and crossfeed (other
    /// settings are kept). They add to any crossfeed or width the outputs'
    /// chains apply.
    Stereo {
        #[arg(value_enum)]
        stem: StemArg,
        /// Width, 0 to 200 % (0 mono, 100 unchanged).
        #[arg(long)]
        width: Option<f64>,
        /// `flat` (every frequency) or `above-bass` (the width above the
        /// corner only).
        #[arg(long, value_enum)]
        shape: Option<WidthShapeArg>,
        /// Corner of the `above-bass` shape, 200 to 2000 Hz.
        #[arg(long)]
        corner_hz: Option<f64>,
        /// Pan, -100 (left) to 100 (right) %.
        #[arg(long, allow_hyphen_values = true)]
        pan: Option<f64>,
        /// Crossfeed (`none` by default).
        #[arg(long, value_enum)]
        crossfeed: Option<StemCrossfeedArg>,
        /// Clear the stem's stereo controls first.
        #[arg(long)]
        reset: bool,
        #[arg(long, value_enum)]
        bank: Option<StemsLayoutArg>,
    },
    /// Set one stem's compressor (other settings are kept): a linked peak
    /// compressor after the EQ, without lookahead or automatic makeup. A
    /// stem without one starts from threshold -18 dB, ratio 3, attack
    /// 10 ms, release 150 ms, knee 6 dB.
    Dynamics {
        #[arg(value_enum)]
        stem: StemArg,
        /// Threshold, -60 to 0 dBFS.
        #[arg(long, allow_hyphen_values = true)]
        threshold: Option<f64>,
        /// Ratio, 1 to 20.
        #[arg(long)]
        ratio: Option<f64>,
        /// Attack, 0.1 to 200 ms.
        #[arg(long)]
        attack_ms: Option<f64>,
        /// Release, 5 to 2000 ms.
        #[arg(long)]
        release_ms: Option<f64>,
        /// Knee width, 0 to 24 dB.
        #[arg(long)]
        knee: Option<f64>,
        /// Makeup gain, 0 to 24 dB.
        #[arg(long)]
        makeup: Option<f64>,
        /// Bypass it (the settings are kept).
        #[arg(long, conflicts_with = "on")]
        off: bool,
        /// Turn it back on.
        #[arg(long)]
        on: bool,
        /// Remove it (with other options: start from the defaults).
        #[arg(long)]
        reset: bool,
        #[arg(long, value_enum)]
        bank: Option<StemsLayoutArg>,
    },
    /// Remove a stem's EQ bands.
    EqClear {
        #[arg(value_enum)]
        stem: StemArg,
        #[arg(long, value_enum)]
        bank: Option<StemsLayoutArg>,
    },
    /// Return a bank to neutral (every stem at 0 dB, unmuted, no EQ).
    Reset {
        #[arg(long, value_enum)]
        bank: Option<StemsLayoutArg>,
    },
    /// Load again a model that failed, that was turned off as too slow or
    /// that was held back after the engine stopped unexpectedly.
    Retry,
    /// Installed models.
    Models,
    /// Import a model folder (ONNX graphs and their JSON description; no
    /// file in it is executed). Runs in the background: see `status`.
    Import { path: PathBuf },
    /// Remove an installed model (not the selected one).
    Remove { id: String },
}

fn set_stems(client: &mut Client, call: Call) -> CtlResult<StemsStatus> {
    Ok(serde_json::from_value(client.call(call)?)?)
}

fn empty_set() -> Call {
    Call::SetStems {
        enabled: None,
        model: None,
        layout: None,
        precision: None,
        bank: None,
        controls: None,
        reset: None,
        residual: None,
        fallback: None,
        retry: false,
    }
}

fn with(f: impl FnOnce(&mut Call)) -> Call {
    let mut c = empty_set();
    f(&mut c);
    c
}

/// The stored control of `stem` in `bank` (neutral when not stored).
fn current_control(
    client: &mut Client,
    bank: Option<StemsLayoutArg>,
    stem: StemName,
) -> CtlResult<(StemsLayout, StemControl)> {
    let cfg: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
    let bank = bank.map_or(cfg.stems.layout, StemsLayout::from);
    let c = cfg.stems.bank(bank).get(&stem).cloned().unwrap_or_default();
    Ok((bank, c))
}

fn set_control(
    client: &mut Client,
    bank: StemsLayout,
    stem: StemName,
    control: StemControl,
) -> CtlResult<StemsStatus> {
    set_stems(
        client,
        with(|c| {
            if let Call::SetStems {
                bank: b, controls, ..
            } = c
            {
                *b = Some(bank);
                *controls = Some(BTreeMap::from([(stem, control)]));
            }
        }),
    )
}

pub(crate) fn stems_dispatch(
    client: &mut Client,
    command: Option<StemsCommand>,
    json: bool,
) -> CtlResult<i32> {
    let command = command.unwrap_or(StemsCommand::Status);
    let status = match command {
        StemsCommand::Status => {
            let st: Status = serde_json::from_value(client.call(Call::Status)?)?;
            st.stems.unwrap_or_default()
        }
        StemsCommand::On => set_stems(
            client,
            with(|c| {
                if let Call::SetStems { enabled, .. } = c {
                    *enabled = Some(true);
                }
            }),
        )?,
        StemsCommand::Off => set_stems(
            client,
            with(|c| {
                if let Call::SetStems { enabled, .. } = c {
                    *enabled = Some(false);
                }
            }),
        )?,
        StemsCommand::Model { id } => {
            let id = if id.eq_ignore_ascii_case("none") {
                String::new()
            } else {
                id
            };
            set_stems(
                client,
                with(|c| {
                    if let Call::SetStems { model, .. } = c {
                        *model = Some(id);
                    }
                }),
            )?
        }
        StemsCommand::Precision { precision: p } => set_stems(
            client,
            with(|c| {
                if let Call::SetStems { precision, .. } = c {
                    *precision = Some(p.into());
                }
            }),
        )?,
        StemsCommand::Layout { layout: l } => set_stems(
            client,
            with(|c| {
                if let Call::SetStems { layout, .. } = c {
                    *layout = Some(l.into());
                }
            }),
        )?,
        StemsCommand::Set {
            stem,
            gain,
            mute,
            unmute,
            bank,
        } => {
            if gain.is_none() && !mute && !unmute {
                bail!("nothing to set: give --gain, --mute or --unmute");
            }
            if let Some(g) = gain
                && !g.is_finite()
            {
                bail!("invalid --gain {g}: expected -24 to 6 dB");
            }
            let stem = StemName::from(stem);
            let (bank, mut control) = current_control(client, bank, stem)?;
            if let Some(g) = gain {
                control.gain_db = g;
            }
            if mute {
                control.muted = true;
            }
            if unmute {
                control.muted = false;
            }
            set_control(client, bank, stem, control)?
        }
        StemsCommand::EqAdd {
            stem,
            kind,
            freq,
            gain,
            q,
            bank,
        } => {
            let stem = StemName::from(stem);
            let (bank, mut control) = current_control(client, bank, stem)?;
            control.eq.push(Band {
                kind: kind.into(),
                freq_hz: freq,
                gain_db: gain,
                q,
                enabled: true,
            });
            set_control(client, bank, stem, control)?
        }
        StemsCommand::Stereo {
            stem,
            width,
            shape,
            corner_hz,
            pan,
            crossfeed,
            reset,
            bank,
        } => {
            if !reset
                && width.is_none()
                && shape.is_none()
                && corner_hz.is_none()
                && pan.is_none()
                && crossfeed.is_none()
            {
                bail!(
                    "nothing to set: give --width, --shape, --corner-hz, --pan, --crossfeed or --reset"
                );
            }
            for (name, v) in [
                ("--width", width),
                ("--corner-hz", corner_hz),
                ("--pan", pan),
            ] {
                if let Some(v) = v
                    && !v.is_finite()
                {
                    bail!("invalid {name} {v}");
                }
            }
            let stem = StemName::from(stem);
            let (bank, mut control) = current_control(client, bank, stem)?;
            let mut st = if reset {
                StemStereo::default()
            } else {
                control.stereo.take().unwrap_or_default()
            };
            if let Some(w) = width {
                st.width = w / 100.0;
            }
            if let Some(s) = shape {
                st.width_shape = s.into();
            }
            if let Some(hz) = corner_hz {
                st.width_corner_hz = hz;
            }
            if let Some(p) = pan {
                st.pan = p / 100.0;
            }
            if let Some(c) = crossfeed {
                st.crossfeed = c.into();
            }
            control.stereo = (st != StemStereo::default()).then_some(st);
            set_control(client, bank, stem, control)?
        }
        StemsCommand::Dynamics {
            stem,
            threshold,
            ratio,
            attack_ms,
            release_ms,
            knee,
            makeup,
            off,
            on,
            reset,
            bank,
        } => {
            let values = [
                ("--threshold", threshold),
                ("--ratio", ratio),
                ("--attack-ms", attack_ms),
                ("--release-ms", release_ms),
                ("--knee", knee),
                ("--makeup", makeup),
            ];
            let edits = values.iter().any(|(_, v)| v.is_some()) || off || on;
            if !reset && !edits {
                bail!(
                    "nothing to set: give --threshold, --ratio, --attack-ms, --release-ms, --knee, --makeup, --on, --off or --reset"
                );
            }
            for (name, v) in values {
                if let Some(v) = v
                    && !v.is_finite()
                {
                    bail!("invalid {name} {v}");
                }
            }
            let stem = StemName::from(stem);
            let (bank, mut control) = current_control(client, bank, stem)?;
            control.dynamics = if reset && !edits {
                None
            } else {
                let mut d = if reset {
                    StemDynamics::default()
                } else {
                    control.dynamics.take().unwrap_or_default()
                };
                if let Some(v) = threshold {
                    d.threshold_db = v;
                }
                if let Some(v) = ratio {
                    d.ratio = v;
                }
                if let Some(v) = attack_ms {
                    d.attack_ms = v;
                }
                if let Some(v) = release_ms {
                    d.release_ms = v;
                }
                if let Some(v) = knee {
                    d.knee_db = v;
                }
                if let Some(v) = makeup {
                    d.makeup_db = v;
                }
                if off || on {
                    d.enabled = on;
                }
                Some(d)
            };
            set_control(client, bank, stem, control)?
        }
        StemsCommand::Residual { gain, mute, unmute } => {
            if gain.is_none() && !mute && !unmute {
                bail!("nothing to set: give --gain, --mute or --unmute");
            }
            if let Some(g) = gain
                && !g.is_finite()
            {
                bail!("invalid --gain {g}: expected -24 to 6 dB");
            }
            let cfg: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut r = cfg.stems.residual.unwrap_or_default();
            if let Some(g) = gain {
                r.gain_db = g;
            }
            if mute || unmute {
                r.muted = mute;
            }
            set_stems(
                client,
                with(|c| {
                    if let Call::SetStems { residual, .. } = c {
                        *residual = Some(r);
                    }
                }),
            )?
        }
        StemsCommand::Fallback { fallback: f } => set_stems(
            client,
            with(|c| {
                if let Call::SetStems { fallback, .. } = c {
                    *fallback = Some(f.into());
                }
            }),
        )?,
        StemsCommand::EqClear { stem, bank } => {
            let stem = StemName::from(stem);
            let (bank, mut control) = current_control(client, bank, stem)?;
            control.eq.clear();
            set_control(client, bank, stem, control)?
        }
        StemsCommand::Reset { bank: b } => set_stems(
            client,
            with(|c| {
                if let Call::SetStems { bank, reset, .. } = c {
                    *bank = b.map(StemsLayout::from);
                    *reset = Some(true);
                }
            }),
        )?,
        StemsCommand::Retry => set_stems(
            client,
            with(|c| {
                if let Call::SetStems { retry, .. } = c {
                    *retry = true;
                }
            }),
        )?,
        StemsCommand::Models => {
            let models: Vec<StemsModelInfo> =
                serde_json::from_value(client.call(Call::ListStemsModels)?)?;
            if json {
                print_json(&serde_json::to_value(&models)?)?;
            } else if models.is_empty() {
                println!("no stem models available (import one with `avdsp ctl stems import`)");
            } else {
                for m in &models {
                    println!("{}", format_model(m));
                }
            }
            return Ok(0);
        }
        StemsCommand::Import { path } => {
            let path = std::path::absolute(&path)
                .with_context(|| format!("cannot resolve {}", path.display()))?;
            client.call(Call::ImportStemsModel {
                path: path.to_string_lossy().into_owned(),
            })?;
            if !json {
                println!("importing {} (see `avdsp ctl stems`)", path.display());
            }
            return Ok(0);
        }
        StemsCommand::Remove { id } => {
            client.call(Call::RemoveStemsModel { id: id.clone() })?;
            if !json {
                println!("removed {id}");
            }
            return Ok(0);
        }
    };
    if json {
        print_json(&serde_json::to_value(&status)?)?;
    } else {
        println!("{}", format_stems(&status));
    }
    Ok(0)
}

fn layout_str(l: StemsLayout) -> &'static str {
    match l {
        StemsLayout::Four => "four",
        StemsLayout::Six => "six",
    }
}

fn precision_str(p: StemsPrecision) -> &'static str {
    match p {
        StemsPrecision::Auto => "auto",
        StemsPrecision::Full => "full",
        StemsPrecision::Efficient => "efficient",
    }
}

fn state_str(s: StemsState) -> &'static str {
    match s {
        StemsState::Off => "off",
        StemsState::Loading => "loading",
        StemsState::Warming => "warming up",
        StemsState::Active => "active",
        StemsState::Fallback => "falling back (late stems)",
        StemsState::Overloaded => "off (too slow)",
        StemsState::Error => "error",
        StemsState::Idle => "idle",
    }
}

pub(crate) fn format_stems(s: &StemsStatus) -> String {
    let mut out = format!("stems: {}", state_str(s.state));
    if let Some(m) = &s.model {
        out += &format!(", model {m}");
    }
    out += &format!(", {} stems", layout_str(s.layout));
    if s.enabled && s.latency_ms > 0.0 {
        out += &format!(", {:.0} ms delay", s.latency_ms);
    }
    if s.misses > 0 {
        out += &format!(", {} late ({:.0} ms dry)", s.misses, s.fallback_ms);
    }
    if let Some(e) = &s.engine {
        out += &format!(
            "\n  engine: {} {}, {} thread{}",
            match e.kind {
                StemsEngineKind::Native => "native",
                StemsEngineKind::Tract => "reference (tract)",
            },
            precision_str(e.precision),
            e.threads,
            if e.threads == 1 { "" } else { "s" }
        );
        if let Some(r) = &e.reason {
            out += &format!(" ({r})");
        }
    }
    if s.hop_ms_p99 > 0.0 {
        out += &format!(
            "\n  separation: p99 {:.1} ms per block (deadline {:.1} ms), {:.0}% of a core",
            s.hop_ms_p99,
            s.deadline_ms,
            s.cpu_share * 100.0
        );
    }
    if let Some(a) = &s.adjusted {
        out += &format!("\n  {a}");
    }
    if s.silent_fallback {
        out += "\n  missing stems play silence";
    }
    if !s.gain_reduction_db.is_empty() {
        let gr: Vec<String> = s
            .gain_reduction_db
            .iter()
            .map(|(stem, db)| format!("{} {db:.1} dB", stem.as_str()))
            .collect();
        out += &format!("\n  gain reduction: {}", gr.join(", "));
    }
    if let Some(e) = &s.error {
        out += &format!("\n  {e}");
    }
    match &s.import {
        Some(StemsImport::Running { step, .. }) => out += &format!("\n  import: {step}"),
        Some(StemsImport::Done { id, .. }) => out += &format!("\n  import: installed {id}"),
        Some(StemsImport::Failed { error, .. }) => out += &format!("\n  import failed: {error}"),
        None => {}
    }
    out
}

fn format_model(m: &StemsModelInfo) -> String {
    let layouts: Vec<&str> = m.layouts.iter().map(|l| layout_str(*l)).collect();
    let mut out = format!(
        "{}  {}{} ({} stems)",
        m.id,
        m.name,
        if m.bundled { " [bundled]" } else { "" },
        layouts.join(", "),
    );
    if let Some(e) = &m.error {
        out += &format!("\n  {e}");
    }
    out
}
