//! Harmonic distortion (tube / THD) commands.

mod print;
mod report;
mod wiring;
use audivane_protocol::{
    CircuitModel, HarmonicsDevice, HarmonicsDeviceKind, HarmonicsInputJack, HarmonicsJackLevel,
    HarmonicsModelKind,
};
use wiring::*;

pub(crate) use print::*;
pub(crate) use report::*;

use super::*;

#[derive(Subcommand, Debug)]
pub enum HarmonicsCommand {
    /// Print the current layers and the stage's readouts.
    Show,
    /// Turn harmonics off.
    Off,
    /// List the built-in layer presets.
    Presets,
    /// One layer from a preset (see `presets`).
    Preset {
        /// Preset id.
        id: String,
        #[command(flatten)]
        layer: HarmonicsLayerArgs,
    },
    /// List the built-in system presets (whole stages standing for a
    /// typical piece of gear).
    Systems,
    /// Replace the whole stage with a system preset (see `systems`): its
    /// layers, each from a layer preset, its output stage and
    /// volume position.
    System {
        /// System id.
        id: String,
    },
    /// The `triode` preset (dominant 2nd harmonic, subtle 3rd/4th).
    Triode {
        #[command(flatten)]
        layer: HarmonicsLayerArgs,
    },
    /// The `pentode` preset (dominant 3rd harmonic, subtle 2nd/5th).
    Pentode {
        #[command(flatten)]
        layer: HarmonicsLayerArgs,
    },
    /// A Chebyshev layer with your own levels, relative to the fundamental
    /// for a 0 dBFS sine at drive 0 dB (orders left out are off).
    Custom {
        /// 2nd harmonic level in dB (-120..=-20).
        #[arg(long, allow_hyphen_values = true)]
        h2_db: Option<f64>,
        /// 3rd harmonic level in dB (-120..=-20).
        #[arg(long, allow_hyphen_values = true)]
        h3_db: Option<f64>,
        /// 4th harmonic level in dB (-120..=-20).
        #[arg(long, allow_hyphen_values = true)]
        h4_db: Option<f64>,
        /// 5th harmonic level in dB (-120..=-20).
        #[arg(long, allow_hyphen_values = true)]
        h5_db: Option<f64>,
        /// 6th harmonic level in dB (-120..=-20).
        #[arg(long, allow_hyphen_values = true)]
        h6_db: Option<f64>,
        /// 7th harmonic level in dB (-120..=-20).
        #[arg(long, allow_hyphen_values = true)]
        h7_db: Option<f64>,
        /// 8th harmonic level in dB (-120..=-20).
        #[arg(long, allow_hyphen_values = true)]
        h8_db: Option<f64>,
        /// 9th harmonic level in dB (-120..=-20).
        #[arg(long, allow_hyphen_values = true)]
        h9_db: Option<f64>,
        /// Sign of each order's term from H2 up, one `+` or `-` each (e.g.
        /// `+-+-`); orders left out keep the default (H3 `-`, others `+`).
        #[arg(long, allow_hyphen_values = true, value_parser = parse_harmonic_signs)]
        signs: Option<[HarmonicSign; HARMONICS_ORDERS]>,
        /// Flip every even order's sign.
        #[arg(long)]
        invert_even: bool,
        #[command(flatten)]
        layer: HarmonicsLayerArgs,
    },
    /// A flux (transformer or tape core saturation) layer.
    Flux {
        /// Low-shelf corner in Hz (1..=5000): the boost starts below it.
        #[arg(long)]
        corner_hz: f64,
        /// Low-frequency boost in dB (0..=40).
        #[arg(long)]
        boost_db: f64,
        /// H3 in dBc for a 0 dBFS sine at `--at-hz` (-120..=-3).
        #[arg(long, allow_hyphen_values = true)]
        h3_db: f64,
        /// Calibration frequency in Hz (5..=1000).
        #[arg(long)]
        at_hz: f64,
        /// Add the layer to the current ones instead of replacing them.
        #[arg(long)]
        add: bool,
    },
    /// Make flux layer N (as numbered by `show`, from 1) follow the output
    /// stage's transformer: its corner and calibration derive from the
    /// output stage's bass corner (`output low`) and a core size, the
    /// full-power low corner over that bass corner (1..=20). `se` (4.8) is a
    /// gapped single-ended transformer, `pp` (6) push-pull; larger is a
    /// smaller core. `off` keeps the layer's own fields.
    FluxLink {
        index: usize,
        /// Core size, `se`, `pp` or `off`.
        #[arg(value_name = "RATIO|se|pp|off", value_parser = parse_flux_link)]
        ratio: FluxLinkArg,
    },
    /// A tape magnetic hysteresis (Jiles-Atherton) layer.
    Hysteresis {
        /// Saturation character (0..=1): lower emphasizes Rayleigh pinning,
        /// higher pushes deeper into the soft Langevin knee near full scale.
        #[arg(long, default_value_t = 0.5)]
        saturation: f64,
        /// Hysteresis loop width (0..=1): 0 is anhysteretic, 1 is a wide loop.
        #[arg(long, default_value_t = 0.35)]
        width: f64,
        /// Distortion wet amount (0..=1).
        #[arg(long, default_value_t = 1.0)]
        amount: f64,
        /// H3 in dBc for a 0 dBFS sine at `--at-hz` (at amount 1, -120..=-10).
        #[arg(long, allow_hyphen_values = true)]
        h3_db: f64,
        /// Calibration frequency in Hz (20..=5000).
        #[arg(long, default_value_t = 1_000.0)]
        at_hz: f64,
        /// Record/playback bass EQ pair, `HZ:DB` (corner 20..=500 Hz, boost
        /// into the core 0..=12 dB, 12 dB/oct; exact inverse after it): the
        /// distortion rises toward the bass, the music stays flat.
        #[arg(long, value_parser = parse_bass_eq)]
        bass_eq: Option<TiltShelf>,
        /// DC offset of the core's field (-1..=1, in units of its
        /// saturation knee): adds H2 and the other even orders.
        #[arg(long, allow_hyphen_values = true)]
        asymmetry: Option<f64>,
        /// Add the layer to the current ones instead of replacing them.
        #[arg(long)]
        add: bool,
    },
    /// Remove layer N (as numbered by `show`, from 1).
    Remove { index: usize },
    /// Move layer N to position TO (as numbered by `show`, from 1); the
    /// order is the chain's.
    Move { index: usize, to: usize },
    /// List the built-in output stage presets (amp output impedance and
    /// transformer/filter bandwidth).
    Outputs,
    /// List the built-in load impedance curves (speakers and headphones).
    Loads,
    /// Configure the amp's output stage (output impedance, transformer
    /// bandwidth and load).
    Output {
        #[command(subcommand)]
        command: HarmonicsOutputCommand,
    },
    /// The amp as a runtime circuit (tubes, coupling, supply, output
    /// transformer, into the output stage's load), run instead of the
    /// layers when on.
    Circuit {
        #[command(subcommand)]
        command: HarmonicsCircuitCommand,
    },
}

