//! Release channel discovery and manifest parsing.
//!
//! Supports both:
//! 1. The official `NixOS/nix-installer` channel bootstrap shell script served at
//!    `https://channels.nixos.org/nix-latest/nix-installer` (which embeds
//!    `NIX_INSTALLER_BINARY_ROOT` and per-architecture SHA-256 checksums), and
//! 2. A structured JSON manifest (`version`, `binary_root`, `sha256` map) for
//!    custom mirrors and automated testing.

use std::collections::HashMap;

use semver::Version;
use target_lexicon::{Architecture, OperatingSystem};
use url::Url;

use super::{UpgradeError, sha256::is_valid_hex_digest};

/// Official NixOS latest `nix-installer` channel entrypoint.
pub const DEFAULT_CHANNEL_URL: &str = "https://channels.nixos.org/nix-latest/nix-installer";

/// Official NixOS versioned release prefix (`<base>/nix-<VER>/nix-installer`).
pub const DEFAULT_RELEASE_BASE_URL: &str = "https://releases.nixos.org/nix";

/// Relationship between the currently installed version and a candidate target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionRelation {
    Upgrade,
    UpToDate,
    Downgrade,
}

impl VersionRelation {
    pub fn compare(current: &Version, target: &Version) -> Self {
        match target.cmp(current) {
            std::cmp::Ordering::Greater => Self::Upgrade,
            std::cmp::Ordering::Equal => Self::UpToDate,
            std::cmp::Ordering::Less => Self::Downgrade,
        }
    }
}

/// Parsed release metadata for a single `nix-installer` release.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReleaseManifest {
    pub version: Version,
    pub binary_root: Url,
    /// Map of `<arch>-<os>` (e.g. `aarch64-darwin`, `x86_64-linux`) to lowercase
    /// 64-character SHA-256 hex digest.
    #[serde(default, alias = "sha256")]
    pub hashes: HashMap<String, String>,
    /// Optional explicit per-architecture binary download URL overrides.
    #[serde(default)]
    pub binaries: HashMap<String, Url>,
}

impl ReleaseManifest {
    /// Resolve the download URL and expected SHA-256 (if present) for `arch`.
    pub fn artifact_for(&self, arch: &str) -> Result<(Url, Option<String>), UpgradeError> {
        let url = if let Some(explicit) = self.binaries.get(arch) {
            explicit.clone()
        } else {
            let root = self.binary_root.as_str().trim_end_matches('/');
            Url::parse(&format!("{root}/nix-installer-{arch}"))
                .map_err(|e| UpgradeError::InvalidUrl(format!("{root}/nix-installer-{arch}"), e))?
        };

        let hash = self.hashes.get(arch).cloned();
        if let Some(ref h) = hash
            && !is_valid_hex_digest(h)
        {
            return Err(UpgradeError::InvalidManifest(format!(
                "invalid SHA-256 hash `{h}` for architecture `{arch}`"
            )));
        }

        // If the manifest lists specific architectures and ours isn't among them,
        // report an unsupported platform instead of hitting a blind 404.
        if !self.hashes.is_empty()
            && !self.hashes.contains_key(arch)
            && !self.binaries.contains_key(arch)
        {
            return Err(UpgradeError::UnsupportedReleasePlatform {
                arch: arch.to_string(),
                version: self.version.to_string(),
            });
        }

        Ok((url, hash))
    }
}

/// Return the Nix system identifier used in `nix-installer-<arch>` release
/// asset names (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`, etc.).
pub fn host_arch_str() -> Result<&'static str, UpgradeError> {
    match (Architecture::host(), OperatingSystem::host()) {
        (Architecture::X86_64, OperatingSystem::Linux) => Ok("x86_64-linux"),
        (Architecture::Aarch64(_), OperatingSystem::Linux) => Ok("aarch64-linux"),
        (Architecture::Aarch64(_), OperatingSystem::MacOSX(_) | OperatingSystem::Darwin(_)) => {
            Ok("aarch64-darwin")
        },
        (Architecture::X86_64, OperatingSystem::MacOSX(_) | OperatingSystem::Darwin(_)) => {
            Ok("x86_64-darwin")
        },
        _ => Err(UpgradeError::UnsupportedHost(Box::new(
            target_lexicon::HOST,
        ))),
    }
}

