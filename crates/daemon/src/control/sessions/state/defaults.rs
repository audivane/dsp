use super::super::backend::{ROLES, SessionBackend};
use super::super::journal::{self, DefaultSnapshot};
use super::State;
use audivane_protocol::ipc::SinkChoice;

impl<B: SessionBackend> State<B> {
    /// Give back a default a previous run took and never returned. Once,
    /// on the first look.
    pub(super) fn recover_defaults(&mut self) {
        let Some(snapshot) = self.recovery.take() else {
            return;
        };
        if self.backend.default_routing().is_err() {
            return;
        }
        log::info!("checking the default output left by an earlier run");
        let ok = self.give_back(&snapshot);
        if ok && let Some(path) = &self.opts.restore_path {
            journal::remove(path);
        }
    }

    pub(super) fn reconcile_default(&mut self) {
        let dsp = self.endpoint_id(SinkChoice::Dsp);
        match (self.want_default, dsp) {
            (true, Some(dsp)) => {
                if let Err(reason) = self.backend.default_routing() {
                    self.warn_once("default-routing", || {
                        format!("system-wide routing is not available: {reason}")
                    });
                    return;
                }
                self.take_default(&dsp);
            }
            (true, None) if self.prev_defaults.is_some() => {
                log::info!("system-wide routing: Audivane DSP is gone; giving the default back");
                self.restore_defaults();
            }
            (false, _) => self.restore_defaults(),
            (true, None) => {}
        }
    }

    fn take_default(&mut self, dsp: &str) {
        if self.prev_defaults.is_none() {
            let snapshot = DefaultSnapshot::taken(&self.defaults, dsp);
            // Saved before anything changes: a crash from here on is
            // repaired on the next start.
            if let Some(path) = &self.opts.restore_path
                && let Err(err) = journal::save(path, &snapshot)
            {
                log::warn!(
                    "cannot save the previous default output to {}: {err} (a crash will not \
                     be repaired)",
                    path.display()
                );
            }
            log::info!(
                "system-wide routing: default output -> {} (was {})",
                self.endpoint_name(dsp),
                snapshot
                    .console
                    .as_deref()
                    .map(|id| self.endpoint_name(id))
                    .unwrap_or_else(|| "none".into())
            );
            self.prev_defaults = Some(snapshot);
        }
        for role in ROLES {
            if self
                .defaults
                .get(role)
                .is_some_and(|id| id.eq_ignore_ascii_case(dsp))
            {
                continue;
            }
            let key = format!("set-default-{role:?}");
            match self.backend.set_default(role, dsp) {
                Ok(()) => {
                    self.defaults.set(role, Some(dsp.to_string()));
                    self.cleared(&key);
                }
                Err(err) => self.warn_once(&key, || {
                    format!("cannot make Audivane DSP the default {role:?} output: {err}")
                }),
            }
        }
    }

    pub(super) fn restore_defaults(&mut self) {
        let Some(snapshot) = self.prev_defaults.take() else {
            return;
        };
        let ok = self.give_back(&snapshot);
        if let Some(path) = &self.opts.restore_path {
            if ok {
                journal::remove(path);
            } else {
                log::warn!(
                    "the previous default output was not fully given back; {} stays for the \
                     next start",
                    path.display()
                );
            }
        }
    }

    /// Put each role back to what `snapshot` had, while it still points at
    /// an endpoint we wrote. False when a write failed.
    fn give_back(&mut self, snapshot: &DefaultSnapshot) -> bool {
        // As Windows has it now, not as the last look saw it: a default the
        // user picked a moment ago must not be overwritten.
        self.defaults = self.backend.defaults();
        let mut ok = true;
        for role in ROLES {
            let now = self.defaults.get(role).map(str::to_string);
            if !snapshot.wrote(now.as_deref()) {
                log::info!(
                    "leaving the default {role:?} output alone (now {}, not ours)",
                    now.as_deref()
                        .map(|id| self.endpoint_name(id))
                        .unwrap_or_else(|| "none".into())
                );
                continue;
            }
            let Some(previous) = snapshot.previous(role).map(str::to_string) else {
                log::info!("there was no default {role:?} output before; leaving it to Windows");
                continue;
            };
            if snapshot.wrote(Some(&previous)) {
                continue;
            }
            if !self
                .endpoints
                .iter()
                .any(|e| e.id.eq_ignore_ascii_case(&previous))
            {
                log::info!(
                    "the previous default {role:?} output ({previous}) is not connected; \
                     leaving the choice to Windows"
                );
                continue;
            }
            match self.backend.set_default(role, &previous) {
                Ok(()) => {
                    log::info!(
                        "default {role:?} output given back to {}",
                        self.endpoint_name(&previous)
                    );
                    self.defaults.set(role, Some(previous));
                }
                Err(err) => {
                    log::warn!("cannot give the default {role:?} output back: {err}");
                    ok = false;
                }
            }
        }
        ok
    }
}
