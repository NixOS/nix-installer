use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, atomic::AtomicUsize},
};

use clap::{CommandFactory, FromArgMatches};
use nix_installer::{
    action::common::{
        AutoUpdateInterval, ConfigureAutoUpdate, DARWIN_AUTO_UPDATE_LABEL, generate_launchd_plist,
        generate_systemd_service, generate_systemd_timer,
    },
    cli::NixInstallerCli,
    payload::{Metadata, read_trailer_from_path, write_trailer},
    upgrade::{
        BinarySwapGuard, ReleaseSource, UpgradeCheckOptions, VersionRelation, check_for_update,
        host_arch_str, sha256::sha256_bytes, stage_release, update_receipt_after_upgrade,
    },
};
use semver::Version;
use url::Url;

fn build_fake_packed_installer(nix_version: &str) -> Vec<u8> {
    let mut tar_builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    let reginfo = b"/nix/store/aaa-nix\n\n0\n";
    header.set_size(reginfo.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar_builder
        .append_data(
            &mut header,
            format!("nix-{nix_version}-test/.reginfo"),
            &reginfo[..],
        )
        .unwrap();
    let tar_bytes = tar_builder.into_inner().unwrap();
    let zstd_tarball = zstd::encode_all(&tar_bytes[..], 1).unwrap();

    let mut binary = b"#!/bin/sh\necho fake-nix-installer\n".to_vec();
    let meta = Metadata {
        nix_store_path: format!("/nix/store/aaa-nix-{nix_version}"),
        cacert_store_path: "/nix/store/bbb-cacert".into(),
        nix_version: nix_version.into(),
    };
    write_trailer(&mut binary, &zstd_tarball, &meta).unwrap();
    binary
}

#[test]
fn end_to_end_channel_check_stage_swap_and_receipt_update() -> eyre::Result<()> {
    let arch = host_arch_str()?;
    let target_version = "99.0.0";
    let binary_bytes = build_fake_packed_installer(target_version);
    let binary_sha256 = sha256_bytes(&binary_bytes);

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;

    let script = format!(
        r#"#!/bin/sh
NIX_INSTALLER_BINARY_ROOT="${{NIX_INSTALLER_BINARY_ROOT:-http://{addr}/nix/nix-{target_version}}}"
case "$_arch" in
  {arch})
      _hash={binary_sha256}
      ;;
esac
"#
    );

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_server = hits.clone();
    let binary_for_server = binary_bytes.clone();
    let script_for_server = script.clone();

    let server = std::thread::spawn(move || {
        // Expect:
        // 1. GET /nix-latest/nix-installer -> 302 to /nix/nix-99.0.0/nix-installer
        // 2. GET /nix/nix-99.0.0/nix-installer -> 200 shell script
        // 3. GET /nix/nix-99.0.0/nix-installer-<arch> -> 200 packed binary
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            hits_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            if req.starts_with("GET /nix-latest/nix-installer ") {
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/nix/nix-{target_version}/nix-installer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(resp.as_bytes()).unwrap();
            } else if req.starts_with(&format!("GET /nix/nix-{target_version}/nix-installer ")) {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    script_for_server.len(),
                    script_for_server
                );
                stream.write_all(resp.as_bytes()).unwrap();
            } else if req.starts_with(&format!(
                "GET /nix/nix-{target_version}/nix-installer-{arch} "
            )) {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    binary_for_server.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(&binary_for_server).unwrap();
            } else {
                let resp =
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                stream.write_all(resp.as_bytes()).unwrap();
            }
        }
    });

    let channel_url = Url::parse(&format!("http://{addr}/nix-latest/nix-installer"))?;
    let check = check_for_update(&UpgradeCheckOptions {
        channel_url,
        requested_version: None,
        allow_insecure_http: false,
    })?;

    assert_eq!(check.target_version, Version::new(99, 0, 0));
    assert_eq!(check.relation, VersionRelation::Upgrade);
    assert!(check.update_available);
    assert_eq!(
        check.expected_sha256.as_deref(),
        Some(binary_sha256.as_str())
    );

    let dir = tempfile::tempdir()?;
    let installed_binary = dir.path().join("nix-installer");
    std::fs::write(&installed_binary, b"old-installer-binary")?;

    let receipt_path = dir.path().join("receipt.json");
    std::fs::write(
        &receipt_path,
        r#"{"version":"2.36.0","actions":[],"planner":{"planner":"linux"}}"#,
    )?;

    let mut staged = stage_release(
        &ReleaseSource::Remote {
            url: check.binary_url,
            expected_sha256: check.expected_sha256,
            target_version: Some(check.target_version.clone()),
            allow_insecure_http: false,
        },
        dir.path(),
        true,
    )?;

    assert_eq!(staged.sha256, binary_sha256);
    assert_eq!(staged.payload.as_ref().unwrap().nix_version, target_version);

    let swap = BinarySwapGuard::swap(staged.path(), &installed_binary)?;
    staged.mark_persisted();

    let backup_receipt = update_receipt_after_upgrade(&receipt_path, &check.target_version)?
        .expect("backup receipt should be written");
    swap.commit();

    server.join().unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);

    // Installed binary now carries the upgraded NIXINST1 trailer.
    let installed_payload = read_trailer_from_path(&installed_binary)?;
    assert_eq!(installed_payload.nix_version, target_version);
    assert_eq!(
        installed_payload.nix_store_path,
        format!("/nix/store/aaa-nix-{target_version}")
    );

    // Receipt was updated and previous receipt backed up.
    assert!(backup_receipt.exists());
    let receipt_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&receipt_path)?)?;
    assert_eq!(receipt_json["version"], target_version);

    Ok(())
}

