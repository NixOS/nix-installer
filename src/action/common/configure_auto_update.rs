//! Configure an optional background schedule (`launchd` on macOS, `systemd`
//! timer on Linux) that periodically runs `/nix/nix-installer upgrade --no-confirm`.

use std::{
    fmt,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
};

use serde::{Deserialize, Serialize};
use tracing::{Span, span};
use url::Url;

use crate::{
    action::macos::DARWIN_LAUNCHD_DOMAIN,
    action::{Action, ActionDescription, ActionError, ActionErrorKind, ActionTag, StatefulAction},
    error::HasExpectedErrors,
    execute_command,
    settings::InitSystem,
    upgrade::NIX_INSTALLER_BINARY_PATH,
    util::{OnMissing, which},
};

pub const DARWIN_AUTO_UPDATE_LABEL: &str = "org.nixos.nix-installer-auto-update";
pub const DARWIN_AUTO_UPDATE_PLIST: &str =
    "/Library/LaunchDaemons/org.nixos.nix-installer-auto-update.plist";
pub const DARWIN_AUTO_UPDATE_STDOUT_LOG: &str = "/nix/.nix-installer-auto-update.out.log";
pub const DARWIN_AUTO_UPDATE_STDERR_LOG: &str = "/nix/.nix-installer-auto-update.err.log";

pub const SYSTEMD_AUTO_UPDATE_SERVICE_NAME: &str = "nix-installer-auto-update.service";
pub const SYSTEMD_AUTO_UPDATE_TIMER_NAME: &str = "nix-installer-auto-update.timer";
pub const SYSTEMD_AUTO_UPDATE_SERVICE_PATH: &str =
    "/etc/systemd/system/nix-installer-auto-update.service";
pub const SYSTEMD_AUTO_UPDATE_TIMER_PATH: &str =
    "/etc/systemd/system/nix-installer-auto-update.timer";

/// Minimum custom polling interval (5 minutes) to prevent abusive polling.
pub const MIN_CUSTOM_INTERVAL_SECS: u64 = 300;

/// Interval for scheduled background auto-updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutoUpdateInterval {
    Hourly,
    #[default]
    Daily,
    Weekly,
    /// Custom interval in seconds (must be >= [`MIN_CUSTOM_INTERVAL_SECS`]).
    Custom(u64),
}

impl AutoUpdateInterval {
    pub fn as_seconds(self) -> u64 {
        match self {
            Self::Hourly => 3_600,
            Self::Daily => 86_400,
            Self::Weekly => 604_800,
            Self::Custom(secs) => secs,
        }
    }

    pub(crate) fn systemd_timer_body(self) -> String {
        match self {
            Self::Hourly => "OnCalendar=hourly\nRandomizedDelaySec=10m".to_string(),
            Self::Daily => "OnCalendar=daily\nRandomizedDelaySec=1h".to_string(),
            Self::Weekly => "OnCalendar=weekly\nRandomizedDelaySec=4h".to_string(),
            Self::Custom(secs) => {
                let jitter = (secs / 10).clamp(60, 3_600);
                format!("OnBootSec=15m\nOnUnitActiveSec={secs}s\nRandomizedDelaySec={jitter}s")
            },
        }
    }
}

impl fmt::Display for AutoUpdateInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hourly => f.write_str("hourly"),
            Self::Daily => f.write_str("daily"),
            Self::Weekly => f.write_str("weekly"),
            Self::Custom(secs) => {
                if secs.is_multiple_of(86_400) {
                    write!(f, "{}d", secs / 86_400)
                } else if secs.is_multiple_of(3_600) {
                    write!(f, "{}h", secs / 3_600)
                } else if secs.is_multiple_of(60) {
                    write!(f, "{}m", secs / 60)
                } else {
                    write!(f, "{secs}s")
                }
            },
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseIntervalError {
    #[error(
        "Invalid auto-update interval `{0}`. Expected `hourly`, `daily`, `weekly`, or a duration like `6h`, `30m`, `2d`, or seconds >= 300."
    )]
    InvalidFormat(String),
    #[error(
        "Auto-update interval `{0}` is too short (minimum is {MIN_CUSTOM_INTERVAL_SECS}s / 5m)."
    )]
    TooShort(String),
}

