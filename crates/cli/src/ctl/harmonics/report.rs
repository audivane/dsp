//! Harmonic layer parsers, summaries and output-stage edits.

use super::*;

/// `V` or `V:ATTACK_MS:RELEASE_MS` (times from `default`).
pub(crate) fn parse_envelope(text: &str, default: (f64, f64)) -> Result<(f64, f64, f64), String> {
    let num = |v: &str| {
        v.trim()
            .parse::<f64>()
            .map_err(|_| format!("not a number: {v:?}"))
    };
    let parts: Vec<&str> = text.split(':').collect();
    match parts[..] {
        [v] => Ok((num(v)?, default.0, default.1)),
        [v, a, r] => Ok((num(v)?, num(a)?, num(r)?)),
        _ => Err(format!(
            "expected VALUE or VALUE:ATTACK_MS:RELEASE_MS, got {text:?}"
        )),
    }
}

/// `--sag DB[:ATTACK_MS:RELEASE_MS]`, e.g. `2` or `2:10:300`.
pub(crate) fn parse_sag(text: &str) -> Result<HarmonicsSag, String> {
    let d = HarmonicsSag::default();
    let (depth_db, attack_ms, release_ms) = parse_envelope(text, (d.attack_ms, d.release_ms))?;
    let sag = HarmonicsSag::new(depth_db, attack_ms, release_ms);
    sag.validate()?;
    Ok(sag)
}

/// `--supply KIND`, e.g. `tube-rectifier`.
pub(crate) fn parse_supply(text: &str) -> Result<HarmonicsSupply, String> {
    let key = text.trim().replace('-', "_");
    HarmonicsSupply::ALL
        .into_iter()
        .find(|k| serde_json::to_value(k).ok().and_then(|v| v.as_str().map(str::to_owned)) == Some(key.clone()))
        .ok_or_else(|| {
            format!(
                "unknown supply {text:?} (solid-state, solid-state-choke, tube-rectifier, tube-rectifier-choke, regulated)"
            )
        })
}

/// `--screen DB[:ATTACK_MS:RELEASE_MS]`, e.g. `0.6` or `0.6:47:47`.
pub(crate) fn parse_screen(text: &str) -> Result<HarmonicsScreen, String> {
    let d = HarmonicsScreen::default();
    let (depth_db, attack_ms, release_ms) = parse_envelope(text, (d.attack_ms, d.release_ms))?;
    let screen = HarmonicsScreen {
        depth_db,
        attack_ms,
        release_ms,
    };
    HarmonicsSag {
        screen: Some(screen),
        ..HarmonicsSag::new(0.0, 20.0, 200.0)
    }
    .validate()?;
    Ok(screen)
}

/// `--load-law EXPONENT[:LOW_EXPONENT]`, e.g. `0.5` or `0.45:0.70`.
pub(crate) fn parse_load_law(text: &str) -> Result<HarmonicsLoadLaw, String> {
    let mut parts = text.trim().split(':');
    let first = parts.next().unwrap_or("");
    let exponent = first
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("not a number: {first:?}"))?;
    let low_exponent = match parts.next() {
        Some(second) => Some(
            second
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("not a number: {second:?}"))?,
        ),
        None => None,
    };
    if parts.next().is_some() {
        return Err(format!("expected EXPONENT[:LOW_EXPONENT], got {text:?}"));
    }
    let law = HarmonicsLoadLaw {
        exponent,
        low_exponent,
        primary_cutoff: None,
        oversample: false,
        supply_gain: None,
    };
    law.validate()?;
    Ok(law)
}

/// `--bias DEPTH[:ATTACK_MS:RELEASE_MS]`, e.g. `0.1` or `-0.1:300:2000`.
pub(crate) fn parse_bias(text: &str) -> Result<HarmonicsBias, String> {
    let d = HarmonicsBias::default();
    let (depth, attack_ms, release_ms) = parse_envelope(text, (d.attack_ms, d.release_ms))?;
    let bias = HarmonicsBias::new(depth, attack_ms, release_ms);
    bias.validate()?;
    Ok(bias)
}

