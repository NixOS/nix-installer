use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::atomic::Ordering,
    time::SystemTime,
};

use clap::{ArgAction, Parser, Subcommand};
use color_eyre::eyre::{WrapErr, eyre};
use owo_colors::OwoColorize;
use semver::Version;
use url::Url;

use crate::{
    InstallPlan,
    action::{
        Action, ActionState, StatefulAction,
        common::{AutoUpdateInterval, ConfigureAutoUpdate, inspect_schedule_status},
    },
    cli::{
        CommandExecute, ensure_root,
        interaction::{self, PromptChoice},
        setup_signal_handler,
    },
    error::HasExpectedErrors,
    plan::{RECEIPT_LOCATION, current_version, write_receipt},
    settings::InitSystem,
    upgrade::{
        BinarySwapGuard, DEFAULT_CHANNEL_URL, NIX_INSTALLER_BINARY_PATH, ReleaseSource,
        UPGRADE_LOCK_PATH, UpgradeCheckOptions, UpgradeLock, VersionRelation, apply_nix_upgrade,
        check_for_update, detect_install_runtime_settings, detect_installed_nix_version,
        load_existing_receipt, stage_release, update_receipt_after_upgrade,
    },
};

/**
Upgrade `nix-installer` and Nix in place, or manage background auto-updates.

By default, downloads and verifies the latest `nix-installer` release from the
configured release channel, upgrades Nix in place while preserving
`/etc/nix/nix.conf` and `/etc/nix/nix.custom.conf`, atomically replaces
`/nix/nix-installer`, and updates `/nix/receipt.json`.
*/
#[derive(Debug, Parser)]
#[command(args_conflicts_with_subcommands = true, disable_version_flag = true)]
pub struct Upgrade {
    /// Run without requiring explicit user confirmation
    #[clap(
        long,
        env = "NIX_INSTALLER_NO_CONFIRM",
        action(ArgAction::SetTrue),
        default_value = "false",
        global = true
    )]
    pub no_confirm: bool,

    /// Provide a detailed explanation of the planned upgrade actions
    #[clap(
        long,
        env = "NIX_INSTALLER_EXPLAIN",
        action(ArgAction::SetTrue),
        default_value = "false",
        global = true
    )]
    pub explain: bool,

    /// Check whether a newer release is available without applying it
    #[clap(long, action(ArgAction::SetTrue), default_value = "false")]
    pub check: bool,

    /// Emit status or check results as JSON
    #[clap(long, action(ArgAction::SetTrue), default_value = "false")]
    pub json: bool,

    /// Upgrade (or switch) to a specific release version (e.g. `2.36.1` or `v2.36.1`)
    #[clap(
        long,
        env = "NIX_INSTALLER_UPGRADE_VERSION",
        conflicts_with_all = ["binary_url", "binary_path"]
    )]
    pub version: Option<String>,

    /// Release channel URL to query for updates
    #[clap(
        long,
        env = "NIX_INSTALLER_AUTO_UPDATE_CHANNEL",
        default_value = DEFAULT_CHANNEL_URL
    )]
    pub channel_url: Url,

    /// Download the target `nix-installer` binary directly from this URL
    #[clap(
        long,
        env = "NIX_INSTALLER_UPGRADE_BINARY_URL",
        conflicts_with_all = ["version", "binary_path"]
    )]
    pub binary_url: Option<Url>,

    /// Upgrade from a local packed `nix-installer` binary (for offline/airgapped use)
    #[clap(
        long,
        env = "NIX_INSTALLER_UPGRADE_BINARY_PATH",
        conflicts_with_all = ["version", "binary_url"]
    )]
    pub binary_path: Option<PathBuf>,

    /// Expected SHA-256 hex digest for the target `nix-installer` binary
    #[clap(long, env = "NIX_INSTALLER_UPGRADE_SHA256")]
    pub sha256: Option<String>,

    /// Only update the `/nix/nix-installer` binary without upgrading Nix itself
    #[clap(
        long,
        action(ArgAction::SetTrue),
        default_value = "false",
        conflicts_with = "nix_only"
    )]
    pub self_only: bool,

    /// Only upgrade Nix in place without replacing `/nix/nix-installer`
    #[clap(
        long,
        action(ArgAction::SetTrue),
        default_value = "false",
        conflicts_with = "self_only"
    )]
    pub nix_only: bool,

    /// Apply the upgrade even if the system is already on (or newer than) the target version
    #[clap(long, action(ArgAction::SetTrue), default_value = "false")]
    pub force: bool,

    /// Skip the post-upgrade Nix self-test
    #[clap(
        long,
        env = "NIX_INSTALLER_SKIP_SELF_TEST",
        action(ArgAction::SetTrue),
        default_value = "false"
    )]
    pub skip_self_test: bool,

    /// Allow plain HTTP download URLs (loopback/localhost is always allowed for local testing)
    #[clap(
        long,
        env = "NIX_INSTALLER_ALLOW_INSECURE_HTTP",
        action(ArgAction::SetTrue),
        default_value = "false"
    )]
    pub allow_insecure_http: bool,

    #[clap(subcommand)]
    pub command: Option<UpgradeSubcommand>,
}

