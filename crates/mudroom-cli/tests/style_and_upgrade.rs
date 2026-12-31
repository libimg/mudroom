use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tiny_http::{Header, Method, Response, Server, StatusCode};

fn mud_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mud"))
}

fn current_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu",
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "macos") => "aarch64-apple-darwin",
        (a, o) => panic!("unsupported test target {a}-{o}"),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn make_release_tarball(work_dir: &Path, archive_name: &str, version_label: &str) -> Vec<u8> {
    let pkg_dir = work_dir.join("pkg");
    fs::create_dir_all(&pkg_dir).unwrap();
    let bin_path = pkg_dir.join("mud");
    fs::write(
        &bin_path,
        format!("#!/bin/sh\necho \"mud {version_label}\"\n"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&bin_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&bin_path, perms).unwrap();
    }
    let tar_path = work_dir.join(archive_name);
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&tar_path)
        .arg("-C")
        .arg(&pkg_dir)
        .arg("mud")
        .status()
        .unwrap();
    assert!(status.success(), "tar -czf failed");
    fs::read(&tar_path).unwrap()
}

#[test]
fn style_precedence_and_grouped_help_headings() {
    // 1. Grouped headings + examples in plain piped --help.
    let help = mud_bin()
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("NO_COLOR")
        .env_remove("MUDROOM_AGENT")
        .arg("--help")
        .output()
        .unwrap();
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(
        !stdout.contains("\x1b["),
        "piped --help must be ANSI-free:\n{stdout}"
    );
    assert!(stdout.contains("Workflow:"), "{stdout}");
    assert!(stdout.contains("Maintenance & Diagnostics:"), "{stdout}");
    assert!(stdout.contains("Examples:"), "{stdout}");
    assert!(stdout.contains("https://suo.is/mud"), "{stdout}");
    for sub in ["io", "lib", "edit", "ui", "doctor", "upgrade"] {
        assert!(
            stdout.contains(&format!("  {sub}")),
            "missing `{sub}`:\n{stdout}"
        );
    }

    // Subcommands include Examples in --help.
    for sub in ["io", "lib", "edit", "doctor", "ui", "upgrade"] {
        let sub_help = mud_bin().args([sub, "--help"]).output().unwrap();
        assert!(sub_help.status.success(), "`{sub} --help` failed");
        let text = String::from_utf8_lossy(&sub_help.stdout);
        assert!(
            text.contains("Examples:"),
            "`{sub} --help` missing Examples:\n{text}"
        );
    }

    // 2. FORCE_COLOR=1 emits ANSI escapes; NO_COLOR=1 overrides FORCE_COLOR=1.
    let forced = mud_bin()
        .env("FORCE_COLOR", "1")
        .env_remove("NO_COLOR")
        .env_remove("MUDROOM_AGENT")
        .arg("--help")
        .output()
        .unwrap();
    assert!(forced.status.success());
    let forced_text = String::from_utf8_lossy(&forced.stdout);
    assert!(
        forced_text.contains("\x1b["),
        "FORCE_COLOR=1 should emit ANSI:\n{forced_text}"
    );

    let no_color = mud_bin()
        .env("FORCE_COLOR", "1")
        .env("NO_COLOR", "1")
        .env_remove("MUDROOM_AGENT")
        .arg("--help")
        .output()
        .unwrap();
    assert!(no_color.status.success());
    let no_color_text = String::from_utf8_lossy(&no_color.stdout);
    assert!(
        !no_color_text.contains("\x1b["),
        "NO_COLOR=1 must override FORCE_COLOR=1:\n{no_color_text}"
    );

    // 3. TERM=dumb disables ANSI and falls back to ASCII brand glyph `*`.
    let dumb = mud_bin()
        .env("TERM", "dumb")
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("NO_COLOR")
        .env_remove("MUDROOM_AGENT")
        .arg("--help")
        .output()
        .unwrap();
    assert!(dumb.status.success());
    let dumb_text = String::from_utf8_lossy(&dumb.stdout);
    assert!(!dumb_text.contains("\x1b["), "{dumb_text}");
    assert!(
        dumb_text.starts_with("* mud"),
        "TERM=dumb should use ASCII glyph '*':\n{dumb_text}"
    );

    // 4. MUDROOM_AGENT=1 emits compact JSON on stdout even when FORCE_COLOR=1.
    let tmp = TempDir::new().unwrap();
    let agent_doc = mud_bin()
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("MUDROOM_AGENT", "1")
        .env("FORCE_COLOR", "1")
        .args(["doctor", "--no-config"])
        .output()
        .unwrap();
    assert!(
        agent_doc.status.success(),
        "{}",
        String::from_utf8_lossy(&agent_doc.stderr)
    );
    let agent_stdout = String::from_utf8_lossy(&agent_doc.stdout);
    assert!(!agent_stdout.contains("\x1b["), "{agent_stdout}");
    assert_eq!(
        agent_stdout.trim().lines().count(),
        1,
        "MUDROOM_AGENT=1 must emit compact single-line JSON:\n{agent_stdout}"
    );
    let v: Value = serde_json::from_str(agent_stdout.trim()).unwrap();
    assert_eq!(v["ok"], true);
}