/// Resolve the channel/release URL for either the latest channel or a specific
/// requested version (e.g. `"2.36.1"` or `"v2.36.1"`).
pub fn resolve_channel_url(
    channel_url: &Url,
    requested_version: Option<&str>,
) -> Result<Url, UpgradeError> {
    let Some(raw_version) = requested_version else {
        return Ok(channel_url.clone());
    };

    let clean_version = raw_version.trim().trim_start_matches('v');
    let parsed = Version::parse(clean_version)
        .map_err(|e| UpgradeError::InvalidVersion(raw_version.to_string(), e))?;

    // If using the default NixOS latest channel, switch to the official
    // versioned releases.nixos.org URL.
    if channel_url.as_str() == DEFAULT_CHANNEL_URL {
        let pinned = format!("{DEFAULT_RELEASE_BASE_URL}/nix-{parsed}/nix-installer");
        return Url::parse(&pinned).map_err(|e| UpgradeError::InvalidUrl(pinned, e));
    }

    // For custom mirrors that follow the `/nix-latest/...` or `/nix-<ver>/...`
    // convention, rewrite that path segment to `/nix-<parsed>/...`.
    let raw = channel_url.as_str();
    if raw.contains("/nix-latest/") {
        let replaced = raw.replacen("/nix-latest/", &format!("/nix-{parsed}/"), 1);
        return Url::parse(&replaced).map_err(|e| UpgradeError::InvalidUrl(replaced, e));
    }

    // Otherwise append `nix-<ver>/nix-installer` if the custom URL looks like a
    // directory base (ends with `/`), or return it directly if it already points
    // to a manifest file.
    if raw.ends_with('/') {
        let pinned = format!("{raw}nix-{parsed}/nix-installer");
        return Url::parse(&pinned).map_err(|e| UpgradeError::InvalidUrl(pinned, e));
    }

    Ok(channel_url.clone())
}

/// Parse either a JSON [`ReleaseManifest`] or an official `nix-installer` shell
/// bootstrap script into a [`ReleaseManifest`].
pub fn parse_release_descriptor(
    content: &str,
    effective_url: &Url,
) -> Result<ReleaseManifest, UpgradeError> {
    let trimmed = content.trim_start();
    if trimmed.starts_with('{') {
        let manifest: ReleaseManifest = serde_json::from_str(trimmed)
            .map_err(|e| UpgradeError::InvalidManifest(format!("invalid JSON manifest: {e}")))?;
        return Ok(manifest);
    }

    parse_shell_bootstrap_script(content, effective_url)
}

/// Extract `binary_root`, `version`, and per-architecture SHA-256 hashes from
/// the official `channels.nixos.org/nix-latest/nix-installer` shell script.
fn parse_shell_bootstrap_script(
    script: &str,
    effective_url: &Url,
) -> Result<ReleaseManifest, UpgradeError> {
    let mut binary_root: Option<Url> = None;
    let mut hashes: HashMap<String, String> = HashMap::new();
    let mut current_arch: Option<String> = None;

    for raw_line in script.lines() {
        let line = raw_line.trim();

        // Parse: NIX_INSTALLER_BINARY_ROOT="${NIX_INSTALLER_BINARY_ROOT:-https://releases.nixos.org/nix/nix-2.36.1}"
        if binary_root.is_none()
            && line.starts_with("NIX_INSTALLER_BINARY_ROOT=")
            && let Some(idx) = line.find(":-")
        {
            let rest = &line[idx + 2..];
            let candidate = rest
                .trim_end_matches('"')
                .trim_end_matches('\'')
                .trim_end_matches('}')
                .trim();
            if let Ok(url) = Url::parse(candidate) {
                binary_root = Some(url);
            }
        }

        // Parse case branches inside `case "$_arch" in`:
        //   x86_64-linux)
        //       _hash=<64 hex>
        //       ;;
        if let Some(arm) = line.strip_suffix(')') {
            let candidate = arm.trim().trim_matches('"').trim_matches('\'');
            if is_known_arch_pattern(candidate) {
                current_arch = Some(candidate.to_string());
                continue;
            }
        }

        if line == ";;" || line == "esac" {
            current_arch = None;
            continue;
        }

        if let Some(ref arch) = current_arch
            && let Some(hash_val) = line.strip_prefix("_hash=")
        {
            let cleaned = hash_val.trim().trim_matches('"').trim_matches('\'');
            if is_valid_hex_digest(cleaned) {
                hashes.insert(arch.clone(), cleaned.to_ascii_lowercase());
            }
        }
    }

    let binary_root = binary_root
        .or_else(|| parent_url(effective_url))
        .ok_or_else(|| {
            UpgradeError::InvalidManifest(
                "could not determine NIX_INSTALLER_BINARY_ROOT from release script".into(),
            )
        })?;

    let version = extract_version_from_url(&binary_root)
        .or_else(|| extract_version_from_url(effective_url))
        .ok_or_else(|| {
            UpgradeError::InvalidManifest(format!(
                "could not extract release version from `{binary_root}` or `{effective_url}`"
            ))
        })?;

    Ok(ReleaseManifest {
        version,
        binary_root,
        hashes,
        binaries: HashMap::new(),
    })
}

fn is_known_arch_pattern(s: &str) -> bool {
    matches!(
        s,
        "x86_64-linux" | "aarch64-linux" | "aarch64-darwin" | "x86_64-darwin"
    )
}

