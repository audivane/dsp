//! Registry globals: nodes, links, clients, other sinks and the `default`
//! metadata, plus removals.

use super::snapshot::{CONFIGURED_KEY, EFFECTIVE_KEY, parse_default_name};
use super::*;

pub(super) fn on_global(
    registry: &pw::registry::Registry,
    graph: &Rc<RefCell<Graph>>,
    global: &GlobalObject<&SpaDictRef>,
) {
    match global.type_ {
        pw::types::ObjectType::Node => on_node_global(registry, graph, global),
        pw::types::ObjectType::Link => {
            let props = global.props;
            let output = props
                .and_then(|p| p.get("link.output.node"))
                .and_then(parse_u32);
            let input = props
                .and_then(|p| p.get("link.input.node"))
                .and_then(parse_u32);
            if let (Some(output), Some(input)) = (output, input) {
                let mut graph = graph.borrow_mut();
                graph.links.insert(global.id, (output, input));
                graph.publish();
                // A stream linked (or moved) onto our sink is guarded from
                // now on, judged by its age, not by when it next changes.
                graph.guard_stream(output);
            }
        }
        pw::types::ObjectType::Metadata => on_metadata_global(registry, graph, global),
        pw::types::ObjectType::Client => {
            let pid = global.props.and_then(|p| {
                p.get("pipewire.sec.pid")
                    .or_else(|| p.get("application.process.id"))
                    .and_then(parse_u32)
            });
            if let Some(pid) = pid {
                let mut graph = graph.borrow_mut();
                graph.clients.insert(global.id, pid);
                graph.publish();
            }
        }
        _ => {}
    }
}

fn on_node_global(
    registry: &pw::registry::Registry,
    graph: &Rc<RefCell<Graph>>,
    global: &GlobalObject<&SpaDictRef>,
) {
    let props = global.props;
    let media_class = props.and_then(|p| p.get("media.class"));
    let node_name = props.and_then(|p| p.get("node.name"));
    let (dsp_name, direct_name) = {
        let graph = graph.borrow();
        (
            graph.opts.dsp_sink_name.clone(),
            graph.opts.direct_sink_name.clone(),
        )
    };
    let is_stream = media_class == Some("Stream/Output/Audio");
    let is_ours =
        node_name.is_some_and(|name| name == dsp_name.as_str() || name == direct_name.as_str());
    if !is_stream && !is_ours {
        if media_class == Some("Audio/Sink")
            && let Some(name) = node_name
        {
            let description = props
                .and_then(|p| p.get("node.description"))
                .map(str::to_string);
            let mut graph = graph.borrow_mut();
            graph
                .other_sinks
                .insert(global.id, (name.to_string(), description));
            graph.publish();
        }
        return;
    }
    let Ok(node) = registry.bind::<Node, _>(global) else {
        log::debug!("cannot bind node {}", global.id);
        return;
    };
    let id = global.id;
    {
        let mut graph = graph.borrow_mut();
        let entry = graph.nodes.entry(id).or_default();
        entry.appeared.get_or_insert_with(Instant::now);
        if let Some(props) = props {
            entry.app_name = props.get("application.name").map(str::to_string);
            entry.binary = props.get("application.process.binary").map(str::to_string);
            entry.pid = props
                .get("application.process.id")
                .and_then(|v| v.parse().ok());
            entry.client = props.get("client.id").and_then(parse_u32);
            entry.media_name = props.get("media.name").map(str::to_string);
            entry.media_class = props.get("media.class").map(str::to_string);
            entry.node_name = props.get("node.name").map(str::to_string);
            entry.serial = props.get("object.serial").and_then(|v| v.parse().ok());
            entry.rate = props.get("audio.rate").and_then(|v| v.parse().ok());
            entry.channels = props.get("audio.channels").and_then(|v| v.parse().ok());
        }
        graph.refresh_role(id);
    }

    let weak = Rc::downgrade(graph);
    let listener = node
        .add_listener_local()
        .info({
            let weak = Weak::clone(&weak);
            move |info| {
                let Some(graph) = weak.upgrade() else { return };
                let mut graph = graph.borrow_mut();
                if let Some(props) = info.props() {
                    graph.on_node_props(id, props);
                }
                let running = matches!(info.state(), pw::node::NodeState::Running);
                let failed = matches!(info.state(), pw::node::NodeState::Error(_));
                if let Some(node) = graph.nodes.get_mut(&id) {
                    node.running = running;
                }
                if failed {
                    graph.mark_gone(id);
                }
                // Params are only meaningful once the node has a format;
                // re-enumerate when it starts running.
                if running && let Some(node) = graph.nodes.get(&id).and_then(|n| n.node.as_ref()) {
                    node.enum_params(0, Some(ParamType::Format), 0, u32::MAX);
                    node.enum_params(1, Some(ParamType::Props), 0, u32::MAX);
                }
                graph.publish();
            }
        })
        .param({
            let weak = Weak::clone(&weak);
            move |_seq, param, _index, _next, pod| {
                let Some(graph) = weak.upgrade() else { return };
                let Some(pod) = pod else { return };
                graph.borrow_mut().on_param(id, param, pod);
            }
        })
        .register();
    // The node's removal, as soon as PipeWire tells the proxy (the registry
    // removal may come later): writes to it are no longer reported done.
    let proxy_listener = node
        .upcast_ref()
        .add_listener_local()
        .removed({
            let weak = Weak::clone(&weak);
            move || {
                let Some(graph) = weak.upgrade() else { return };
                // Never inside a borrow (a proxy dropped while the graph
                // is borrowed): the registry removal handles that case.
                if let Ok(mut graph) = graph.try_borrow_mut() {
                    graph.mark_gone(id);
                }
            }
        })
        .register();
    {
        let mut graph = graph.borrow_mut();
        if let Some(entry) = graph.nodes.get_mut(&id) {
            entry.node = Some(node);
            entry.listener = Some(listener);
            entry.proxy_listener = Some(proxy_listener);
        }
        graph.publish();
        // Subscribe after the proxy is owned by the graph so it lives as long
        // as the node does.
        if let Some(node) = graph.nodes.get(&id).and_then(|n| n.node.as_ref()) {
            node.subscribe_params(&[ParamType::Format, ParamType::Props]);
            node.enum_params(0, Some(ParamType::Format), 0, u32::MAX);
            node.enum_params(1, Some(ParamType::Props), 0, u32::MAX);
        }
    }
}

