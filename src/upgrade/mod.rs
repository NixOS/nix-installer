//! Self-updating `nix-installer` binary and transactional in-place Nix upgrades,
//! modeled after Determinate Nix's `determinate-nixd upgrade` workflow.
//!
//! Each official `nix-installer` release binary embeds its corresponding Nix
//! closure as a `NIXINST1` trailer (see [`crate::payload`]). Upgrading therefore
//! coordinates two things atomically:
//!
//! 1. Resolving, downloading, and SHA-256 verifying the target `nix-installer`
//!    release binary (and checking its embedded `NIXINST1` trailer).
//! 2. Applying the embedded Nix closure in place—unpacking missing store paths,
//!    registering `.reginfo`, atomically switching `/nix/var/nix/profiles/default`,
//!    refreshing `launchd`/`systemd` daemon definitions while preserving
//!    `/etc/nix/nix.conf` and `/etc/nix/nix.custom.conf`, swapping
//!    `/nix/nix-installer`, and updating `/nix/receipt.json`.

pub mod http;
pub mod manifest;
pub mod sha256;

use std::{
    fs::{File, OpenOptions},
    io::{Cursor, Write},
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

use nix::fcntl::{Flock, FlockArg};
use rand::RngExt as _;
use semver::Version;
use target_lexicon::OperatingSystem;
use url::Url;
use walkdir::WalkDir;

use crate::{
    InstallPlan,
    action::common::configure_upstream_init_service::DARWIN_NIX_DAEMON_DEST,
    action::common::provision_nix::NIX_STORE_LOCATION,
    action::macos::DARWIN_LAUNCHD_DOMAIN,
    error::HasExpectedErrors,
    execute_command,
    payload::{self, Payload, PayloadError},
    plan::{RECEIPT_LOCATION, current_version, write_receipt},
    settings::InitSystem,
    util::OnMissing,
};

pub use manifest::{
    DEFAULT_CHANNEL_URL, DEFAULT_RELEASE_BASE_URL, ReleaseManifest, VersionRelation, host_arch_str,
    parse_release_descriptor, resolve_channel_url,
};

/// Default location where `nix-installer` keeps a copy of itself.
pub const NIX_INSTALLER_BINARY_PATH: &str = "/nix/nix-installer";

/// Advisory lock file preventing concurrent manual & scheduled upgrades.
pub const UPGRADE_LOCK_PATH: &str = "/nix/.nix-installer-upgrade.lock";

/// Default system Nix profile symlink updated during upgrades.
pub const DEFAULT_PROFILE_PATH: &str = "/nix/var/nix/profiles/default";

const DARWIN_NIX_DAEMON_SOURCE: &str =
    "/nix/var/nix/profiles/default/Library/LaunchDaemons/org.nixos.nix-daemon.plist";
const DARWIN_LAUNCHD_SERVICE_NAME: &str = "org.nixos.nix-daemon";
const NIX_STORE_MODE: u32 = 0o1775;

/// Errors that may occur while checking for or applying an upgrade.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum UpgradeError {
    #[error(
        "Another `nix-installer upgrade` process is currently running (lock held on `{0}`). Try again after it completes."
    )]
    AlreadyRunning(PathBuf),

    #[error(
        "Imperative Nix upgrades are not supported on NixOS (found `/etc/NIXOS`). Use `nixos-rebuild` instead, or pass `--self-only` to update only the installer binary."
    )]
    NixOsUnsupported,

    #[error("No supported downloader (`curl` or `wget`) was found in PATH")]
    NoDownloader,

    #[error(
        "Refusing to download over plain HTTP (`{0}`). Use HTTPS or pass `--allow-insecure-http` explicitly."
    )]
    InsecureHttpUrl(String),

    #[error("Unsupported URL scheme `{scheme}` in `{url}`")]
    UnsupportedUrlScheme { url: String, scheme: String },

    #[error("Invalid `file://` URL `{0}`")]
    InvalidFileUrl(String),

    #[error("Invalid URL `{0}`")]
    InvalidUrl(String, #[source] url::ParseError),

    #[error("Invalid version `{0}`")]
    InvalidVersion(String, #[source] semver::Error),

    #[error("Unsupported host platform `{0}` for release upgrades")]
    UnsupportedHost(Box<target_lexicon::Triple>),

    #[error("Release `{version}` does not publish an installer binary for `{arch}`")]
    UnsupportedReleasePlatform { arch: String, version: String },

    #[error("Failed to invoke `{0}`")]
    DownloadCommand(String, #[source] std::io::Error),

    #[error("Failed to download `{url}`: {stderr}")]
    DownloadFailed { url: String, stderr: String },

    #[error("Invalid release manifest: {0}")]
    InvalidManifest(String),

    #[error("Invalid SHA-256 digest `{0}` (expected 64 hexadecimal characters)")]
    InvalidSha256(String),

    #[error("SHA-256 mismatch for `{artifact}`: expected `{expected}`, got `{actual}`")]
    ChecksumMismatch {
        artifact: String,
        expected: String,
        actual: String,
    },

    #[error("Downloaded binary `{path}` does not carry a valid embedded Nix payload")]
    InvalidPayload {
        path: PathBuf,
        #[source]
        source: PayloadError,
    },

    #[error(
        "Current binary has no embedded Nix payload; cannot run `--nix-only` without a source binary"
    )]
    MissingEmbeddedPayload(#[source] &'static PayloadError),

    #[error("Failed to unpack embedded Nix closure: {0}")]
    Unpack(String, #[source] std::io::Error),

    #[error(
        "Embedded Nix closure tarball is malformed (missing `nix-<version>` directory or `.reginfo`)"
    )]
    MalformedTarball,

    #[error("No root home directory found for running Nix database registration")]
    NoRootHome,

    #[error("Nix profile update failed")]
    Profile(#[source] Box<crate::profile::Error>),

    #[error("Failed to execute `{command}`")]
    Command {
        command: String,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "Command `{command}` failed (exit status {status})\nstdout: {stdout}\nstderr: {stderr}"
    )]
    CommandOutput {
        command: String,
        status: String,
        stdout: String,
        stderr: String,
    },

    #[error("Daemon management error")]
    Daemon(#[source] Box<crate::action::ActionErrorKind>),

    #[error("Failed while {0}")]
    Io(String, #[source] std::io::Error),

    #[error("Failed to parse or serialize receipt JSON")]
    ReceiptJson(#[from] serde_json::Error),

    #[error("Installer error")]
    Installer(#[source] Box<crate::NixInstallerError>),
}

impl From<crate::profile::Error> for UpgradeError {
    fn from(err: crate::profile::Error) -> Self {
        Self::Profile(Box::new(err))
    }
}

impl From<crate::NixInstallerError> for UpgradeError {
    fn from(err: crate::NixInstallerError) -> Self {
        Self::Installer(Box::new(err))
    }
}

impl HasExpectedErrors for UpgradeError {
    fn expected<'a>(&'a self) -> Option<Box<dyn std::error::Error + 'a>> {
        match self {
            this @ (UpgradeError::AlreadyRunning(_)
            | UpgradeError::NixOsUnsupported
            | UpgradeError::NoDownloader
            | UpgradeError::InsecureHttpUrl(_)
            | UpgradeError::UnsupportedHost(_)
            | UpgradeError::UnsupportedReleasePlatform { .. }
            | UpgradeError::InvalidVersion(_, _)
            | UpgradeError::InvalidSha256(_)
            | UpgradeError::ChecksumMismatch { .. }) => Some(Box::new(this)),
            _ => None,
        }
    }
}

/// Exclusive non-blocking advisory lock held for the duration of an upgrade.
#[derive(Debug)]
pub struct UpgradeLock {
    _flock: Flock<File>,
    path: PathBuf,
}

impl UpgradeLock {
    /// Acquire an exclusive non-blocking lock on `path`.
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self, UpgradeError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                UpgradeError::Io(format!("creating lock parent {}", parent.display()), e)
            })?;
        }

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| UpgradeError::Io(format!("opening lock file {}", path.display()), e))?;

        let mut flock =
            Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, errno)| {
                if errno == nix::errno::Errno::EWOULDBLOCK || errno == nix::errno::Errno::EAGAIN {
                    UpgradeError::AlreadyRunning(path.clone())
                } else {
                    UpgradeError::Io(
                        format!("locking {}", path.display()),
                        std::io::Error::from_raw_os_error(errno as i32),
                    )
                }
            })?;

        let _ = flock.set_len(0);
        let _ = writeln!(&mut *flock, "{}", std::process::id());
        let _ = flock.flush();

        Ok(Self {
            _flock: flock,
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Parameters for checking whether a newer release is available.
#[derive(Debug, Clone)]
pub struct UpgradeCheckOptions {
    pub channel_url: Url,
    pub requested_version: Option<String>,
    pub allow_insecure_http: bool,
}

impl UpgradeCheckOptions {
    pub fn default_channel() -> Self {
        Self {
            channel_url: Url::parse(DEFAULT_CHANNEL_URL)
                .expect("DEFAULT_CHANNEL_URL must be valid"),
            requested_version: None,
            allow_insecure_http: false,
        }
    }
}

/// Result of checking a release channel against the locally installed version.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UpgradeCheckResult {
    pub current_installer_version: Version,
    pub current_nix_version: Option<String>,
    pub target_version: Version,
    pub relation: VersionRelation,
    pub update_available: bool,
    pub nix_update_available: bool,
    pub arch: String,
    pub manifest_url: Url,
    pub binary_url: Url,
    pub expected_sha256: Option<String>,
}

/// Check the configured release channel for an available update.
#[tracing::instrument(level = "debug", skip_all)]
pub fn check_for_update(opts: &UpgradeCheckOptions) -> Result<UpgradeCheckResult, UpgradeError> {
    let arch = host_arch_str()?.to_string();
    let current_installer_version = current_version()?;
    let current_nix_version = detect_installed_nix_version();

    let resolved_url = resolve_channel_url(&opts.channel_url, opts.requested_version.as_deref())?;
    let (body, effective_url) = http::fetch_text(&resolved_url, opts.allow_insecure_http)?;
    let manifest = parse_release_descriptor(&body, &effective_url)?;
    let (binary_url, expected_sha256) = manifest.artifact_for(&arch)?;

    let relation = VersionRelation::compare(&current_installer_version, &manifest.version);
    let nix_update_available = current_nix_version
        .as_deref()
        .and_then(|v| Version::parse(v).ok())
        .is_some_and(|v| v < manifest.version);
    let update_available = relation == VersionRelation::Upgrade
        || (relation == VersionRelation::UpToDate && nix_update_available);

    Ok(UpgradeCheckResult {
        current_installer_version,
        current_nix_version,
        target_version: manifest.version,
        relation,
        update_available,
        nix_update_available,
        arch,
        manifest_url: effective_url,
        binary_url,
        expected_sha256,
    })
}

/// Source for staging a candidate `nix-installer` binary.
#[derive(Debug, Clone)]
pub enum ReleaseSource {
    Remote {
        url: Url,
        expected_sha256: Option<String>,
        target_version: Option<Version>,
        allow_insecure_http: bool,
    },
    LocalPath {
        path: PathBuf,
        expected_sha256: Option<String>,
        target_version: Option<Version>,
    },
}

/// A downloaded (or copied), checksum-verified, and optionally trailer-validated
/// `nix-installer` binary staged on disk ready for atomic swap & Nix upgrade.
pub struct StagedRelease {
    staged_path: PathBuf,
    persisted: bool,
    pub sha256: String,
    pub target_version: Option<Version>,
    pub payload: Option<Payload>,
}

impl StagedRelease {
    pub fn path(&self) -> &Path {
        &self.staged_path
    }

    /// Mark the staged path as consumed (e.g. renamed into `/nix/nix-installer`)
    /// so `Drop` will not delete it.
    pub fn mark_persisted(&mut self) {
        self.persisted = true;
    }
}

impl Drop for StagedRelease {
    fn drop(&mut self) {
        if !self.persisted {
            let _ = crate::util::remove_file(&self.staged_path, OnMissing::Ignore);
        }
    }
}

/// Download or copy a candidate `nix-installer` binary into `staging_dir`,
/// verify its SHA-256 checksum (if provided), set mode `0755`, and validate its
/// embedded `NIXINST1` payload when `require_payload` is true.
#[tracing::instrument(level = "debug", skip_all, fields(staging_dir = %staging_dir.display()))]
pub fn stage_release(
    source: &ReleaseSource,
    staging_dir: &Path,
    require_payload: bool,
) -> Result<StagedRelease, UpgradeError> {
    std::fs::create_dir_all(staging_dir).map_err(|e| {
        UpgradeError::Io(
            format!("creating staging directory {}", staging_dir.display()),
            e,
        )
    })?;

    let nonce: u64 = rand::rng().random();
    let staged_path = staging_dir.join(format!(
        ".nix-installer.staged.{}.{:016x}",
        std::process::id(),
        nonce
    ));

    // Guard ensures cleanup if anything below returns early with an error.
    struct CleanupOnErr<'a> {
        path: &'a Path,
        armed: bool,
    }
    impl Drop for CleanupOnErr<'_> {
        fn drop(&mut self) {
            if self.armed {
                let _ = crate::util::remove_file(self.path, OnMissing::Ignore);
            }
        }
    }
    let mut cleanup = CleanupOnErr {
        path: &staged_path,
        armed: true,
    };

    let (artifact_label, expected_sha256, target_version) = match source {
        ReleaseSource::Remote {
            url,
            expected_sha256,
            target_version,
            allow_insecure_http,
        } => {
            if let Some(h) = expected_sha256
                && !sha256::is_valid_hex_digest(h)
            {
                return Err(UpgradeError::InvalidSha256(h.clone()));
            }
            tracing::info!("Downloading installer release from {url}");
            http::fetch_to_file(url, &staged_path, *allow_insecure_http)?;
            (
                url.to_string(),
                expected_sha256.clone(),
                target_version.clone(),
            )
        },
        ReleaseSource::LocalPath {
            path,
            expected_sha256,
            target_version,
        } => {
            if let Some(h) = expected_sha256
                && !sha256::is_valid_hex_digest(h)
            {
                return Err(UpgradeError::InvalidSha256(h.clone()));
            }
            std::fs::copy(path, &staged_path).map_err(|e| {
                UpgradeError::Io(
                    format!(
                        "copying local binary {} to {}",
                        path.display(),
                        staged_path.display()
                    ),
                    e,
                )
            })?;
            (
                path.display().to_string(),
                expected_sha256.clone(),
                target_version.clone(),
            )
        },
    };

    let actual_sha256 = sha256::sha256_file(&staged_path).map_err(|e| {
        UpgradeError::Io(format!("computing SHA-256 of {}", staged_path.display()), e)
    })?;

    if let Some(expected) = expected_sha256 {
        if !sha256::digests_equal(&expected, &actual_sha256) {
            return Err(UpgradeError::ChecksumMismatch {
                artifact: artifact_label,
                expected: expected.to_ascii_lowercase(),
                actual: actual_sha256,
            });
        }
        tracing::debug!(sha256 = %actual_sha256, "Verified release SHA-256 checksum");
    }

    std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o755)).map_err(
        |e| {
            UpgradeError::Io(
                format!("setting permissions on {}", staged_path.display()),
                e,
            )
        },
    )?;

    let payload = if require_payload {
        let p = payload::read_trailer_from_path(&staged_path).map_err(|source| {
            UpgradeError::InvalidPayload {
                path: staged_path.clone(),
                source,
            }
        })?;
        Some(p)
    } else {
        payload::try_read_trailer_from_path(&staged_path)
            .ok()
            .flatten()
    };

    let resolved_version = target_version.or_else(|| {
        payload
            .as_ref()
            .and_then(|p| Version::parse(p.nix_version.trim()).ok())
    });

    cleanup.armed = false;
    drop(cleanup);
    Ok(StagedRelease {
        staged_path,
        persisted: false,
        sha256: actual_sha256,
        target_version: resolved_version,
        payload,
    })
}

