//! The selected shared format and Windows' readback for our two endpoints.

use super::backend::{EndpointInfo, MixFormat, SessionBackend};
use super::journal;
use audivane_protocol::ipc::{WindowsSharedEndpointFormat, WindowsSharedFormat};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A verified write for this endpoint and requested rate. Keep it across
/// restarts so a different Windows readback can still be shown as an override.
#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
struct Applied {
    requested_rate: u32,
    endpoints: [Option<String>; 2],
}

pub(super) struct SharedFormats {
    path: Option<PathBuf>,
    applied: Applied,
    revision: u64,
    errors: [Option<(String, String)>; 2],
    pub(super) status: Option<WindowsSharedFormat>,
}

impl SharedFormats {
    pub(super) fn new(path: Option<PathBuf>) -> Self {
        let applied = path.as_deref().and_then(journal::load).unwrap_or_default();
        Self {
            path,
            applied,
            revision: 0,
            errors: Default::default(),
            status: None,
        }
    }

    pub(super) fn reconcile(
        &mut self,
        rate: u32,
        revision: u64,
        endpoints: [Option<&EndpointInfo>; 2],
        backend: &mut impl SessionBackend,
    ) {
        let previous = self.applied.clone();
        if self.revision != revision || self.applied.requested_rate != rate {
            self.revision = revision;
            self.applied = Applied {
                requested_rate: rate,
                ..Applied::default()
            };
            self.errors = Default::default();
        }
        let [dsp, direct] =
            std::array::from_fn(|index| self.endpoint(index, rate, endpoints[index], backend));
        self.status = Some(WindowsSharedFormat {
            requested_rate: rate,
            dsp,
            direct,
        });
        if self.applied != previous
            && let Some(path) = &self.path
            && let Err(err) = journal::save(path, &self.applied)
        {
            log::warn!(
                "cannot save shared-format history to {}: {err}",
                path.display()
            );
        }
    }

    fn endpoint(
        &mut self,
        index: usize,
        rate: u32,
        endpoint: Option<&EndpointInfo>,
        backend: &mut impl SessionBackend,
    ) -> WindowsSharedEndpointFormat {
        let Some(endpoint) = endpoint else {
            self.errors[index] = None;
            return WindowsSharedEndpointFormat::default();
        };
        let mut mix = MixFormat::from(endpoint);
        let mut overridden = false;
        let mut error = None;
        if !matches!(rate, 44_100 | 48_000) {
            error = Some("The shared default supports 44.1 and 48 kHz.".into());
        } else if mix.matches(rate) {
            self.applied.endpoints[index] = Some(endpoint.id.clone());
            self.errors[index] = None;
        } else if self.applied.endpoints[index].as_ref() == Some(&endpoint.id) {
            if mix.rate.is_some() {
                overridden = true;
            } else {
                error = Some("Could not read the Windows shared format.".into());
            }
        } else if let Some((id, why)) = &self.errors[index]
            && *id == endpoint.id
        {
            error = Some(why.clone());
        } else {
            let id = &endpoint.id;
            match backend.set_shared_format(id, rate) {
                Ok(readback) => {
                    mix = readback;
                    if mix.matches(rate) {
                        self.applied.endpoints[index] = Some(id.clone());
                        self.errors[index] = None;
                    } else {
                        error = Some("Windows did not report the requested shared format.".into());
                    }
                }
                Err(why) => error = Some(why),
            }
            if let Some(why) = &error {
                log::warn!(
                    "could not set the shared format of {}: {why}",
                    endpoint.name
                );
                self.errors[index] = Some((id.clone(), why.clone()));
            }
        }
        WindowsSharedEndpointFormat {
            rate: mix.rate,
            format: mix.format,
            overridden,
            error,
        }
    }
}