#[derive(Debug, Subcommand)]
pub enum UpgradeSubcommand {
    /// Manage the optional background auto-update schedule (`launchd` on macOS, `systemd` timer on Linux)
    Schedule(Schedule),
}

#[derive(Debug, Parser)]
pub struct Schedule {
    #[clap(subcommand)]
    pub action: ScheduleAction,
}

#[derive(Debug, Subcommand)]
pub enum ScheduleAction {
    /// Enable (or reconfigure) background automatic updates
    Enable {
        /// Update interval (`hourly`, `daily`, `weekly`, or a duration like `6h`, `30m`, `2d`)
        #[clap(
            long,
            default_value = "daily",
            env = "NIX_INSTALLER_AUTO_UPDATE_INTERVAL"
        )]
        interval: AutoUpdateInterval,

        /// Custom release channel URL for scheduled upgrades
        #[clap(long, env = "NIX_INSTALLER_AUTO_UPDATE_CHANNEL")]
        channel_url: Option<Url>,

        /// Override init system detection (`launchd` or `systemd`)
        #[clap(long)]
        init: Option<InitSystem>,
    },
    /// Disable and remove the background automatic update schedule
    Disable {
        /// Override init system detection (`launchd` or `systemd`)
        #[clap(long)]
        init: Option<InitSystem>,
    },
    /// Show the current background automatic update schedule status
    Status {
        /// Output status as JSON
        #[clap(long, action(ArgAction::SetTrue), default_value = "false")]
        json: bool,

        /// Override init system detection (`launchd` or `systemd`)
        #[clap(long)]
        init: Option<InitSystem>,
    },
}

impl CommandExecute for Upgrade {
    #[tracing::instrument(level = "debug", skip_all)]
    fn execute(self) -> eyre::Result<ExitCode> {
        let no_confirm = self.no_confirm;
        let explain = self.explain;

        if let Some(UpgradeSubcommand::Schedule(schedule)) = self.command {
            return execute_schedule(schedule, no_confirm, explain);
        }

        if self.check {
            return execute_check(&self);
        }

        execute_upgrade(self)
    }
}