impl FromStr for AutoUpdateInterval {
    type Err = ParseIntervalError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let s = raw.trim().to_ascii_lowercase();
        match s.as_str() {
            "hourly" => return Ok(Self::Hourly),
            "daily" => return Ok(Self::Daily),
            "weekly" => return Ok(Self::Weekly),
            _ => {},
        }

        let (num_str, multiplier) = if let Some(n) = s.strip_suffix('d') {
            (n, 86_400u64)
        } else if let Some(n) = s.strip_suffix('h') {
            (n, 3_600u64)
        } else if let Some(n) = s.strip_suffix('m') {
            (n, 60u64)
        } else if let Some(n) = s.strip_suffix('s') {
            (n, 1u64)
        } else {
            (s.as_str(), 1u64)
        };

        let value: u64 = num_str
            .parse()
            .map_err(|_| ParseIntervalError::InvalidFormat(raw.to_string()))?;
        let secs = value
            .checked_mul(multiplier)
            .ok_or_else(|| ParseIntervalError::InvalidFormat(raw.to_string()))?;

        if secs < MIN_CUSTOM_INTERVAL_SECS {
            return Err(ParseIntervalError::TooShort(raw.to_string()));
        }

        Ok(match secs {
            3_600 => Self::Hourly,
            86_400 => Self::Daily,
            604_800 => Self::Weekly,
            other => Self::Custom(other),
        })
    }
}

impl Serialize for AutoUpdateInterval {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for AutoUpdateInterval {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        AutoUpdateInterval::from_str(&s).map_err(serde::de::Error::custom)
    }
}

/**
Configure a background auto-update schedule (`launchd` on macOS, `systemd` timer
on Linux) to periodically invoke `/nix/nix-installer upgrade --no-confirm`.
*/
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(tag = "action_name", rename = "configure_auto_update")]
pub struct ConfigureAutoUpdate {
    pub init: InitSystem,
    pub start_daemon: bool,
    pub interval: AutoUpdateInterval,
    #[serde(default)]
    pub channel_url: Option<Url>,
    #[serde(default = "default_installer_path")]
    pub installer_path: PathBuf,
    #[serde(default)]
    needs_bootout: bool,
}

fn default_installer_path() -> PathBuf {
    PathBuf::from(NIX_INSTALLER_BINARY_PATH)
}