/// `HZ:DB[:SLOPE]`, e.g. `60:12` or `60:12:24` (slope in dB/oct).
/// `--bass-eq HZ:DB`: a tilt shelf without a slope (the pair is fixed at
/// 12 dB/oct).
pub(crate) fn parse_bass_eq(text: &str) -> Result<TiltShelf, String> {
    let shelf = parse_tilt_shelf(text)?;
    if shelf.slope.is_some() {
        return Err(format!(
            "expected HZ:DB (the bass EQ is 12 dB/oct), got {text:?}"
        ));
    }
    Ok(shelf)
}

pub(crate) fn parse_tilt_shelf(text: &str) -> Result<TiltShelf, String> {
    let num = |v: &str| {
        v.trim()
            .parse::<f64>()
            .map_err(|_| format!("not a number: {v:?}"))
    };
    let parts: Vec<&str> = text.split(':').collect();
    let (hz, db, slope) = match parts[..] {
        [hz, db] => (hz, db, None),
        [hz, db, slope] => (hz, db, Some(slope)),
        _ => {
            return Err(format!(
                "expected HZ:DB or HZ:DB:SLOPE (e.g. 60:12 or 60:12:24), got {text:?}"
            ));
        }
    };
    let slope = match slope {
        None => None,
        Some(v) => {
            let v = v.trim();
            match v.parse::<u8>() {
                Ok(s) if TILT_SLOPES.contains(&s) => Some(s),
                _ => return Err(format!("slope must be 6, 12, 18 or 24 dB/oct, got {v:?}")),
            }
        }
    };
    Ok(TiltShelf {
        hz: num(hz)?,
        db: num(db)?,
        slope,
    })
}

/// `, 24 dB/oct` for a shelf whose slope is set.
pub(crate) fn slope_text(s: &TiltShelf) -> String {
    s.slope.map(|v| format!(", {v} dB/oct")).unwrap_or_default()
}

/// A tilt in words: "tilt low +12 dB below 60 Hz (odd), high +6 dB above
/// 6000 Hz, 1 order overridden".
pub(crate) fn summarize_tilt(t: &HarmonicsTilt) -> Option<String> {
    if t.is_flat() {
        return None;
    }
    let mut parts = Vec::new();
    if t.low.db != 0.0 {
        let which = if t.low_even {
            "all orders"
        } else {
            "odd orders"
        };
        parts.push(format!(
            "low {:+.1} dB below {} Hz ({which}{})",
            t.low.db,
            t.low.hz,
            slope_text(&t.low)
        ));
    }
    if t.high.db != 0.0 {
        let slope = t
            .high
            .slope
            .map(|v| format!(" ({v} dB/oct)"))
            .unwrap_or_default();
        parts.push(format!(
            "high {:+.1} dB above {} Hz{slope}",
            t.high.db, t.high.hz
        ));
    }
    let n = t.orders.iter().filter(|o| o.is_some()).count();
    if n > 0 {
        parts.push(format!(
            "{n} order{} overridden",
            if n == 1 { "" } else { "s" }
        ));
    }
    Some(format!("tilt {}", parts.join(", ")))
}

pub(crate) fn summarize_harmonics(h: Option<&HarmonicsConfig>) -> String {
    let Some(h) = h else {
        return "off".to_string();
    };
    if !h.enabled {
        return "off".to_string();
    }
    let mut parts: Vec<String> = layers(h)
        .map(|l| describe_layer(l, output_stage(h).as_ref()))
        .collect();
    if parts.is_empty() {
        parts.push("no layers".to_string());
    }
    if !h.dc_block {
        parts.push("no dc-block".to_string());
    }
    if let Some(os) = output_stage(h).filter(|s| s.enabled) {
        parts.push(format!("output {}", describe_output_stage(&os)));
    }
    // The level change hardly depends on the rate (DC blocker, flux filters).
    if let Ok(stage) = audivane_dsp_core::harmonics::Harmonics::try_new(h, 192_000.0, 1) {
        parts.push(format!(
            "peak {:+.2} dB, {:+.2} dB small-signal",
            stage.peak_gain_db(),
            stage.small_signal_gain_db()
        ));
    }
    parts.join("; ")
}

