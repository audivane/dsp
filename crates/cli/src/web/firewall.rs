//! The gateway's Windows Firewall rule: one inbound rule for the gateway
//! program, TCP on its port, Private profile, remote addresses on the local
//! subnet only. Windows blocks inbound connections without one.
//!
//! Everything goes through Windows PowerShell's NetSecurity cmdlets, whose
//! values (`Inbound`, `Private`, `LocalSubnet`) are not translated, so the
//! checks work in any system language. Reading the rules needs no
//! elevation; adding or removing one runs a second PowerShell elevated
//! (one UAC prompt, showing Windows PowerShell from Microsoft). The scripts
//! are passed with `-EncodedCommand`, so no path needs command-line quoting.
//!
//! This module only builds the scripts and reads their output; it is
//! tested on every OS.

use serde_json::Value;

/// Windows PowerShell, by full path (never a `powershell.exe` from PATH).
pub(super) const POWERSHELL: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";

/// The exit code of the elevating script when the user declines the UAC
/// prompt (`ERROR_CANCELLED`).
pub(super) const DECLINED: i32 = 1223;

/// The rules' group in Windows Defender Firewall.
const GROUP: &str = "Audivane DSP";

/// The rule `avdsp web setup` wants.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Rule {
    /// The rule's unique name, per user (the rule is machine-wide).
    pub id: String,
    /// What the firewall settings show.
    pub display: String,
    /// The gateway program.
    pub program: String,
    pub port: u16,
}

/// A single-quoted PowerShell string.
fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

impl Rule {
    pub(super) fn new(user_sid: &str, user: &str, program: &str, port: u16) -> Self {
        Self {
            id: format!("AudivaneDspWeb-{user_sid}"),
            display: format!("Audivane DSP web gateway ({user})"),
            program: program.to_string(),
            port,
        }
    }

    /// Windows' own block rules for the program (left when someone
    /// dismissed its "allow access" prompt), which would win over the
    /// allow rule.
    fn blocks_expr(&self) -> String {
        format!(
            "Get-NetFirewallApplicationFilter | Where-Object {{ $_.Program -ieq {} }} | \
             Get-NetFirewallRule | Where-Object {{ $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' }}",
            q(&self.program)
        )
    }

    /// The elevated script: replace the rule (and remove Windows' block
    /// rules for the program). Exits 0 when done, 1 on an error.
    pub(super) fn add_script(&self) -> String {
        format!(
            "$ErrorActionPreference = 'Stop'\n\
             try {{\n\
             Get-NetFirewallRule -Name {id} -ErrorAction SilentlyContinue | Remove-NetFirewallRule\n\
             {blocks} | Remove-NetFirewallRule\n\
             New-NetFirewallRule -Name {id} -DisplayName {display} -Group {group} \
             -Description {desc} -Direction Inbound -Action Allow -Program {program} \
             -Protocol TCP -LocalPort {port} -Profile Private -RemoteAddress LocalSubnet | Out-Null\n\
             exit 0\n\
             }} catch {{ Write-Error $_; exit 1 }}\n",
            id = q(&self.id),
            blocks = self.blocks_expr(),
            display = q(&self.display),
            group = q(GROUP),
            desc = q(
                "Lets phones and computers on this network reach the Audivane DSP web gateway. \
                 `avdsp web off` removes it."
            ),
            program = q(&self.program),
            port = self.port,
        )
    }

    /// The elevated script that removes the rule.
    pub(super) fn remove_script(&self) -> String {
        format!(
            "$ErrorActionPreference = 'Stop'\n\
             try {{\n\
             Get-NetFirewallRule -Name {id} -ErrorAction SilentlyContinue | Remove-NetFirewallRule\n\
             exit 0\n\
             }} catch {{ Write-Error $_; exit 1 }}\n",
            id = q(&self.id),
        )
    }

    /// The same rule for an administrator to add by hand.
    pub(super) fn add_by_hand(&self) -> String {
        format!(
            "New-NetFirewallRule -Name {} -DisplayName {} -Direction Inbound -Action Allow \
             -Program {} -Protocol TCP -LocalPort {} -Profile Private -RemoteAddress LocalSubnet",
            q(&self.id),
            q(&self.display),
            q(&self.program),
            self.port
        )
    }

    pub(super) fn remove_by_hand(&self) -> String {
        format!("Remove-NetFirewallRule -Name {}", q(&self.id))
    }