impl ConfigureAutoUpdate {
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn plan(
        init: InitSystem,
        start_daemon: bool,
        interval: AutoUpdateInterval,
        channel_url: Option<Url>,
    ) -> Result<StatefulAction<Self>, ActionError> {
        Self::plan_with_installer_path(
            init,
            start_daemon,
            interval,
            channel_url,
            default_installer_path(),
        )
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub fn plan_with_installer_path(
        init: InitSystem,
        start_daemon: bool,
        interval: AutoUpdateInterval,
        channel_url: Option<Url>,
        installer_path: PathBuf,
    ) -> Result<StatefulAction<Self>, ActionError> {
        let mut needs_bootout = false;

        match init {
            InitSystem::None => {
                return Err(Self::error(ConfigureAutoUpdateError::InitRequired));
            },
            InitSystem::Systemd => {
                if start_daemon && !Path::new("/run/systemd/system").exists() {
                    return Err(Self::error(ActionErrorKind::SystemdMissing));
                }
                if which("systemctl").is_none() {
                    return Err(Self::error(ActionErrorKind::SystemdMissing));
                }
            },
            InitSystem::Launchd => {
                let loaded = Command::new("launchctl")
                    .args([
                        "print",
                        &format!("{DARWIN_LAUNCHD_DOMAIN}/{DARWIN_AUTO_UPDATE_LABEL}"),
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                needs_bootout = loaded;
            },
        }

        Ok(StatefulAction::uncompleted(Self {
            init,
            start_daemon,
            interval,
            channel_url,
            installer_path,
            needs_bootout,
        }))
    }

    /// Construct a completed action instance for reverting an existing schedule
    /// without running plan-time checks.
    pub fn for_removal(init: InitSystem) -> Self {
        Self {
            init,
            start_daemon: false,
            interval: AutoUpdateInterval::Daily,
            channel_url: None,
            installer_path: default_installer_path(),
            needs_bootout: false,
        }
    }
}

#[typetag::serde(name = "configure_auto_update")]
impl Action for ConfigureAutoUpdate {
    fn action_tag() -> ActionTag {
        ActionTag("configure_auto_update")
    }

    fn tracing_synopsis(&self) -> String {
        match self.init {
            InitSystem::Launchd => {
                format!(
                    "Configure launchd auto-update schedule ({}) at `{DARWIN_AUTO_UPDATE_PLIST}`",
                    self.interval
                )
            },
            InitSystem::Systemd => {
                format!(
                    "Configure systemd auto-update timer ({}) at `{SYSTEMD_AUTO_UPDATE_TIMER_PATH}`",
                    self.interval
                )
            },
            InitSystem::None => "Skip auto-update schedule (no init system)".to_string(),
        }
    }

    fn tracing_span(&self) -> Span {
        span!(
            tracing::Level::DEBUG,
            "configure_auto_update",
            init = %self.init,
            interval = %self.interval,
        )
    }

    fn execute_description(&self) -> Vec<ActionDescription> {
        match self.init {
            InitSystem::Launchd => {
                let mut explanation = vec![format!(
                    "Write launchd plist `{DARWIN_AUTO_UPDATE_PLIST}` running `{}` every {} ({}s)",
                    self.installer_path.display(),
                    self.interval,
                    self.interval.as_seconds()
                )];
                if let Some(ref url) = self.channel_url {
                    explanation.push(format!("Use release channel `{url}`"));
                }
                if self.start_daemon {
                    explanation.push(format!(
                        "Bootstrap `{DARWIN_LAUNCHD_DOMAIN}/{DARWIN_AUTO_UPDATE_LABEL}` with `launchctl`"
                    ));
                }
                vec![ActionDescription::new(self.tracing_synopsis(), explanation)]
            },
            InitSystem::Systemd => {
                let mut explanation = vec![
                    format!("Write `{SYSTEMD_AUTO_UPDATE_SERVICE_PATH}`"),
                    format!(
                        "Write `{SYSTEMD_AUTO_UPDATE_TIMER_PATH}` (interval: {})",
                        self.interval
                    ),
                ];
                if let Some(ref url) = self.channel_url {
                    explanation.push(format!("Use release channel `{url}`"));
                }
                if self.start_daemon {
                    explanation.push("Run `systemctl daemon-reload`".to_string());
                    explanation.push(format!(
                        "Run `systemctl enable --now {SYSTEMD_AUTO_UPDATE_TIMER_NAME}`"
                    ));
                } else {
                    explanation.push(format!(
                        "Run `systemctl enable {SYSTEMD_AUTO_UPDATE_TIMER_NAME}`"
                    ));
                }
                vec![ActionDescription::new(self.tracing_synopsis(), explanation)]
            },
            InitSystem::None => vec![],
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    fn execute(&mut self) -> Result<(), ActionError> {
        match self.init {
            InitSystem::Launchd => {
                if self.needs_bootout {
                    crate::action::macos::retry_bootout(
                        DARWIN_LAUNCHD_DOMAIN,
                        DARWIN_AUTO_UPDATE_LABEL,
                    )
                    .map_err(Self::error)?;
                }

                let plist_data = generate_launchd_plist(
                    DARWIN_AUTO_UPDATE_LABEL,
                    &self.installer_path,
                    self.interval,
                    self.channel_url.as_ref(),
                );
                let mut xml = Vec::new();
                plist::to_writer_xml(&mut xml, &plist_data).map_err(Self::error)?;
                let xml_str = String::from_utf8(xml).map_err(Self::error)?;

                let dest = Path::new(DARWIN_AUTO_UPDATE_PLIST);
                crate::util::write_atomic(dest, &xml_str).map_err(Self::error)?;
                std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o644)).map_err(
                    |e| Self::error(ActionErrorKind::SetPermissions(0o644, dest.into(), e)),
                )?;

                if self.start_daemon {
                    crate::action::macos::retry_bootstrap(
                        DARWIN_LAUNCHD_DOMAIN,
                        DARWIN_AUTO_UPDATE_LABEL,
                        dest,
                    )
                    .map_err(Self::error)?;

                    if crate::action::macos::service_is_disabled(
                        DARWIN_LAUNCHD_DOMAIN,
                        DARWIN_AUTO_UPDATE_LABEL,
                    )
                    .map_err(Self::error)?
                    {
                        execute_command(
                            Command::new("launchctl")
                                .args([
                                    "enable",
                                    &format!("{DARWIN_LAUNCHD_DOMAIN}/{DARWIN_AUTO_UPDATE_LABEL}"),
                                ])
                                .stdin(Stdio::null()),
                        )
                        .map_err(Self::error)?;
                    }
                }
            },
            InitSystem::Systemd => {
                let service_body =
                    generate_systemd_service(&self.installer_path, self.channel_url.as_ref());
                let timer_body = generate_systemd_timer(self.interval);

                let service_path = Path::new(SYSTEMD_AUTO_UPDATE_SERVICE_PATH);
                let timer_path = Path::new(SYSTEMD_AUTO_UPDATE_TIMER_PATH);

                crate::util::write_atomic(service_path, &service_body).map_err(Self::error)?;
                std::fs::set_permissions(service_path, std::fs::Permissions::from_mode(0o644))
                    .map_err(|e| {
                        Self::error(ActionErrorKind::SetPermissions(
                            0o644,
                            service_path.into(),
                            e,
                        ))
                    })?;

                crate::util::write_atomic(timer_path, &timer_body).map_err(Self::error)?;
                std::fs::set_permissions(timer_path, std::fs::Permissions::from_mode(0o644))
                    .map_err(|e| {
                        Self::error(ActionErrorKind::SetPermissions(0o644, timer_path.into(), e))
                    })?;

                if self.start_daemon {
                    execute_command(
                        Command::new("systemctl")
                            .arg("daemon-reload")
                            .stdin(Stdio::null()),
                    )
                    .map_err(Self::error)?;

                    execute_command(
                        Command::new("systemctl")
                            .args(["enable", "--now", SYSTEMD_AUTO_UPDATE_TIMER_NAME])
                            .stdin(Stdio::null()),
                    )
                    .map_err(Self::error)?;
                } else {
                    execute_command(
                        Command::new("systemctl")
                            .args(["enable", SYSTEMD_AUTO_UPDATE_TIMER_NAME])
                            .stdin(Stdio::null()),
                    )
                    .map_err(Self::error)?;
                }
            },
            InitSystem::None => {},
        }

        Ok(())
    }

    fn revert_description(&self) -> Vec<ActionDescription> {
        match self.init {
            InitSystem::Launchd => vec![ActionDescription::new(
                format!("Remove launchd auto-update schedule `{DARWIN_AUTO_UPDATE_LABEL}`"),
                vec![
                    format!(
                        "Run `launchctl bootout {DARWIN_LAUNCHD_DOMAIN}/{DARWIN_AUTO_UPDATE_LABEL}`"
                    ),
                    format!("Delete `{DARWIN_AUTO_UPDATE_PLIST}`"),
                ],
            )],
            InitSystem::Systemd => vec![ActionDescription::new(
                format!("Remove systemd auto-update timer `{SYSTEMD_AUTO_UPDATE_TIMER_NAME}`"),
                vec![
                    format!("Run `systemctl disable --now {SYSTEMD_AUTO_UPDATE_TIMER_NAME}`"),
                    format!("Delete `{SYSTEMD_AUTO_UPDATE_TIMER_PATH}`"),
                    format!("Delete `{SYSTEMD_AUTO_UPDATE_SERVICE_PATH}`"),
                    "Run `systemctl daemon-reload`".to_string(),
                ],
            )],
            InitSystem::None => vec![],
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    fn revert(&mut self) -> Result<(), ActionError> {
        let mut errors = vec![];

        match self.init {
            InitSystem::Launchd => {
                if let Err(e) = crate::action::macos::retry_bootout(
                    DARWIN_LAUNCHD_DOMAIN,
                    DARWIN_AUTO_UPDATE_LABEL,
                ) {
                    errors.push(e);
                }

                let dest = Path::new(DARWIN_AUTO_UPDATE_PLIST);
                if let Err(e) = crate::util::remove_file(dest, OnMissing::Ignore) {
                    errors.push(ActionErrorKind::Remove(dest.to_path_buf(), e));
                }
            },
            InitSystem::Systemd => {
                let has_systemctl = which("systemctl").is_some();
                let systemd_running = Path::new("/run/systemd/system").exists();

                if has_systemctl {
                    if systemd_running {
                        let _ = execute_command(
                            Command::new("systemctl")
                                .args(["stop", SYSTEMD_AUTO_UPDATE_TIMER_NAME])
                                .stdin(Stdio::null()),
                        );
                        let _ = execute_command(
                            Command::new("systemctl")
                                .args(["stop", SYSTEMD_AUTO_UPDATE_SERVICE_NAME])
                                .stdin(Stdio::null()),
                        );
                    }
                    let _ = execute_command(
                        Command::new("systemctl")
                            .args(["disable", SYSTEMD_AUTO_UPDATE_TIMER_NAME])
                            .stdin(Stdio::null()),
                    );
                }

                for path in [
                    Path::new(SYSTEMD_AUTO_UPDATE_TIMER_PATH),
                    Path::new(SYSTEMD_AUTO_UPDATE_SERVICE_PATH),
                ] {
                    if let Err(e) = crate::util::remove_file(path, OnMissing::Ignore) {
                        errors.push(ActionErrorKind::Remove(path.to_path_buf(), e));
                    }
                }

                if has_systemctl
                    && systemd_running
                    && let Err(e) = execute_command(
                        Command::new("systemctl")
                            .arg("daemon-reload")
                            .stdin(Stdio::null()),
                    )
                {
                    errors.push(e);
                }
            },
            InitSystem::None => {},
        }

        if errors.is_empty() {
            Ok(())
        } else if errors.len() == 1 {
            Err(Self::error(errors.into_iter().next().unwrap()))
        } else {
            Err(Self::error(ActionErrorKind::Multiple(errors)))
        }
    }
}

/// Shell-quote an argument safely for `/bin/sh -c` on macOS launchd.
fn shell_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// Quote an argument safely for systemd `ExecStart=` lines.
fn systemd_quote(arg: &str) -> String {
    if arg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b':' | b'='))
    {
        arg.to_string()
    } else {
        let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    }
}

#[derive(Deserialize, Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct LaunchdAutoUpdatePlist {
    pub label: String,
    pub program_arguments: Vec<String>,
    pub start_interval: u64,
    pub run_at_load: bool,
    #[serde(rename = "LowPriorityIO")]
    pub low_priority_io: bool,
    pub process_type: String,
    pub standard_error_path: String,
    pub standard_out_path: String,
}

/// Generate the macOS `launchd` plist definition for background auto-updates.
pub fn generate_launchd_plist(
    label: &str,
    installer_path: &Path,
    interval: AutoUpdateInterval,
    channel_url: Option<&Url>,
) -> LaunchdAutoUpdatePlist {
    let bin = shell_quote(&installer_path.display().to_string());
    let mut cmd = format!("/bin/wait4path {bin} && {bin} upgrade --no-confirm");
    if let Some(url) = channel_url {
        cmd.push_str(" --channel-url ");
        cmd.push_str(&shell_quote(url.as_str()));
    }

    LaunchdAutoUpdatePlist {
        label: label.to_string(),
        program_arguments: vec!["/bin/sh".into(), "-c".into(), cmd],
        start_interval: interval.as_seconds(),
        run_at_load: false,
        low_priority_io: true,
        process_type: "Background".into(),
        standard_error_path: DARWIN_AUTO_UPDATE_STDERR_LOG.into(),
        standard_out_path: DARWIN_AUTO_UPDATE_STDOUT_LOG.into(),
    }
}

/// Generate the Linux systemd oneshot `.service` unit for background auto-updates.
pub fn generate_systemd_service(installer_path: &Path, channel_url: Option<&Url>) -> String {
    let bin_str = installer_path.display().to_string();
    let mut exec_parts = vec![
        systemd_quote(&bin_str),
        "upgrade".to_string(),
        "--no-confirm".to_string(),
    ];
    if let Some(url) = channel_url {
        exec_parts.push("--channel-url".to_string());
        exec_parts.push(systemd_quote(url.as_str()));
    }
    let exec_start = exec_parts.join(" ");

    format!(
        "\
[Unit]
Description=Automatic Nix and nix-installer updater
After=network-online.target nix-daemon.socket
Wants=network-online.target
ConditionPathIsExecutable={bin_str}

[Service]
Type=oneshot
ExecStart={exec_start}
Nice=10
IOSchedulingClass=idle
"
    )
}

/// Generate the Linux systemd `.timer` unit for background auto-updates.
pub fn generate_systemd_timer(interval: AutoUpdateInterval) -> String {
    let timer_spec = interval.systemd_timer_body();
    format!(
        "\
[Unit]
Description=Periodically upgrade Nix and nix-installer

[Timer]
{timer_spec}
Persistent=true

[Install]
WantedBy=timers.target
"
    )
}

/// Snapshot of the current background auto-update schedule configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoUpdateScheduleStatus {
    pub init: InitSystem,
    pub configured: bool,
    pub active_or_loaded: bool,
    pub unit_paths: Vec<PathBuf>,
    pub interval: Option<String>,
    pub channel_url: Option<String>,
}

/// Inspect whether the background auto-update schedule is configured and active.
/// Does not require root privileges.
pub fn inspect_schedule_status(init: InitSystem) -> AutoUpdateScheduleStatus {
    match init {
        InitSystem::Launchd => {
            let plist_path = PathBuf::from(DARWIN_AUTO_UPDATE_PLIST);
            let configured = plist_path.exists();
            let parsed = std::fs::read(&plist_path)
                .ok()
                .and_then(|bytes| plist::from_bytes::<LaunchdAutoUpdatePlist>(&bytes).ok());

            let interval = parsed
                .as_ref()
                .map(|p| interval_from_seconds(p.start_interval).to_string());
            let channel_url = parsed
                .as_ref()
                .and_then(|p| p.program_arguments.get(2))
                .and_then(|cmd| extract_flag_value(cmd, "--channel-url"));

            let active_or_loaded = Command::new("launchctl")
                .args([
                    "print",
                    &format!("{DARWIN_LAUNCHD_DOMAIN}/{DARWIN_AUTO_UPDATE_LABEL}"),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());

            AutoUpdateScheduleStatus {
                init,
                configured,
                active_or_loaded,
                unit_paths: vec![plist_path],
                interval,
                channel_url,
            }
        },
        InitSystem::Systemd => {
            let service_path = PathBuf::from(SYSTEMD_AUTO_UPDATE_SERVICE_PATH);
            let timer_path = PathBuf::from(SYSTEMD_AUTO_UPDATE_TIMER_PATH);
            let configured = service_path.exists() && timer_path.exists();

            let interval = std::fs::read_to_string(&timer_path)
                .ok()
                .and_then(|text| parse_systemd_timer_interval(&text));
            let channel_url = std::fs::read_to_string(&service_path)
                .ok()
                .and_then(|text| {
                    text.lines()
                        .find_map(|l| l.strip_prefix("ExecStart="))
                        .and_then(|cmd| extract_flag_value(cmd, "--channel-url"))
                });

            let active_or_loaded = which("systemctl").is_some()
                && Command::new("systemctl")
                    .args(["is-active", SYSTEMD_AUTO_UPDATE_TIMER_NAME])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .output()
                    .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("active"));

            AutoUpdateScheduleStatus {
                init,
                configured,
                active_or_loaded,
                unit_paths: vec![service_path, timer_path],
                interval,
                channel_url,
            }
        },
        InitSystem::None => AutoUpdateScheduleStatus {
            init,
            configured: false,
            active_or_loaded: false,
            unit_paths: vec![],
            interval: None,
            channel_url: None,
        },
    }
}

fn interval_from_seconds(secs: u64) -> AutoUpdateInterval {
    match secs {
        3_600 => AutoUpdateInterval::Hourly,
        86_400 => AutoUpdateInterval::Daily,
        604_800 => AutoUpdateInterval::Weekly,
        other => AutoUpdateInterval::Custom(other),
    }
}

fn parse_systemd_timer_interval(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(cal) = trimmed.strip_prefix("OnCalendar=") {
            return Some(cal.trim().to_string());
        }
        if let Some(sec) = trimmed.strip_prefix("OnUnitActiveSec=") {
            return Some(sec.trim().to_string());
        }
    }
    None
}