/// Guard for atomic binary replacement that keeps a backup copy until
/// [`BinarySwapGuard::commit`] is called and automatically restores the prior
/// binary if dropped early.
pub struct BinarySwapGuard {
    target_path: PathBuf,
    backup_path: Option<PathBuf>,
    committed: bool,
}

impl BinarySwapGuard {
    /// Atomically replace `target_path` with `staged_path`, preserving a backup
    /// of any existing file at `target_path` for rollback until `commit()`.
    pub fn swap(staged_path: &Path, target_path: &Path) -> Result<Self, UpgradeError> {
        if let Some(parent) = target_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                UpgradeError::Io(format!("creating target directory {}", parent.display()), e)
            })?;
        }

        let backup_path = if target_path.exists() {
            let backup = target_path.with_file_name(format!(
                ".{}.prev.{}",
                target_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("nix-installer"),
                std::process::id()
            ));
            std::fs::copy(target_path, &backup).map_err(|e| {
                UpgradeError::Io(
                    format!(
                        "backing up {} to {}",
                        target_path.display(),
                        backup.display()
                    ),
                    e,
                )
            })?;
            std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o755)).ok();
            Some(backup)
        } else {
            None
        };

        // Ensure executable bit is set before rename.
        std::fs::set_permissions(staged_path, std::fs::Permissions::from_mode(0o755)).map_err(
            |e| {
                UpgradeError::Io(
                    format!(
                        "setting executable permissions on {}",
                        staged_path.display()
                    ),
                    e,
                )
            },
        )?;

        // Atomic rename works even while `/nix/nix-installer` is currently
        // executing on Linux (avoids ETXTBSY) and macOS.
        if let Err(err) = std::fs::rename(staged_path, target_path) {
            // Fall back to cross-filesystem copy into a sibling temp file + atomic rename.
            let sibling_tmp = target_path.with_file_name(format!(
                ".{}.new.{}",
                target_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("nix-installer"),
                std::process::id()
            ));
            tracing::debug!(%err, "Direct rename failed, staging sibling copy for atomic rename");
            std::fs::copy(staged_path, &sibling_tmp).map_err(|e| {
                UpgradeError::Io(
                    format!(
                        "copying staged binary {} to {}",
                        staged_path.display(),
                        sibling_tmp.display()
                    ),
                    e,
                )
            })?;
            std::fs::set_permissions(&sibling_tmp, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| {
                    UpgradeError::Io(
                        format!("setting permissions on {}", sibling_tmp.display()),
                        e,
                    )
                })?;
            if let Err(rename_err) = std::fs::rename(&sibling_tmp, target_path) {
                let _ = crate::util::remove_file(&sibling_tmp, OnMissing::Ignore);
                return Err(UpgradeError::Io(
                    format!(
                        "renaming {} to {}",
                        sibling_tmp.display(),
                        target_path.display()
                    ),
                    rename_err,
                ));
            }
            let _ = crate::util::remove_file(staged_path, OnMissing::Ignore);
        }

        Ok(Self {
            target_path: target_path.to_path_buf(),
            backup_path,
            committed: false,
        })
    }

    /// Finalize the binary swap and delete the backup copy.
    pub fn commit(mut self) {
        self.committed = true;
        if let Some(ref backup) = self.backup_path {
            let _ = crate::util::remove_file(backup, OnMissing::Ignore);
        }
    }

    /// Explicitly restore the previous binary from backup.
    pub fn rollback(mut self) -> Result<(), UpgradeError> {
        self.committed = true;
        self.restore_backup()
    }

    fn restore_backup(&self) -> Result<(), UpgradeError> {
        if let Some(ref backup) = self.backup_path
            && backup.exists()
        {
            std::fs::rename(backup, &self.target_path).map_err(|e| {
                UpgradeError::Io(
                    format!(
                        "restoring backup {} to {}",
                        backup.display(),
                        self.target_path.display()
                    ),
                    e,
                )
            })?;
        }
        Ok(())
    }
}

