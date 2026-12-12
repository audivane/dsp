//! What the session watcher needs from Windows, as a trait and plain
//! values, so the logic above it runs (and is tested) anywhere.

use super::watcher::Command;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

/// A default-endpoint role we set (`eConsole`, `eMultimedia`). The
/// communications role stays the user's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Console,
    Multimedia,
}

/// The roles system mode takes over, in the order they are written.
pub const ROLES: [Role; 2] = [Role::Console, Role::Multimedia];

/// One active render endpoint.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EndpointInfo {
    pub audivane: Option<audivane_protocol::ipc::SinkChoice>,
    /// The endpoint id (`{0.0.0.00000000}.{guid}`).
    pub id: String,
    /// The friendly name ("Speakers (USB DAC)").
    pub name: String,
    /// Master volume, linear 0..=1, when readable.
    pub volume: Option<f64>,
    pub muted: bool,
    /// The shared-mode format the audio engine mixes to.
    pub channels: Option<u32>,
    pub rate: Option<u32>,
    /// `F32LE`, `S16LE`, ... as the Linux facts name formats.
    pub format: Option<String>,
}

#[derive(Debug, Default)]
pub struct MixFormat {
    pub rate: Option<u32>,
    pub channels: Option<u32>,
    pub format: Option<String>,
}

impl MixFormat {
    pub fn matches(&self, rate: u32) -> bool {
        self.rate == Some(rate)
            && self.channels == Some(2)
            && self.format.as_deref() == Some("F32LE")
    }
}

impl From<&EndpointInfo> for MixFormat {
    fn from(endpoint: &EndpointInfo) -> Self {
        Self {
            rate: endpoint.rate,
            channels: endpoint.channels,
            format: endpoint.format.clone(),
        }
    }
}

/// One audio session (an app's stream group on one endpoint).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionInfo {
    /// The session instance identifier: unique per session and endpoint.
    pub key: String,
    /// The endpoint id it plays on.
    pub endpoint: String,
    pub pid: u32,
    /// Full path of the executable, when the process could be queried.
    pub exe: Option<String>,
    /// Full app user model ID when the process has a packaged identity.
    pub app_id: Option<String>,
    /// Package family from the process, when available.
    pub package_family: Option<String>,
    /// The display name the app set, when it is a plain name.
    pub display_name: Option<String>,
    /// `AudioSessionStateActive`: a stream of it is running.
    pub active: bool,
    /// Simple volume, linear 0..=1.
    pub volume: Option<f32>,
    pub muted: bool,
    /// The system sounds session (never listed or routed).
    pub system: bool,
}

/// The default render endpoint per role.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Defaults {
    pub console: Option<String>,
    pub multimedia: Option<String>,
}

impl Defaults {
    pub fn get(&self, role: Role) -> Option<&str> {
        match role {
            Role::Console => self.console.as_deref(),
            Role::Multimedia => self.multimedia.as_deref(),
        }
    }

    pub fn set(&mut self, role: Role, id: Option<String>) {
        match role {
            Role::Console => self.console = id,
            Role::Multimedia => self.multimedia = id,
        }
    }
}

/// Windows as the session watcher sees it. Lives on the watcher thread
/// (COM objects stay there); every call is made from that thread.
pub trait SessionBackend {
    /// Active render endpoints.
    fn endpoints(&mut self) -> Vec<EndpointInfo>;
    /// Apply a stereo float32 mix format and read it back.
    fn set_shared_format(&mut self, endpoint: &str, rate: u32) -> Result<MixFormat, String>;
    /// Sessions on the active render endpoints, expired ones left out.
    fn sessions(&mut self) -> Vec<SessionInfo>;
    fn defaults(&mut self) -> Defaults;
    /// `Err` with the reason when the default endpoint cannot be set here.
    fn default_routing(&self) -> Result<(), String>;
    fn set_default(&mut self, role: Role, endpoint: &str) -> Result<(), String>;
    /// `Err` with the reason when per-app routing is not available here.
    fn app_routing(&self) -> Result<(), String>;
    /// The endpoint for an app and role (Windows keeps it per executable;
    /// the call takes a running process).
    fn app_endpoint(&mut self, pid: u32, role: Role) -> Result<Option<String>, String>;
    /// Persist (or with `None` clear) one role's endpoint for an app.
    fn set_app_endpoint(
        &mut self,
        pid: u32,
        role: Role,
        endpoint: Option<&str>,
    ) -> Result<(), String>;
    /// Set a session's simple volume and/or mute.
    fn set_session_volume(
        &mut self,
        key: &str,
        level: Option<f32>,
        muted: Option<bool>,
    ) -> Result<(), String>;
}

/// Which endpoint is one of ours: an endpoint id, or a piece of the
/// friendly name (case-insensitive).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointMatch {
    Audivane(audivane_protocol::ipc::SinkChoice),
    Id(String),
    Name(String),
}

impl EndpointMatch {
    /// An endpoint id (`{0.0.0.00000000}.{...}`) or a name fragment.
    pub fn parse(spec: &str) -> Self {
        let spec = spec.trim();
        if spec.starts_with("{0.0.0.") {
            Self::Id(spec.to_string())
        } else {
            Self::Name(spec.to_string())
        }
    }

    pub fn matches(&self, endpoint: &EndpointInfo) -> bool {
        match self {
            Self::Audivane(sink) => endpoint.audivane == Some(*sink),
            Self::Id(id) => endpoint.id.eq_ignore_ascii_case(id),
            Self::Name(name) => {
                !name.is_empty() && endpoint.name.to_lowercase().contains(&name.to_lowercase())
            }
        }
    }
}

/// Wakes the watcher thread to look again (a session or device changed).
/// Cheap and callable from any thread (the COM callbacks); wakes that come
/// before the watcher looked are merged into one.
#[derive(Clone)]
pub struct Wake {
    tx: mpsc::Sender<Command>,
    pending: Arc<AtomicBool>,
}

impl Wake {
    pub(super) fn new(tx: mpsc::Sender<Command>) -> Self {
        Self {
            tx,
            pending: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn wake(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(Command::Rescan);
        }
    }

    /// The watcher is about to look: later wakes send again.
    pub(super) fn taken(&self) {
        self.pending.store(false, Ordering::Release);
    }
}