fn on_metadata_global(
    registry: &pw::registry::Registry,
    graph: &Rc<RefCell<Graph>>,
    global: &GlobalObject<&SpaDictRef>,
) {
    let Some(props) = global.props else { return };
    if props.get("metadata.name") != Some("default") {
        return;
    }
    let Ok(meta) = registry.bind::<Metadata, _>(global) else {
        log::debug!("cannot bind default metadata");
        return;
    };
    track_default_metadata(graph, meta);
}

pub(super) fn track_default_metadata(graph: &Rc<RefCell<Graph>>, meta: Metadata) {
    let weak = Rc::downgrade(graph);
    let listener = meta
        .add_listener_local()
        .property(move |subject, key, _type, value| {
            let Some(graph) = weak.upgrade() else {
                return 0;
            };
            if subject != 0 {
                return 0;
            }
            let mut graph = graph.borrow_mut();
            let raw = value.map(str::to_string);
            match key {
                Some(EFFECTIVE_KEY) => {
                    graph.default_sink = raw.as_deref().and_then(parse_default_name)
                }
                Some(CONFIGURED_KEY) => {
                    graph.configured_sink = raw.as_deref().and_then(parse_default_name)
                }
                _ => return 0,
            }
            match key {
                Some(EFFECTIVE_KEY) => graph.default_sink_raw = raw,
                Some(CONFIGURED_KEY) => graph.configured_sink_raw = raw,
                _ => {}
            }
            graph.publish();
            0
        })
        .register();
    let mut graph = graph.borrow_mut();
    graph.meta_listener = Some(listener);
    graph.meta = Some(meta);
    graph.defaults_known = false;
    // Binding and the initial property events precede this acknowledgement.
    // Recover the journal even when system-default routing is disabled.
    graph.default_metadata_sync = graph.core.as_ref().and_then(|core| core.sync(0).ok());
    graph.shared.meta_ready.store(true, Ordering::Relaxed);
    graph.publish();
}

impl Graph {
    pub(super) fn on_global_remove(&mut self, id: u32) {
        if self
            .meta
            .as_ref()
            .is_some_and(|meta| meta.upcast_ref().id() == id)
        {
            // WirePlumber restarted. Wait for the new metadata snapshot
            // before restoring or taking the default again.
            self.meta_listener = None;
            self.meta = None;
            self.defaults_known = false;
            self.default_metadata_sync = None;
            self.default_sink = None;
            self.default_sink_raw = None;
            self.configured_sink = None;
            self.configured_sink_raw = None;
            self.shared.meta_ready.store(false, Ordering::Relaxed);
            self.publish();
            return;
        }
        self.clients.remove(&id);
        let removed_node = self.nodes.remove(&id).is_some();
        let removed_link = self.links.remove(&id);
        if let Some((output, _)) = removed_link
            && !self.on_our_sink(output)
        {
            // Moved off our sinks: back on, it starts from its level then.
            self.stream_guards.remove(output);
        }
        let removed_link = removed_link.is_some();
        let removed_sink = self.other_sinks.remove(&id).is_some();
        if !removed_node && !removed_link && !removed_sink {
            return;
        }
        self.routed.remove(&id);
        self.rule_routed.remove(&id);
        self.stream_guards.remove(id);
        // A stream is no longer ours to route once it is gone; keep rules for
        // the next instance of the app.
        self.publish();
    }
}

pub(super) fn parse_u32(value: &str) -> Option<u32> {
    value.trim().parse().ok()
}