fn execute_check(args: &Upgrade) -> eyre::Result<ExitCode> {
    let opts = UpgradeCheckOptions {
        channel_url: args.channel_url.clone(),
        requested_version: args.version.clone(),
        allow_insecure_http: args.allow_insecure_http,
    };

    let result = match check_for_update(&opts) {
        Ok(res) => res,
        Err(err) => {
            if let Some(expected) = err.expected() {
                eprintln!("{}", expected.red());
                return Ok(ExitCode::FAILURE);
            }
            return Err(err.into());
        },
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(ExitCode::SUCCESS);
    }

    let current_nix = result.current_nix_version.as_deref().unwrap_or("<unknown>");
    println!(
        "Current nix-installer: v{} (Nix {})",
        result.current_installer_version, current_nix
    );
    println!(
        "Latest release ({}): v{}",
        result.arch, result.target_version
    );
    println!("Channel: {}", result.manifest_url);

    match result.relation {
        VersionRelation::Upgrade => {
            println!(
                "\n{}\nRun `{}` to upgrade.",
                format!(
                    "Update available: v{} -> v{}",
                    result.current_installer_version, result.target_version
                )
                .green()
                .bold(),
                "sudo /nix/nix-installer upgrade".bold()
            );
        },
        VersionRelation::UpToDate if result.nix_update_available => {
            println!(
                "\n{}\nRun `{}` to upgrade Nix.",
                format!(
                    "Installer is up to date (v{}), but Nix ({current_nix}) can be upgraded to v{}.",
                    result.current_installer_version, result.target_version
                )
                .green()
                .bold(),
                "sudo /nix/nix-installer upgrade".bold()
            );
        },
        VersionRelation::UpToDate => {
            println!(
                "\n{}",
                "nix-installer and Nix are already up to date."
                    .green()
                    .bold()
            );
        },
        VersionRelation::Downgrade => {
            println!(
                "\n{}",
                format!(
                    "Installed nix-installer (v{}) is newer than the target release (v{}). Pass `--force` to downgrade{}.",
                    result.current_installer_version,
                    result.target_version,
                    if result.nix_update_available {
                        format!(
                            " (or `--nix-only` to upgrade Nix from {current_nix} to v{})",
                            result.target_version
                        )
                    } else {
                        String::new()
                    }
                )
                .yellow()
            );
        },
    }

    Ok(ExitCode::SUCCESS)
}