fn extract_flag_value(cmd: &str, flag: &str) -> Option<String> {
    let idx = cmd.find(flag)?;
    let rest = cmd[idx + flag.len()..].trim_start();
    if let Some(quoted) = rest.strip_prefix('\'') {
        let end = quoted.find('\'')?;
        Some(quoted[..end].to_string())
    } else if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        Some(quoted[..end].to_string())
    } else {
        rest.split_whitespace().next().map(|s| s.to_string())
    }
}

#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ConfigureAutoUpdateError {
    #[error(
        "Automatic background updates require a supported init system (`launchd` on macOS or `systemd` on Linux), and cannot be enabled with `--init none`."
    )]
    InitRequired,
}

impl HasExpectedErrors for ConfigureAutoUpdateError {
    fn expected<'a>(&'a self) -> Option<Box<dyn std::error::Error + 'a>> {
        Some(Box::new(self))
    }
}

impl From<ConfigureAutoUpdateError> for ActionErrorKind {
    fn from(val: ConfigureAutoUpdateError) -> Self {
        ActionErrorKind::Custom(Box::new(val))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_intervals() {
        assert_eq!(
            AutoUpdateInterval::from_str("hourly").unwrap(),
            AutoUpdateInterval::Hourly
        );
        assert_eq!(
            AutoUpdateInterval::from_str("daily").unwrap(),
            AutoUpdateInterval::Daily
        );
        assert_eq!(
            AutoUpdateInterval::from_str("weekly").unwrap(),
            AutoUpdateInterval::Weekly
        );
        assert_eq!(
            AutoUpdateInterval::from_str("24h").unwrap(),
            AutoUpdateInterval::Daily
        );
        assert_eq!(
            AutoUpdateInterval::from_str("6h").unwrap(),
            AutoUpdateInterval::Custom(21_600)
        );
        assert_eq!(AutoUpdateInterval::Custom(21_600).to_string(), "6h");
        assert_eq!(
            AutoUpdateInterval::from_str("30m").unwrap(),
            AutoUpdateInterval::Custom(1_800)
        );
        assert_eq!(AutoUpdateInterval::Custom(1_800).to_string(), "30m");

        assert!(matches!(
            AutoUpdateInterval::from_str("60s"),
            Err(ParseIntervalError::TooShort(_))
        ));
        assert!(matches!(
            AutoUpdateInterval::from_str("whenever"),
            Err(ParseIntervalError::InvalidFormat(_))
        ));
    }

    #[test]
    fn interval_serde_roundtrip() {
        for interval in [
            AutoUpdateInterval::Hourly,
            AutoUpdateInterval::Daily,
            AutoUpdateInterval::Weekly,
            AutoUpdateInterval::Custom(21_600),
        ] {
            let json = serde_json::to_string(&interval).unwrap();
            let parsed: AutoUpdateInterval = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, interval);
        }
    }

