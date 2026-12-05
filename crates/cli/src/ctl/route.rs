//! Stream routing and routing mode.

use super::*;

#[derive(Args, Debug)]
pub struct RouteArgs {
    /// PipeWire node id (see `avdsp ctl streams`).
    ///
    /// With `--app`, the sink may be given after the app name, so this
    /// positional is parsed by hand in that case.
    pub node: Option<String>,
    /// Route every stream of this app instead.
    #[arg(long, value_name = "NAME")]
    pub app: Option<String>,
    /// Destination sink.
    #[arg(value_enum)]
    pub sink: Option<SinkArg>,
}

impl RouteArgs {
    /// Resolve `route NODE SINK` and `route --app NAME SINK` into the protocol
    /// target/sink pair.
    fn resolve(self) -> CtlResult<(RouteTarget, SinkChoice)> {
        let sink_from = |text: &str| -> Option<SinkArg> {
            match text {
                "dsp" => Some(SinkArg::Dsp),
                "direct" => Some(SinkArg::Direct),
                "default" => Some(SinkArg::Default),
                _ => None,
            }
        };
        match (self.app, self.sink) {
            (Some(app), Some(sink)) if self.node.is_none() => {
                Ok((RouteTarget::App(app), sink.into()))
            }
            (Some(_), Some(_)) => {
                bail!("give either a node id or --app NAME, not both")
            }
            (Some(app), None) => {
                // `route --app NAME dsp`: clap put the sink in `node`.
                let text = self
                    .node
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("give a destination: dsp, direct or default"))?;
                let sink = sink_from(text).ok_or_else(|| {
                    anyhow::anyhow!("unknown destination {text:?}: use dsp, direct or default")
                })?;
                Ok((RouteTarget::App(app), sink.into()))
            }
            (None, Some(sink)) => {
                let text = self.node.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("give a node id (see `avdsp ctl streams`) or --app NAME")
                })?;
                let node: u32 = text
                    .parse()
                    .with_context(|| format!("node id must be a number, got {text:?}"))?;
                Ok((RouteTarget::Node(node), sink.into()))
            }
            (None, None) => {
                bail!("give a node id and a destination: avdsp ctl route NODE dsp|direct|default")
            }
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum ModeCommand {
    /// Make Audivane DSP the default sink.
    System,
    /// Leave the default alone and move only matching apps.
    Apps {
        /// Rule in the form `APP=dsp|direct|default` (repeatable).
        #[arg(long = "rule", value_name = "APP=SINK")]
        rules: Vec<String>,
    },
}

pub(crate) fn sink_name(sink: SinkChoice) -> &'static str {
    match sink {
        SinkChoice::Dsp => "dsp",
        SinkChoice::Direct => "direct",
        SinkChoice::Default => "default",
    }
}

pub(crate) fn route(client: &mut Client, args: RouteArgs) -> CtlResult<i32> {
    let (target, sink) = args.resolve()?;
    client.call(Call::Route { target, sink })?;
    println!("routed to {}", sink_name(sink));
    Ok(0)
}

pub(crate) fn mode(client: &mut Client, command: ModeCommand) -> CtlResult<i32> {
    let mode = match command {
        ModeCommand::System => RoutingMode::System,
        ModeCommand::Apps { rules } => {
            let mut parsed = Vec::new();
            for rule in rules {
                let (app, sink) = rule
                    .split_once('=')
                    .with_context(|| format!("rule {rule:?} must be APP=SINK"))?;
                let sink = match sink {
                    "dsp" => SinkChoice::Dsp,
                    "direct" => SinkChoice::Direct,
                    "default" => SinkChoice::Default,
                    other => bail!("unknown sink {other:?} in rule {rule:?}"),
                };
                parsed.push(audivane_protocol::ipc::AppRule {
                    app: app.trim().to_string(),
                    sink,
                });
            }
            if parsed.is_empty() {
                // Keep the rules already stored, if any.
                let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
                if let RoutingMode::Apps { rules } = current.routing {
                    parsed = rules;
                }
            }
            RoutingMode::Apps { rules: parsed }
        }
    };
    client.call(Call::SetRoutingMode(mode.clone()))?;
    match mode {
        RoutingMode::System => {
            println!("routing: system-wide (Audivane DSP is the default sink)")
        }
        RoutingMode::Apps { rules } if rules.is_empty() => {
            println!("routing: per-app (no rules)")
        }
        RoutingMode::Apps { rules } => {
            println!("routing: per-app");
            for rule in rules {
                println!("  {} -> {}", rule.app, sink_name(rule.sink));
            }
        }
    }
    Ok(0)
}