#[derive(Subcommand, Debug)]
pub enum HarmonicsCircuitCommand {
    /// Print the circuit (JSON) and whether it runs.
    Show,
    /// List the built-in circuit presets.
    Presets,
    /// Load a circuit preset (see `presets`) and run it.
    Preset {
        /// Circuit preset id.
        id: String,
    },
    /// Run the circuit instead of the layers.
    On,
    /// Run the layers (the circuit is kept, for A/B).
    Off,
    /// Set circuit fields by path, e.g. `supply.kind=tube_rectifier
    /// supply.mains_hz=50 bias=cathode power.bias_v=-70
    /// transformer.gap_share=0.6` (values as JSON; `null` clears an
    /// optional field).
    Set {
        /// `path=value` pairs.
        #[arg(required = true, allow_hyphen_values = true)]
        fields: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum HarmonicsOutputCommand {
    /// Print the current output stage and its load.
    Show,
    /// Turn the output stage off (keeping its settings).
    Off,
    /// Turn the output stage on (starting from `set_triode` if unset).
    On,
    /// Apply a built-in output stage preset (see `outputs`), keeping the
    /// current load.
    Preset {
        /// Output stage preset id.
        id: String,
    },
    /// Set the midband output impedance in ohms (0..=1000).
    Source {
        /// Output impedance in ohms.
        ohm: f64,
    },
    /// Set the nominal load impedance (tap) in ohms (1..=1000).
    Nominal {
        /// Nominal load impedance in ohms.
        ohm: f64,
    },
    /// Set the transformer bass corner (-3 dB into nominal_ohm, 1..=200 Hz),
    /// or `none` for no output transformer.
    Low {
        /// Bass corner in Hz, or `none`.
        #[arg(value_name = "HZ|none", value_parser = parse_opt_hz)]
        hz: OptHz,
    },
    /// Set the high-frequency resonance (leakage + winding capacitance, or
    /// class D filter): `<HZ> <Q>` or `none` to clear.
    High {
        /// Resonance frequency in Hz (5000..=500000), or `none`.
        #[arg(value_name = "HZ|none", value_parser = parse_opt_hz)]
        hz: OptHz,
        /// Resonance Q into nominal_ohm (0.3..=5, capped by source/nominal);
        /// required with HZ.
        q: Option<f64>,
    },
    /// Set the load: `<archetype-id>` (see `loads`) or
    /// `import <file> [--name <name>]`.
    Load {
        /// Load archetype id (see `loads`), or `import` to load a text file.
        #[arg(value_name = "ID|import")]
        target: String,
        /// Impedance text file (REW, ZMA, CSV) when using `import`.
        #[arg(value_name = "FILE")]
        file: Option<PathBuf>,
        /// Display name for an imported curve (default: file stem).
        #[arg(long)]
        name: Option<String>,
    },
}

/// `harmonics flux-link`: a core size, or off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FluxLinkArg(pub Option<f64>);

pub(crate) fn parse_flux_link(s: &str) -> Result<FluxLinkArg, String> {
    let s = s.trim();
    let ratio = match s.to_ascii_lowercase().as_str() {
        "off" | "none" => return Ok(FluxLinkArg(None)),
        "se" => FLUX_SINGLE_ENDED_POWER_RATIO,
        "pp" => FLUX_PUSH_PULL_POWER_RATIO,
        _ => s
            .parse()
            .map_err(|_| format!("expected a core size, 'se', 'pp' or 'off', got {s:?}"))?,
    };
    FluxOutputLink {
        power_ratio: ratio,
        ..FluxOutputLink::default()
    }
    .validate()?;
    Ok(FluxLinkArg(Some(ratio)))
}

/// A frequency in Hz or `none` (clap cannot hold `Option<Option<_>>` from a parser).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OptHz(pub Option<f64>);

pub(crate) fn parse_opt_hz(s: &str) -> Result<OptHz, String> {
    if s.eq_ignore_ascii_case("none") || s.eq_ignore_ascii_case("off") {
        return Ok(OptHz(None));
    }
    let v: f64 = s
        .trim()
        .parse()
        .map_err(|_| format!("expected a frequency in Hz or 'none', got {s:?}"))?;
    if !v.is_finite() {
        return Err(format!("frequency must be finite (got {s:?})"));
    }
    Ok(OptHz(Some(v)))
}

/// Options shared by the Chebyshev layer commands.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct HarmonicsLayerArgs {
    /// Drive in dB (-40..=24): where a 0 dBFS sine sits on the curve.
    #[arg(long, allow_hyphen_values = true)]
    drive_db: Option<f64>,
    /// Amount of the layer's harmonics (0..=1).
    #[arg(long)]
    amount: Option<f64>,
    /// Harmonics rising toward the bass, `HZ:DB[:SLOPE]` (corner 20..=2000
    /// Hz, -24..=24 dB, slope 6, 12, 18 or 24 dB/oct, default 12; odd
    /// orders unless --tilt-even). Replaces a preset's.
    #[arg(long, allow_hyphen_values = true, value_parser = parse_tilt_shelf)]
    tilt_low: Option<TiltShelf>,
    /// Harmonics rising toward the treble, `HZ:DB[:SLOPE]` (corner
    /// 200..=20000 Hz, -24..=24 dB, slope 6, 12, 18 or 24 dB/oct, default
    /// 6; every order). Replaces a preset's.
    #[arg(long, allow_hyphen_values = true, value_parser = parse_tilt_shelf)]
    tilt_high: Option<TiltShelf>,
    /// The low tilt applies to even orders too.
    #[arg(long)]
    tilt_even: bool,
    /// Supply sag, `DB[:ATTACK_MS:RELEASE_MS]`: loud passages lower the
    /// supply rail by up to DB at full output (0..=6; 0 = off; default
    /// times 20:200 ms), which compresses the curve: louder passages come
    /// out a little quieter and more distorted.
    #[arg(long, value_parser = parse_sag)]
    sag: Option<HarmonicsSag>,
    /// The supply behind the sag: solid-state, solid-state-choke,
    /// tube-rectifier, tube-rectifier-choke (each fills in its typical
    /// depth and times unless --sag gives them) or regulated (no sag).
    #[arg(long, value_parser = parse_supply)]
    supply: Option<HarmonicsSupply>,
    /// A pentode's screen supply sag, `DB[:ATTACK_MS:RELEASE_MS]` (0..=6;
    /// default times 47:47 ms).
    #[arg(long, value_parser = parse_screen)]
    screen: Option<HarmonicsScreen>,
    /// Bias shift, `DEPTH[:ATTACK_MS:RELEASE_MS]`: sustained loud passages
    /// move the operating point to DEPTH (-0.25..=0.25 of full scale; 0 =
    /// off; default times 300:2000 ms).
    #[arg(long, allow_hyphen_values = true, value_parser = parse_bias)]
    bias: Option<HarmonicsBias>,
    /// Fixed bias: the operating point moves with the sag (by the bias
    /// depth at the full sag), not with the drive (default: cathode bias).
    #[arg(long)]
    fixed_bias: bool,
    /// The bias shift is a balanced push-pull pair's: both halves shift
    /// together, so it moves the odd harmonics only (default: single-ended).
    #[arg(long)]
    push_pull_bias: bool,
    /// The layer drives the load: its distortion follows the output stage's
    /// load curve, `EXPONENT` (-1..=1; 0 = off; a power triode about 0.5, a
    /// pentode with feedback 0.3). Acts only with an output stage on.
    #[arg(long, allow_hyphen_values = true, value_parser = parse_load_law)]
    load_law: Option<HarmonicsLoadLaw>,
    /// Add the layer to the current ones instead of replacing them.
    #[arg(long)]
    add: bool,
    /// Disable the DC-blocking high-pass filter on the even orders.
    #[arg(long)]
    no_dc_block: bool,
}

/// Remap configured plate taps with the CLI's one-based layer numbering.
fn remap_supply_donors(layers: &mut [HarmonicsLayer], map: impl Fn(usize) -> Option<usize>) {
    for layer in layers {
        if let HarmonicsLayer::Chebyshev(layer) = layer {
            layer.shared_supply = layer.shared_supply.and_then(|mut link| {
                link.donor_layer = (map(link.donor_layer as usize + 1)? - 1) as u32;
                Some(link)
            });
        }
    }
}

/// `harmonics circuit …`.
pub(crate) fn harmonics_circuit_command(
    client: &mut Client,
    command: HarmonicsCircuitCommand,
    json: bool,
) -> CtlResult<()> {
    use audivane_protocol::{circuit_preset, circuit_presets};
    if let HarmonicsCircuitCommand::Presets = command {
        if json {
            print_json(&serde_json::to_value(circuit_presets())?)?;
        } else {
            for p in circuit_presets() {
                println!("{:<26} {}\n{:<26} {}", p.id, p.name, "", p.description);
            }
        }
        return Ok(());
    }
    let Some(mut cfg) = current_harmonics(client)? else {
        bail!("harmonics are off");
    };
    match command {
        HarmonicsCircuitCommand::Presets => unreachable!("handled above"),
        HarmonicsCircuitCommand::Show => {
            let devices: Vec<_> = cfg.devices.iter().filter(|d| matches!(&d.kind, HarmonicsDeviceKind::Amplifier(amp) if amp.circuit.is_some())).collect();
            if json {
                print_json(&serde_json::to_value(&devices)?)?;
            } else {
                for device in devices {
                    println!(
                        "{} {}",
                        device.id,
                        serde_json::to_string_pretty(&device.kind)?
                    );
                }
            }
            return Ok(());
        }
        HarmonicsCircuitCommand::Preset { id } => {
            let preset = circuit_preset(&id)
                .ok_or_else(|| anyhow::anyhow!("unknown circuit preset {id:?}"))?;
            let circuit = preset.circuit.clone();
            let level = circuit.output_level().unwrap_or(HarmonicsJackLevel::Line);
            let mut device = HarmonicsDevice::fitted_line("", Vec::new());
            let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
                unreachable!()
            };
            amp.preset = Some(id);
            amp.circuit = Some(Box::new(circuit));
            amp.approximation = None;
            amp.active_model = HarmonicsModelKind::Circuit;
            let mut load = HarmonicsInputJack::line();
            if level == HarmonicsJackLevel::Speaker {
                load.level = level;
                let headphone = matches!(
                    amp.circuit.as_ref().map(|c| &c.model),
                    Some(CircuitModel::LineStage(_))
                );
                load.impedance = LoadRef::Archetype {
                    id: if headphone {
                        "headphone_dynamic_300".into()
                    } else {
                        audivane_protocol::output_stage::DEFAULT_LOAD.into()
                    },
                };
                load.nominal_peak_v = 10.0;
            }
            device.outputs[0].level = level;
            device.outputs[0].nominal_peak_v = load.nominal_peak_v;
            append_device(&mut cfg, device)?;
            set_terminal(&mut cfg, load.level, load.impedance, load.nominal_peak_v)?;
        }
        HarmonicsCircuitCommand::On | HarmonicsCircuitCommand::Off => {
            let on = matches!(command, HarmonicsCircuitCommand::On);
            let amp = circuit_amplifier(&mut cfg)?;
            if !on && amp.approximation.is_none() {
                bail!("this circuit has no fitted implementation");
            }
            amp.active_model = if on {
                HarmonicsModelKind::Circuit
            } else {
                HarmonicsModelKind::Approximation
            };
        }
        HarmonicsCircuitCommand::Set { fields } => {
            let amp = circuit_amplifier(&mut cfg)?;
            let c = amp.circuit.as_mut().expect("circuit device");
            let mut model = serde_json::to_value(&c.model)?;
            for f in &fields {
                let Some((path, value)) = f.split_once('=') else {
                    bail!("expected path=value (got {f:?})");
                };
                let value: serde_json::Value = serde_json::from_str(value)
                    .unwrap_or_else(|_| serde_json::Value::String(value.to_string()));
                let mut at = &mut model;
                let keys: Vec<&str> = path.split('.').collect();
                for (i, k) in keys.iter().enumerate() {
                    let Some(obj) = at.as_object_mut() else {
                        bail!("{path}: {k:?} is not inside an object");
                    };
                    if i + 1 == keys.len() {
                        if !obj.contains_key(*k) && !value.is_null() && *k != "mains_hz" {
                            bail!("{path}: no field {k:?}");
                        }
                        obj.insert(k.to_string(), value.clone());
                        break;
                    }
                    let Some(next) = obj.get_mut(*k) else {
                        bail!("{path}: no field {k:?}");
                    };
                    at = next;
                }
            }
            c.model = serde_json::from_value(model).map_err(|e| anyhow::anyhow!("circuit: {e}"))?;
            amp.preset = None;
            c.model
                .validate()
                .map_err(|e| anyhow::anyhow!("circuit.{e}"))?;
        }
    }
    client.call(Call::SetHarmonics(Some(cfg.clone())))?;
    println!("harmonics set: {}", summarize_harmonics(Some(&cfg)));
    Ok(())
}