#[test]
fn agent_mode_emits_structured_error_envelopes() {
    let tmp = TempDir::new().unwrap();
    let missing_cfg = tmp.path().join("missing.toml");

    // 1. Runtime error under --agent emits compact mud.error@v1 on stderr.
    let err_out = mud_bin()
        .env("FORCE_COLOR", "1")
        .args([
            "--agent",
            "doctor",
            "--config",
            missing_cfg.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!err_out.status.success());
    assert!(err_out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&err_out.stderr);
    assert!(!stderr.contains("\x1b["), "{stderr}");
    assert_eq!(stderr.trim().lines().count(), 1, "{stderr}");
    let v: Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["schema"], "mud.error@v1");
    assert_eq!(v["code"], "NOT_FOUND");
    assert_eq!(v["category"], "io");
    assert_eq!(v["exit_code"], 1);
    assert!(v["message"].as_str().unwrap().contains("missing.toml"));

    // 2. Clap parse error under --agent emits compact mud.error@v1 INVALID_INPUT.
    let clap_out = mud_bin()
        .args(["--agent", "--definitely-unknown-flag"])
        .output()
        .unwrap();
    assert_eq!(clap_out.status.code(), Some(2));
    let clap_err = String::from_utf8_lossy(&clap_out.stderr);
    assert_eq!(clap_err.trim().lines().count(), 1, "{clap_err}");
    let cv: Value = serde_json::from_str(clap_err.trim()).unwrap();
    assert_eq!(cv["ok"], false);
    assert_eq!(cv["schema"], "mud.error@v1");
    assert_eq!(cv["code"], "INVALID_INPUT");
    assert_eq!(cv["category"], "input");
    assert_eq!(cv["exit_code"], 2);
}

