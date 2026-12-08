//! `avdsp ctl`: talk to the running daemon over its local socket.
//!
//! One subcommand per IPC call. Output is human-readable by default and raw
//! JSON with `--json`. A daemon error reply exits 1 with the daemon's message;
//! a missing daemon exits 3 with a hint.

use anyhow::{Context, Result};
use audivane_dsp_core::design::budget::MAX_KERNEL_TAPS;
use audivane_platform::transport::Stream as UnixStream;
use audivane_protocol::ipc::{
    AbB, AbConfig, AbSide, Call, EngineConfig, FollowerState, FollowerStatus, LevelMatch,
    LevelWeighting, OutputChannels, OutputsStatus, PresetPart, RouteTarget, RoutingMode,
    SinkChoice, Status, Topic, VarispeedConfig, VarispeedOverloadHold, VarispeedStatus,
};
use audivane_protocol::{
    Band, ChainConfig, ChannelEq, ChebyshevLayer, ConvolutionConfig, CrossfeedConfig,
    CrossfeedMode, CutoffMode, DcBlockConfig, EqProfile, FLUX_PUSH_PULL_POWER_RATIO,
    FLUX_SINGLE_ENDED_POWER_RATIO, FilterPhase, FilterPreset, FilterType, FluxLayer,
    FluxOutputLink, HARMONICS_DEFAULT_SIGNS, HARMONICS_ORDERS, HarmonicSign, HarmonicsBias,
    HarmonicsBiasKind, HarmonicsConfig, HarmonicsLayer, HarmonicsLoadLaw, HarmonicsSag,
    HarmonicsScreen, HarmonicsSupply, HarmonicsTilt, HarmonicsTopology, HysteresisBassEq,
    HysteresisLayer, LoadKind, LoadRef, OutputResonance, OutputStage, PitchConfig, PitchQuality,
    RateTarget, SampleFormat, StereoWidthShape, TILT_SLOPES, TapsUnit, TiltConfig, TiltPivot,
    TiltShelf, UpsamplerConfig, WindowKind,
};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::Value;
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `bail!` that produces a [`CtlError`] (a usage error, exit code 3).
macro_rules! bail {
    ($($arg:tt)*) => {
        return Err(CtlError::Other(::anyhow::anyhow!($($arg)*)))
    };
}

mod ab;
mod args;
mod bundle;
mod client;
mod config;
mod conv;
mod crossfeed;
mod dcblock;
mod devices;
mod eq;
mod follower;
mod format;
mod harmonics;
mod measure;
mod pitch;
mod preset;
mod rates;
mod route;
mod session;
mod status;
mod streams;
mod upsample;
mod volume;
mod watch;

pub(crate) use ab::*;
pub(crate) use args::*;
pub(crate) use bundle::*;
pub(crate) use client::*;
pub(crate) use config::*;
pub(crate) use conv::*;
pub(crate) use crossfeed::*;
pub(crate) use dcblock::*;
pub(crate) use devices::*;
pub(crate) use eq::*;
pub(crate) use follower::*;
pub(crate) use format::*;
pub(crate) use harmonics::*;
pub(crate) use measure::*;
pub(crate) use pitch::*;
pub(crate) use preset::*;
pub(crate) use rates::*;
pub(crate) use route::*;
pub(crate) use status::*;
pub(crate) use streams::*;
pub(crate) use upsample::*;
pub(crate) use volume::*;
pub(crate) use watch::*;

#[derive(Args, Debug)]
pub struct CtlArgs {
    /// Control socket (default: $AUDIVANE_DSP_SOCKET, else
    /// $XDG_RUNTIME_DIR/audivane-dsp.sock on Linux or
    /// %LOCALAPPDATA%\Audivane\DSP\audivane-dsp.sock on Windows).
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Print raw JSON instead of human-readable output.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: CtlCommand,
}

