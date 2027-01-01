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
    let web_dir = tmp.path().join("share/mudroom/web");
    fs::create_dir_all(web_dir.join("src")).unwrap();
    fs::write(web_dir.join("index.html"), "<html>ok</html>").unwrap();
    fs::write(web_dir.join("src/app.js"), "export {};\n").unwrap();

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

#[cfg(unix)]
#[test]
fn upgrade_repairs_missing_web_bundle_retires_legacy_pwa_and_warns_on_running_ui_and_path_shadow() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;
    use tiny_http::{Header, Response, Server, StatusCode};

    let tmp = TempDir::new().unwrap();
    let target = current_target_triple();
    let tag = "v9.9.9";
    let pkg_name = format!("mud-{tag}-{target}");
    let pkg_root = tmp.path().join("pkg").join(&pkg_name);
    fs::create_dir_all(pkg_root.join("bin")).unwrap();
    fs::create_dir_all(pkg_root.join("share/mudroom/web/src/views")).unwrap();

    // Use a tiny canary script inside the tarball so gzip stays fast; we test real `mud ui --web`
    // against `prefix/share/mudroom/web` before and after via `CARGO_BIN_EXE_mud`.
    let bin_path = pkg_root.join("bin/mud");
    fs::write(&bin_path, "#!/bin/sh\necho 'mud 9.9.9'\n").unwrap();
    let mut perms = fs::metadata(&bin_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&bin_path, perms).unwrap();

    fs::write(
        pkg_root.join("share/mudroom/web/index.html"),
        "<!doctype html><html><body>New Web UI</body></html>\n",
    )
    .unwrap();
    fs::write(
        pkg_root.join("share/mudroom/web/src/app.js"),
        "export const ui = 'new-ai';\n",
    )
    .unwrap();
    fs::write(
        pkg_root.join("share/mudroom/web/src/views/ai.js"),
        "export const title = 'AI Workflows (⌘K)';\n",
    )
    .unwrap();
    fs::write(
        pkg_root.join("share/mudroom/web/sw.js"),
        "const CACHE_NAME = 'mudroom-web-shell-deadbeef01234567';\n",
    )
    .unwrap();

    let asset_name = format!("{pkg_name}.tar.gz");
    let archive_path = tmp.path().join(&asset_name);
    let tar_st = Command::new("tar")
        .args(["-czf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(tmp.path().join("pkg"))
        .arg(&pkg_name)
        .status()
        .unwrap();
    assert!(tar_st.success());
    let archive_bytes = fs::read(&archive_path).unwrap();
    let mut hasher = sha2::Sha256::new();
    hasher.update(&archive_bytes);
    let good_sha: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let sha_line = format!("{good_sha}  {asset_name}\n");

    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let addr = server.server_addr().to_ip().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let srv_w = Arc::clone(&server);
    let stop_w = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_w.load(Ordering::Acquire) {
            let req = match srv_w.recv_timeout(Duration::from_millis(25)) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => break,
            };
            let url = req.url().to_owned();
            if url == "/releases/latest" {
                let loc = format!("http://{addr}/releases/tag/{tag}");
                let _ = req.respond(
                    Response::empty(StatusCode(302))
                        .with_header(Header::from_bytes("Location", loc).unwrap()),
                );
            } else if url == format!("/releases/download/{tag}/{asset_name}.sha256") {
                let _ = req.respond(Response::from_data(sha_line.as_bytes()));
            } else if url == format!("/releases/download/{tag}/{asset_name}") {
                let _ = req.respond(Response::from_data(archive_bytes.clone()));
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });

    let base_url = format!("http://{addr}/releases");
    let xdg_data = tmp.path().join("xdg_data");
    let prefix = tmp.path().join("prefix");
    let install_dir = prefix.join("bin");
    let legacy_pwa = prefix.join("share/mudroom/pwa");
    let shadow_dir = tmp.path().join("shadow_bin");
    fs::create_dir_all(&install_dir).unwrap();
    fs::create_dir_all(&legacy_pwa).unwrap();
    fs::create_dir_all(&shadow_dir).unwrap();
    fs::create_dir_all(xdg_data.join("mudroom")).unwrap();

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // Simulate legacy v0.1.43->v0.1.147 state: receipt says v9.9.9 and bin/mud exists,
    // but share/mudroom/web is missing and stale share/mudroom/pwa remains on disk.
    let installed_bin = install_dir.join("mud");
    fs::write(&installed_bin, "#!/bin/sh\necho 'mud 9.9.9'\n").unwrap();
    let mut inst_perms = fs::metadata(&installed_bin).unwrap().permissions();
    inst_perms.set_mode(0o755);
    fs::set_permissions(&installed_bin, inst_perms).unwrap();
    fs::write(legacy_pwa.join("index.html"), "<html>Old WASM PWA</html>").unwrap();
    fs::write(legacy_pwa.join("mudroom_ui_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
    fs::write(
        xdg_data.join("mudroom/install.json"),
        serde_json::json!({
            "schema_version": 1,
            "channel": "release",
            "version": tag,
            "commit": null,
            "install_dir": install_dir,
            "src_dir": null,
            "updated_at": "2027-01-01T00:00:00Z"
        })
        .to_string(),
    )
    .unwrap();

    // Simulate an earlier shadowed `mud` binary in PATH and a live running `mud ui --web`.
    let shadow_bin = shadow_dir.join("mud");
    fs::write(&shadow_bin, "#!/bin/sh\necho 'mud 0.0.1-shadow'\n").unwrap();
    let mut sp = fs::metadata(&shadow_bin).unwrap().permissions();
    sp.set_mode(0o755);
    fs::set_permissions(&shadow_bin, sp).unwrap();

    let mut live_ui = KillOnDrop(
        mud_bin()
            .env("XDG_DATA_HOME", &xdg_data)
            .args(["ui", "--web", "--no-config", "--port", "0", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let live_out = live_ui.0.stdout.take().unwrap();
    let mut live_reader = BufReader::new(live_out);
    let mut live_line = String::new();
    live_reader.read_line(&mut live_line).unwrap();
    assert!(live_line.contains("\"url\""), "{live_line}");
    assert!(
        xdg_data.join("mudroom/ui-web.json").is_file(),
        "mud ui --web must write ui-web.json while running"
    );

    let path_with_shadow = format!(
        "{}:{}:{}",
        shadow_dir.display(),
        install_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 0. `--check` reports available=true while share/mudroom/web is missing.
    let chk_missing = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--release",
            "--check",
            "--json",
            "--release-base-url",
            &base_url,
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(chk_missing.status.success());
    let chk_missing_v: Value = serde_json::from_slice(&chk_missing.stdout).unwrap();
    assert_eq!(chk_missing_v["available"], true, "{chk_missing_v}");

    // 1. Even with matching binary/receipt version, missing share/mudroom/web triggers repair!
    let up = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .env("PATH", &path_with_shadow)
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
    assert_eq!(up_v["changed"], true, "{up_v}");
    assert!(prefix.join("share/mudroom/web/src/views/ai.js").is_file());
    assert!(!legacy_pwa.exists(), "legacy pwa dir must be retired");
    assert!(
        prefix
            .join("share/mudroom/.pwa.lkg/mudroom_ui_bg.wasm")
            .is_file()
    );

    let warnings = up_v["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .is_some_and(|s| s.contains("mud ui --web is currently running"))),
        "expected running mud ui --web warning in {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains("precedes"))),
        "expected PATH shadow warning in {warnings:?}"
    );

    // Stop the running UI server (SIGKILL leaves stale ui-web.json, which `up2` must clean up).
    drop(live_ui);

    // 2. Now that share/mudroom/web is installed and receipt matches, repeat upgrade short-circuits
    // and cleans up the dead PID's stale ui-web.json without emitting a running-UI warning.
    let up2 = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .env("PATH", format!("{}:/usr/bin:/bin", install_dir.display()))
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
    assert!(up2.status.success());
    let up2_v: Value = serde_json::from_slice(&up2.stdout).unwrap();
    assert_eq!(up2_v["changed"], false, "{up2_v}");
    assert!(
        up2_v.get("warnings").is_none(),
        "stale dead-PID ui-web.json must not emit running warning: {up2_v}"
    );
    assert!(
        !xdg_data.join("mudroom/ui-web.json").exists(),
        "stale dead-PID ui-web.json must be removed"
    );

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
    assert_eq!(st_v["web_bundle_exists"], true, "{st_v}");

    // 3. Restarting `mud ui --web` now serves the upgraded web/ bundle instead of legacy pwa/
    // and ignores any repo CARGO_MANIFEST_DIR fallback.
    let staged_new_bin = install_dir.join(".mud.new.tmp");
    fs::copy(env!("CARGO_BIN_EXE_mud"), &staged_new_bin).unwrap();
    fs::rename(&staged_new_bin, &installed_bin).unwrap();
    let mut new_ui = KillOnDrop({
        let mut attempts = 0;
        loop {
            match Command::new(&installed_bin)
                .env("XDG_DATA_HOME", &xdg_data)
                .env_remove("MUDROOM_PWA_DIR")
                .env_remove("MUDROOM_WEB_DIR")
                .args(["ui", "--web", "--no-config", "--port", "0", "--json"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(c) => break c,
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 20 => {
                    attempts += 1;
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("spawn upgraded mud ui --web failed: {e}"),
            }
        }
    });
    let new_out = new_ui.0.stdout.take().unwrap();
    let mut new_reader = BufReader::new(new_out);
    let mut new_line = String::new();
    new_reader.read_line(&mut new_line).unwrap();
    let boot: Value = serde_json::from_str(&new_line).unwrap();
    assert_eq!(
        fs::canonicalize(boot["pwa_dir"].as_str().unwrap()).unwrap(),
        fs::canonicalize(prefix.join("share/mudroom/web")).unwrap()
    );
    let ui_url = boot["url"].as_str().unwrap().trim_end_matches('/');
    let mut ai_resp = ureq::get(&format!("{ui_url}/src/views/ai.js"))
        .call()
        .unwrap();
    assert_eq!(ai_resp.status().as_u16(), 200);
    assert_eq!(
        ai_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache, no-store, must-revalidate")
    );
    let ai_body = ai_resp.body_mut().read_to_string().unwrap();
    assert_eq!(ai_body, "export const title = 'AI Workflows (⌘K)';\n");

    drop(new_ui);
    stop.store(true, Ordering::Release);
    server.unblock();
    handle.join().unwrap();
}

#[test]
fn cli_binary_stamps_non_zero_git_version_when_built_in_repo() {
    let out = mud_bin().arg("--version").output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    assert!(
        text.starts_with("mud "),
        "expected `mud <version>`, got: {text}"
    );
    let ver = text.strip_prefix("mud ").unwrap().trim();
    assert_ne!(
        ver, "0.1.0",
        "compiled mud binary must not stamp bare 0.1.0 inside git repo: {text}"
    );
    if std::env::var("MUDROOM_RELEASE_VERSION")
        .ok()
        .is_none_or(|v| v.trim().is_empty())
    {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        if let Ok(head_out) = Command::new("git")
            .current_dir(&repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            && head_out.status.success()
        {
            let full_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_owned();
            let expected_suffix = format!("+g{}", &full_sha[..full_sha.len().min(7)]);
            assert!(
                ver.ends_with(&expected_suffix),
                "expected built mud version `{ver}` to end with `{expected_suffix}` (stale build.rs cache?)"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn upgrade_reports_target_binary_version_and_head_stamps_release_version() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let target = current_target_triple();
    let tag = "v0.1.151";
    let pkg_name = format!("mud-{tag}-{target}");
    let archive_name = format!("{pkg_name}.tar.gz");
    let archive_bytes = make_release_tarball(tmp.path(), &archive_name, "0.1.151");
    let good_sha = sha256_hex(&archive_bytes);
    let sha_line = format!("{good_sha}  {archive_name}\n");

    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let addr = server.server_addr().to_ip().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let srv_w = Arc::clone(&server);
    let stop_w = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_w.load(Ordering::Acquire) {
            let req = match srv_w.recv_timeout(Duration::from_millis(25)) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => break,
            };
            let url = req.url().to_owned();
            if url == "/releases/latest" {
                let loc = format!("http://{addr}/releases/tag/{tag}");
                let _ = req.respond(
                    Response::empty(StatusCode(302))
                        .with_header(Header::from_bytes("Location", loc).unwrap()),
                );
            } else if url == format!("/releases/download/{tag}/{archive_name}.sha256") {
                let _ = req.respond(Response::from_data(sha_line.as_bytes()));
            } else if url == format!("/releases/download/{tag}/{archive_name}") {
                let _ = req.respond(Response::from_data(archive_bytes.clone()));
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

    // 1. Fresh --dir without binary reports current_version = "none".
    let fresh_chk = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--release",
            "--check",
            "--json",
            "--release-base-url",
            &base_url,
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(fresh_chk.status.success());
    let fresh_v: Value = serde_json::from_slice(&fresh_chk.stdout).unwrap();
    assert_eq!(fresh_v["current_version"], "none");
    assert_eq!(fresh_v["target_version"], tag);

    // 2. Existing 0.1.0 binary with stale v0.1.151 receipt (even with a valid web bundle) is NOT
    // treated as up-to-date and prints 0.1.0 -> v0.1.151.
    let web_dir = tmp.path().join("share/mudroom/web");
    fs::create_dir_all(web_dir.join("src")).unwrap();
    fs::write(web_dir.join("index.html"), "<html>ok</html>").unwrap();
    fs::write(web_dir.join("src/app.js"), "export {};\n").unwrap();
    let installed_bin = install_dir.join("mud");
    fs::write(&installed_bin, "#!/bin/sh\necho 'mud 0.1.0'\n").unwrap();
    let mut perms = fs::metadata(&installed_bin).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&installed_bin, perms).unwrap();
    fs::write(
        xdg_data.join("mudroom/install.json"),
        serde_json::json!({
            "schema_version": 1,
            "channel": "release",
            "version": tag,
            "commit": null,
            "install_dir": install_dir,
            "src_dir": null,
            "updated_at": "2027-01-01T00:00:00Z"
        })
        .to_string(),
    )
    .unwrap();

    let up_rel = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .args([
            "upgrade",
            "--release",
            "--release-base-url",
            &base_url,
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        up_rel.status.success(),
        "{}",
        String::from_utf8_lossy(&up_rel.stderr)
    );
    let up_rel_out = String::from_utf8_lossy(&up_rel.stdout);
    assert!(
        up_rel_out.contains("0.1.0") && up_rel_out.contains(tag),
        "expected `0.1.0 -> {tag}` in:\n{up_rel_out}"
    );
    let new_ver = Command::new(&installed_bin)
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&new_ver.stdout).trim(),
        "mud 0.1.151"
    );

    // 3. `mud upgrade --head` passes MUDROOM_RELEASE_VERSION=0.1.<count>+g<sha> to cargo and never prints 0.1.0 -> 0.1.0.
    let remote_repo = tmp.path().join("remote-repo");
    fs::create_dir_all(&remote_repo).unwrap();
    fs::write(
        remote_repo.join("Cargo.toml"),
        "[workspace.package]\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let git_in = |dir: &Path, args: &[&str]| {
        let st = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    git_in(&remote_repo, &["init", "-q"]);
    git_in(&remote_repo, &["config", "user.name", "Test"]);
    git_in(&remote_repo, &["config", "user.email", "test@example.com"]);
    git_in(&remote_repo, &["add", "Cargo.toml"]);
    git_in(&remote_repo, &["commit", "-q", "-m", "c1"]);
    fs::write(remote_repo.join("README.md"), "# mud\n").unwrap();
    git_in(&remote_repo, &["add", "README.md"]);
    git_in(&remote_repo, &["commit", "-q", "-m", "c2"]);

    let sha_out = Command::new("git")
        .current_dir(&remote_repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let head_sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_owned();
    let expected_head_ver = format!("0.1.2+g{}", &head_sha[..7]);

    let cargo_shim_dir = tmp.path().join("cargo_shim");
    fs::create_dir_all(&cargo_shim_dir).unwrap();
    let cargo_shim = cargo_shim_dir.join("cargo");
    fs::write(
        &cargo_shim,
        "#!/bin/sh\nset -eu\nif [ \"${1:-}\" = \"build\" ]; then\n  [ -n \"${MUDROOM_RELEASE_VERSION:-}\" ] || { echo 'missing MUDROOM_RELEASE_VERSION' >&2; exit 1; }\n  mkdir -p target/release\n  printf '#!/bin/sh\\necho \"mud %s\"\\n' \"${MUDROOM_RELEASE_VERSION}\" > target/release/mud\n  chmod 0755 target/release/mud\n  exit 0\nfi\nexit 0\n",
    )
    .unwrap();
    let mut cp = fs::metadata(&cargo_shim).unwrap().permissions();
    cp.set_mode(0o755);
    fs::set_permissions(&cargo_shim, cp).unwrap();

    // Reset installed binary back to 0.1.0 before running --head upgrade.
    fs::write(&installed_bin, "#!/bin/sh\necho 'mud 0.1.0'\n").unwrap();
    let src_dir = tmp.path().join("head-src");
    let git_url = format!("file://{}", remote_repo.display());
    let up_head = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .env("CARGO", &cargo_shim)
        .env_remove("CARGO_TARGET_DIR")
        .args([
            "upgrade",
            "--head",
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
        up_head.status.success(),
        "{}",
        String::from_utf8_lossy(&up_head.stderr)
    );
    let up_head_out = String::from_utf8_lossy(&up_head.stdout);
    assert!(
        up_head_out.contains("0.1.0") && up_head_out.contains(&expected_head_ver),
        "expected `0.1.0 -> {expected_head_ver}` in:\n{up_head_out}"
    );
    let head_rcpt: Value =
        serde_json::from_str(&fs::read_to_string(xdg_data.join("mudroom/install.json")).unwrap())
            .unwrap();
    assert_eq!(head_rcpt["version"], expected_head_ver);

    // Re-running --head --force on the same commit must say `reinstalled` (never `ver -> ver`).
    let up_head_re = mud_bin()
        .env("XDG_DATA_HOME", &xdg_data)
        .env("CARGO", &cargo_shim)
        .env_remove("CARGO_TARGET_DIR")
        .args([
            "upgrade",
            "--head",
            "--force",
            "--git-url",
            &git_url,
            "--src-dir",
            src_dir.to_str().unwrap(),
            "--dir",
            install_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(up_head_re.status.success());
    let up_head_re_out = String::from_utf8_lossy(&up_head_re.stdout);
    assert!(
        up_head_re_out.contains("reinstalled") && up_head_re_out.contains(&expected_head_ver),
        "expected `reinstalled mud {expected_head_ver}` in:\n{up_head_re_out}"
    );

    stop.store(true, Ordering::Release);
    server.unblock();
    handle.join().unwrap();
}