    /// The unelevated script that reports the rule, Windows' block rules
    /// for the program, the firewall's Private profile and the networks'
    /// categories as one line of JSON ([`State`]).
    pub(super) fn query_script(&self) -> String {
        format!(
            "$ErrorActionPreference = 'SilentlyContinue'\n\
             [Console]::OutputEncoding = [Text.Encoding]::UTF8\n\
             $o = [ordered]@{{ rule = $null; blocks = @(); private_on = $true; networks = @() }}\n\
             $r = Get-NetFirewallRule -Name {id}\n\
             if ($r) {{\n\
             $p = $r | Get-NetFirewallPortFilter; $a = $r | Get-NetFirewallApplicationFilter; $d = $r | Get-NetFirewallAddressFilter\n\
             $o.rule = [ordered]@{{ enabled = [string]$r.Enabled; direction = [string]$r.Direction; \
             action = [string]$r.Action; profile = [string]$r.Profile; program = [string]$a.Program; \
             protocol = [string]$p.Protocol; port = [string]($p.LocalPort -join ','); \
             remote = [string]($d.RemoteAddress -join ',') }}\n\
             }}\n\
             $o.blocks = @({blocks} | Where-Object {{ $_.Enabled -eq 'True' }} | ForEach-Object {{ [string]$_.DisplayName }})\n\
             $f = Get-NetFirewallProfile -Name Private\n\
             if ($f) {{ $o.private_on = [string]$f.Enabled -ne 'False' }}\n\
             $o.networks = @(Get-NetConnectionProfile | ForEach-Object {{ [ordered]@{{ name = [string]$_.Name; category = [string]$_.NetworkCategory }} }})\n\
             $o | ConvertTo-Json -Compress -Depth 4\n",
            id = q(&self.id),
            blocks = self.blocks_expr(),
        )
    }
}

/// The rule as Windows has it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct RuleInfo {
    pub enabled: String,
    pub direction: String,
    pub action: String,
    pub profile: String,
    pub program: String,
    pub protocol: String,
    pub port: String,
    pub remote: String,
}

impl RuleInfo {
    fn from_json(v: &Value) -> Self {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Self {
            enabled: s("enabled"),
            direction: s("direction"),
            action: s("action"),
            profile: s("profile"),
            program: s("program"),
            protocol: s("protocol"),
            port: s("port"),
            remote: s("remote"),
        }
    }

    /// It is the rule `want` describes.
    pub(super) fn matches(&self, want: &Rule) -> bool {
        self.enabled == "True"
            && self.direction == "Inbound"
            && self.action == "Allow"
            && self.profile == "Private"
            && self.program.eq_ignore_ascii_case(&want.program)
            && self.protocol == "TCP"
            && self.port == want.port.to_string()
            && self.remote == "LocalSubnet"
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Network {
    pub name: String,
    pub category: String,
}

impl Network {
    pub(super) fn is_public(&self) -> bool {
        self.category == "Public"
    }
}

/// What the query script reports.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct State {
    pub rule: Option<RuleInfo>,
    /// Windows' enabled block rules for the program, by display name.
    pub blocks: Vec<String>,
    /// The firewall is on for private networks.
    pub private_on: bool,
    pub networks: Vec<Network>,
}

/// Windows PowerShell 5.1 can write a one-element list as the element
/// itself, and an empty one as null.
fn one_or_many(v: Option<&Value>) -> Vec<&Value> {
    match v {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.iter().collect(),
        Some(x) => vec![x],
    }
}

/// Read the query script's output (the last line that holds JSON).
pub(super) fn parse_state(text: &str) -> Result<State, String> {
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with('{'))
        .ok_or("no answer from Windows PowerShell")?;
    let v: Value = serde_json::from_str(line).map_err(|e| format!("an unexpected answer ({e})"))?;
    Ok(State {
        rule: v
            .get("rule")
            .filter(|r| r.is_object())
            .map(RuleInfo::from_json),
        blocks: one_or_many(v.get("blocks"))
            .into_iter()
            .filter_map(|b| b.as_str().map(str::to_string))
            .collect(),
        private_on: v.get("private_on").and_then(Value::as_bool).unwrap_or(true),
        networks: one_or_many(v.get("networks"))
            .into_iter()
            .map(|n| Network {
                name: n.get("name").and_then(Value::as_str).unwrap_or("").into(),
                category: n
                    .get("category")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .into(),
            })
            .collect(),
    })
}

/// The unelevated script that runs `inner` elevated and exits with its
/// exit code, or [`DECLINED`] when the UAC prompt is declined. In an
/// elevated process Windows runs it without a prompt.
pub(super) fn elevate(inner: &str) -> String {
    format!(
        "try {{\n\
         $p = Start-Process -FilePath {ps} -Verb RunAs -WindowStyle Hidden -Wait -PassThru \
         -ArgumentList '-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-EncodedCommand','{enc}'\n\
         exit $p.ExitCode\n\
         }} catch {{\n\
         $e = $_.Exception\n\
         while ($e) {{ if ($e -is [ComponentModel.Win32Exception] -and $e.NativeErrorCode -eq {DECLINED}) {{ exit {DECLINED} }}; $e = $e.InnerException }}\n\
         Write-Error $_; exit 2\n\
         }}\n",
        ps = q(POWERSHELL),
        enc = encode(inner),
    )
}

/// PowerShell's arguments to run `script`.
pub(super) fn args(script: &str) -> Vec<String> {
    [
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain(std::iter::once(encode(script)))
    .collect()
}

/// `-EncodedCommand`: base64 of the UTF-16LE text.
pub(super) fn encode(script: &str) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}