pub(crate) fn current_harmonics(client: &mut Client) -> CtlResult<Option<HarmonicsConfig>> {
    let cfg: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
    Ok(cfg.chain.harmonics)
}

/// Set one layer: replacing the stage's layers, or added to them.
pub(crate) fn set_harmonics_layer(
    client: &mut Client,
    layer: HarmonicsLayer,
    add: bool,
    no_dc_block: bool,
) -> CtlResult<()> {
    let current = current_harmonics(client)?;
    let mut cfg = match current {
        Some(h) if add => HarmonicsConfig { enabled: true, ..h },
        _ => HarmonicsConfig::blank(),
    };
    if let Ok(layers) = editable_layers(&mut cfg) {
        layers.push(layer);
    } else {
        append_device(&mut cfg, HarmonicsDevice::fitted_line("", vec![layer]))?;
    }
    if no_dc_block {
        cfg.dc_block = false;
    }
    client.call(Call::SetHarmonics(Some(cfg.clone())))?;
    println!("harmonics set: {}", summarize_harmonics(Some(&cfg)));
    Ok(())
}

pub(crate) fn set_harmonics_preset(
    client: &mut Client,
    id: &str,
    args: HarmonicsLayerArgs,
) -> CtlResult<()> {
    let Some(preset) = audivane_protocol::harmonics_preset(id) else {
        let ids: Vec<&str> = audivane_protocol::harmonics_presets()
            .iter()
            .map(|p| p.id.as_str())
            .collect();
        bail!(
            "unknown harmonics preset {id:?} (one of: {})",
            ids.join(", ")
        );
    };
    let mut layer = preset.to_layer();
    let tilting = args.tilt_low.is_some() || args.tilt_high.is_some() || args.tilt_even;
    let dynamic = args.sag.is_some()
        || args.supply.is_some()
        || args.screen.is_some()
        || args.bias.is_some()
        || args.fixed_bias
        || args.push_pull_bias
        || args.load_law.is_some();
    match &mut layer {
        HarmonicsLayer::Chebyshev(l) => {
            l.drive_db = args.drive_db.unwrap_or(l.drive_db);
            l.tilt = args.tilt(l.tilt.take().map(|t| *t)).map(Box::new);
            l.sag = args.sag(l.sag);
            l.bias = args.bias(l.bias);
            l.load_law = args.load_law.or(l.load_law);
        }
        _ if args.drive_db.is_some() || tilting || dynamic => {
            bail!(
                "--drive-db, --tilt-*, --sag, --bias and --load-law apply to Chebyshev layers only"
            );
        }
        _ => {}
    }
    if let Some(amount) = args.amount {
        match layer.amount_mut() {
            Some(a) => *a = amount,
            None => bail!("--amount applies to Chebyshev and hysteresis layers only"),
        }
    }
    set_harmonics_layer(client, layer, args.add, args.no_dc_block)
}