#[test]
fn upgrade_release_verify_tamper_reject_and_rollback_e2e() {
    let tmp = TempDir::new().unwrap();
    let target = current_target_triple();
    let tag = "v9.9.9";
    let asset_name = format!("mud-{tag}-{target}.tar.gz");
    let sha_name = format!("{asset_name}.sha256");

    let good_tar = make_release_tarball(&tmp.path().join("good"), &asset_name, "9.9.9");
    let good_sha = sha256_hex(&good_tar);
    let good_sha_body = format!("{good_sha}  {asset_name}\n");

    let bad_tar = make_release_tarball(&tmp.path().join("bad"), &asset_name, "0.0.0-evil");
    let tamper = Arc::new(AtomicBool::new(false));
    let saw_auth_header = Arc::new(AtomicBool::new(false));

    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let addr = server.server_addr().to_ip().unwrap();
    let stop = Arc::new(AtomicBool::new(false));

    let srv_w = Arc::clone(&server);
    let stop_w = Arc::clone(&stop);
    let tamper_w = Arc::clone(&tamper);
    let auth_w = Arc::clone(&saw_auth_header);
    let good_tar_w = good_tar.clone();
    let bad_tar_w = bad_tar.clone();
    let asset_path = format!("/releases/download/{tag}/{asset_name}");
    let sha_path = format!("/releases/download/{tag}/{sha_name}");

    let handle = thread::spawn(move || {
        while !stop_w.load(Ordering::Acquire) {
            let req = match srv_w.recv_timeout(Duration::from_millis(25)) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => break,
            };
            if req.headers().iter().any(|h| h.field.equiv("Authorization")) {
                auth_w.store(true, Ordering::Release);
            }
            if *req.method() != Method::Get {
                let _ = req.respond(Response::empty(StatusCode(405)));
                continue;
            }
            let url = req.url().to_owned();
            if url == "/releases/latest" {
                let loc = format!("http://{addr}/releases/tag/{tag}");
                let resp = Response::empty(StatusCode(302))
                    .with_header(Header::from_bytes("Location", loc).unwrap());
                let _ = req.respond(resp);
            } else if url == sha_path {
                let _ = req.respond(Response::from_data(good_sha_body.as_bytes()));
            } else if url == asset_path {
                let data = if tamper_w.load(Ordering::Acquire) {
                    bad_tar_w.clone()
                } else {
                    good_tar_w.clone()
                };
                let _ = req.respond(Response::from_data(data));
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });

    let base_url = format!("http://{addr}/releases");
    let install_dir = tmp.path().join("bin");
    let xdg_data = tmp.path().join("xdg_data");
    fs::create_dir_all(&install_dir).unwrap();
    let installed_bin = install_dir.join("mud");
    fs::write(&installed_bin, "#!/bin/sh\necho \"mud 0.1.0-old\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&installed_bin).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&installed_bin, perms).unwrap();
    }

    // 1. --check --json reports update available.
    let chk = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .env("GITHUB_TOKEN", "should_never_leave_github_hosts")
        .args([
            "upgrade",
            "--check",
            "--json",
            "--release-base-url",
            &base_url,
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        chk.status.success(),
        "{}",
        String::from_utf8_lossy(&chk.stderr)
    );
    let chk_v: Value = serde_json::from_slice(&chk.stdout).unwrap();
    assert_eq!(chk_v["available"], true);
    assert_eq!(chk_v["target_version"], tag);

    // 2. Tampered archive is rejected with E_CHECKSUM_MISMATCH and leaves existing binary intact.
    tamper.store(true, Ordering::Release);
    let bad = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .env("GITHUB_TOKEN", "should_never_leave_github_hosts")
        .args([
            "--agent",
            "upgrade",
            "--release-base-url",
            &base_url,
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let bad_err: Value = serde_json::from_str(String::from_utf8_lossy(&bad.stderr).trim()).unwrap();
    assert_eq!(bad_err["schema"], "mud.error@v1");
    assert_eq!(bad_err["code"], "E_CHECKSUM_MISMATCH");
    assert_eq!(bad_err["category"], "integrity");
    assert!(
        !xdg_data.join("mudroom/install.json").exists(),
        "failed SHA-256 check must not write install.json"
    );
    let still_old = Command::new(&installed_bin)
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&still_old.stdout).trim(),
        "mud 0.1.0-old"
    );

    // 3. Valid release archive installs atomically, saves .mud.lkg, and writes install.json.
    tamper.store(false, Ordering::Release);
    let up = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .env("GITHUB_TOKEN", "should_never_leave_github_hosts")
        .args([
            "upgrade",
            "--release",
            "--json",
            "--release-base-url",
            &base_url,
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "{}",
        String::from_utf8_lossy(&up.stderr)
    );
    let up_v: Value = serde_json::from_slice(&up.stdout).unwrap();
    assert_eq!(up_v["ok"], true);
    assert_eq!(up_v["changed"], true);
    assert_eq!(up_v["target_version"], tag);
    assert_eq!(up_v["sha256"], good_sha);

    let now_new = Command::new(&installed_bin)
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&now_new.stdout).trim(), "mud 9.9.9");
    let lkg_ver = Command::new(install_dir.join(".mud.lkg"))
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&lkg_ver.stdout).trim(),
        "mud 0.1.0-old"
    );

    let receipt: Value =
        serde_json::from_str(&fs::read_to_string(xdg_data.join("mudroom/install.json")).unwrap())
            .unwrap();
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["channel"], "release");
    assert_eq!(receipt["version"], tag);

    // 4. --status --json reflects receipt + LKG backup.
    let st = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--status",
            "--json",
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(st.status.success());
    let st_v: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(st_v["lkg_exists"], true);
    assert_eq!(st_v["active_channel"], "release");
    assert_eq!(st_v["receipt"]["version"], tag);

    // 5. --rollback restores .mud.lkg onto mud.
    let rb = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--rollback",
            "--json",
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        rb.status.success(),
        "{}",
        String::from_utf8_lossy(&rb.stderr)
    );
    let rb_v: Value = serde_json::from_slice(&rb.stdout).unwrap();
    assert_eq!(rb_v["action"], "rollback");
    assert_eq!(rb_v["changed"], true);
    let restored = Command::new(&installed_bin)
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&restored.stdout).trim(),
        "mud 0.1.0-old"
    );

    stop.store(true, Ordering::Release);
    server.unblock();
    handle.join().unwrap();

    assert!(
        !saw_auth_header.load(Ordering::Acquire),
        "GITHUB_TOKEN must NEVER be sent to non-GitHub release base URLs"
    );
}

