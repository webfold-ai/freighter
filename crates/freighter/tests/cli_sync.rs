//! The `freighter sync` command line, through the real binary (feature `oci` only).
#![cfg(feature = "oci")]

use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

fn run(args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_freighter")).args(args).output().expect("the binary runs");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

fn write(dir: &std::path::Path, name: &str, body: &str, mode: u32) -> String {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path.to_string_lossy().into_owned()
}

fn config(dir: &std::path::Path, cred: &str, dest_url: &str) -> String {
    write(
        dir,
        "sync.yaml",
        &format!(
            "destination:\n  url: {dest_url}\n  credential_file: {cred}\nsources:\n  hub:\n    url: https://registry-1.docker.io\nmappings:\n  - source: hub\n    repo: library/alpine\n    target: mirror/alpine\n    pins:\n      - digest: sha256:{}\n",
            "ab".repeat(32)
        ),
        0o600,
    )
}

#[test]
fn sync_check_accepts_a_good_config_and_makes_no_request() {
    let dir = tempfile::tempdir().unwrap();
    let cred = write(dir.path(), "cred", "fr1_abcdef123456\n", 0o600);
    let cfg = config(dir.path(), &cred, "http://127.0.0.1:1");
    let (code, text) = run(&["sync", "--config", &cfg, "--check"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("config ok"), "{text}");
}

#[test]
fn sync_refuses_a_loose_credential_file_a_plain_http_destination_and_an_inline_credential_flag() {
    let dir = tempfile::tempdir().unwrap();
    let loose = write(dir.path(), "loose", "fr1_abcdef123456\n", 0o644);
    let (code, text) = run(&["sync", "--config", &config(dir.path(), &loose, "http://127.0.0.1:1"), "--check"]);
    assert_eq!(code, 3, "{text}");
    let cred = write(dir.path(), "cred", "fr1_abcdef123456\n", 0o600);
    let (code, text) = run(&["sync", "--config", &config(dir.path(), &cred, "http://registry.example.test"), "--check"]);
    assert_eq!(code, 3, "{text}");
    let cfg = config(dir.path(), &cred, "http://127.0.0.1:1");
    let (code, text) = run(&["sync", "--config", &cfg, "--token", "fr1_abcdef123456"]);
    assert_eq!(code, 2, "there is no credential flag: {text}");
    assert!(!text.contains("fr1_abcdef123456") || text.contains("unexpected argument"), "{text}");
}

#[test]
fn the_server_command_line_is_unchanged_config_is_still_required() {
    let (code, text) = run(&[]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("--config"), "{text}");
    let (code, _) = run(&["--config", "/nonexistent/freighter.yaml"]);
    assert_ne!(code, 0);
}