fn parent_url(url: &Url) -> Option<Url> {
    let mut parent = url.clone();
    {
        let mut segments = parent.path_segments_mut().ok()?;
        segments.pop();
    }
    Some(parent)
}

/// Extract a SemVer version from a path segment like `nix-2.36.1` or `v2.36.1`.
pub(crate) fn extract_version_from_url(url: &Url) -> Option<Version> {
    let segments = url.path_segments()?;
    for seg in segments.rev() {
        let candidate = seg
            .strip_prefix("nix-")
            .or_else(|| seg.strip_prefix('v'))
            .unwrap_or(seg);
        if let Ok(v) = Version::parse(candidate) {
            return Some(v);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_OFFICIAL_SCRIPT: &str = r#"#!/bin/sh
set -u
NIX_INSTALLER_BINARY_ROOT="${NIX_INSTALLER_BINARY_ROOT:-https://releases.nixos.org/nix/nix-2.36.1}"

main() {
  case "$_arch" in
    x86_64-linux)
        _hash=99568fe6f04a056b016c8af986cd905a81d5cb1f810bf51908abea511bd7eb81
        ;;
    aarch64-linux)
        _hash=1f2811c62deb6ce3bb0a0e580f03618a6e8f4217081b952b65552cb44f1e2c30
        ;;
    aarch64-darwin)
        _hash=efc0a70dfde9dd9130b76f2ae865cb3debb93d106c727d3bec875cb9b0e28d16
        ;;
    x86_64-darwin)
        err "Intel Macs are no longer supported" 1>&2
        exit 1
        ;;
  esac
}
"#;

    #[test]
    fn parses_official_channel_script() {
        let url = Url::parse("https://releases.nixos.org/nix/nix-2.36.1/nix-installer").unwrap();
        let manifest = parse_release_descriptor(SAMPLE_OFFICIAL_SCRIPT, &url).unwrap();

        assert_eq!(manifest.version, Version::new(2, 36, 1));
        assert_eq!(
            manifest.binary_root.as_str(),
            "https://releases.nixos.org/nix/nix-2.36.1"
        );
        assert_eq!(manifest.hashes.len(), 3);

        let (dl_url, hash) = manifest.artifact_for("aarch64-darwin").unwrap();
        assert_eq!(
            dl_url.as_str(),
            "https://releases.nixos.org/nix/nix-2.36.1/nix-installer-aarch64-darwin"
        );
        assert_eq!(
            hash.as_deref(),
            Some("efc0a70dfde9dd9130b76f2ae865cb3debb93d106c727d3bec875cb9b0e28d16")
        );

        assert!(matches!(
            manifest.artifact_for("x86_64-darwin"),
            Err(UpgradeError::UnsupportedReleasePlatform { .. })
        ));
    }

    #[test]
    fn parses_json_manifest() {
        let json = r#"{
            "version": "2.38.0",
            "binary_root": "https://mirror.example.org/nix/nix-2.38.0",
            "sha256": {
                "x86_64-linux": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }
        }"#;
        let url = Url::parse("https://mirror.example.org/manifest.json").unwrap();
        let manifest = parse_release_descriptor(json, &url).unwrap();
        assert_eq!(manifest.version, Version::new(2, 38, 0));
        let (dl, hash) = manifest.artifact_for("x86_64-linux").unwrap();
        assert_eq!(
            dl.as_str(),
            "https://mirror.example.org/nix/nix-2.38.0/nix-installer-x86_64-linux"
        );
        assert_eq!(
            hash.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn resolves_versioned_channel_urls() {
        let default = Url::parse(DEFAULT_CHANNEL_URL).unwrap();
        assert_eq!(resolve_channel_url(&default, None).unwrap(), default);
        assert_eq!(
            resolve_channel_url(&default, Some("v2.36.1"))
                .unwrap()
                .as_str(),
            "https://releases.nixos.org/nix/nix-2.36.1/nix-installer"
        );

        let mirror = Url::parse("https://mirror.internal/nix-latest/nix-installer").unwrap();
        assert_eq!(
            resolve_channel_url(&mirror, Some("2.37.0"))
                .unwrap()
                .as_str(),
            "https://mirror.internal/nix-2.37.0/nix-installer"
        );
    }

    #[test]
    fn compares_versions() {
        let v1 = Version::new(2, 36, 0);
        let v2 = Version::new(2, 36, 1);
        assert_eq!(VersionRelation::compare(&v1, &v2), VersionRelation::Upgrade);
        assert_eq!(
            VersionRelation::compare(&v2, &v2),
            VersionRelation::UpToDate
        );
        assert_eq!(
            VersionRelation::compare(&v2, &v1),
            VersionRelation::Downgrade
        );
    }
}