#[test]
fn upgrade_head_check_and_dry_run_against_local_git_repo() {
    let tmp = TempDir::new().unwrap();
    let remote_repo = tmp.path().join("remote-repo");
    fs::create_dir_all(&remote_repo).unwrap();
    fs::write(remote_repo.join("README.md"), "# mudroom\n").unwrap();

    let git_init = |args: &[&str]| {
        let st = Command::new("git")
            .current_dir(&remote_repo)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    git_init(&["init", "-q"]);
    git_init(&["config", "user.name", "Test"]);
    git_init(&["config", "user.email", "test@example.com"]);
    git_init(&["add", "README.md"]);
    git_init(&["commit", "-q", "-m", "init"]);

    let sha_out = Command::new("git")
        .current_dir(&remote_repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let head_sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_owned();

    let git_url = format!("file://{}", remote_repo.display());
    let xdg_data = tmp.path().join("xdg_data");
    let src_dir = tmp.path().join("managed-src");
    let install_dir = tmp.path().join("bin");

    // 1. --head --check --json detects HEAD commit without cloning.
    let chk = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--head",
            "--check",
            "--json",
            "--git-url",
            &git_url,
            "--src-dir",
            src_dir.to_str().unwrap(),
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        chk.status.success(),
        "{}",
        String::from_utf8_lossy(&chk.stderr)
    );
    let chk_v: Value = serde_json::from_slice(&chk.stdout).unwrap();
    assert_eq!(chk_v["channel"], "head");
    assert_eq!(chk_v["available"], true);
    assert_eq!(chk_v["target_commit"], head_sha);
    assert!(!src_dir.exists(), "--check must not clone managed src_dir");

    // 2. --head --dry-run --json resolves HEAD commit without cloning or building.
    let dry = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--head",
            "--dry-run",
            "--json",
            "--git-url",
            &git_url,
            "--src-dir",
            src_dir.to_str().unwrap(),
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_v: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_v["channel"], "head");
    assert_eq!(dry_v["dry_run"], true);
    assert_eq!(dry_v["commit"], head_sha);
    assert!(
        !src_dir.exists(),
        "--dry-run must not clone managed src_dir"
    );

    // 3. Existing head receipt makes bare `mud upgrade --status --json` default to `head` channel.
    fs::create_dir_all(xdg_data.join("mudroom")).unwrap();
    fs::write(
        xdg_data.join("mudroom/install.json"),
        serde_json::json!({
            "schema_version": 1,
            "channel": "head",
            "version": "0.1.0",
            "commit": head_sha,
            "install_dir": install_dir,
            "src_dir": src_dir,
            "updated_at": "2026-12-30T00:00:00Z"
        })
        .to_string(),
    )
    .unwrap();
    let st = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--status",
            "--json",
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(st.status.success());
    let st_v: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(st_v["active_channel"], "head");

    // Missing target binary reports available=true even when receipt commit matches HEAD.
    let missing_chk = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--check",
            "--json",
            "--git-url",
            &git_url,
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(missing_chk.status.success());
    let missing_v: Value = serde_json::from_slice(&missing_chk.stdout).unwrap();
    assert_eq!(missing_v["available"], true);

    fs::create_dir_all(&install_dir).unwrap();
    fs::write(install_dir.join("mud"), "#!/bin/sh\necho \"mud 0.1.0\"\n").unwrap();

    let bare_chk = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--check",
            "--json",
            "--git-url",
            &git_url,
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        bare_chk.status.success(),
        "{}",
        String::from_utf8_lossy(&bare_chk.stderr)
    );
    let bare_v: Value = serde_json::from_slice(&bare_chk.stdout).unwrap();
    assert_eq!(bare_v["channel"], "head");
    assert_eq!(bare_v["available"], false);

    // 4. Even when `src_dir` is cloned at `HEAD` and `target_bin` exists, `commit: None`
    // (e.g. post-rollback) or `channel: "release"` must still report `available: true` for `--head --check`.
    let clone_ok = Command::new("git")
        .args(["clone", "-q", &git_url])
        .arg(&src_dir)
        .status()
        .unwrap();
    assert!(clone_ok.success());
    fs::write(
        xdg_data.join("mudroom/install.json"),
        serde_json::json!({
            "schema_version": 1,
            "channel": "head",
            "version": "0.1.0",
            "commit": null,
            "install_dir": install_dir,
            "src_dir": src_dir,
            "updated_at": "2026-12-30T00:00:00Z"
        })
        .to_string(),
    )
    .unwrap();
    let post_rb_chk = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--head",
            "--check",
            "--json",
            "--git-url",
            &git_url,
            "--src-dir",
            src_dir.to_str().unwrap(),
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(post_rb_chk.status.success());
    let post_rb_v: Value = serde_json::from_slice(&post_rb_chk.stdout).unwrap();
    assert_eq!(post_rb_v["available"], true);
}