impl Drop for BinarySwapGuard {
    fn drop(&mut self) {
        if !self.committed
            && let Err(e) = self.restore_backup()
        {
            tracing::error!("Failed to roll back installer binary: {e}");
        }
    }
}

/// Summary returned after an in-place Nix upgrade completes.
#[derive(Debug, Clone)]
pub struct NixUpgradeOutcome {
    pub previous_nix_version: Option<String>,
    pub new_nix_version: String,
    pub new_store_paths_installed: usize,
    pub daemon_restarted: bool,
}

/// Apply an in-place upgrade of the Nix installation using `payload`.
///
/// Preserves `/etc/nix/nix.conf`, `/etc/nix/nix.custom.conf`, existing store
/// paths, and non-Nix packages in `/nix/var/nix/profiles/default`. Automatically
/// attempts to roll back the default profile, daemon plist, and daemon state if
/// any mutating step fails.
#[tracing::instrument(level = "debug", skip_all, fields(nix_version = %payload.nix_version))]
pub fn apply_nix_upgrade(
    payload: &Payload,
    init: InitSystem,
    start_daemon: bool,
    nix_store_gid: Option<u32>,
) -> Result<NixUpgradeOutcome, UpgradeError> {
    if Path::new("/etc/NIXOS").exists() {
        return Err(UpgradeError::NixOsUnsupported);
    }

    let previous_nix_version = detect_installed_nix_version();

    // Unpack into a temporary directory under `/nix` so moving into `/nix/store`
    // stays on the same filesystem and uses atomic `rename(2)`.
    let unpack_dir = tempfile::Builder::new()
        .prefix(".nix-installer-upgrade-")
        .tempdir_in("/nix")
        .map_err(|e| UpgradeError::Io("creating temporary upgrade directory in /nix".into(), e))?;

    tracing::info!("Unpacking Nix {} closure", payload.nix_version.trim());
    unpack_tarball_zstd(&payload.tarball, unpack_dir.path())?;

    let found_nix_dir = find_unpacked_nix_dir(unpack_dir.path(), payload.nix_version.trim())?;
    let reginfo_path = found_nix_dir.join(".reginfo");
    if !reginfo_path.exists() {
        return Err(UpgradeError::MalformedTarball);
    }
    let reginfo = std::fs::read(&reginfo_path)
        .map_err(|e| UpgradeError::Io(format!("reading {}", reginfo_path.display()), e))?;

    tracing::info!("Installing new store paths into {NIX_STORE_LOCATION}");
    let new_store_paths_installed =
        merge_unpacked_store(&found_nix_dir.join("store"), Path::new(NIX_STORE_LOCATION))?;
    if let Some(gid) = nix_store_gid {
        ensure_nix_store_dir_permissions(Path::new(NIX_STORE_LOCATION), gid);
    }

    let nix_pkg = PathBuf::from(payload.nix_store_path.trim());
    let cacert_pkg = PathBuf::from(payload.cacert_store_path.trim());

    let previous_profile_target = Path::new(DEFAULT_PROFILE_PATH).canonicalize().ok();

    let mut daemon_guard = DaemonPauseGuard::pause(init, start_daemon)?;

    let mut plist_backup: Option<PathBuf> = None;
    let mut profile_switched = false;

    let upgrade_result: Result<(), UpgradeError> = (|| {
        tracing::info!("Registering Nix store paths in database");
        load_nix_db(&nix_pkg, &reginfo)?;

        tracing::info!("Updating default Nix profile at {DEFAULT_PROFILE_PATH}");
        let profile = crate::profile::Profile {
            nix_store_path: &nix_pkg,
            nss_ca_cert_path: &cacert_pkg,
            profile: Path::new(DEFAULT_PROFILE_PATH),
            pkgs: &[&nix_pkg, &cacert_pkg],
        };
        profile.install_packages()?;
        profile_switched = true;

        plist_backup = refresh_init_service_files(init)?;
        Ok(())
    })();

    if let Err(err) = upgrade_result {
        tracing::error!("Nix upgrade failed ({err}); rolling back");

        if profile_switched && let Some(ref prev_target) = previous_profile_target {
            tracing::warn!(
                prev = %prev_target.display(),
                "Restoring previous default profile generation"
            );
            if let Err(rb_err) = rollback_default_profile(&nix_pkg, prev_target) {
                tracing::error!("Failed to roll back default profile: {rb_err}");
            }
        }

        if let Some(ref backup_path) = plist_backup
            && backup_path.exists()
        {
            let _ = std::fs::rename(backup_path, DARWIN_NIX_DAEMON_DEST);
        }

        if let Err(restart_err) = daemon_guard.resume() {
            tracing::error!("Failed to restart Nix daemon after rollback: {restart_err}");
        }

        return Err(err);
    }

    let daemon_restarted = daemon_guard.resume()?;
    if let Some(ref backup_path) = plist_backup {
        let _ = crate::util::remove_file(backup_path, OnMissing::Ignore);
    }

    if daemon_restarted {
        wait_for_daemon_socket();
    }

    Ok(NixUpgradeOutcome {
        previous_nix_version,
        new_nix_version: payload.nix_version.trim().to_string(),
        new_store_paths_installed,
        daemon_restarted,
    })
}