pub(crate) fn empty_harmonics_config() -> HarmonicsConfig {
    HarmonicsConfig::blank()
}

pub(crate) fn default_custom_output_stage() -> OutputStage {
    OutputStage {
        feedback: None,
        enabled: true,
        preset: None,
        source_ohm: 0.0,
        nominal_ohm: 8.0,
        low_hz: None,
        high: None,
        load: None,
    }
}

pub(crate) fn handle_harmonics_output(
    client: &mut Client,
    command: HarmonicsOutputCommand,
    json: bool,
) -> CtlResult<()> {
    match command {
        HarmonicsOutputCommand::Show => {
            let harmonics = current_harmonics(client)?;
            let stage = harmonics.as_ref().and_then(output_stage);
            if json {
                print_json(&serde_json::to_value(&stage)?)?;
            } else {
                match stage {
                    None => println!("harmonics output stage: off"),
                    Some(s) => {
                        let note = if harmonics.as_ref().is_some_and(|h| !h.enabled) {
                            " (harmonics stage is disabled)"
                        } else {
                            ""
                        };
                        println!(
                            "harmonics output stage: {}{note}",
                            describe_output_stage(&s)
                        );
                    }
                }
            }
        }
        HarmonicsOutputCommand::Off => {
            if let Some(mut cfg) = current_harmonics(client)?
                && let Some(mut s) = output_stage(&cfg)
            {
                s.enabled = false;
                set_output_stage(&mut cfg, &s)?;
                client.call(Call::SetHarmonics(Some(cfg)))?;
            }
            println!("harmonics output stage off");
        }
        HarmonicsOutputCommand::On => {
            let mut cfg = current_harmonics(client)?.unwrap_or_else(empty_harmonics_config);
            cfg.enabled = true;
            let stage = output_stage(&cfg).unwrap_or_else(|| {
                audivane_protocol::output_stage::output_stage_preset("set_triode")
                    .expect("built-in output stage")
                    .to_stage(None)
            });
            set_output_stage(&mut cfg, &stage)?;
            stage.validate().map_err(anyhow::Error::msg)?;
            client.call(Call::SetHarmonics(Some(cfg)))?;
            println!(
                "harmonics output stage on: {}",
                describe_output_stage(&stage)
            );
        }
        HarmonicsOutputCommand::Preset { id } => {
            let Some(preset) = audivane_protocol::output_stage::output_stage_preset(&id) else {
                let ids: Vec<&str> = audivane_protocol::output_stage::output_stage_presets()
                    .iter()
                    .map(|p| p.id.as_str())
                    .collect();
                bail!(
                    "unknown output stage preset {id:?} (one of: {})",
                    ids.join(", ")
                );
            };
            let mut cfg = current_harmonics(client)?.unwrap_or_else(empty_harmonics_config);
            cfg.enabled = true;
            let load =
                preset.carried_load(output_stage(&cfg).as_ref().and_then(|s| s.load.as_ref()));
            let stage = preset.to_stage(load);
            stage.validate().map_err(anyhow::Error::msg)?;
            set_output_stage(&mut cfg, &stage)?;
            client.call(Call::SetHarmonics(Some(cfg)))?;
            println!(
                "harmonics output stage set to {}: {}",
                preset.name,
                describe_output_stage(&stage)
            );
        }
        HarmonicsOutputCommand::Source { ohm } => {
            edit_output_stage(client, |s| {
                s.source_ohm = ohm;
                Ok(())
            })?;
        }
        HarmonicsOutputCommand::Nominal { ohm } => {
            edit_output_stage(client, |s| {
                s.nominal_ohm = ohm;
                Ok(())
            })?;
        }
        HarmonicsOutputCommand::Low { hz } => {
            edit_output_stage(client, |s| {
                s.low_hz = hz.0;
                Ok(())
            })?;
        }
        HarmonicsOutputCommand::High { hz, q } => {
            let high = match (hz.0, q) {
                (None, None) => None,
                (None, Some(_)) => bail!("unexpected Q argument after 'none'"),
                (Some(_), None) => {
                    bail!("expected Q after frequency (use: high <hz> <q> or high none)")
                }
                (Some(hz), Some(q)) => Some(OutputResonance { hz, q }),
            };
            edit_output_stage(client, |s| {
                s.high = high;
                Ok(())
            })?;
        }
        HarmonicsOutputCommand::Load { target, file, name } => {
            let mut import_notes: Vec<String> = Vec::new();
            let load_ref = if target == "import" {
                let Some(path) = file else {
                    bail!("give a file path: load import <file> [--name <name>]");
                };
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                let curve_name = name.unwrap_or_else(|| {
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Imported load")
                        .to_string()
                });
                let parsed = audivane_protocol::parse_impedance_text(&text, curve_name)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
                if parsed.thinned {
                    import_notes.push(format!(
                        "thinned from {} to {} points",
                        parsed.raw_points,
                        parsed.curve.points.len()
                    ));
                }
                if parsed.clamped_phase_points > 0 {
                    import_notes.push(format!(
                        "{} phase value{} clamped to +-90 deg",
                        parsed.clamped_phase_points,
                        if parsed.clamped_phase_points == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ));
                }
                LoadRef::Curve(parsed.curve)
            } else {
                if let Some(extra) = file {
                    bail!("unexpected argument {}", extra.display());
                }
                if name.is_some() {
                    bail!("--name only applies to 'load import <file>'");
                }
                if audivane_protocol::output_stage::load_preset(&target).is_none() {
                    let ids: Vec<&str> = audivane_protocol::output_stage::load_presets()
                        .iter()
                        .map(|l| l.id.as_str())
                        .collect();
                    bail!(
                        "unknown load archetype {target:?} (one of: {})",
                        ids.join(", ")
                    );
                }
                LoadRef::Archetype { id: target }
            };
            edit_output_stage(client, |s| {
                s.load = Some(load_ref);
                Ok(())
            })?;
            if !import_notes.is_empty() {
                println!("  ({})", import_notes.join("; "));
            }
        }
    }
    Ok(())
}