fn parse_cli(args: &[&str]) -> Result<NixInstallerCli, clap::Error> {
    let matches = NixInstallerCli::command()
        .version("2.37.0")
        .try_get_matches_from(args)?;
    NixInstallerCli::from_arg_matches(&matches)
}

#[test]
fn cli_parses_upgrade_and_auto_update_flags() -> eyre::Result<()> {
    let _ = parse_cli(&["nix-installer", "upgrade", "--check", "--json"])?;
    let _ = parse_cli(&[
        "nix-installer",
        "upgrade",
        "--version",
        "2.36.1",
        "--self-only",
        "--no-confirm",
    ])?;
    let _ = parse_cli(&[
        "nix-installer",
        "upgrade",
        "--nix-only",
        "--binary-path",
        "/tmp/nix-installer",
        "--force",
    ])?;
    let _ = parse_cli(&[
        "nix-installer",
        "upgrade",
        "schedule",
        "enable",
        "--interval",
        "6h",
        "--channel-url",
        "https://channels.nixos.org/nix-latest/nix-installer",
        "--no-confirm",
    ])?;
    let _ = parse_cli(&["nix-installer", "upgrade", "schedule", "status", "--json"])?;
    let _ = parse_cli(&[
        "nix-installer",
        "upgrade",
        "schedule",
        "disable",
        "--no-confirm",
    ])?;
    let _ = parse_cli(&[
        "nix-installer",
        "install",
        "--auto-update",
        "--auto-update-interval",
        "weekly",
        "--auto-update-channel",
        "https://channels.nixos.org/nix-latest/nix-installer",
        "--no-confirm",
    ])?;

    // Conflicting flags are rejected by clap.
    assert!(parse_cli(&["nix-installer", "upgrade", "--self-only", "--nix-only"]).is_err());
    assert!(
        parse_cli(&[
            "nix-installer",
            "upgrade",
            "--version",
            "2.36.1",
            "--binary-url",
            "https://example.com/nix-installer"
        ])
        .is_err()
    );

    Ok(())
}

#[test]
fn auto_update_action_and_units_roundtrip() -> eyre::Result<()> {
    let channel = Url::parse("https://channels.nixos.org/nix-latest/nix-installer")?;
    let plist = generate_launchd_plist(
        DARWIN_AUTO_UPDATE_LABEL,
        std::path::Path::new("/nix/nix-installer"),
        AutoUpdateInterval::Weekly,
        Some(&channel),
    );
    assert_eq!(plist.start_interval, 604_800);

    let service =
        generate_systemd_service(std::path::Path::new("/nix/nix-installer"), Some(&channel));
    let timer = generate_systemd_timer(AutoUpdateInterval::Weekly);
    assert!(service.contains("ExecStart=/nix/nix-installer upgrade --no-confirm"));
    assert!(timer.contains("OnCalendar=weekly"));

    // Verify ConfigureAutoUpdate serializes and deserializes cleanly as a boxed Action.
    let action = ConfigureAutoUpdate::for_removal(nix_installer::settings::InitSystem::Launchd);
    let boxed: Box<dyn nix_installer::action::Action> = Box::new(action);
    let json = serde_json::to_string(&boxed)?;
    assert!(json.contains("\"action_name\":\"configure_auto_update\""));
    let _: Box<dyn nix_installer::action::Action> = serde_json::from_str(&json)?;

    Ok(())
}