fn execute_upgrade(args: Upgrade) -> eyre::Result<ExitCode> {
    ensure_root()?;

    let _lock = match UpgradeLock::acquire(UPGRADE_LOCK_PATH) {
        Ok(lock) => lock,
        Err(err) => {
            if let Some(expected) = err.expected() {
                eprintln!("{}", expected.red());
                return Ok(ExitCode::FAILURE);
            }
            return Err(err.into());
        },
    };

    let current_installer_version = current_version()?;
    let current_nix_version = detect_installed_nix_version();
    let existing_receipt = load_existing_receipt(Path::new(RECEIPT_LOCATION));
    let (init, start_daemon, nix_build_group_id) =
        detect_install_runtime_settings(existing_receipt.as_ref());

    let (source, target_version, source_description) = if let Some(ref local_path) =
        args.binary_path
    {
        (
            ReleaseSource::LocalPath {
                path: local_path.clone(),
                expected_sha256: args.sha256.clone(),
                target_version: None,
            },
            None,
            format!("local binary `{}`", local_path.display()),
        )
    } else if let Some(ref binary_url) = args.binary_url {
        (
            ReleaseSource::Remote {
                url: binary_url.clone(),
                expected_sha256: args.sha256.clone(),
                target_version: None,
                allow_insecure_http: args.allow_insecure_http,
            },
            None,
            format!("URL `{binary_url}`"),
        )
    } else {
        let check_opts = UpgradeCheckOptions {
            channel_url: args.channel_url.clone(),
            requested_version: args.version.clone(),
            allow_insecure_http: args.allow_insecure_http,
        };
        let check = match check_for_update(&check_opts) {
            Ok(res) => res,
            Err(err) => {
                if let Some(expected) = err.expected() {
                    eprintln!("{}", expected.red());
                    return Ok(ExitCode::FAILURE);
                }
                return Err(err.into());
            },
        };

        let effective_relation = if args.nix_only {
            check
                .current_nix_version
                .as_deref()
                .and_then(|v| Version::parse(v).ok())
                .map(|nix_ver| VersionRelation::compare(&nix_ver, &check.target_version))
                .unwrap_or(check.relation)
        } else if !args.self_only
            && check.relation == VersionRelation::UpToDate
            && check.nix_update_available
        {
            VersionRelation::Upgrade
        } else {
            check.relation
        };

        match effective_relation {
            VersionRelation::UpToDate if !args.force => {
                println!(
                    "{}",
                    format!(
                        "Already up to date (v{}).",
                        if args.nix_only {
                            check
                                .current_nix_version
                                .as_deref()
                                .unwrap_or(&check.target_version.to_string())
                                .to_string()
                        } else {
                            check.current_installer_version.to_string()
                        }
                    )
                    .green()
                    .bold()
                );
                return Ok(ExitCode::SUCCESS);
            },
            VersionRelation::Downgrade if !args.force && args.version.is_none() => {
                println!(
                    "{}",
                    format!(
                        "Installed version (v{}) is newer than the channel release (v{}). Pass `--force` or `--version {}` to downgrade.",
                        check.current_installer_version,
                        check.target_version,
                        check.target_version
                    )
                    .yellow()
                );
                return Ok(ExitCode::SUCCESS);
            },
            _ => {},
        }

        let expected_sha256 = args.sha256.clone().or(check.expected_sha256);
        let target_ver = check.target_version.clone();
        let desc = format!("v{} from `{}`", check.target_version, check.binary_url);
        (
            ReleaseSource::Remote {
                url: check.binary_url,
                expected_sha256,
                target_version: Some(target_ver.clone()),
                allow_insecure_http: args.allow_insecure_http,
            },
            Some(target_ver),
            desc,
        )
    };

    if !args.no_confirm {
        let mut currently_explaining = args.explain;
        loop {
            let summary = describe_upgrade_plan(
                &current_installer_version,
                current_nix_version.as_deref(),
                target_version.as_ref(),
                &source_description,
                args.self_only,
                args.nix_only,
                init,
                currently_explaining,
            );
            match interaction::prompt(summary, PromptChoice::Yes, currently_explaining)? {
                PromptChoice::Yes => break,
                PromptChoice::Explain => currently_explaining = true,
                PromptChoice::No => interaction::clean_exit_with_message(
                    "Okay, not continuing with the upgrade. Bye!",
                ),
            }
        }
    }

    let cancel_signal = setup_signal_handler();

    let staging_dir = if Path::new("/nix").is_dir() {
        PathBuf::from("/nix")
    } else {
        std::env::temp_dir()
    };

    let require_payload = !args.self_only;
    let mut staged = match stage_release(&source, &staging_dir, require_payload) {
        Ok(s) => s,
        Err(err) => {
            if let Some(expected) = err.expected() {
                eprintln!("{}", expected.red());
                return Ok(ExitCode::FAILURE);
            }
            return Err(err.into());
        },
    };

    if cancel_signal.load(Ordering::Relaxed) {
        eprintln!("{}", "Cancelled by user".red());
        return Ok(ExitCode::FAILURE);
    }

    let resolved_version = target_version.or_else(|| staged.target_version.clone());

    let nix_outcome = if !args.self_only {
        let payload = staged
            .payload
            .as_ref()
            .ok_or_else(|| eyre!("staged release did not contain an embedded Nix payload"))?;
        match apply_nix_upgrade(payload, init, start_daemon, nix_build_group_id) {
            Ok(outcome) => Some(outcome),
            Err(err) => {
                if let Some(expected) = err.expected() {
                    eprintln!("{}", expected.red());
                    return Ok(ExitCode::FAILURE);
                }
                return Err(err.into());
            },
        }
    } else {
        None
    };

    if !args.nix_only {
        tracing::info!("Updating installer binary at {NIX_INSTALLER_BINARY_PATH}");
        let swap_guard = BinarySwapGuard::swap(staged.path(), Path::new(NIX_INSTALLER_BINARY_PATH))
            .wrap_err("Replacing `/nix/nix-installer`")?;
        staged.mark_persisted();

        if let Some(ref new_version) = resolved_version {
            match update_receipt_after_upgrade(Path::new(RECEIPT_LOCATION), new_version) {
                Ok(Some(backup)) => {
                    tracing::info!(
                        backup = %backup.display(),
                        version = %new_version,
                        "Updated installation receipt"
                    );
                },
                Ok(None) => {},
                Err(err) => {
                    tracing::warn!("Could not update `{RECEIPT_LOCATION}`: {err}");
                },
            }
        }

        swap_guard.commit();
    }

    if !args.self_only
        && !args.skip_self_test
        && let Err(errs) = crate::self_test::self_test()
    {
        tracing::warn!("Post-upgrade self-test reported issues: {errs:?}");
    }

    let mut summary_lines = Vec::new();
    if !args.nix_only {
        let ver_display = resolved_version
            .as_ref()
            .map(|v| format!("v{v}"))
            .unwrap_or_else(|| format!("sha256:{}", &staged.sha256[..12]));
        summary_lines.push(format!(
            "Updated `{NIX_INSTALLER_BINARY_PATH}`: v{current_installer_version} -> {ver_display}"
        ));
    }
    if let Some(outcome) = nix_outcome {
        let prev = outcome.previous_nix_version.as_deref().unwrap_or("unknown");
        summary_lines.push(format!(
            "Upgraded Nix: {prev} -> {} ({} new store path(s) installed)",
            outcome.new_nix_version, outcome.new_store_paths_installed
        ));
    }

    println!(
        "\n{}\n{}\n",
        "Upgrade completed successfully!".green().bold(),
        summary_lines.join("\n")
    );

    Ok(ExitCode::SUCCESS)
}