/// Decompress a zstd-compressed Nix binary tarball and unpack it to `dest`,
/// restoring canonical 1-second store directory mtimes.
pub(crate) fn unpack_tarball_zstd(tarball: &[u8], dest: &Path) -> Result<(), UpgradeError> {
    let tar_data = zstd::decode_all(Cursor::new(tarball))
        .map_err(|e| UpgradeError::Unpack("zstd decompression".into(), e))?;

    let mut archive = tar::Archive::new(Cursor::new(tar_data));
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    archive.set_unpack_xattrs(true);
    archive
        .unpack(dest)
        .map_err(|e| UpgradeError::Unpack("tar extraction".into(), e))?;

    let store_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
    for entry in WalkDir::new(dest) {
        let entry =
            entry.map_err(|e| UpgradeError::Unpack("walking unpacked archive".into(), e.into()))?;
        if entry.file_type().is_dir() {
            filetime::set_file_mtime(entry.path(), store_mtime.into())
                .map_err(|e| UpgradeError::Unpack("setting directory mtime".into(), e))?;
        }
    }

    Ok(())
}

fn find_unpacked_nix_dir(unpack_root: &Path, nix_version: &str) -> Result<PathBuf, UpgradeError> {
    let prefix = format!("nix-{nix_version}");
    let mut matches: Vec<PathBuf> = std::fs::read_dir(unpack_root)
        .map_err(|e| UpgradeError::Io(format!("reading {}", unpack_root.display()), e))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.starts_with(&prefix) || name.starts_with("nix-"))
        })
        .collect();

    // Prefer exact `nix-<version>` match if multiple exist.
    if matches.len() > 1 {
        matches.retain(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
        });
    }

    if matches.len() != 1 {
        return Err(UpgradeError::MalformedTarball);
    }

    Ok(matches.into_iter().next().unwrap())
}