    #[test]
    fn generates_launchd_plist_with_channel_and_roundtrips_xml() {
        let url = Url::parse("https://mirror.example.org/nix-latest/nix-installer").unwrap();
        let generated = generate_launchd_plist(
            DARWIN_AUTO_UPDATE_LABEL,
            Path::new("/nix/nix-installer"),
            AutoUpdateInterval::Daily,
            Some(&url),
        );

        assert_eq!(generated.label, DARWIN_AUTO_UPDATE_LABEL);
        assert_eq!(generated.start_interval, 86_400);
        assert!(!generated.run_at_load);
        assert!(generated.low_priority_io);
        assert_eq!(generated.process_type, "Background");
        assert!(
            generated.program_arguments[2]
                .contains("/bin/wait4path '/nix/nix-installer' && '/nix/nix-installer' upgrade --no-confirm --channel-url 'https://mirror.example.org/nix-latest/nix-installer'")
        );

        let mut buf = Vec::new();
        plist::to_writer_xml(&mut buf, &generated).unwrap();
        let parsed: LaunchdAutoUpdatePlist = plist::from_bytes(&buf).unwrap();
        assert_eq!(parsed, generated);
        assert_eq!(
            extract_flag_value(&parsed.program_arguments[2], "--channel-url").as_deref(),
            Some("https://mirror.example.org/nix-latest/nix-installer")
        );
    }