impl HarmonicsLayerArgs {
    /// The sag from `--sag`, `--supply` and `--screen` over `base`.
    fn sag(&self, base: Option<HarmonicsSag>) -> Option<HarmonicsSag> {
        if self.sag.is_none() && self.supply.is_none() && self.screen.is_none() {
            return base;
        }
        let mut s = match (self.sag, self.supply) {
            (Some(s), supply) => HarmonicsSag { supply, ..s },
            (None, Some(supply)) => HarmonicsSag::of_supply(supply),
            (None, None) => base.unwrap_or_else(|| HarmonicsSag::new(0.0, 20.0, 200.0)),
        };
        if let Some(screen) = self.screen {
            s.screen = Some(screen);
        }
        Some(s)
    }

    /// The bias from `--bias`, `--fixed-bias` and `--push-pull-bias` over
    /// `base`.
    fn bias(&self, base: Option<HarmonicsBias>) -> Option<HarmonicsBias> {
        self.bias.or(base).map(|mut b| {
            if self.fixed_bias {
                b.kind = Some(HarmonicsBiasKind::Fixed);
            }
            if self.push_pull_bias {
                b.topology = Some(HarmonicsTopology::PushPull);
            }
            b
        })
    }

    /// `base` (a preset's tilt) with the `--tilt-*` options applied.
    fn tilt(&self, base: Option<HarmonicsTilt>) -> Option<HarmonicsTilt> {
        if self.tilt_low.is_none() && self.tilt_high.is_none() && !self.tilt_even {
            return base;
        }
        let mut t = base.unwrap_or_default();
        if let Some(s) = self.tilt_low {
            t.low = s;
        }
        if let Some(s) = self.tilt_high {
            t.high = s;
        }
        t.low_even |= self.tilt_even;
        Some(t)
    }
}