#[derive(Subcommand, Debug)]
pub enum CtlCommand {
    /// Show engine status, including passthrough integrity.
    Status,
    /// Read or replace the whole configuration.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Configure the DC-blocking high-pass filter before pitch and crossfeed.
    DcBlock {
        /// Turn DC blocking on or off (omit to inspect, or adjust --cutoff).
        #[arg(value_enum)]
        state: Option<OnOff>,
        /// High-pass cutoff frequency in Hz (1..=20, default 5).
        #[arg(long)]
        cutoff: Option<f64>,
    },
    /// Configure headphone crossfeed (BS2B or Linkwitz).
    Crossfeed {
        #[command(subcommand)]
        command: CrossfeedCommand,
    },
    /// Set, inspect, or clear the parametric EQ of chain A.
    Eq {
        #[command(subcommand)]
        command: EqCommand,
    },
    /// Manage the convolution impulse response chain.
    Conv {
        #[command(subcommand)]
        command: ConvCommand,
    },
    /// Set upsampling (ratio, max rate, or off).
    Upsample(UpsampleArgs),
    /// Upsampling filter designs: expand a preset, check a design file.
    Design {
        #[command(subcommand)]
        command: DesignCommand,
    },
    /// Set or inspect tempo-preserving pitch shifting.
    Pitch(PitchArgs),
    /// Set or inspect variable-speed playback (0.5..=2.0, on, or off).
    Varispeed(VarispeedArgs),
    /// Multi-device: the master's alignment and every follower's state.
    Outputs,
    /// Multi-device: add, edit or remove a follower (another DAC playing
    /// the same source in sync).
    Follower(FollowerArgs),
    /// Configure harmonic distortion ("tube" / THD) after the upsampler.
    Harmonics {
        #[command(subcommand)]
        command: HarmonicsCommand,
    },
    /// Inspect or set post-volume peak protection (off, limit, auto-headroom).
    Limiter {
        #[arg(value_enum)]
        mode: Option<LimiterModeArg>,
        #[arg(long, allow_hyphen_values = true)]
        ceiling: Option<f64>,
        #[arg(long)]
        lookahead: Option<f64>,
        #[arg(long)]
        release: Option<f64>,
    },
    /// Inspect the output format.
    Output,
    /// Turn all DSP off/on, keeping the settings.
    Dsp {
        #[arg(value_enum)]
        state: OnOff,
    },
    /// A/B comparison: configure chain B, switch sides, or turn it off.
    Ab {
        #[command(subcommand)]
        command: AbCommand,
    },
    /// Show or set master volume, L/R balance, and mute.
    Volume(VolumeArgs),
    /// Show the DACs' own hardware levels (their mixers), or set one, dB.
    /// Rounded down to a card step; Audivane stores nothing.
    HwVolume {
        /// The level to set, dB. Omit to show them all.
        #[arg(allow_hyphen_values = true)]
        db: Option<f64>,
        /// The output to set (the master's or a follower's device; default:
        /// the master).
        #[arg(long, value_name = "DEVICE", requires = "db")]
        device: Option<String>,
    },
    /// Show or change the allowed graph sample rates and the default rate.
    Rates(RatesArgs),
    /// List streams in the PipeWire graph.
    Streams,
    /// One app stream on our sinks: show or set its volume and mute.
    Stream {
        #[command(subcommand)]
        command: StreamCommand,
    },
    /// Presets stored by the daemon: global ones (parts of chain A's
    /// signal path) or, with --part, one page's own.
    Preset {
        /// A page's presets: eq, convolution, stereo, harmonics, upsampling
        /// or output (DC block, pitch, limiter and output together; default:
        /// the global ones).
        #[arg(long, global = true, value_parser = parse_preset_part)]
        part: Option<PresetPart>,
        #[command(subcommand)]
        command: PresetCommand,
    },
    /// List ALSA playback devices (from /proc/asound; nothing is opened).
    Devices {
        #[command(subcommand)]
        command: Option<DevicesCommand>,
    },
    /// Show or set the output device, and the device channels the left and
    /// right play on (for a device with more than two).
    Device {
        /// ALSA device, e.g. hw:CARD=USB,DEV=0 (left out: show the current
        /// one).
        device: Option<String>,
        /// The device channels (from 0) the left and right play on, e.g.
        /// `2,3`; `0,1` is the default (the first two). The other channels
        /// play silence.
        #[arg(long, value_name = "L,R", value_parser = parse_output_channels)]
        output_channels: Option<OutputChannels>,
    },
    /// Move a stream (by node id or app) to one of our sinks.
    Route(RouteArgs),
    /// Choose system-wide routing or per-app rules.
    Mode {
        #[command(subcommand)]
        command: ModeCommand,
    },
    /// Show the current MPRIS track.
    NowPlaying,
    /// Run the bit-exactness self-test through the Direct path.
    Selftest,
    /// Measurement playback: a WAV file straight to chosen output channels,
    /// other streams muted, the DACs kept awake.
    Measure {
        #[command(subcommand)]
        command: MeasureCommand,
    },
    /// Room calibration: a bundle of per-device filter matrices, gains and
    /// trims, loaded as one edit.
    Bundle {
        #[command(subcommand)]
        command: BundleCommand,
    },
    /// Give the DAC back to the session (engine idles).
    Release,
    /// Take the DAC again.
    Acquire,
    /// Subscribe to live events.
    Watch(WatchArgs),
    /// Stop the daemon.
    Shutdown,
}

impl StreamVolumeArgs {
    fn muted(&self) -> Option<bool> {
        match (self.mute, self.unmute) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        }
    }
}

impl VolumeArgs {
    fn edits_settings(&self) -> bool {
        self.ceiling.is_some()
            || self.sink_volume.is_some()
            || self.guard.is_some()
            || self.rise.is_some()
            || self.stream_max.is_some()
    }

    fn edits_level(&self) -> bool {
        self.db.is_some() || self.balance.is_some() || self.mute || self.unmute
    }
}

impl From<SinkArg> for SinkChoice {
    fn from(value: SinkArg) -> Self {
        match value {
            SinkArg::Dsp => SinkChoice::Dsp,
            SinkArg::Direct => SinkChoice::Direct,
            SinkArg::Default => SinkChoice::Default,
        }
    }
}