    #[test]
    fn generates_systemd_units_for_presets_and_custom_intervals() {
        let url = Url::parse("https://mirror.example.org/nix-latest/nix-installer").unwrap();
        let service = generate_systemd_service(Path::new("/nix/nix-installer"), Some(&url));
        assert!(service.contains("ConditionPathIsExecutable=/nix/nix-installer"));
        assert!(service.contains(
            "ExecStart=/nix/nix-installer upgrade --no-confirm --channel-url https://mirror.example.org/nix-latest/nix-installer"
        ));
        assert!(service.contains("Type=oneshot"));

        let daily_timer = generate_systemd_timer(AutoUpdateInterval::Daily);
        assert!(daily_timer.contains("OnCalendar=daily"));
        assert!(daily_timer.contains("RandomizedDelaySec=1h"));
        assert!(daily_timer.contains("Persistent=true"));

        let custom_timer = generate_systemd_timer(AutoUpdateInterval::Custom(21_600));
        assert!(custom_timer.contains("OnUnitActiveSec=21600s"));
        assert!(custom_timer.contains("RandomizedDelaySec=2160s"));
        assert_eq!(
            parse_systemd_timer_interval(&daily_timer).as_deref(),
            Some("daily")
        );
        assert_eq!(
            parse_systemd_timer_interval(&custom_timer).as_deref(),
            Some("21600s")
        );
    }

    #[test]
    fn plan_rejects_init_none() {
        let err =
            ConfigureAutoUpdate::plan(InitSystem::None, false, AutoUpdateInterval::Daily, None)
                .unwrap_err();
        assert!(err.kind().to_string().contains("--init none"));
    }
}