/// Move store entries from `src_store` into `dest_store`, skipping paths that
/// already exist in `dest_store` (immutable content-addressed store paths).
pub(crate) fn merge_unpacked_store(
    src_store: &Path,
    dest_store: &Path,
) -> Result<usize, UpgradeError> {
    if !dest_store.exists() {
        std::fs::create_dir_all(dest_store)
            .map_err(|e| UpgradeError::Io(format!("creating store {}", dest_store.display()), e))?;
    }

    let entries: Vec<_> = std::fs::read_dir(src_store)
        .map_err(|e| UpgradeError::Io(format!("reading {}", src_store.display()), e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| UpgradeError::Io(format!("iterating {}", src_store.display()), e))?;

    let mut installed = 0usize;
    for entry in entries {
        let entry_dest = dest_store.join(entry.file_name());
        if entry_dest.exists() {
            tracing::trace!(
                dest = %entry_dest.display(),
                "Store path already present; keeping existing entry"
            );
            continue;
        }

        tracing::trace!(
            src = %entry.path().display(),
            dest = %entry_dest.display(),
            "Moving new store path"
        );
        std::fs::rename(entry.path(), &entry_dest).map_err(|e| {
            UpgradeError::Io(
                format!(
                    "moving {} to {}",
                    entry.path().display(),
                    entry_dest.display()
                ),
                e,
            )
        })?;

        for item in WalkDir::new(&entry_dest)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
        {
            let path = item.path();
            if nix::unistd::Uid::effective().is_root() {
                let _ = std::os::unix::fs::lchown(path, Some(0), Some(0));
            }
            if !item.file_type().is_symlink()
                && let Ok(meta) = path.metadata()
            {
                let mut perms = meta.permissions();
                perms.set_readonly(true);
                let _ = std::fs::set_permissions(path, perms);
            }
        }

        installed += 1;
    }

    Ok(installed)
}

fn ensure_nix_store_dir_permissions(store: &Path, nix_store_gid: u32) {
    if let Ok(meta) = std::fs::symlink_metadata(store) {
        if meta.uid() != 0 || meta.gid() != nix_store_gid {
            let _ = std::os::unix::fs::lchown(store, Some(0), Some(nix_store_gid));
        }
        if meta.mode() & 0o7777 != NIX_STORE_MODE {
            let _ =
                std::fs::set_permissions(store, std::fs::Permissions::from_mode(NIX_STORE_MODE));
        }
    }
}

fn load_nix_db(nix_pkg: &Path, reginfo: &[u8]) -> Result<(), UpgradeError> {
    let home = dirs::home_dir().ok_or(UpgradeError::NoRootHome)?;
    let mut cmd = Command::new(nix_pkg.join("bin/nix-store"));
    cmd.arg("--load-db")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("HOME", home)
        .env_remove("NIX_REMOTE");

    let cmd_str = format!("{cmd:?}");
    let mut child = cmd.spawn().map_err(|source| UpgradeError::Command {
        command: cmd_str.clone(),
        source,
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(reginfo)
            .map_err(|e| UpgradeError::Io("writing .reginfo to nix-store --load-db".into(), e))?;
        stdin
            .flush()
            .map_err(|e| UpgradeError::Io("flushing .reginfo to nix-store --load-db".into(), e))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|source| UpgradeError::Command {
            command: cmd_str.clone(),
            source,
        })?;

    if !output.status.success() {
        return Err(UpgradeError::CommandOutput {
            command: cmd_str,
            status: output.status.to_string(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    Ok(())
}

fn rollback_default_profile(nix_pkg: &Path, prev_target: &Path) -> Result<(), UpgradeError> {
    let home = dirs::home_dir().ok_or(UpgradeError::NoRootHome)?;
    let nix_env_bin = {
        let candidate = prev_target.join("bin/nix-env");
        if candidate.exists() {
            candidate
        } else {
            nix_pkg.join("bin/nix-env")
        }
    };

    let mut cmd = Command::new(nix_env_bin);
    cmd.args(["--option", "substitute", "false"])
        .args(["--option", "post-build-hook", ""])
        .arg("--profile")
        .arg(DEFAULT_PROFILE_PATH)
        .arg("--set")
        .arg(prev_target)
        .env("HOME", home)
        .env_remove("NIX_REMOTE")
        .stdin(Stdio::null());

    let cmd_str = format!("{cmd:?}");
    let output = cmd.output().map_err(|source| UpgradeError::Command {
        command: cmd_str.clone(),
        source,
    })?;

    if !output.status.success() {
        return Err(UpgradeError::CommandOutput {
            command: cmd_str,
            status: output.status.to_string(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(())
}

/// Update OS init unit files when needed after switching the default Nix profile.
/// Returns a backup path on macOS if the LaunchDaemon plist was replaced.
fn refresh_init_service_files(init: InitSystem) -> Result<Option<PathBuf>, UpgradeError> {
    match init {
        InitSystem::Launchd => {
            let src = Path::new(DARWIN_NIX_DAEMON_SOURCE);
            let dest = Path::new(DARWIN_NIX_DAEMON_DEST);
            if src.exists() {
                let new_bytes = std::fs::read(src)
                    .map_err(|e| UpgradeError::Io(format!("reading {}", src.display()), e))?;
                let existing_bytes = std::fs::read(dest).ok();
                if existing_bytes.as_deref() != Some(new_bytes.as_slice()) {
                    let backup = if dest.exists() {
                        let backup_path = dest
                            .with_extension(format!("plist.pre-upgrade.{}", std::process::id()));
                        std::fs::copy(dest, &backup_path).map_err(|e| {
                            UpgradeError::Io(
                                format!(
                                    "backing up {} to {}",
                                    dest.display(),
                                    backup_path.display()
                                ),
                                e,
                            )
                        })?;
                        Some(backup_path)
                    } else {
                        None
                    };

                    let tmp = dest.with_extension(format!("plist.tmp.{}", std::process::id()));
                    std::fs::write(&tmp, &new_bytes)
                        .map_err(|e| UpgradeError::Io(format!("writing {}", tmp.display()), e))?;
                    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).ok();
                    std::fs::rename(&tmp, dest).map_err(|e| {
                        UpgradeError::Io(
                            format!("renaming {} to {}", tmp.display(), dest.display()),
                            e,
                        )
                    })?;
                    tracing::debug!("Updated LaunchDaemon plist at {}", dest.display());
                    return Ok(backup);
                }
            }
            Ok(None)
        },
        InitSystem::Systemd => {
            if crate::util::which("systemd-tmpfiles").is_some() {
                let _ = execute_command(
                    Command::new("systemd-tmpfiles")
                        .args(["--create", "--prefix=/nix/var/nix"])
                        .stdin(Stdio::null()),
                );
            }
            if Path::new("/run/systemd/system").exists()
                && crate::util::which("systemctl").is_some()
            {
                execute_command(
                    Command::new("systemctl")
                        .arg("daemon-reload")
                        .stdin(Stdio::null()),
                )
                .map_err(|e| UpgradeError::Daemon(Box::new(e)))?;
            }
            Ok(None)
        },
        InitSystem::None => Ok(None),
    }
}

/// Tracks whether `nix-daemon` was stopped for the upgrade so it can be cleanly
/// restarted on completion or rollback.
struct DaemonPauseGuard {
    init: InitSystem,
    start_daemon: bool,
    was_running_socket: bool,
    was_running_service: bool,
    was_loaded_launchd: bool,
    resumed: bool,
}

impl DaemonPauseGuard {
    fn pause(init: InitSystem, start_daemon: bool) -> Result<Self, UpgradeError> {
        let mut guard = Self {
            init,
            start_daemon,
            was_running_socket: false,
            was_running_service: false,
            was_loaded_launchd: false,
            resumed: false,
        };

        match init {
            InitSystem::Launchd => {
                let service_id = format!("{DARWIN_LAUNCHD_DOMAIN}/{DARWIN_LAUNCHD_SERVICE_NAME}");
                let loaded = Command::new("launchctl")
                    .args(["print", &service_id])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if loaded {
                    guard.was_loaded_launchd = true;
                    tracing::info!("Stopping launchd service `{DARWIN_LAUNCHD_SERVICE_NAME}`");
                    crate::action::macos::retry_bootout(
                        DARWIN_LAUNCHD_DOMAIN,
                        DARWIN_LAUNCHD_SERVICE_NAME,
                    )
                    .map_err(|e| UpgradeError::Daemon(Box::new(e)))?;
                }
            },
            InitSystem::Systemd => {
                if Path::new("/run/systemd/system").exists()
                    && crate::util::which("systemctl").is_some()
                {
                    guard.was_running_socket = systemd_is_active("nix-daemon.socket");
                    guard.was_running_service = systemd_is_active("nix-daemon.service");

                    if guard.was_running_socket {
                        tracing::info!("Stopping `nix-daemon.socket`");
                        execute_command(
                            Command::new("systemctl")
                                .args(["stop", "nix-daemon.socket"])
                                .stdin(Stdio::null()),
                        )
                        .map_err(|e| UpgradeError::Daemon(Box::new(e)))?;
                    }
                    if guard.was_running_service {
                        tracing::info!("Stopping `nix-daemon.service`");
                        execute_command(
                            Command::new("systemctl")
                                .args(["stop", "nix-daemon.service"])
                                .stdin(Stdio::null()),
                        )
                        .map_err(|e| UpgradeError::Daemon(Box::new(e)))?;
                    }
                }
            },
            InitSystem::None => {},
        }

        Ok(guard)
    }

    fn resume(&mut self) -> Result<bool, UpgradeError> {
        if self.resumed {
            return Ok(false);
        }
        self.resumed = true;

        match self.init {
            InitSystem::Launchd => {
                let should_start = self.was_loaded_launchd || self.start_daemon;
                if should_start && Path::new(DARWIN_NIX_DAEMON_DEST).exists() {
                    tracing::info!("Starting launchd service `{DARWIN_LAUNCHD_SERVICE_NAME}`");
                    crate::action::macos::retry_bootstrap(
                        DARWIN_LAUNCHD_DOMAIN,
                        DARWIN_LAUNCHD_SERVICE_NAME,
                        Path::new(DARWIN_NIX_DAEMON_DEST),
                    )
                    .map_err(|e| UpgradeError::Daemon(Box::new(e)))?;

                    if crate::action::macos::service_is_disabled(
                        DARWIN_LAUNCHD_DOMAIN,
                        DARWIN_LAUNCHD_SERVICE_NAME,
                    )
                    .unwrap_or(false)
                    {
                        let _ = execute_command(
                            Command::new("launchctl")
                                .args([
                                    "enable",
                                    &format!(
                                        "{DARWIN_LAUNCHD_DOMAIN}/{DARWIN_LAUNCHD_SERVICE_NAME}"
                                    ),
                                ])
                                .stdin(Stdio::null()),
                        );
                    }

                    crate::action::macos::retry_kickstart(
                        DARWIN_LAUNCHD_DOMAIN,
                        DARWIN_LAUNCHD_SERVICE_NAME,
                    )
                    .map_err(|e| UpgradeError::Daemon(Box::new(e)))?;
                    return Ok(true);
                }
                Ok(false)
            },
            InitSystem::Systemd => {
                if !Path::new("/run/systemd/system").exists()
                    || crate::util::which("systemctl").is_none()
                {
                    return Ok(false);
                }

                let mut restarted = false;
                if self.was_running_socket || self.start_daemon {
                    tracing::info!("Starting `nix-daemon.socket`");
                    execute_command(
                        Command::new("systemctl")
                            .args(["start", "nix-daemon.socket"])
                            .stdin(Stdio::null()),
                    )
                    .map_err(|e| UpgradeError::Daemon(Box::new(e)))?;
                    restarted = true;
                } else if self.was_running_service {
                    tracing::info!("Starting `nix-daemon.service`");
                    execute_command(
                        Command::new("systemctl")
                            .args(["start", "nix-daemon.service"])
                            .stdin(Stdio::null()),
                    )
                    .map_err(|e| UpgradeError::Daemon(Box::new(e)))?;
                    restarted = true;
                }
                Ok(restarted)
            },
            InitSystem::None => Ok(false),
        }
    }
}

fn systemd_is_active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["is-active", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("active"))
}

fn wait_for_daemon_socket() {
    let path = Path::new("/nix/var/nix/daemon-socket/socket");
    if path.exists() {
        return;
    }

    const TIMEOUT: Duration = Duration::from_secs(10);
    const INTERVAL: Duration = Duration::from_millis(250);
    let deadline = std::time::Instant::now() + TIMEOUT;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(INTERVAL);
        if path.exists() {
            return;
        }
    }
    tracing::warn!(
        "Nix daemon socket did not appear at {} within {}s after upgrade",
        path.display(),
        TIMEOUT.as_secs()
    );
}

/// Back up an existing installation receipt and update its recorded `version`
/// to `new_version`, keeping all recorded actions and planner settings intact
/// so `/nix/nix-installer uninstall` and `repair` stay compatible.
pub fn update_receipt_after_upgrade(
    receipt_path: &Path,
    new_version: &Version,
) -> Result<Option<PathBuf>, UpgradeError> {
    if !receipt_path.exists() {
        return Ok(None);
    }

    let raw = std::fs::read_to_string(receipt_path)
        .map_err(|e| UpgradeError::Io(format!("reading {}", receipt_path.display()), e))?;

    let timestamp_millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    let backup_path = receipt_path.with_extension(format!("pre-upgrade.{timestamp_millis}.json"));
    std::fs::copy(receipt_path, &backup_path).map_err(|e| {
        UpgradeError::Io(
            format!(
                "backing up {} to {}",
                receipt_path.display(),
                backup_path.display()
            ),
            e,
        )
    })?;

    // Try typed deserialization first; fall back to opaque JSON mutation so
    // receipts created by older installer versions still update cleanly.
    if let Ok(mut plan) = serde_json::from_str::<InstallPlan>(&raw) {
        plan.version = new_version.clone();
        write_receipt(&plan, receipt_path)?;
    } else {
        let mut value: serde_json::Value = serde_json::from_str(&raw)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "version".to_string(),
                serde_json::Value::String(new_version.to_string()),
            );
        }
        write_receipt(&value, receipt_path)?;
    }

    Ok(Some(backup_path))
}

/// Detect the currently installed Nix version on the host by inspecting the
/// default profile's `nix --version` output, falling back to this binary's
/// embedded payload metadata if available.
pub fn detect_installed_nix_version() -> Option<String> {
    let nix_bin = Path::new(DEFAULT_PROFILE_PATH).join("bin/nix");
    let candidate = if nix_bin.exists() {
        nix_bin
    } else {
        crate::util::which("nix")?
    };

    if let Ok(output) = Command::new(candidate)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(parsed) = parse_nix_version_output(&stdout) {
            return Some(parsed);
        }
    }

    payload::get()
        .ok()
        .map(|p| p.nix_version.trim().to_string())
}

/// Parse the version token out of `nix --version` output, e.g.
/// `"nix (Nix) 2.36.1"` -> `Some("2.36.1")`.
pub(crate) fn parse_nix_version_output(stdout: &str) -> Option<String> {
    let first_line = stdout.lines().next()?.trim();
    let token = first_line.split_whitespace().last()?;
    if token.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        Some(token.to_string())
    } else {
        None
    }
}

/// Determine the `(InitSystem, start_daemon, nix_build_group_id)` from an
/// existing install receipt when available, or fall back to host detection.
pub fn detect_install_runtime_settings(
    receipt: Option<&InstallPlan>,
) -> (InitSystem, bool, Option<u32>) {
    if let Some(plan) = receipt
        && let Ok(settings) = plan.planner.settings()
    {
        let init = match settings.get("init").and_then(|v| v.as_str()) {
            Some("none") => InitSystem::None,
            Some("systemd") => InitSystem::Systemd,
            Some("launchd") => InitSystem::Launchd,
            _ => default_host_init_system(),
        };
        let start_daemon = settings
            .get("start_daemon")
            .and_then(|v| v.as_bool())
            .unwrap_or(init != InitSystem::None);
        let gid = settings
            .get("nix_build_group_id")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        return (init, start_daemon, gid);
    }

    let init = default_host_init_system();
    let start_daemon = match init {
        InitSystem::Launchd => true,
        InitSystem::Systemd => Path::new("/run/systemd/system").exists(),
        InitSystem::None => false,
    };
    (init, start_daemon, None)
}

pub fn default_host_init_system() -> InitSystem {
    match OperatingSystem::host() {
        OperatingSystem::MacOSX(_) | OperatingSystem::Darwin(_) => InitSystem::Launchd,
        OperatingSystem::Linux => {
            if Path::new("/run/systemd/system").exists()
                || crate::util::which("systemctl").is_some()
            {
                InitSystem::Systemd
            } else {
                InitSystem::None
            }
        },
        _ => InitSystem::None,
    }
}

/// Try to load the existing installation receipt at [`RECEIPT_LOCATION`].
pub fn load_existing_receipt(receipt_path: &Path) -> Option<InstallPlan> {
    let raw = std::fs::read_to_string(receipt_path).ok()?;
    serde_json::from_str::<InstallPlan>(&raw).ok()
}

/// Return the default receipt path (`/nix/receipt.json`).
pub fn default_receipt_path() -> &'static Path {
    Path::new(RECEIPT_LOCATION)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::{Metadata, write_trailer};

    #[test]
    fn parses_nix_version_cli_output() {
        assert_eq!(
            parse_nix_version_output("nix (Nix) 2.36.1\n").as_deref(),
            Some("2.36.1")
        );
        assert_eq!(
            parse_nix_version_output("nix (Determinate Nix 3.6.2) 2.28.3").as_deref(),
            Some("2.28.3")
        );
        assert_eq!(parse_nix_version_output("not a version"), None);
    }

    #[test]
    fn advisory_lock_blocks_concurrent_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("upgrade.lock");

        let lock1 = UpgradeLock::acquire(&lock_path).unwrap();
        let err = UpgradeLock::acquire(&lock_path).unwrap_err();
        assert!(matches!(err, UpgradeError::AlreadyRunning(_)));

        drop(lock1);
        let _lock2 = UpgradeLock::acquire(&lock_path).unwrap();
    }

    #[test]
    fn stage_release_verifies_checksum_and_payload() {
        let dir = tempfile::tempdir().unwrap();
        let src_bin = dir.path().join("nix-installer-release");
        let mut bytes = b"#!/bin/sh\necho fake-installer\n".to_vec();
        let meta = Metadata {
            nix_store_path: "/nix/store/aaa-nix-2.38.0".into(),
            cacert_store_path: "/nix/store/bbb-cacert".into(),
            nix_version: "2.38.0".into(),
        };
        write_trailer(&mut bytes, b"fake-zstd-tarball", &meta).unwrap();
        std::fs::write(&src_bin, &bytes).unwrap();
        let digest = sha256::sha256_bytes(&bytes);

        let staging_dir = dir.path().join("staging");
        let staged = stage_release(
            &ReleaseSource::LocalPath {
                path: src_bin.clone(),
                expected_sha256: Some(digest.clone()),
                target_version: Some(Version::new(2, 38, 0)),
            },
            &staging_dir,
            true,
        )
        .unwrap();

        assert_eq!(staged.sha256, digest);
        assert_eq!(staged.target_version, Some(Version::new(2, 38, 0)));
        assert_eq!(staged.payload.as_ref().unwrap().nix_version, "2.38.0");
        assert!(staged.path().exists());

        // Checksum mismatch is rejected and cleans up staged file.
        let bad = stage_release(
            &ReleaseSource::LocalPath {
                path: src_bin,
                expected_sha256: Some("0".repeat(64)),
                target_version: None,
            },
            &staging_dir,
            true,
        );
        assert!(matches!(bad, Err(UpgradeError::ChecksumMismatch { .. })));
    }

    #[test]
    fn binary_swap_commits_and_rolls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nix-installer");
        std::fs::write(&target, b"old-binary").unwrap();

        // Rollback test (dropping guard without commit restores old binary).
        let staged1 = dir.path().join("staged-1");
        std::fs::write(&staged1, b"new-binary-bad").unwrap();
        {
            let _guard = BinarySwapGuard::swap(&staged1, &target).unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"new-binary-bad");
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"old-binary");

        // Commit test (persists new binary and removes backup).
        let staged2 = dir.path().join("staged-2");
        std::fs::write(&staged2, b"new-binary-good").unwrap();
        let guard = BinarySwapGuard::swap(&staged2, &target).unwrap();
        guard.commit();
        assert_eq!(std::fs::read(&target).unwrap(), b"new-binary-good");
    }

    #[test]
    fn receipt_upgrade_updates_version_and_creates_backup() {
        let dir = tempfile::tempdir().unwrap();
        let receipt_path = dir.path().join("receipt.json");
        std::fs::write(
            &receipt_path,
            r#"{"version":"2.35.0","actions":[],"planner":{"planner":"linux"}}"#,
        )
        .unwrap();

        let backup = update_receipt_after_upgrade(&receipt_path, &Version::new(2, 37, 0))
            .unwrap()
            .expect("backup should be created");
        assert!(backup.exists());

        let updated: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&receipt_path).unwrap()).unwrap();
        assert_eq!(updated["version"], "2.37.0");
    }

    #[test]
    fn merge_unpacked_store_preserves_existing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let src_store = dir.path().join("src-store");
        let dest_store = dir.path().join("dest-store");
        std::fs::create_dir_all(&src_store).unwrap();
        std::fs::create_dir_all(&dest_store).unwrap();

        std::fs::write(dest_store.join("aaa-existing"), b"original-content").unwrap();
        std::fs::write(src_store.join("aaa-existing"), b"should-not-overwrite").unwrap();
        std::fs::write(src_store.join("bbb-new-nix"), b"new-nix-content").unwrap();

        let count = merge_unpacked_store(&src_store, &dest_store).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            std::fs::read(dest_store.join("aaa-existing")).unwrap(),
            b"original-content"
        );
        assert_eq!(
            std::fs::read(dest_store.join("bbb-new-nix")).unwrap(),
            b"new-nix-content"
        );
    }
}