#[allow(clippy::too_many_arguments)]
fn describe_upgrade_plan(
    current_installer_version: &Version,
    current_nix_version: Option<&str>,
    target_version: Option<&Version>,
    source_description: &str,
    self_only: bool,
    nix_only: bool,
    init: InitSystem,
    explain: bool,
) -> String {
    let target_label = target_version
        .map(|v| format!("v{v}"))
        .unwrap_or_else(|| "custom release".to_string());

    let mut steps: Vec<(&str, Vec<String>)> = vec![(
        "Download and verify release binary",
        vec![format!(
            "Fetch {source_description}, verify SHA-256 digest, and validate the embedded NIXINST1 closure."
        )],
    )];

    if !self_only {
        steps.push((
            "Upgrade Nix in place",
            vec![
                "Unpack new Nix closure and copy missing store paths into `/nix/store` without deleting existing paths.".to_string(),
                format!("Pause `{init}` Nix daemon, register `.reginfo`, atomically update `/nix/var/nix/profiles/default`, and restart the daemon."),
                "Preserve `/etc/nix/nix.conf` and `/etc/nix/nix.custom.conf` untouched.".to_string(),
            ],
        ));
    }

    if !nix_only {
        steps.push((
            "Replace `/nix/nix-installer` and update receipt",
            vec![
                "Atomically swap the verified binary into `/nix/nix-installer` (with rollback backup).".to_string(),
                "Back up `/nix/receipt.json` and update its recorded version so `uninstall` and `repair` remain compatible.".to_string(),
            ],
        ));
    }

    let rendered_steps = steps
        .into_iter()
        .map(|(title, details)| {
            let mut s = format!("* {title}");
            if explain {
                for line in details {
                    s.push_str(&format!("\n  {line}"));
                }
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "Nix upgrade plan (v{current_installer_version} -> {target_label})\n\
         Current Nix: {current_nix}\n\
         Source: {source_description}\n\
         \n\
         Planned actions:\n\
         {rendered_steps}\n",
        current_nix = current_nix_version.unwrap_or("<unknown>"),
    )
}

fn execute_schedule(schedule: Schedule, no_confirm: bool, explain: bool) -> eyre::Result<ExitCode> {
    let existing_receipt = load_existing_receipt(Path::new(RECEIPT_LOCATION));
    let (detected_init, start_daemon, _) =
        detect_install_runtime_settings(existing_receipt.as_ref());

    match schedule.action {
        ScheduleAction::Status { json, init } => {
            let init = init.unwrap_or(detected_init);
            let status = inspect_schedule_status(init);
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!("Init system: {}", status.init);
                println!(
                    "Auto-update configured: {}",
                    if status.configured {
                        "yes".green().bold().to_string()
                    } else {
                        "no".yellow().to_string()
                    }
                );
                println!(
                    "Schedule active/loaded: {}",
                    if status.active_or_loaded {
                        "yes".green().bold().to_string()
                    } else {
                        "no".yellow().to_string()
                    }
                );
                if let Some(interval) = status.interval {
                    println!("Interval: {interval}");
                }
                if let Some(channel) = status.channel_url {
                    println!("Channel: {channel}");
                }
                if !status.unit_paths.is_empty() {
                    println!(
                        "Unit files: {}",
                        status
                            .unit_paths
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        },
        ScheduleAction::Enable {
            interval,
            channel_url,
            init,
        } => {
            ensure_root()?;
            let init = init.unwrap_or(detected_init);

            let mut action =
                match ConfigureAutoUpdate::plan(init, start_daemon, interval, channel_url) {
                    Ok(a) => a,
                    Err(err) => {
                        if let Some(expected) = err.kind().expected() {
                            eprintln!("{}", expected.red());
                            return Ok(ExitCode::FAILURE);
                        }
                        return Err(err.into());
                    },
                };

            if !no_confirm {
                let mut currently_explaining = explain;
                loop {
                    let desc = format_action_descriptions(
                        "Enable background auto-updates",
                        &action.describe_execute(),
                        currently_explaining,
                    );
                    match interaction::prompt(desc, PromptChoice::Yes, currently_explaining)? {
                        PromptChoice::Yes => break,
                        PromptChoice::Explain => currently_explaining = true,
                        PromptChoice::No => interaction::clean_exit_with_message(
                            "Okay, not enabling background auto-updates. Bye!",
                        ),
                    }
                }
            }

            action.try_execute()?;

            if let Some(receipt) = existing_receipt
                && let Err(err) = record_auto_update_in_receipt(receipt, Some(action))
            {
                tracing::warn!(
                    "Could not update `{RECEIPT_LOCATION}` with auto-update action: {err}"
                );
            }

            println!(
                "{}",
                format!("Background auto-updates enabled ({interval}, init: {init}).")
                    .green()
                    .bold()
            );
            Ok(ExitCode::SUCCESS)
        },
        ScheduleAction::Disable { init } => {
            ensure_root()?;
            let init = init.unwrap_or(detected_init);

            let mut action = StatefulAction::completed(ConfigureAutoUpdate::for_removal(init));

            if !no_confirm {
                let mut currently_explaining = explain;
                loop {
                    let desc = format_action_descriptions(
                        "Disable background auto-updates",
                        &action.describe_revert(),
                        currently_explaining,
                    );
                    match interaction::prompt(desc, PromptChoice::Yes, currently_explaining)? {
                        PromptChoice::Yes => break,
                        PromptChoice::Explain => currently_explaining = true,
                        PromptChoice::No => interaction::clean_exit_with_message(
                            "Okay, leaving background auto-updates unchanged. Bye!",
                        ),
                    }
                }
            }

            action.try_revert()?;

            if let Some(receipt) = existing_receipt
                && let Err(err) = record_auto_update_in_receipt(receipt, None)
            {
                tracing::warn!(
                    "Could not remove auto-update action from `{RECEIPT_LOCATION}`: {err}"
                );
            }

            println!(
                "{}",
                "Background auto-updates disabled and removed."
                    .green()
                    .bold()
            );
            Ok(ExitCode::SUCCESS)
        },
    }
}

fn format_action_descriptions(
    heading: &str,
    descriptions: &[crate::action::ActionDescription],
    explain: bool,
) -> String {
    let body = descriptions
        .iter()
        .map(|d| {
            let mut s = format!("* {}", d.description);
            if explain {
                for line in &d.explanation {
                    s.push_str(&format!("\n  {line}"));
                }
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n");

    format!("{heading}\n\nPlanned actions:\n{body}\n")
}

/// Update `/nix/receipt.json` (with a timestamped backup) to add/replace or
/// remove the `configure_auto_update` action so future `nix-installer uninstall`
/// runs stay completely in sync.
fn record_auto_update_in_receipt(
    mut receipt: InstallPlan,
    maybe_action: Option<StatefulAction<ConfigureAutoUpdate>>,
) -> eyre::Result<()> {
    let tag = ConfigureAutoUpdate::action_tag().0;
    receipt.actions.retain(|a| a.inner_typetag_name() != tag);

    if let Some(mut action) = maybe_action {
        action.state = ActionState::Completed;
        receipt.actions.push(action.boxed());
    }

    let receipt_path = Path::new(RECEIPT_LOCATION);
    if receipt_path.exists() {
        let timestamp_millis = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let backup = receipt_path.with_extension(format!("pre-schedule.{timestamp_millis}.json"));
        std::fs::copy(receipt_path, &backup)?;
    }

    write_receipt(&receipt, receipt_path)?;
    Ok(())
}
