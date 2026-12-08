//! Daemon socket connection and IPC calls.

use super::*;

// ---------------------------------------------------------------- errors

pub(crate) enum CtlError {
    Rpc(audivane_protocol::ipc::RpcError),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for CtlError {
    fn from(value: anyhow::Error) -> Self {
        Self::Other(value)
    }
}

impl From<serde_json::Error> for CtlError {
    fn from(value: serde_json::Error) -> Self {
        Self::Other(value.into())
    }
}

impl From<std::io::Error> for CtlError {
    fn from(value: std::io::Error) -> Self {
        Self::Other(value.into())
    }
}

pub(crate) type CtlResult<T> = std::result::Result<T, CtlError>;

// ---------------------------------------------------------------- client

pub(crate) struct Client {
    pub(crate) stream: UnixStream,
    pub(crate) reader: BufReader<UnixStream>,
    pub(crate) next_id: u64,
}

impl Client {
    pub(crate) fn connect(explicit: Option<&Path>) -> Result<Self> {
        let path = daemon_socket_path(explicit)?;
        let stream = match UnixStream::connect(&path) {
            Ok(stream) => stream,
            // Windows reports a missing socket as a raw Winsock error
            // ("a socket operation encountered a dead network"): say what
            // it means and how to start the engine.
            Err(err) if cfg!(windows) && audivane_platform::transport::nothing_listening(&err) => {
                anyhow::bail!(
                    "audivane-dsp is not running (nothing answers at {}). Start it with \
                     `avdsp service start` or from the Audivane DSP app.",
                    path.display()
                )
            }
            Err(err) => anyhow::bail!(
                "audivane-dsp is not running (cannot connect to {}: {err})",
                path.display()
            ),
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let reader = BufReader::new(stream.try_clone().context("clone socket")?);
        Ok(Self {
            stream,
            reader,
            next_id: 1,
        })
    }

    fn send(&mut self, call: Call) -> std::io::Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let request = audivane_protocol::ipc::Request { id, call };
        let mut line = serde_json::to_vec(&request)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        line.push(b'\n');
        self.stream.write_all(&line)?;
        self.stream.flush()?;
        Ok(id)
    }

    /// Send a call and wait for its reply, skipping event lines.
    pub(crate) fn call(&mut self, call: Call) -> CtlResult<Value> {
        let id = self.send(call)?;
        let mut line = String::new();
        loop {
            line.clear();
            let read = self
                .reader
                .read_line(&mut line)
                .map_err(|err| anyhow::anyhow!("reading from the daemon failed: {err}"))?;
            if read == 0 {
                return Err(CtlError::Other(anyhow::anyhow!(
                    "the daemon closed the connection"
                )));
            }
            let value: Value = match serde_json::from_str(line.trim()) {
                Ok(value) => value,
                Err(_) => continue,
            };
            if value.get("event").is_some() || value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                let error: audivane_protocol::ipc::RpcError = serde_json::from_value(error.clone())
                    .map_err(|err| anyhow::anyhow!("bad error reply: {err}"))?;
                return Err(CtlError::Rpc(error));
            }
            return Ok(value.get("ok").cloned().unwrap_or(Value::Null));
        }
    }
}

pub(crate) fn daemon_socket_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Some(path) = std::env::var_os("AUDIVANE_DSP_SOCKET") {
        return Ok(PathBuf::from(path));
    }
    Ok(audivane_platform::paths::default_socket_path())
}

/// The running engine's version from `status`, or None when nothing answers
/// within `timeout` (used by `avdsp upgrade`).
pub(crate) fn engine_version(timeout: Duration) -> Option<String> {
    engine_version_at(&daemon_socket_path(None).ok()?, timeout)
}

pub(crate) fn engine_version_at(path: &Path, timeout: Duration) -> Option<String> {
    let stream = UnixStream::connect(path).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    let reader = BufReader::new(stream.try_clone().ok()?);
    let mut client = Client {
        stream,
        reader,
        next_id: 1,
    };
    let status = client.call(Call::Status).ok()?;
    status.get("version")?.as_str().map(str::to_owned)
}