pub(crate) fn edit_output_stage(
    client: &mut Client,
    edit: impl FnOnce(&mut OutputStage) -> CtlResult<()>,
) -> CtlResult<OutputStage> {
    let mut cfg = current_harmonics(client)?.unwrap_or_else(empty_harmonics_config);
    cfg.enabled = true;
    let mut stage = output_stage(&cfg).unwrap_or_else(default_custom_output_stage);
    edit(&mut stage)?;
    stage.validate().map_err(anyhow::Error::msg)?;
    set_output_stage(&mut cfg, &stage)?;
    client.call(Call::SetHarmonics(Some(cfg)))?;
    println!(
        "harmonics output stage set: {}",
        describe_output_stage(&stage)
    );
    Ok(stage)
}

pub(crate) fn output_stage_modified(s: &OutputStage) -> bool {
    let Some(id) = s.preset.as_deref() else {
        return false;
    };
    let Some(p) = audivane_protocol::output_stage::output_stage_preset(id) else {
        return false;
    };
    s.source_ohm != p.stage.source_ohm
        || s.nominal_ohm != p.stage.nominal_ohm
        || s.low_hz != p.stage.low_hz
        || s.high != p.stage.high
}

pub(crate) fn summarize_output_stage(s: &OutputStage) -> String {
    let mut parts = vec![format!(
        "source {} ohm into {} ohm",
        s.source_ohm, s.nominal_ohm
    )];
    if let Some(hz) = s.low_hz {
        parts.push(format!("low {hz} Hz"));
    }
    if let Some(h) = s.high {
        parts.push(format!("high {} Hz Q {}", h.hz, h.q));
    }
    parts.join(", ")
}

