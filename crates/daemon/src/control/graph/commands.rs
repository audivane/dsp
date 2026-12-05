//! Command dispatch on the watcher thread.

use super::*;

impl Graph {
    pub(super) fn handle(&mut self, command: Command) {
        match command {
            Command::SetSystemDefault(enabled) => self.set_system_default(enabled),
            Command::AssertSystemDefault => {
                if self.system_default {
                    if !self.defaults_known {
                        // The metadata appeared after start-up; give its
                        // contents a few ticks to arrive before believing
                        // "nothing set".
                        self.settle_ticks += 1;
                        if self.settle_ticks < METADATA_SETTLE_TICKS {
                            return;
                        }
                        self.defaults_known = true;
                    }
                    if !self.dsp_sink_present() {
                        // Our sink is gone (its device was unplugged and the
                        // driver went idle): a default pointing at it would
                        // leave the session silent. Hand the default back and
                        // take it again when the sink returns.
                        if self.prev_defaults.is_some() {
                            log::info!(
                                "system-wide routing: {} is gone; handing the default sink back",
                                self.opts.dsp_sink_name
                            );
                            self.restore_defaults();
                        }
                        return;
                    }
                    self.enter_system_default();
                }
            }
            Command::SetRules(rules) => {
                // Undo what the old rules pinned before applying the new ones,
                // otherwise a stream stays on a sink nobody asked for.
                self.undo_rules();
                self.rules = rules;
                self.routed.clear();
                let facts = self.build_facts();
                self.apply_rules(&facts);
            }
            Command::RouteNode { node, sink } => {
                if sink == SinkChoice::Default {
                    // Unrouting hands the stream back to its own default, so
                    // app rules may match it again.
                    self.routed.remove(&node);
                    self.rule_routed.remove(&node);
                } else {
                    self.routed.insert(node);
                    self.rule_routed.remove(&node);
                }
                self.route(node, sink);
            }
            Command::SetVolumeGuard(guard, log) => {
                self.volume_log = Some(log);
                let mode_changed = guard.mode != self.volume_guard.mode;
                self.volume_guard = guard;
                // Only a new mode re-takes the streams as they are; a new
                // rise rate or cap applies to the state as it is.
                if mode_changed {
                    self.stream_guards.engage(&guard);
                    self.seed_stream_guards();
                }
            }
            Command::SetStreamVolume {
                node,
                volume_db,
                muted,
                reply,
                ticket,
            } => {
                // The caller gave up waiting: it reported that nothing
                // changed, so nothing must.
                if !ticket.claim() {
                    log::debug!("stream {node}: a timed-out set_stream_volume was dropped");
                    return;
                }
                let result = self.set_stream_volume(node, volume_db, muted);
                let _ = reply.send(result);
            }
            Command::GuardTick => self.guard_tick(),
            Command::Quit => {}
            Command::QuitAbandon => {}
        }
    }
}