#[test]
fn upgrade_non_tag_redirect_uses_sha256sums_and_rollback_handles_corrupt_receipt() {
    let tmp = TempDir::new().unwrap();
    let target = current_target_triple();
    let asset = format!("mud-v2.3.4-{target}.tar.gz");
    let sums = format!("{}  {asset}\n", "b".repeat(64));

    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let addr = server.server_addr().to_ip().unwrap();
    let stop = Arc::new(AtomicBool::new(false));

    let srv_w = Arc::clone(&server);
    let stop_w = Arc::clone(&stop);
    let sums_w = sums.clone();
    let handle = thread::spawn(move || {
        while !stop_w.load(Ordering::Acquire) {
            let req = match srv_w.recv_timeout(Duration::from_millis(25)) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => break,
            };
            let url = req.url().to_owned();
            if url == "/releases/latest" {
                let loc = format!("http://{addr}/releases");
                let resp = Response::empty(StatusCode(302))
                    .with_header(Header::from_bytes("Location", loc).unwrap());
                let _ = req.respond(resp);
            } else if url == "/releases" {
                let _ = req.respond(Response::from_data("<html>not json</html>"));
            } else if url == "/releases/latest/download/SHA256SUMS" {
                let _ = req.respond(Response::from_data(sums_w.as_bytes()));
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });

    let base_url = format!("http://{addr}/releases");
    let xdg_data = tmp.path().join("xdg_data");
    let install_dir = tmp.path().join("bin");
    fs::create_dir_all(&install_dir).unwrap();
    fs::create_dir_all(xdg_data.join("mudroom")).unwrap();

    // Non-/tag/ redirect (/releases/latest -> /releases) must NOT yield "vreleases";
    // it falls through to SHA256SUMS and resolves "v2.3.4".
    let chk = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--check",
            "--json",
            "--release-base-url",
            &base_url,
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        chk.status.success(),
        "{}",
        String::from_utf8_lossy(&chk.stderr)
    );
    let chk_v: Value = serde_json::from_slice(&chk.stdout).unwrap();
    assert_eq!(chk_v["target_version"], "v2.3.4");

    // 404 on explicit tag must map to NOT_FOUND, not E_CHECKSUM_MISMATCH.
    let not_found = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "--agent",
            "upgrade",
            "--version",
            "v9.8.7",
            "--release-base-url",
            &base_url,
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!not_found.status.success());
    let nf_v: Value =
        serde_json::from_str(String::from_utf8_lossy(&not_found.stderr).trim()).unwrap();
    assert_eq!(nf_v["code"], "NOT_FOUND");

    // Corrupt install.json must NOT block --rollback.
    fs::write(xdg_data.join("mudroom/install.json"), "{corrupt json").unwrap();
    let lkg = install_dir.join(".mud.lkg");
    fs::write(&lkg, "#!/bin/sh\necho \"mud 0.1.0-lkg\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&lkg).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&lkg, perms).unwrap();
    }
    let rb = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--rollback",
            "--json",
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        rb.status.success(),
        "{}",
        String::from_utf8_lossy(&rb.stderr)
    );
    let rb_v: Value = serde_json::from_slice(&rb.stdout).unwrap();
    assert_eq!(rb_v["target_version"], "0.1.0-lkg");

    stop.store(true, Ordering::Release);
    server.unblock();
    handle.join().unwrap();
}