impl From<PhaseArg> for audivane_protocol::FilterPhase {
    fn from(value: PhaseArg) -> Self {
        match value {
            PhaseArg::Linear => Self::Linear,
            PhaseArg::Minimum => Self::Minimum,
            PhaseArg::Intermediate => Self::Intermediate,
        }
    }
}

impl From<CutoffModeArg> for CutoffMode {
    fn from(value: CutoffModeArg) -> Self {
        match value {
            CutoffModeArg::Fraction => Self::Fraction,
            CutoffModeArg::NyquistStop => Self::NyquistStop,
            CutoffModeArg::Band => Self::Band,
        }
    }
}

impl From<WindowArg> for WindowKind {
    fn from(value: WindowArg) -> Self {
        match value {
            WindowArg::Kaiser => Self::Kaiser,
            WindowArg::Gaussian => Self::Gaussian,
            WindowArg::Tukey => Self::Tukey,
        }
    }
}

impl From<TapsUnitArg> for TapsUnit {
    fn from(value: TapsUnitArg) -> Self {
        match value {
            TapsUnitArg::Output => Self::Output,
            TapsUnitArg::Input => Self::Input,
        }
    }
}

// ---------------------------------------------------------------- entry

pub fn run(args: CtlArgs) -> Result<i32> {
    let mut client = Client::connect(args.socket.as_deref())?;
    let json = args.json;
    match dispatch(&mut client, args.command, json) {
        Ok(code) => Ok(code),
        Err(CtlError::Rpc(error)) => {
            eprintln!("avdsp: {} (code {})", error.message, error.code);
            Ok(1)
        }
        Err(CtlError::Other(error)) => Err(error),
    }
}

fn dispatch(client: &mut Client, command: CtlCommand, json: bool) -> CtlResult<i32> {
    match command {
        CtlCommand::Status => status::status_dispatch(client, json),
        CtlCommand::Limiter {
            mode,
            ceiling,
            lookahead,
            release,
        } => status::limiter(client, mode, ceiling, lookahead, release, json),
        CtlCommand::Output => status::output_cmd(client, json),
        CtlCommand::Config { command } => config::config_dispatch(client, command),
        CtlCommand::Harmonics { command } => harmonics::harmonics_dispatch(client, command, json),
        CtlCommand::DcBlock { state, cutoff } => {
            dcblock::dcblock_dispatch(client, state, cutoff, json)
        }
        CtlCommand::Crossfeed { command } => crossfeed::crossfeed_dispatch(client, command, json),
        CtlCommand::Eq { command } => eq::eq_dispatch(client, command, json),
        CtlCommand::Conv { command } => conv::conv_dispatch(client, command, json),
        CtlCommand::Upsample(args) => upsample::upsample_dispatch(client, args, json),
        CtlCommand::Pitch(args) => pitch::pitch(client, args, json),
        CtlCommand::Varispeed(args) => pitch::varispeed(client, args, json),
        CtlCommand::Outputs => status::outputs(client, json),
        CtlCommand::Follower(args) => follower::follower_dispatch(client, args, json),
        CtlCommand::Dsp { state } => session::dsp(client, state),
        CtlCommand::Ab { command } => ab::ab_dispatch(client, command),
        CtlCommand::Rates(args) => rates::rates_dispatch(client, args, json),
        CtlCommand::Volume(args) => volume::volume_dispatch(client, args, json),
        CtlCommand::HwVolume { db, device } => volume::hw_volume(client, db, device, json),
        CtlCommand::Streams => streams::streams_list(client, json),
        CtlCommand::Stream {
            command: StreamCommand::Volume(args),
        } => streams::stream_set_volume(client, args, json),
        CtlCommand::Preset { part, command } => {
            preset::preset_dispatch(client, part, command, json)
        }
        CtlCommand::Devices {
            command: Some(DevicesCommand::Assign { pairs }),
        } => devices::devices_assign(client, pairs, json),
        CtlCommand::Device {
            device,
            output_channels,
        } => devices::device_set(client, device, output_channels, json),
        CtlCommand::Devices { command: None } => devices::devices_list(client, json),
        CtlCommand::Route(args) => route::route(client, args),
        CtlCommand::Mode { command } => route::mode(client, command),
        CtlCommand::NowPlaying => status::now_playing(client, json),
        CtlCommand::Design { command } => upsample::design_dispatch(client, command, json),
        CtlCommand::Measure { command } => measure::measure_dispatch(client, command, json),
        CtlCommand::Bundle { command } => bundle::bundle_dispatch(client, command, json),
        CtlCommand::Selftest => session::selftest(client, json),
        CtlCommand::Release => session::release(client),
        CtlCommand::Acquire => session::acquire(client),
        CtlCommand::Watch(args) => watch::watch(client, args.topic, json),
        CtlCommand::Shutdown => session::shutdown(client),
    }
}

#[cfg(test)]
mod tests;