pub(crate) fn describe_load(s: &OutputStage) -> String {
    match s.load.as_ref() {
        Some(LoadRef::Resistor { ohm }) => format!("{ohm} ohm resistor"),
        None => format!("{} (default)", s.default_load()),
        Some(LoadRef::Archetype { id }) => {
            if let Some(l) = audivane_protocol::output_stage::load_preset(id) {
                format!("{id} ({})", l.name)
            } else {
                id.clone()
            }
        }
        Some(LoadRef::Curve(c)) => {
            let lo = c.points.first().map_or(0.0, |p| p.hz);
            let hi = c.points.last().map_or(0.0, |p| p.hz);
            let phase = if c.points.first().is_some_and(|p| p.deg.is_some()) {
                "with phase"
            } else {
                "min-phase"
            };
            format!(
                "{:?} ({} pts, {:.0}..{:.0} Hz, {phase})",
                c.name,
                c.points.len(),
                lo,
                hi
            )
        }
    }
}

pub(crate) fn describe_output_stage(s: &OutputStage) -> String {
    let name = match s.preset.as_deref() {
        Some(id) if output_stage_modified(s) => format!("{id} (modified)"),
        Some(id) => id.to_string(),
        None => "custom".to_string(),
    };
    let off = if s.enabled { "" } else { ", off" };
    format!(
        "{name} ({}, load {}{off})",
        summarize_output_stage(s),
        describe_load(s)
    )
}

/// A layer's name (its preset, marked when modified) and parameters.
/// A linked flux layer shows the fields it runs with (`stage`: the
/// stage's output stage).
pub(crate) fn describe_layer(l: &HarmonicsLayer, stage: Option<&OutputStage>) -> String {
    let name = match l.preset() {
        Some(id) if l.is_modified() == Some(true) => format!("{id} (modified)"),
        Some(id) => id.to_string(),
        None => match l {
            HarmonicsLayer::Chebyshev(_) => "custom".to_string(),
            HarmonicsLayer::Flux(_) => "flux".to_string(),
            HarmonicsLayer::RectifiedSet(_) => "rectified SET".to_string(),
            HarmonicsLayer::Hysteresis(_) => "hysteresis".to_string(),
        },
    };
    let off = if l.enabled() { "" } else { ", off" };
    let (params, link) = match l {
        HarmonicsLayer::Flux(f) => match f.follow_output.filter(|k| k.enabled) {
            Some(k) if f.followed_low_hz(stage).is_some() => (
                summarize_layer(&HarmonicsLayer::Flux(f.resolved(stage))),
                if k.headroom_db > 0.0 {
                    format!(
                        ", follows the output stage, core size {}, 0 dBFS {} dB below rated power",
                        k.power_ratio, k.headroom_db
                    )
                } else {
                    format!(", follows the output stage, core size {}", k.power_ratio)
                },
            ),
            Some(_) => (
                summarize_layer(l),
                ", follows the output stage (no transformer: own fields)".to_string(),
            ),
            None => (summarize_layer(l), String::new()),
        },
        _ => (summarize_layer(l), String::new()),
    };
    format!("{name} ({params}{link}{off})")
}

