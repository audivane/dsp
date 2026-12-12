use super::super::backend::{ROLES, Role, SessionBackend};
use super::super::journal::{self, AppRoleRoute, AppRoute};
use super::{State, Stream, rule_matches};
use std::collections::HashSet;

impl<B: SessionBackend> State<B> {
    /// Bring every running app's persisted endpoint in line with the rules
    /// and explicit routes; `all_off` gives every one back (shutdown).
    pub(super) fn reconcile_apps(&mut self, all_off: bool) {
        if self.backend.app_routing().is_err() {
            return;
        }
        let mut seen = HashSet::new();
        for stream in self.streams() {
            if !seen.insert(stream.exe_key.clone()) {
                continue;
            }
            let want = if all_off { None } else { self.desired(&stream) };
            self.apply_app(&stream, want);
        }
    }

    /// The endpoint an app should be persisted to, if any.
    fn desired(&self, stream: &Stream) -> Option<String> {
        let choice = self.explicit.get(&stream.exe_key).copied().or_else(|| {
            self.rules
                .iter()
                .find(|rule| {
                    rule_matches(
                        &rule.app,
                        [stream.display_name.as_deref(), stream.binary.as_deref()],
                    )
                })
                .map(|rule| rule.sink)
        })?;
        // A route to an endpoint that is not there must not pin the app
        // anywhere: it is routed again when the endpoint appears.
        self.endpoint_id(choice)
    }

    fn apply_app(&mut self, stream: &Stream, want: Option<String>) {
        for role in ROLES {
            self.apply_app_role(stream, role, want.as_deref());
        }
    }

    fn apply_app_role(&mut self, stream: &Stream, role: Role, want: Option<&str>) {
        let key = &stream.exe_key;
        let entry = self
            .apps
            .apps
            .get(key)
            .and_then(|app| app.roles.get(&role))
            .cloned();
        match (&entry, want) {
            (None, None) => return,
            (Some(route), Some(id)) if !route.pending && route.written.eq_ignore_ascii_case(id) => {
                return;
            }
            _ => {}
        }
        let exe = stream.exe.clone().unwrap_or_else(|| stream.label());
        let warn_key = format!("app-route-{key}-{role:?}");
        let now = match self.backend.app_endpoint(stream.pid, role) {
            Ok(now) => now,
            Err(err) => {
                self.warn_once(&warn_key, || {
                    format!("cannot read the {role:?} output of {exe}: {err}")
                });
                return;
            }
        };
        let ours = entry.as_ref().filter(|route| route.wrote(now.as_deref()));
        if let Some(id) = want {
            if now.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(id)) {
                // A failed setter may actually have applied the requested id.
                let route = ours.map(|route| AppRoleRoute {
                    previous: route.previous.clone(),
                    written: id.to_string(),
                    replacing: None,
                    pending: false,
                });
                if entry.is_some() {
                    self.set_app_role(key, &exe, role, route);
                    self.save_apps();
                }
                self.cleared(&warn_key);
                return;
            }
            // Journal before writing. If the setter errors after changing
            // Windows policy, both the old and attempted ids can be restored.
            let route = AppRoleRoute {
                previous: ours.map_or_else(|| now.clone(), |route| route.previous.clone()),
                written: id.to_string(),
                replacing: ours.and(now),
                pending: true,
            };
            self.set_app_role(key, &exe, role, Some(route));
            if !self.save_apps() {
                self.set_app_role(key, &exe, role, entry);
                return;
            }
            match self.backend.set_app_endpoint(stream.pid, role, Some(id)) {
                Ok(()) => {
                    let route = self
                        .apps
                        .apps
                        .get_mut(key)
                        .unwrap()
                        .roles
                        .get_mut(&role)
                        .unwrap();
                    route.replacing = None;
                    route.pending = false;
                    self.save_apps();
                    log::info!(
                        "routing {} ({role:?}) to {}",
                        stream.label(),
                        self.endpoint_name(id)
                    );
                }
                Err(err) => {
                    let target = self.endpoint_name(id);
                    self.warn_once(&warn_key, || {
                        format!(
                            "cannot route {} ({role:?}) to {target}: {err}",
                            stream.label()
                        )
                    });
                    return;
                }
            }
        } else {
            if let Some(route) = ours {
                if let Err(err) =
                    self.backend
                        .set_app_endpoint(stream.pid, role, route.previous.as_deref())
                {
                    self.warn_once(&warn_key, || {
                        format!(
                            "cannot give {} its {role:?} output back: {err}",
                            stream.label()
                        )
                    });
                    return;
                }
                let target = route
                    .previous
                    .as_deref()
                    .map(|id| self.endpoint_name(id))
                    .unwrap_or_else(|| "the default output".into());
                log::info!("{} ({role:?}) goes back to {target}", stream.label());
            } else {
                log::info!(
                    "leaving the {role:?} output of {} as it is now",
                    stream.label()
                );
            }
            self.set_app_role(key, &exe, role, None);
            self.save_apps();
        }
        self.cleared(&warn_key);
    }

    fn set_app_role(&mut self, key: &str, exe: &str, role: Role, route: Option<AppRoleRoute>) {
        if let Some(route) = route {
            self.apps
                .apps
                .entry(key.to_string())
                .or_insert_with(|| AppRoute {
                    exe: exe.to_string(),
                    roles: Default::default(),
                })
                .roles
                .insert(role, route);
        } else if let Some(app) = self.apps.apps.get_mut(key) {
            app.roles.remove(&role);
            if app.roles.is_empty() {
                self.apps.apps.remove(key);
            }
        }
    }

    fn save_apps(&self) -> bool {
        let Some(path) = &self.opts.apps_path else {
            return true;
        };
        if self.apps.apps.is_empty() {
            journal::remove(path);
        } else if let Err(err) = journal::save(path, &self.apps) {
            log::warn!("cannot save the app routes to {}: {err}", path.display());
            return false;
        }
        true
    }
}