pub(crate) fn harmonics_dispatch(
    client: &mut Client,
    command: HarmonicsCommand,
    json: bool,
) -> CtlResult<i32> {
    match command {
        HarmonicsCommand::Show => {
            let harmonics = current_harmonics(client)?;
            if json {
                print_json(&serde_json::to_value(&harmonics)?)?;
            } else {
                print_harmonics(harmonics.as_ref());
                if let Some(h) = harmonics.as_ref().filter(|h| h.enabled) {
                    for (i, l) in layers(h).enumerate() {
                        println!(
                            "  {}. {}",
                            i + 1,
                            describe_layer(l, output_stage(h).as_ref())
                        );
                    }
                    if let Some(os) = output_stage(h) {
                        println!("  output stage: {}", describe_output_stage(&os));
                    }
                    // An older daemon has no readouts: skip them.
                    if let Ok(v) = client.call(Call::HarmonicsReadout {
                        clip_only: false,
                        config: None,
                        sweep: false,
                        sweep_freq_hz: None,
                        sweep_level_dbfs: None,
                    }) && let Ok(r) = serde_json::from_value(v)
                    {
                        print_harmonics_readout(&r);
                        if layers(h).any(|l| {
                            l.enabled()
                                && matches!(l, HarmonicsLayer::Chebyshev(c) if c.is_dynamic())
                        }) {
                            println!("  (curves at rest: sag and bias move them on loud passages)");
                        }
                    }
                    let output_rate = client
                        .call(Call::Status)
                        .ok()
                        .and_then(|v| serde_json::from_value::<Status>(v).ok())
                        .map(|s| s.output_rate);
                    if let Some(note) = output_rate.and_then(|r| harmonics_alias_note(h, r)) {
                        println!("{note}");
                    }
                }
            }
        }
        HarmonicsCommand::Off => {
            client.call(Call::SetHarmonics(None))?;
            println!("harmonics off");
        }
        HarmonicsCommand::Presets => {
            let presets = audivane_protocol::harmonics_presets();
            if json {
                print_json(&serde_json::to_value(presets)?)?;
            } else {
                for p in presets {
                    println!(
                        "{:<22} {} [{}]: {}",
                        p.id,
                        p.name,
                        p.origin,
                        summarize_layer(&p.layer)
                    );
                }
            }
        }
        HarmonicsCommand::Systems => {
            let systems = audivane_protocol::harmonics_systems();
            if json {
                print_json(&serde_json::to_value(systems)?)?;
            } else {
                for s in systems {
                    println!(
                        "{:<22} {}\n{:<22} {}\n{:<22} {}",
                        s.id, s.name, "", s.gear, "", s.sound
                    );
                }
            }
        }
        HarmonicsCommand::System { id } => {
            let Some(system) = audivane_protocol::harmonics_system(&id) else {
                let ids: Vec<&str> = audivane_protocol::harmonics_systems()
                    .iter()
                    .map(|s| s.id.as_str())
                    .collect();
                bail!(
                    "unknown harmonics system {id:?} (one of: {})",
                    ids.join(", ")
                );
            };
            let cfg = system.to_config();
            client.call(Call::SetHarmonics(Some(cfg.clone())))?;
            println!(
                "harmonics set to {}: {}",
                system.name,
                summarize_harmonics(Some(&cfg))
            );
        }
        HarmonicsCommand::Preset { id, layer } => set_harmonics_preset(client, &id, layer)?,
        HarmonicsCommand::Triode { layer } => set_harmonics_preset(client, "triode", layer)?,
        HarmonicsCommand::Pentode { layer } => set_harmonics_preset(client, "pentode", layer)?,
        HarmonicsCommand::Custom {
            h2_db,
            h3_db,
            h4_db,
            h5_db,
            h6_db,
            h7_db,
            h8_db,
            h9_db,
            signs,
            invert_even,
            layer,
        } => {
            let l = ChebyshevLayer {
                enabled: true,
                preset: None,
                levels_db: [h2_db, h3_db, h4_db, h5_db, h6_db, h7_db, h8_db, h9_db],
                signs: signs.unwrap_or(HARMONICS_DEFAULT_SIGNS),
                invert_even,
                drive_db: layer.drive_db.unwrap_or(0.0),
                amount: layer.amount.unwrap_or(1.0),
                tilt: layer.tilt(None).map(Box::new),
                sag: layer.sag(None),
                shared_supply: None,
                bias: layer.bias(None),
                load_law: layer.load_law,
                clip: None,
                crossover: None,
            };
            set_harmonics_layer(
                client,
                HarmonicsLayer::Chebyshev(l),
                layer.add,
                layer.no_dc_block,
            )?;
        }
        HarmonicsCommand::Flux {
            corner_hz,
            boost_db,
            h3_db,
            at_hz,
            add,
        } => {
            let l = FluxLayer {
                calibration_thd: false,
                calibration_level_db: 0.0,
                transformer: None,
                enabled: true,
                preset: None,
                corner_hz,
                max_boost_db: boost_db,
                target_h3_db: h3_db,
                calibration_hz: at_hz,
                follow_output: None,
            };
            set_harmonics_layer(client, HarmonicsLayer::Flux(l), add, false)?;
        }
        HarmonicsCommand::Hysteresis {
            saturation,
            width,
            amount,
            h3_db,
            at_hz,
            bass_eq,
            asymmetry,
            add,
        } => {
            let l = HysteresisLayer {
                enabled: true,
                preset: None,
                saturation,
                width,
                amount,
                target_h3_db: h3_db,
                calibration_hz: at_hz,
                bass_eq: bass_eq.map(|s| HysteresisBassEq {
                    enabled: true,
                    hz: s.hz,
                    db: s.db,
                }),
                asymmetry,
                machine: None,
            };
            set_harmonics_layer(client, HarmonicsLayer::Hysteresis(l), add, false)?;
        }
        HarmonicsCommand::FluxLink { index, ratio } => {
            let Some(mut cfg) = current_harmonics(client)? else {
                bail!("harmonics are off");
            };
            let layers = editable_layers(&mut cfg)?;
            let n = layers.len();
            let Some(HarmonicsLayer::Flux(f)) =
                index.checked_sub(1).and_then(|i| layers.get_mut(i))
            else {
                bail!("layer {index} is not a flux layer (the stage has {n})");
            };
            match ratio.0 {
                // Off keeps the core size for turning it back on.
                None => {
                    if let Some(link) = &mut f.follow_output {
                        link.enabled = false;
                    }
                }
                // A new core size keeps the link's headroom.
                Some(power_ratio) => {
                    f.follow_output = Some(FluxOutputLink {
                        enabled: true,
                        power_ratio,
                        headroom_db: f.follow_output.map_or(0.0, |k| k.headroom_db),
                    })
                }
            }
            if ratio.0.is_some()
                && !output_stage(&cfg)
                    .as_ref()
                    .is_some_and(|s| s.enabled && s.low_hz.is_some())
            {
                eprintln!(
                    "note: the output stage has no transformer (`harmonics output low <HZ>`): the layer keeps its own fields until it has one"
                );
            }
            client.call(Call::SetHarmonics(Some(cfg.clone())))?;
            println!("harmonics set: {}", summarize_harmonics(Some(&cfg)));
        }
        HarmonicsCommand::Remove { index } => {
            let Some(mut cfg) = current_harmonics(client)? else {
                bail!("harmonics are off");
            };
            let layers = editable_layers(&mut cfg)?;
            if index == 0 || index > layers.len() {
                bail!("no layer {index} (the stage has {})", layers.len());
            }
            layers.remove(index - 1);
            remap_supply_donors(layers, |donor| match donor.cmp(&index) {
                std::cmp::Ordering::Less => Some(donor),
                std::cmp::Ordering::Equal => None,
                std::cmp::Ordering::Greater => Some(donor - 1),
            });
            client.call(Call::SetHarmonics(Some(cfg.clone())))?;
            println!("harmonics set: {}", summarize_harmonics(Some(&cfg)));
        }
        HarmonicsCommand::Move { index, to } => {
            let Some(mut cfg) = current_harmonics(client)? else {
                bail!("harmonics are off");
            };
            let layers = editable_layers(&mut cfg)?;
            let n = layers.len();
            if index == 0 || index > n || to == 0 || to > n {
                bail!(
                    "no layer {} (the stage has {n})",
                    if index == 0 || index > n { index } else { to }
                );
            }
            let layer = layers.remove(index - 1);
            layers.insert(to - 1, layer);
            remap_supply_donors(layers, |donor| {
                Some(if donor == index {
                    to
                } else if index < donor && donor <= to {
                    donor - 1
                } else if to <= donor && donor < index {
                    donor + 1
                } else {
                    donor
                })
            });
            client.call(Call::SetHarmonics(Some(cfg.clone())))?;
            println!("harmonics set: {}", summarize_harmonics(Some(&cfg)));
        }
        HarmonicsCommand::Circuit { command } => {
            harmonics_circuit_command(client, command, json)?;
        }
        HarmonicsCommand::Outputs => {
            let presets = audivane_protocol::output_stage::output_stage_presets();
            if json {
                print_json(&serde_json::to_value(presets)?)?;
            } else {
                for p in presets {
                    println!(
                        "{:<22} {} [{}]\n{:<22} {}",
                        p.id,
                        p.name,
                        summarize_output_stage(&p.stage),
                        "",
                        p.description
                    );
                }
            }
        }
        HarmonicsCommand::Loads => {
            let loads = audivane_protocol::output_stage::load_presets();
            if json {
                print_json(&serde_json::to_value(loads)?)?;
            } else {
                for l in loads {
                    let kind = match l.kind {
                        LoadKind::Speaker => "speaker",
                        LoadKind::Headphone => "headphone",
                    };
                    let (min_z, max_z) = l
                        .curve
                        .points
                        .iter()
                        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), pt| {
                            (lo.min(pt.ohm), hi.max(pt.ohm))
                        });
                    println!(
                        "{:<22} {} [{}, {:.0} ohm nom, {:.1}..{:.1} ohm]\n{:<22} {}",
                        l.id, l.name, kind, l.nominal_ohm, min_z, max_z, "", l.description
                    );
                }
            }
        }
        HarmonicsCommand::Output { command } => {
            handle_harmonics_output(client, command, json)?;
        }
    }
    Ok(0)
}
