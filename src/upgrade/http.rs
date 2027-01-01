//! Dependency-free HTTP(S) and `file://` download helpers using system `curl`
//! or `wget`, matching the transport strategy of the official Nix installer
//! bootstrap script without introducing TLS or `/nix/store` runtime library
//! dependencies.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use url::Url;

use crate::util::which;

use super::UpgradeError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Downloader {
    Curl,
    Wget,
}

fn detect_downloader() -> Result<Downloader, UpgradeError> {
    if let Some(curl_path) = which("curl") {
        // Avoid broken snap-packaged curl (same check as official nix-installer.sh).
        if !curl_path.to_string_lossy().contains("/snap/") {
            return Ok(Downloader::Curl);
        }
    }
    if which("wget").is_some() {
        return Ok(Downloader::Wget);
    }
    Err(UpgradeError::NoDownloader)
}

/// Validate that a download URL uses a safe scheme (`https`, `file`, or
/// loopback `http` unless `allow_insecure_http` is set).
pub fn validate_url(url: &Url, allow_insecure_http: bool) -> Result<(), UpgradeError> {
    match url.scheme() {
        "https" | "file" => Ok(()),
        "http" => {
            let is_loopback = matches!(
                url.host_str(),
                Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
            );
            if is_loopback || allow_insecure_http {
                Ok(())
            } else {
                Err(UpgradeError::InsecureHttpUrl(url.to_string()))
            }
        },
        other => Err(UpgradeError::UnsupportedUrlScheme {
            url: url.to_string(),
            scheme: other.to_string(),
        }),
    }
}

fn url_to_file_path(url: &Url) -> Result<PathBuf, UpgradeError> {
    url.to_file_path()
        .map_err(|()| UpgradeError::InvalidFileUrl(url.to_string()))
}

/// Fetch a UTF-8 text resource and return `(body, effective_url)`.
#[tracing::instrument(level = "debug", skip_all, fields(url = %url))]
pub fn fetch_text(url: &Url, allow_insecure_http: bool) -> Result<(String, Url), UpgradeError> {
    validate_url(url, allow_insecure_http)?;

    if url.scheme() == "file" {
        let path = url_to_file_path(url)?;
        let content = std::fs::read_to_string(&path)
            .map_err(|e| UpgradeError::Io(format!("reading {}", path.display()), e))?;
        return Ok((content, url.clone()));
    }

    let tmp = tempfile::NamedTempFile::new()
        .map_err(|e| UpgradeError::Io("creating temporary download file".into(), e))?;
    let effective_url = download_remote(url, tmp.path(), allow_insecure_http)?;
    let content = std::fs::read_to_string(tmp.path())
        .map_err(|e| UpgradeError::Io("reading downloaded release manifest".into(), e))?;

    Ok((content, effective_url))
}

/// Download a URL to `dest`, returning the effective URL after redirects.
#[tracing::instrument(level = "debug", skip_all, fields(url = %url, dest = %dest.display()))]
pub fn fetch_to_file(
    url: &Url,
    dest: &Path,
    allow_insecure_http: bool,
) -> Result<Url, UpgradeError> {
    validate_url(url, allow_insecure_http)?;

    if url.scheme() == "file" {
        let src = url_to_file_path(url)?;
        std::fs::copy(&src, dest).map_err(|e| {
            UpgradeError::Io(
                format!("copying {} to {}", src.display(), dest.display()),
                e,
            )
        })?;
        return Ok(url.clone());
    }

    download_remote(url, dest, allow_insecure_http)
}

fn download_remote(url: &Url, dest: &Path, allow_insecure_http: bool) -> Result<Url, UpgradeError> {
    let downloader = detect_downloader()?;
    let https_only = url.scheme() == "https" && !allow_insecure_http;

    match downloader {
        Downloader::Curl => {
            let mut cmd = Command::new("curl");
            if https_only {
                cmd.args(["--proto", "=https", "--tlsv1.2"]);
            }
            cmd.args([
                "--silent",
                "--show-error",
                "--fail",
                "--location",
                "--retry",
                "3",
                "--connect-timeout",
                "30",
                "--write-out",
                "%{url_effective}",
                "--output",
            ]);
            cmd.arg(dest);
            cmd.arg(url.as_str());
            cmd.stdin(Stdio::null());

            let output = cmd
                .output()
                .map_err(|e| UpgradeError::DownloadCommand("curl".into(), e))?;
            if !output.status.success() {
                return Err(UpgradeError::DownloadFailed {
                    url: url.to_string(),
                    stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                });
            }

            let effective = String::from_utf8_lossy(&output.stdout).trim().to_string();
            Ok(Url::parse(&effective).unwrap_or_else(|_| url.clone()))
        },
        Downloader::Wget => {
            let mut cmd = Command::new("wget");
            if https_only {
                cmd.args(["--https-only", "--secure-protocol=TLSv1_2"]);
            }
            cmd.args(["--quiet", "--tries=3", "--timeout=30", "-O"]);
            cmd.arg(dest);
            cmd.arg(url.as_str());
            cmd.stdin(Stdio::null());

            let output = cmd
                .output()
                .map_err(|e| UpgradeError::DownloadCommand("wget".into(), e))?;
            if !output.status.success() {
                return Err(UpgradeError::DownloadFailed {
                    url: url.to_string(),
                    stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                });
            }
            Ok(url.clone())
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn rejects_non_loopback_http_by_default() {
        let url = Url::parse("http://example.com/nix-installer").unwrap();
        assert!(matches!(
            validate_url(&url, false),
            Err(UpgradeError::InsecureHttpUrl(_))
        ));
        assert!(validate_url(&url, true).is_ok());
    }

    #[test]
    fn allows_https_file_and_loopback_http() {
        assert!(validate_url(&Url::parse("https://channels.nixos.org/x").unwrap(), false).is_ok());
        assert!(validate_url(&Url::parse("file:///tmp/manifest").unwrap(), false).is_ok());
        assert!(validate_url(&Url::parse("http://127.0.0.1:8080/x").unwrap(), false).is_ok());
        assert!(validate_url(&Url::parse("http://localhost:8080/x").unwrap(), false).is_ok());
    }

    #[test]
    fn fetches_file_url() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("manifest.json");
        std::fs::write(&src, r#"{"version":"2.36.1"}"#).unwrap();

        let url = Url::from_file_path(&src).unwrap();
        let (text, effective) = fetch_text(&url, false).unwrap();
        assert_eq!(text, r#"{"version":"2.36.1"}"#);
        assert_eq!(effective, url);
    }

    #[test]
    fn fetches_loopback_http_with_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let n = stream.read(&mut req).unwrap();
                let req_str = String::from_utf8_lossy(&req[..n]);
                if req_str.starts_with("GET /latest ") {
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/nix/nix-2.36.1/nix-installer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let body = "hello-from-redirect";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let url = Url::parse(&format!("http://{addr}/latest")).unwrap();
        let (body, effective) = fetch_text(&url, false).unwrap();
        server.join().unwrap();

        assert_eq!(body, "hello-from-redirect");
        assert!(
            effective
                .as_str()
                .ends_with("/nix/nix-2.36.1/nix-installer")
        );
    }
}