/// One layer's parameters.
pub(crate) fn summarize_layer(l: &HarmonicsLayer) -> String {
    match l {
        HarmonicsLayer::Chebyshev(c) => {
            let mut parts: Vec<String> = c
                .levels_db
                .iter()
                .enumerate()
                .filter_map(|(i, level)| level.map(|v| format!("H{} {v:.1} dB", i + 2)))
                .collect();
            if parts.is_empty() {
                parts.push("no orders".to_string());
            }
            if c.signs != HARMONICS_DEFAULT_SIGNS {
                parts.push(format!(
                    "signs {} (H2..H9)",
                    format_harmonic_signs(&c.signs)
                ));
            }
            if c.invert_even {
                parts.push("even orders inverted".to_string());
            }
            if c.drive_db != 0.0 {
                parts.push(format!("drive {:.1} dB", c.drive_db));
            }
            if c.amount != 1.0 {
                parts.push(format!("amount {:.2}", c.amount));
            }
            if let Some(t) = c.tilt.as_deref().and_then(summarize_tilt) {
                parts.push(t);
            }
            if let Some(sag) = c.sag.filter(HarmonicsSag::is_on) {
                parts.push(format!(
                    "sag {:.1} dB ({}/{} ms)",
                    sag.rail_db(),
                    sag.attack_ms,
                    sag.release_ms
                ));
                if let Some(s) = sag.screen.filter(|s| s.depth_db > 0.0) {
                    parts.push(format!(
                        "screen sag {:.1} dB ({}/{} ms)",
                        s.depth_db, s.attack_ms, s.release_ms
                    ));
                }
            }
            if let Some(bias) = c.bias.filter(HarmonicsBias::is_on) {
                let pair = if bias.push_pull() { ", push-pull" } else { "" };
                if bias.bias_kind() == HarmonicsBiasKind::Fixed {
                    parts.push(format!("fixed bias {:+.3} at full sag{pair}", bias.depth));
                } else {
                    parts.push(format!(
                        "bias {:+.3} ({}/{} ms{pair})",
                        bias.depth, bias.attack_ms, bias.release_ms
                    ));
                }
            }
            if let Some(law) = c.load_law.filter(HarmonicsLoadLaw::is_on) {
                match law.low_exponent {
                    Some(lo) if lo != law.exponent => parts.push(format!(
                        "follows the load (exponent {:+.2}, below nominal {:+.2})",
                        law.exponent, lo
                    )),
                    _ => parts.push(format!("follows the load (exponent {:+.2})", law.exponent)),
                }
            }
            parts.join(", ")
        }
        HarmonicsLayer::RectifiedSet(l) => format!(
            "{:?}, {:?}, {:.1} V power-grid drive",
            l.model.supply.kind, l.model.supply.filter, l.model.drive_v
        ),
        HarmonicsLayer::Flux(f) => {
            let at = if f.calibration_level_db == 0.0 {
                String::new()
            } else {
                format!(", {:+.1} dBFS", f.calibration_level_db)
            };
            let measure = if f.calibration_thd { "THD" } else { "H3" };
            match &f.transformer {
                Some(t) => format!(
                    "transformer core ({}, gap {:.2}, DC bias {:.2}, hysteresis {:.2}), corner {} Hz, {measure} {:.1} dBc at {} Hz{at}",
                    serde_json::to_value(t.material)
                        .ok()
                        .and_then(|v| v.as_str().map(String::from))
                        .unwrap_or_default(),
                    t.gap,
                    t.dc_bias,
                    t.hysteresis,
                    round_hz(f.corner_hz),
                    f.target_h3_db,
                    round_hz(f.calibration_hz)
                ),
                None => format!(
                    "flux, corner {} Hz, boost {} dB, {measure} {:.1} dBc at {} Hz{at}",
                    round_hz(f.corner_hz),
                    f.max_boost_db,
                    f.target_h3_db,
                    round_hz(f.calibration_hz)
                ),
            }
        }
        HarmonicsLayer::Hysteresis(h) => {
            let mut s = format!(
                "hysteresis, sat {:.2}, width {:.2}, H3 {:.1} dBc at {} Hz",
                h.saturation, h.width, h.target_h3_db, h.calibration_hz
            );
            if h.amount != 1.0 {
                s.push_str(&format!(", amount {:.2}", h.amount));
            }
            if let Some(eq) = h.active_bass_eq() {
                s.push_str(&format!(", bass EQ +{} dB below {} Hz", eq.db, eq.hz));
            }
            if h.asymmetry() != 0.0 {
                s.push_str(&format!(", asymmetry {:+.2}", h.asymmetry()));
            }
            if let Some(m) = h.active_machine() {
                s.push_str(&format!(
                    ", machine {} ips {:?}, SOL gap {} dB, bias {:+} dB, head bump {} dB at {:.0} Hz, gap {} um",
                    m.speed_ips,
                    m.eq,
                    m.sol_gap_db,
                    m.bias_db,
                    m.head_bump_db,
                    m.head_bump_hz(),
                    m.gap_um
                ));
            }
            s
        }
    }
}
