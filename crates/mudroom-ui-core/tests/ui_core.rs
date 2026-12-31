#![cfg(not(target_arch = "wasm32"))]

use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use libimg_core::ImgResult;
use libimg_io::ByteSource;
use mudroom_core::{
    CloudConfig, CollisionPolicy, EndpointScheme, EndpointUri, EntryMeta, NasConfig, RelPath,
    ResourcePreset, TransferMode, TransferPlan,
};
use mudroom_io::{ListingResult, OpenedStream, SourceEndpoint, open_dest_with};
use mudroom_ui_core::{
    BackendEvent, DoctorRequest, EndpointHealthStatus, EnvVarPresence, LaneStatus, LayoutMode,
    LocalBackend, MOBILE_BREAKPOINT_PX, PlanRowAction, PreviewBackend, TOUCH_TARGET_MIN_PX,
    TransferBackendRequest, TransferRunState, TransportUiBackend, UiState,
    check_endpoint_credential_isolation, evaluate_doctor_with_lookup,
};
use tempfile::TempDir;

#[test]
fn layout_breakpoint_switches_desktop_and_compact_mobile() {
    assert_eq!(
        LayoutMode::from_viewport_width(390.0),
        LayoutMode::CompactMobile
    );
    assert_eq!(
        LayoutMode::from_viewport_width(MOBILE_BREAKPOINT_PX - 0.1),
        LayoutMode::CompactMobile
    );
    assert_eq!(
        LayoutMode::from_viewport_width(MOBILE_BREAKPOINT_PX),
        LayoutMode::Desktop
    );
    assert_eq!(LayoutMode::from_viewport_width(1440.0), LayoutMode::Desktop);
    assert_eq!(
        LayoutMode::from_viewport_width(f32::NAN),
        LayoutMode::Desktop
    );

    assert!(LayoutMode::CompactMobile.is_compact());
    assert_eq!(LayoutMode::CompactMobile.grid_columns(), 1);
    assert!(LayoutMode::CompactMobile.button_min_height() >= TOUCH_TARGET_MIN_PX);
    assert!(!LayoutMode::Desktop.is_compact());
    assert_eq!(LayoutMode::Desktop.grid_columns(), 2);
}

#[test]
fn live_plan_preview_validates_all_11_schemes_and_updates_at_zero_ms() {
    let backend = PreviewBackend::new();
    let mut state = UiState::new(&backend);
    assert!(state.route.source_input.is_empty());
    assert!(state.route.dest_inputs.is_empty());
    state.set_source("file:///tmp/test-card".to_owned());
    state.add_destination("file:///tmp/test-raw".to_owned());

    assert!(state.validation.is_valid());
    assert_eq!(state.preview.planned_count, 3);
    assert_eq!(state.preview.ignored_count, 1);

    let all_schemes = [
        "file:///Volumes/Archive/Raw",
        "http://nas.local:8080/raw",
        "https://cdn.example.com/raw",
        "smb://nas.local/photos",
        "sftp://alice@nas.local/photos",
        "s3://bucket/prefix",
        "gs://bucket/prefix",
        "az://account/container/prefix",
        "gdrive://my-drive/Raw",
        "dropbox://root/Raw",
        "box://0/Raw",
        "onedrive://me/Raw",
    ];
    state.route.dest_inputs = all_schemes.iter().map(|s| (*s).to_owned()).collect();
    state.recompute_live_preview();
    assert!(state.validation.is_valid());
    assert_eq!(state.validation.destinations.len(), all_schemes.len());

    // Changing template immediately updates resolved destinations without backend calls.
    state.set_template("{blake3_8}/{stem}.{ext_lower}".to_owned());
    assert!(state.preview.error.is_none());
    let first_transfer = state
        .preview
        .rows
        .iter()
        .find(|r| r.action == PlanRowAction::Transfer)
        .expect("transfer row");
    assert!(first_transfer.hash_pending);
    assert!(
        first_transfer.resolved_dests[0]
            .dest_key
            .as_str()
            .starts_with("00000000/")
    );

    // Changing ignore glob moves previously ignored .THM into planned transfers.
    state.set_ignore(String::new());
    assert_eq!(state.preview.ignored_count, 0);
    assert_eq!(state.preview.planned_count, 4);

    // Collision policy and throttle validation.
    state.set_collision(CollisionPolicy::AutoSuffix);
    assert!(state.validation.is_valid());
    state.set_max_mbps("50MB/s".to_owned());
    state.set_max_iops("500".to_owned());
    assert_eq!(state.validation.max_mbps, Ok(Some(50)));
    assert_eq!(state.validation.max_iops, Ok(Some(500)));
    assert!(state.validation.is_valid());

    // Invalid template surfaces clear error without panicking.
    state.set_template("/absolute/bad/{unknown}".to_owned());
    assert!(state.validation.template_error.is_some());
    assert!(state.preview.error.is_some());
}

#[test]
fn doctor_never_leaks_secret_values_and_checks_auth_accurately() {
    let req = DoctorRequest {
        source: "sftp://alice:super-secret-value@nas.local/raw".to_owned(),
        destinations: vec![
            "s3://bucket/prefix".to_owned(),
            "gdrive://my-drive/Photos".to_owned(),
            "smb://alice@nas.local/photos".to_owned(),
            "invalid-uri".to_owned(),
        ],
        bearer_token_env: Some("MUDROOM_HTTP_TOKEN".to_owned()),
        ..Default::default()
    };

    // Partial OAuth2 (only client_id_env set) must NOT mark gdrive Ready.
    let summary = evaluate_doctor_with_lookup(&req, |name| {
        if matches!(
            name,
            "AWS_ACCESS_KEY_ID" | "AWS_SECRET_ACCESS_KEY" | "MUDROOM_GDRIVE_CLIENT_ID"
        ) {
            EnvVarPresence::Set
        } else {
            EnvVarPresence::Unset
        }
    });

    assert_eq!(summary.total_count, 5);
    assert_eq!(summary.ready_count, 1); // only s3://
    assert_eq!(
        summary.endpoints[0].status,
        EndpointHealthStatus::InvalidUri
    );
    assert!(summary.endpoints[0].uri.contains("alice:***@nas.local"));
    assert_eq!(summary.endpoints[1].scheme, Some(EndpointScheme::S3));
    assert_eq!(summary.endpoints[1].status, EndpointHealthStatus::Ready);
    assert_eq!(
        summary.endpoints[2].status,
        EndpointHealthStatus::MissingEnv
    );
    // SMB with URI user and no password_env must warn, never report guest/anonymous.
    assert_eq!(summary.endpoints[3].status, EndpointHealthStatus::Warning);
    assert!(!summary.endpoints[3].detail.contains("Guest"));

    let json = serde_json::to_string(&summary).unwrap();
    assert!(json.contains("AWS_ACCESS_KEY_ID"));
    assert!(json.contains("MUDROOM_GDRIVE_TOKEN"));
    assert!(json.contains("MUDROOM_GDRIVE_REFRESH_TOKEN"));
    assert!(!json.contains("super-secret-value"));

    // Complete default OAuth2 refresh env marks gdrive Ready.
    let oauth_ok = evaluate_doctor_with_lookup(&req, |name| {
        if matches!(
            name,
            "MUDROOM_GDRIVE_CLIENT_ID"
                | "MUDROOM_GDRIVE_CLIENT_SECRET"
                | "MUDROOM_GDRIVE_REFRESH_TOKEN"
        ) {
            EnvVarPresence::Set
        } else {
            EnvVarPresence::Unset
        }
    });
    assert_eq!(oauth_ok.endpoints[2].status, EndpointHealthStatus::Ready);

    // SFTP with key_passphrase_env alone (no key_path, no use_agent, no password_env) is MissingEnv.
    let mut sftp_req = DoctorRequest {
        source: "sftp://alice@nas.local/raw".to_owned(),
        ..Default::default()
    };
    sftp_req.nas.sftp.use_agent = false;
    sftp_req.nas.sftp.key_passphrase_env = Some("CARGO_MANIFEST_DIR".to_owned());
    let sftp_doc = evaluate_doctor_with_lookup(&sftp_req, |_| EnvVarPresence::Set);
    assert_eq!(
        sftp_doc.endpoints[0].status,
        EndpointHealthStatus::MissingEnv
    );

    // LocalBackend::doctor_summary against a real set env var never leaks its value.
    let mut real_req = DoctorRequest {
        source: "file:///tmp/src".to_owned(),
        destinations: vec!["http://example.com/ingest".to_owned()],
        bearer_token_env: Some("CARGO_MANIFEST_DIR".to_owned()),
        ..Default::default()
    };
    real_req.cloud.s3.access_key_env = "CARGO_MANIFEST_DIR".to_owned();
    let backend = LocalBackend::new();
    let real_summary = backend.doctor_summary(&real_req);
    assert_eq!(
        real_summary.endpoints[1].status,
        EndpointHealthStatus::Ready
    );
    assert_eq!(
        real_summary.endpoints[1].env_vars[0].presence,
        EnvVarPresence::Set
    );
    let real_json = serde_json::to_string(&real_summary).unwrap();
    assert!(real_json.contains("CARGO_MANIFEST_DIR"));
    assert!(real_json.contains("\"set\""));
    assert!(!real_json.contains(env!("CARGO_MANIFEST_DIR")));
}

#[test]
fn cross_origin_credential_isolation_rejects_shared_secrets_across_origins() {
    let az1 = EndpointUri::parse("az://acct1/raw").unwrap();
    let az2 = EndpointUri::parse("az://acct2/raw").unwrap();
    let cloud = CloudConfig::default();
    let mut nas = NasConfig::default();

    let err = check_endpoint_credential_isolation(
        &az1,
        std::slice::from_ref(&az2),
        &cloud,
        &nas,
        None,
        |_| false,
    )
    .unwrap_err();
    assert!(err.contains("Azure"));

    // Distinct SFTP origins with shared password_env must fail.
    let sftp1 = EndpointUri::parse("sftp://nas1.local/raw").unwrap();
    let sftp2 = EndpointUri::parse("sftp://nas2.local/raw").unwrap();
    nas.sftp.password_env = Some("SFTP_PW".to_owned());
    let err = check_endpoint_credential_isolation(
        &sftp1,
        std::slice::from_ref(&sftp2),
        &cloud,
        &nas,
        None,
        |_| false,
    )
    .unwrap_err();
    assert!(err.contains("SFTP"));

    // Distinct SMB origins with shared password_env must fail.
    let smb1 = EndpointUri::parse("smb://nas1.local/photos").unwrap();
    let smb2 = EndpointUri::parse("smb://nas2.local/photos").unwrap();
    nas.sftp.password_env = None;
    nas.smb.password_env = Some("SMB_PW".to_owned());
    let err = check_endpoint_credential_isolation(
        &smb1,
        std::slice::from_ref(&smb2),
        &cloud,
        &nas,
        None,
        |_| false,
    )
    .unwrap_err();
    assert!(err.contains("SMB"));

    // Distinct HTTP origins with bearer_token_env must fail.
    let h1 = EndpointUri::parse("https://a.example.com/in").unwrap();
    let h2 = EndpointUri::parse("https://b.example.com/out").unwrap();
    nas.smb.password_env = None;
    let err = check_endpoint_credential_isolation(
        &h1,
        std::slice::from_ref(&h2),
        &cloud,
        &nas,
        Some("HTTP_TOK"),
        |_| false,
    )
    .unwrap_err();
    assert!(err.contains("HTTP"));

    // LocalBackend::start_transfer enforces the guard before spawning (env-independent HTTP check).
    let mut backend = LocalBackend::new();
    let req = TransferBackendRequest {
        source: h1,
        destinations: vec![h2],
        mode: TransferMode::Copy,
        transform: Default::default(),
        transport: ResourcePreset::Balanced.config(),
        cloud,
        nas,
        bearer_token_env: Some("HTTP_TOK".to_owned()),
        db_path: None,
        resume: false,
        entries: None,
    };
    assert!(backend.start_transfer(req).is_err());
}

#[test]
fn scan_and_plan_preserves_fingerprints_for_resume_skip() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src");
    let dst_dir = tmp.path().join("dst");
    let db_path = tmp.path().join("seen.db");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(src_dir.join("IMG_0001.CR3"), vec![7u8; 4096]).unwrap();

    let mut backend = LocalBackend::new();
    let mut state = UiState::new(&backend);
    state.set_source(format!("file://{}", src_dir.display()));
    state.route.dest_inputs = vec![format!("file://{}", dst_dir.display())];
    state.set_template("{stem}.{ext_lower}".to_owned());
    state.route.db_path_input = db_path.to_string_lossy().into_owned();
    state.route.resume = true;

    // 1. Initial transfer records completion in SeenStore.
    state.request_start_transfer(&mut backend);
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.snapshot.state.is_active() && Instant::now() < deadline {
        state.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(state.snapshot.state, TransferRunState::Completed);
    assert_eq!(state.snapshot.files_succeeded, 1);

    // 2. Run Scan & Plan (puts IMG_0001.CR3 in plan.skipped) -> Start Copy must still skip it.
    state.request_plan(&mut backend);
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.snapshot.state.is_active() && Instant::now() < deadline {
        state.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(state.preview.already_completed_count, 1);
    assert_eq!(state.preview.planned_count, 0);
    assert!(
        state.source_entries[0].0.has_fingerprint(),
        "skipped EntryMeta from Scan & Plan must retain fingerprint for Resume"
    );

    state.request_start_transfer(&mut backend);
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.snapshot.state.is_active() && Instant::now() < deadline {
        state.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(state.snapshot.state, TransferRunState::Completed);
    assert_eq!(state.snapshot.files_succeeded, 1);
    assert_eq!(state.snapshot.files_failed, 0);
    assert_eq!(state.snapshot.bytes_read, 0);
    assert_eq!(state.snapshot.telemetry.kernel_copies, 0);
    assert_eq!(state.snapshot.telemetry.streamed_reads, 0);
    assert_eq!(state.snapshot.telemetry.striped_reads, 0);
    assert_eq!(state.snapshot.telemetry.buffered_fallbacks, 0);
}

#[test]
fn cancelling_plan_and_stale_events_never_deadlock_or_corrupt_state() {
    let mut backend = PreviewBackend::new();
    let mut state = UiState::new(&backend);
    state.set_source("file:///Volumes/CardA".to_owned());
    state.route.dest_inputs = vec!["file:///Volumes/DestA".to_owned()];

    state.request_plan(&mut backend);
    let cancelled_job = state.active_job_id.expect("plan job id");
    state.request_cancel(&mut backend);
    assert_eq!(state.snapshot.state, TransferRunState::Cancelling);

    // Even when Planned arrives from the worker after cancel, Cancelling resolves cleanly to Cancelled.
    state.poll_backend(&mut backend);
    assert!(state.active_job_id.is_none());
    assert_eq!(state.snapshot.state, TransferRunState::Cancelled);

    // Stale mismatched job_id events (or Progress when active_job_id is None) are ignored.
    let other_src = EndpointUri::parse("file:///Volumes/CardB").unwrap();
    state.apply_backend_event(BackendEvent::Planned {
        job_id: cancelled_job + 99,
        plan: TransferPlan {
            source: other_src,
            mode: TransferMode::Copy,
            items: Vec::new(),
            skipped: Vec::new(),
            total_known_bytes: 0,
        },
        entries: Vec::new(),
        is_sample: false,
    });
    assert_eq!(state.snapshot.state, TransferRunState::Cancelled);
    assert!(state.using_sample_entries);
}

#[test]
fn failed_destination_lane_reports_partial_error_never_done() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src");
    let ok_dst = tmp.path().join("ok_dst");
    let bad_dst_file = tmp.path().join("not_a_dir");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&ok_dst).unwrap();
    std::fs::write(src_dir.join("IMG_0001.CR3"), vec![1u8; 2048]).unwrap();
    // FileEndpoint rejects a destination URI pointing at an existing regular file.
    std::fs::write(&bad_dst_file, b"regular file").unwrap();

    let mut backend = LocalBackend::new();
    let mut state = UiState::new(&backend);
    state.set_source(format!("file://{}", src_dir.display()));
    state.route.dest_inputs = vec![
        format!("file://{}", ok_dst.display()),
        format!("file://{}", bad_dst_file.display()),
    ];
    state.set_template("{stem}.{ext_lower}".to_owned());
    state.request_start_transfer(&mut backend);

    let deadline = Instant::now() + Duration::from_secs(10);
    while state.snapshot.state.is_active() && Instant::now() < deadline {
        state.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(state.snapshot.state, TransferRunState::Failed);
    assert_eq!(state.snapshot.files_failed, 1);
    assert_eq!(state.snapshot.lanes.len(), 2);
    assert_eq!(state.snapshot.lanes[0].status, LaneStatus::Done);
    assert_eq!(state.snapshot.lanes[1].status, LaneStatus::PartialError);
    assert!(state.snapshot.lanes[1].files_failed >= 1);
    assert!(state.snapshot.lanes[1].last_error.is_some());
    assert!(!state.snapshot.recent_errors.is_empty());
}

#[test]
fn local_backend_plan_and_fanout_transfer_and_move_succeed() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src");
    let dst1_dir = tmp.path().join("dst1");
    let dst2_dir = tmp.path().join("dst2");
    std::fs::create_dir_all(src_dir.join("DCIM")).unwrap();
    std::fs::create_dir_all(&dst1_dir).unwrap();
    std::fs::create_dir_all(&dst2_dir).unwrap();

    std::fs::write(src_dir.join("DCIM/A.RAW"), vec![7u8; 4096]).unwrap();
    std::fs::write(src_dir.join("DCIM/B.RAW"), vec![9u8; 8192]).unwrap();
    std::fs::write(src_dir.join("DCIM/A.THM"), b"thumb").unwrap();

    let mut backend = LocalBackend::new();
    let mut state = UiState::new(&backend);
    state.set_source(format!("file://{}", src_dir.display()));
    state.route.dest_inputs = vec![
        format!("file://{}", dst1_dir.display()),
        format!("file://{}", dst2_dir.display()),
    ];
    state.set_template("{src_dir}/{stem}.{ext_lower}".to_owned());
    state.set_ignore("*.THM".to_owned());

    // Non-blocking plan
    state.request_plan(&mut backend);
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.snapshot.state == TransferRunState::Planning && Instant::now() < deadline {
        state.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(state.preview.planned_count, 2);
    assert_eq!(state.preview.ignored_count, 1);

    // Non-blocking Move transfer (deletes source only after both dests commit)
    state.set_mode(TransferMode::Move);
    state.request_start_transfer(&mut backend);
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.snapshot.state.is_active() && Instant::now() < deadline {
        state.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(state.snapshot.state, TransferRunState::Completed);
    assert_eq!(state.snapshot.files_succeeded, 2);
    assert_eq!(state.snapshot.files_failed, 0);
    assert_eq!(state.snapshot.lanes.len(), 2);
    assert!(
        state
            .snapshot
            .lanes
            .iter()
            .all(|l| l.status == LaneStatus::Done && l.files_done == 2)
    );

    assert!(dst1_dir.join("DCIM/A.raw").exists());
    assert!(dst2_dir.join("DCIM/B.raw").exists());
    assert!(!src_dir.join("DCIM/A.RAW").exists());
    assert!(!src_dir.join("DCIM/B.RAW").exists());
    // Ignored .THM must remain untouched on source in Move mode.
    assert!(src_dir.join("DCIM/A.THM").exists());
}

struct SlowSource {
    uri: EndpointUri,
    entries: Vec<EntryMeta>,
    chunk_delay: Duration,
    started: Arc<AtomicBool>,
}

impl SourceEndpoint for SlowSource {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }

    fn concurrency(&self) -> usize {
        1
    }

    fn list(&self, _if_none_match: Option<&str>) -> mudroom_core::Result<ListingResult> {
        Ok(ListingResult::Entries {
            entries: self.entries.clone(),
            etag: None,
        })
    }

    fn stat(&self, key: &RelPath) -> mudroom_core::Result<Option<EntryMeta>> {
        Ok(self.entries.iter().find(|e| e.key == key.as_str()).cloned())
    }

    fn open_stream(&self, key: &RelPath) -> mudroom_core::Result<OpenedStream> {
        let meta = self
            .entries
            .iter()
            .find(|e| e.key == key.as_str())
            .cloned()
            .expect("known entry");
        let total = meta.size_bytes.unwrap_or(512 * 1024) as usize;
        Ok(OpenedStream {
            reader: Box::new(SlowReader {
                remaining: total,
                delay: self.chunk_delay,
                started: Arc::clone(&self.started),
            }),
            meta,
        })
    }

    fn open_random(&self, _key: &RelPath) -> mudroom_core::Result<Arc<dyn ByteSource>> {
        struct Unseekable;
        impl ByteSource for Unseekable {
            fn len(&self) -> Option<u64> {
                None
            }
            fn is_seekable(&self) -> bool {
                false
            }
            fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> ImgResult<usize> {
                Ok(0)
            }
        }
        Ok(Arc::new(Unseekable))
    }
}

struct SlowReader {
    remaining: usize,
    delay: Duration,
    started: Arc<AtomicBool>,
}

impl Read for SlowReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.started.store(true, Ordering::Relaxed);
        if self.remaining == 0 {
            return Ok(0);
        }
        thread::sleep(self.delay);
        let n = buf.len().min(32 * 1024).min(self.remaining);
        buf[..n].fill(0x5a);
        self.remaining -= n;
        Ok(n)
    }
}

#[test]
fn local_backend_streams_30hz_progress_without_blocking_and_cancels_mid_flight() {
    let tmp = TempDir::new().unwrap();
    let dst_dir = tmp.path().join("dst");
    std::fs::create_dir_all(&dst_dir).unwrap();

    let src_uri = EndpointUri::parse("file:///simulated-slow-card").unwrap();
    let dst_uri = EndpointUri::parse(&format!("file://{}", dst_dir.display())).unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let slow_src = Arc::new(SlowSource {
        uri: src_uri.clone(),
        entries: vec![EntryMeta {
            key: "BIG_RAW.CR3".to_owned(),
            size_bytes: Some(8 * 1024 * 1024),
            ..Default::default()
        }],
        chunk_delay: Duration::from_millis(20),
        started: Arc::clone(&started),
    });

    let mut backend = LocalBackend::with_openers(
        Arc::new(move |_, _, _, _| Ok(Arc::clone(&slow_src) as Arc<dyn SourceEndpoint>)),
        Arc::new(open_dest_with),
    );

    let mut transport = ResourcePreset::Quiet.config();
    transport.chunk_size = 64 * 1024;
    transport.stripe_threshold_bytes = 512 * 1024 * 1024; // force streaming SlowReader

    let req = TransferBackendRequest {
        source: src_uri,
        destinations: vec![dst_uri],
        mode: TransferMode::Copy,
        transform: Default::default(),
        transport,
        cloud: Default::default(),
        nas: Default::default(),
        bearer_token_env: None,
        db_path: None,
        resume: false,
        entries: None,
    };

    let t0 = Instant::now();
    let job_id = backend.start_transfer(req).unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "start_transfer must return immediately without blocking UI thread"
    );

    let mut progress_count = 0usize;
    let wait_progress = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_progress {
        for ev in backend.poll_progress() {
            if let BackendEvent::Progress(snap) = ev {
                assert_eq!(snap.job_id, job_id);
                assert_eq!(snap.state, TransferRunState::Running);
                progress_count += 1;
            }
        }
        if started.load(Ordering::Relaxed) && progress_count >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        progress_count >= 2,
        "expected >= 2 coalesced 30 Hz progress snapshots before cancel"
    );

    let cancel_t0 = Instant::now();
    backend.cancel(job_id);
    assert!(
        cancel_t0.elapsed() < Duration::from_millis(50),
        "cancel must not block UI thread"
    );

    let mut finished = None;
    let wait_done = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_done {
        for ev in backend.poll_progress() {
            if let BackendEvent::Finished { snapshot, .. } = ev {
                finished = Some(snapshot);
            }
        }
        if finished.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let snap = finished.expect("finished snapshot after cancel");
    assert_eq!(snap.state, TransferRunState::Cancelled);
    assert!(!dst_dir.join("BIG_RAW.CR3").exists());
}

#[test]
fn local_backend_immediate_cancel_before_engine_init_and_unknown_size_live_bytes() {
    let tmp = TempDir::new().unwrap();
    let dst_dir = tmp.path().join("dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    let db_path = tmp.path().join("seen.db");

    let src_uri = EndpointUri::parse("file:///slow-init").unwrap();
    let dst_uri = EndpointUri::parse(&format!("file://{}", dst_dir.display())).unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let slow_src = Arc::new(SlowSource {
        uri: src_uri.clone(),
        entries: vec![EntryMeta {
            key: "UNKNOWN_SIZE.CR3".to_owned(),
            size_bytes: None,
            ..Default::default()
        }],
        chunk_delay: Duration::from_millis(25),
        started: Arc::clone(&started),
    });

    // 1. Verify unknown-size streaming surfaces live bytes_read > 1 during active Progress.
    let mut transport = ResourcePreset::Quiet.config();
    transport.chunk_size = 64 * 1024;
    transport.stripe_threshold_bytes = 512 * 1024 * 1024;
    let src_clone = Arc::clone(&slow_src);
    let mut backend_live = LocalBackend::with_openers(
        Arc::new(move |_, _, _, _| Ok(Arc::clone(&src_clone) as Arc<dyn SourceEndpoint>)),
        Arc::new(open_dest_with),
    );
    let req_live = TransferBackendRequest {
        source: src_uri.clone(),
        destinations: vec![dst_uri.clone()],
        mode: TransferMode::Copy,
        transform: Default::default(),
        transport: transport.clone(),
        cloud: Default::default(),
        nas: Default::default(),
        bearer_token_env: None,
        db_path: None,
        resume: false,
        entries: None,
    };
    backend_live.start_transfer(req_live).unwrap();
    let mut saw_live_bytes = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        for ev in backend_live.poll_progress() {
            match ev {
                BackendEvent::Progress(s) if s.bytes_read > 1 => saw_live_bytes = true,
                BackendEvent::Finished { .. } => break,
                _ => {}
            }
        }
        if saw_live_bytes {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_live_bytes,
        "unknown-size transfer must report live bytes_read > 1 before completion"
    );

    // 2. Verify immediate cancel before engine/SeenStore setup finishes cancels cleanly.
    let mut backend = LocalBackend::with_openers(
        Arc::new(move |_, _, _, _| {
            thread::sleep(Duration::from_millis(60));
            Ok(Arc::clone(&slow_src) as Arc<dyn SourceEndpoint>)
        }),
        Arc::new(open_dest_with),
    );

    let req = TransferBackendRequest {
        source: src_uri,
        destinations: vec![dst_uri],
        mode: TransferMode::Copy,
        transform: Default::default(),
        transport,
        cloud: Default::default(),
        nas: Default::default(),
        bearer_token_env: None,
        db_path: Some(db_path.to_string_lossy().into_owned()),
        resume: true,
        entries: None,
    };

    let t0 = Instant::now();
    let job_id = backend.start_transfer(req).unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "start_transfer must not block on SQLite/SlabPool init"
    );

    // Cancel immediately while worker is still sleeping in open_source.
    backend.cancel(job_id);
    let mut finished = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        for ev in backend.poll_progress() {
            if let BackendEvent::Finished { snapshot, .. } = ev {
                finished = Some(snapshot);
            }
        }
        if finished.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let snap = finished.expect("finished snapshot after immediate cancel");
    assert_eq!(snap.state, TransferRunState::Cancelled);
}

#[test]
fn route_builder_from_mudroom_config_and_route_loaded_respects_dirty_flag() {
    use mudroom_core::MudroomConfig;
    use mudroom_ui_core::{DoctorSummary, RouteBuilderState};

    let cfg = MudroomConfig::from_toml_str(
        r#"
        [transform]
        template = "{yyyy}/{stem}.{ext_lower}"
        ignore = ["*.TMP"]
        collision = "auto_suffix"

        [transport]
        preset = "quiet"
        max_mbps = "40MB/s"
        max_iops = 250
        "#,
    )
    .unwrap();
    let route = RouteBuilderState::from_mudroom_config(&cfg);
    assert_eq!(route.template_input, "{yyyy}/{stem}.{ext_lower}");
    assert_eq!(route.ignore_input, "*.TMP");
    assert_eq!(route.collision, CollisionPolicy::AutoSuffix);
    assert_eq!(route.preset, ResourcePreset::Quiet);
    assert_eq!(route.max_mbps_input, "40");
    assert_eq!(route.max_iops_input, "250");

    let backend = PreviewBackend::new();
    let mut state = UiState::new(&backend);
    assert!(!state.route_dirty);

    state.apply_backend_event(BackendEvent::RouteLoaded(Box::new(route.clone())));
    assert_eq!(state.route.template_input, "{yyyy}/{stem}.{ext_lower}");

    state.apply_backend_event(BackendEvent::DoctorUpdated(DoctorSummary {
        ready_count: 2,
        total_count: 2,
        ..Default::default()
    }));
    assert_eq!(state.doctor.ready_count, 2);

    // Once user edits the route, late RouteLoaded events must NOT clobber their edits.
    state.set_template("{stem}.{ext_lower}".to_owned());
    assert!(state.route_dirty);
    state.apply_backend_event(BackendEvent::RouteLoaded(Box::new(route)));
    assert_eq!(state.route.template_input, "{stem}.{ext_lower}");
}

#[test]
fn remote_http_backend_is_non_blocking_drops_stale_doctor_and_cancels_pre_ack_jobs() {
    use std::io::Write;
    use std::sync::Mutex;

    use mudroom_ui_core::{DoctorSummary, RemoteHttpBackend};

    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let recorded_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded_paths);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        while !stop_clone.load(Ordering::Acquire) {
            let Ok(Some(mut req)) = server.recv_timeout(Duration::from_millis(20)) else {
                continue;
            };
            let recorded_inner = Arc::clone(&recorded_clone);
            thread::spawn(move || {
                let path = req.url().split(['?', '#']).next().unwrap_or("/").to_owned();
                let line = format!("{} {}", req.method(), req.url());
                recorded_inner.lock().unwrap().push(line);
                let mut req_body = String::new();
                let _ = req.as_reader().read_to_string(&mut req_body);

                if path == "/api/events" {
                    let mut writer = req.into_writer();
                    let _ = writer.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: ok\n\n",
                    );
                    let _ = writer.flush();
                    thread::sleep(Duration::from_millis(50));
                    return;
                }

                let (code, body) = if path == "/api/config" {
                    (200, "{}".to_owned())
                } else if path == "/api/doctor" {
                    if req_body.contains("file:///slow") {
                        thread::sleep(Duration::from_millis(120));
                        (
                            200,
                            serde_json::to_string(&DoctorSummary {
                                ready_count: 1,
                                total_count: 10,
                                ..Default::default()
                            })
                            .unwrap(),
                        )
                    } else {
                        (
                            200,
                            serde_json::to_string(&DoctorSummary {
                                ready_count: 9,
                                total_count: 10,
                                ..Default::default()
                            })
                            .unwrap(),
                        )
                    }
                } else if path == "/api/plan" {
                    thread::sleep(Duration::from_millis(80));
                    (202, r#"{"job_id":4242}"#.to_owned())
                } else if path == "/api/transfers/4242/cancel" {
                    (200, r#"{"ok":true}"#.to_owned())
                } else {
                    (404, "{}".to_owned())
                };
                let mut resp = tiny_http::Response::from_string(body).with_status_code(code);
                if let Ok(h) = tiny_http::Header::from_bytes("Content-Type", "application/json") {
                    resp.add_header(h);
                }
                let _ = req.respond(resp);
            });
        }
    });

    let mut backend = RemoteHttpBackend::new(format!("http://{addr}/"));
    let mut state = UiState::new(&backend);

    // 1. poll_progress never blocks on HTTP.
    let t0 = Instant::now();
    let _ = backend.poll_progress();
    assert!(t0.elapsed() < Duration::from_millis(50));

    // 2. Two rapid refresh_doctor calls: slow stale #1 must NOT overwrite fast #2.
    state.set_source("file:///slow".to_owned());
    state.refresh_doctor(&backend);
    state.set_source("file:///fast".to_owned());
    state.add_destination("file:///tmp/test-dest".to_owned());
    state.refresh_doctor(&backend);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        state.poll_backend(&mut backend);
        if state.doctor.ready_count == 9 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(state.doctor.ready_count, 9);
    thread::sleep(Duration::from_millis(160));
    state.poll_backend(&mut backend);
    assert_eq!(
        state.doctor.ready_count, 9,
        "stale doctor response must not overwrite newer doctor summary"
    );

    // 3. Cancel before POST /api/plan finishes: must send server cancel once mapped AND stay Cancelling (not Planning).
    state.request_plan(&mut backend);
    assert!(state.snapshot.state.is_active());
    state.request_cancel(&mut backend);
    assert_eq!(state.snapshot.state, TransferRunState::Cancelling);

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        state.poll_backend(&mut backend);
        if recorded_paths
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("/api/transfers/4242/cancel"))
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        recorded_paths
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("/api/transfers/4242/cancel")),
        "expected deferred cancel for server job 4242, got: {:?}",
        *recorded_paths.lock().unwrap()
    );
    assert_eq!(state.snapshot.state, TransferRunState::Cancelling);

    stop.store(true, Ordering::Release);
    drop(backend);
    let _ = srv.join();
}

#[test]
fn local_backend_catalog_open_search_convert_and_sync_non_blocking() {
    use mudroom_catalog::{
        ActorId, CanonicalCatalogSnapshot, CatalogEvent, CatalogOp, CatalogState, CollectionId,
        CollectionRole, ColorLabel, EditDelta, Flag, HlcClock, LibraryInitOptions, LibraryStore,
        LocationBinding, Rating, TagPath, Variant, VariantId, VariantRef,
    };
    use mudroom_core::{AssetId, RepoBackendKind, RepoRemote, RepoRole};
    use mudroom_ui_core::{CatalogCheckoutMode, CatalogFormatUi};

    let tmp = TempDir::new().unwrap();
    let actor = ActorId::parse("ui-test-actor").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 1_700_000_000_000);
    let mut state = CatalogState::new("ui-wave3-cat").unwrap();

    let id_a = AssetId::from_hex(&"aa".repeat(32)).unwrap();
    let id_b = AssetId::from_hex(&"bb".repeat(32)).unwrap();

    let edit_a = EditDelta {
        ev_delta: Some(0.5),
        ..Default::default()
    };

    let events = vec![
        CatalogEvent::new(
            clock.tick(1_700_000_000_010),
            CatalogOp::UpsertAsset {
                asset_id: id_a,
                byte_len: Some(42_000_000),
                format: Some("CR3".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_020),
            CatalogOp::SetRating {
                asset_id: id_a,
                rating: Rating::new(5).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_030),
            CatalogOp::SetFlag {
                asset_id: id_a,
                flag: Flag::Pick,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_040),
            CatalogOp::SetColorLabel {
                asset_id: id_a,
                label: Some(ColorLabel::parse("Blue").unwrap()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_050),
            CatalogOp::SetTitle {
                asset_id: id_a,
                title: Some("Kyoto Dawn".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_060),
            CatalogOp::AddTag {
                asset_id: id_a,
                tag: TagPath::parse("Trip|Japan|Kyoto").unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_070),
            CatalogOp::UpsertLocation {
                asset_id: id_a,
                binding: LocationBinding {
                    endpoint_uri: EndpointUri::parse("file:///Volumes/WorkNVMe").unwrap(),
                    rel_path: RelPath::parse("2026/IMG_0001.CR3").unwrap(),
                    role: Default::default(),
                    present: true,
                    byte_len: Some(42_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_080),
            CatalogOp::UpsertLocation {
                asset_id: id_a,
                binding: LocationBinding {
                    endpoint_uri: EndpointUri::parse(
                        "https://cdn.example.com/raw?sig=TOPSECRET_SIG",
                    )
                    .unwrap(),
                    rel_path: RelPath::parse("2026/IMG_0001.CR3").unwrap(),
                    role: Default::default(),
                    present: false,
                    byte_len: Some(42_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_090),
            CatalogOp::UpsertVariant {
                asset_id: id_a,
                variant: Variant {
                    id: VariantId::master(),
                    name: Some("Master".to_owned()),
                    is_master: true,
                    look_profile_id: None,
                    edit_delta: edit_a,
                    foreign_passthrough: Default::default(),
                },
                base_revs: Vec::new(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_100),
            CatalogOp::UpsertAsset {
                asset_id: id_b,
                byte_len: Some(12_000_000),
                format: Some("JPG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_110),
            CatalogOp::UpsertLocation {
                asset_id: id_b,
                binding: LocationBinding {
                    endpoint_uri: EndpointUri::parse("file:///Volumes/WorkNVMe").unwrap(),
                    rel_path: RelPath::parse("2026/IMG_0002.JPG").unwrap(),
                    role: Default::default(),
                    present: true,
                    byte_len: Some(12_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_120),
            CatalogOp::UpsertCollection {
                id: CollectionId::parse("selects").unwrap(),
                name: "Selects".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 1,
                smart_query: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_130),
            CatalogOp::AddCollectionItem {
                collection_id: CollectionId::parse("selects").unwrap(),
                item: VariantRef::master(id_a),
                order_key: 1.0,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_140),
            CatalogOp::UpsertCollection {
                id: CollectionId::parse("five-stars").unwrap(),
                name: "FiveStars".to_owned(),
                parent_id: None,
                role: CollectionRole::SmartAlbum,
                sort_order: 2,
                smart_query: Some(mudroom_catalog::SmartPredicate::RatingGte(
                    Rating::new(5).unwrap(),
                )),
            },
        )
        .unwrap(),
    ];
    state.apply_events(&events).unwrap();

    let cat_file = tmp.path().join("sample.mudroom.cat.json");
    CanonicalCatalogSnapshot::new(state.clone(), None)
        .unwrap()
        .write_to_file(&cat_file)
        .unwrap();

    let mut backend = LocalBackend::new();
    let mut ui = UiState::new(&backend);

    // 1. Non-blocking load_catalog
    ui.catalog.catalog_path = cat_file.display().to_string();
    ui.request_load_catalog(&mut backend, false);
    assert!(ui.catalog.busy);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!ui.catalog.busy);
    assert!(ui.catalog.last_error.is_none());
    assert_eq!(ui.catalog.hits.len(), 2);
    assert_eq!(ui.catalog.facets.total_assets, 2);
    assert_eq!(ui.catalog.facets.tags[0].name, "Trip|Japan|Kyoto");
    assert!(
        ui.catalog
            .facets
            .collections
            .iter()
            .any(|c| c.name == "Selects" && c.count == 1)
    );
    assert!(
        ui.catalog
            .facets
            .collections
            .iter()
            .any(|c| c.name == "FiveStars" && c.count == 1)
    );
    // Ensure query secrets in LocationBinding URIs are redacted in hits and facets!
    let all_json = serde_json::to_string(&(&ui.catalog.hits, &ui.catalog.facets)).unwrap();
    assert!(
        !all_json.contains("TOPSECRET_SIG"),
        "secret leaked in UI catalog state: {all_json}"
    );

    // 2. FTS5 + Faceted search (including Smart collection facet)
    ui.catalog.query = "Kyoto".to_owned();
    ui.catalog.min_rating = Some(4);
    ui.catalog.selected_tag = Some("Trip|Japan".to_owned());
    ui.catalog.selected_collection = Some("Selects".to_owned());
    ui.request_search_catalog(&mut backend);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!ui.catalog.busy);
    assert!(ui.catalog.last_error.is_none());
    assert_eq!(ui.catalog.hits.len(), 1);
    assert_eq!(ui.catalog.hits[0].primary_filename, "IMG_0001.CR3");
    assert_eq!(ui.catalog.hits[0].reachable_location_count(), 1);
    assert_eq!(ui.catalog.hits[0].offline_location_count(), 1);

    ui.catalog.clear_filters();
    ui.catalog.selected_collection = Some("FiveStars".to_owned());
    ui.request_search_catalog(&mut backend);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!ui.catalog.busy);
    assert!(ui.catalog.last_error.is_none());
    assert_eq!(ui.catalog.hits.len(), 1);
    assert_eq!(ui.catalog.hits[0].primary_filename, "IMG_0001.CR3");

    // 3. Star-topology conversion (dry_run with empty dst_path + explicit XMP dst)
    ui.catalog.convert_src = cat_file.display().to_string();
    ui.catalog.convert_dst.clear();
    ui.catalog.from_fmt = Some(CatalogFormatUi::Canonical);
    ui.catalog.to_fmt = None;
    ui.catalog.dry_run = true;
    ui.request_convert_catalog(&mut backend);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!ui.catalog.busy);
    assert!(
        ui.catalog.last_error.is_none(),
        "empty dst dry_run failed: {:?}",
        ui.catalog.last_error
    );
    assert!(ui.catalog.last_report.is_some());

    let xmp_out = tmp.path().join("xmp-out");
    ui.catalog.convert_src = cat_file.display().to_string();
    ui.catalog.convert_dst = xmp_out.display().to_string();
    ui.catalog.from_fmt = Some(CatalogFormatUi::Canonical);
    ui.catalog.to_fmt = Some(CatalogFormatUi::Xmp);
    ui.catalog.dry_run = true;
    ui.request_convert_catalog(&mut backend);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    let rep = ui.catalog.last_report.as_ref().expect("conversion report");
    assert!(rep.dry_run);
    assert!(!xmp_out.exists());
    assert!(rep.lossless_count > 0 || rep.approximate_count > 0);
    assert!(!rep.judgment_calls.is_empty());

    // 4. Checkout + Transport Hub Sync + switching checkouts updates hub_uri
    let hub_dir = tmp.path().join("hub");
    let hub_dir_b = tmp.path().join("hub-b");
    std::fs::create_dir_all(&hub_dir).unwrap();
    std::fs::create_dir_all(&hub_dir_b).unwrap();
    let hub_uri = format!("file://{}", hub_dir.display());
    let hub_uri_b = format!("file://{}", hub_dir_b.display());
    let co_dir = tmp.path().join("store-a.sqlite");
    let co_dir_b = tmp.path().join("store-b.sqlite");
    let lib_a = LibraryStore::init(
        &co_dir,
        LibraryInitOptions {
            catalog_id: Some(state.catalog_id.clone()),
            library_id: None,
            actor_id: Some(actor.clone()),
            force: true,
        },
    )
    .unwrap();
    lib_a.append_events(&events).unwrap();
    lib_a
        .upsert_repo_remote(&RepoRemote {
            name: "origin".to_owned(),
            catalog_id: state.catalog_id.clone(),
            kind: RepoBackendKind::TransportBundle,
            redacted_uri: hub_uri.clone(),
            auth_env: None,
            role: RepoRole::PrimaryHub,
            auto_sync: true,
            priority: 10,
        })
        .unwrap();

    let lib_b = LibraryStore::init(
        &co_dir_b,
        LibraryInitOptions {
            catalog_id: Some(state.catalog_id.clone()),
            library_id: None,
            actor_id: Some(actor),
            force: true,
        },
    )
    .unwrap();
    lib_b.append_events(&events).unwrap();
    lib_b
        .upsert_repo_remote(&RepoRemote {
            name: "origin".to_owned(),
            catalog_id: state.catalog_id.clone(),
            kind: RepoBackendKind::TransportBundle,
            redacted_uri: hub_uri_b.clone(),
            auth_env: None,
            role: RepoRole::PrimaryHub,
            auto_sync: true,
            priority: 10,
        })
        .unwrap();

    ui.catalog.catalog_path = co_dir.display().to_string();
    ui.catalog.sync_hub_uri.clear();
    ui.request_load_catalog(&mut backend, false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(ui.catalog.sync_hub_uri, hub_uri);
    let st = ui
        .catalog
        .checkout_status
        .as_ref()
        .expect("checkout status");
    assert_eq!(st.mode, CatalogCheckoutMode::Online);
    assert!(st.pending_local_events > 0);

    ui.request_sync_catalog(&mut backend);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    let sync = ui.catalog.last_sync.as_ref().expect("sync summary");
    assert!(sync.converged);
    assert_eq!(sync.pending_local_events, 0);
    assert!(sync.pushed_events > 0);

    // Switching to checkout B updates auto-filled sync_hub_uri!
    ui.catalog.catalog_path = co_dir_b.display().to_string();
    ui.request_load_catalog(&mut backend, false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(ui.catalog.sync_hub_uri, hub_uri_b);
}

#[test]
fn ui_mode_io_config_preservation_and_no_macos_defaults() {
    use mudroom_core::{FastCopyMode, MudroomConfig};
    use mudroom_ui_core::{RouteBuilderState, UiMode};

    assert_eq!(UiMode::Io.label(), "I/O");
    assert_eq!(UiMode::ALL, [UiMode::Io, UiMode::Catalog]);
    let legacy_mode: UiMode = serde_json::from_str("\"transport\"").unwrap();
    assert_eq!(legacy_mode, UiMode::Io);

    let default_route = RouteBuilderState::default();
    assert!(!default_route.source_input.contains("/Volumes/"));
    assert!(
        default_route
            .dest_inputs
            .iter()
            .all(|d| !d.contains("/Volumes/"))
    );

    // [io] canonical section + [transport] backwards-compatible alias + path-aware error
    let io_cfg = MudroomConfig::from_toml_str(
        r#"
        [io]
        preset = "balanced"
        threads = 6
        chunk_size = "2MiB"
        header_probe_bytes = "512KiB"
        in_flight_chunks = 7
        source_concurrency = 5
        max_ram_bytes = "128MiB"
        stripe_threshold_bytes = "32MiB"
        fast_copy = "never"
        max_mbps = "80MB/s"
        max_iops = 900
        "#,
    )
    .unwrap();
    let legacy_cfg = MudroomConfig::from_toml_str(
        r#"
        [transport]
        preset = "balanced"
        threads = 6
        chunk_size = "2MiB"
        header_probe_bytes = "512KiB"
        in_flight_chunks = 7
        source_concurrency = 5
        max_ram_bytes = "128MiB"
        stripe_threshold_bytes = "32MiB"
        fast_copy = "never"
        max_mbps = "80MB/s"
        max_iops = 900
        "#,
    )
    .unwrap();
    assert_eq!(io_cfg, legacy_cfg);

    let toml_err = MudroomConfig::from_toml_str("unknown_key = 1")
        .unwrap_err()
        .to_string();
    assert!(
        toml_err.contains("invalid config TOML"),
        "expected config TOML error, got: {toml_err}"
    );

    let route = RouteBuilderState::from_mudroom_config(&io_cfg);
    let preserved = route.to_transport_config().unwrap();
    assert_eq!(preserved.threads, Some(6));
    assert_eq!(preserved.chunk_size, 2 << 20);
    assert_eq!(preserved.header_probe_bytes, 512 << 10);
    assert_eq!(preserved.in_flight_chunks, 7);
    assert_eq!(preserved.source_concurrency, Some(5));
    assert_eq!(preserved.max_ram_bytes, 128 << 20);
    assert_eq!(preserved.stripe_threshold_bytes, 32 << 20);
    assert_eq!(preserved.fast_copy, FastCopyMode::Never);
    assert_eq!(preserved.max_mbps, Some(80));
    assert_eq!(preserved.max_iops, Some(900));

    // Re-selecting the active preset keeps all overrides intact; switching presets updates
    // preset-derived fields while preserving user overrides (header_probe_bytes, max_mbps,
    // max_iops, fast_copy) to match CLI `TuneArgs::apply`.
    let mut state = UiState::from_route(route, &PreviewBackend::new());
    assert_eq!(state.ui_mode, UiMode::Io);
    state.set_preset(ResourcePreset::Balanced);
    assert_eq!(state.route.to_transport_config().unwrap().threads, Some(6));

    state.set_preset(ResourcePreset::Quiet);
    let switched = state.route.to_transport_config().unwrap();
    assert_eq!(switched.preset, ResourcePreset::Quiet);
    assert_eq!(switched.threads, Some(2));
    assert_eq!(switched.chunk_size, 256 << 10);
    assert_eq!(switched.header_probe_bytes, 512 << 10);
    assert_eq!(switched.fast_copy, FastCopyMode::Never);
    assert_eq!(switched.max_mbps, Some(80));
    assert_eq!(switched.max_iops, Some(900));
}

#[test]
fn local_backend_search_dsl_parity_and_inline_parse_errors() {
    use mudroom_catalog::{
        ActorId, CanonicalCatalogSnapshot, CatalogEvent, CatalogOp, CatalogState, Flag, GpsCoords,
        HlcClock, LocationBinding, Rating, TagKey, TagPath, TagProvenance, TagValue,
    };
    use mudroom_core::{AssetId, RelPath};
    use mudroom_ui_core::{CatalogOpenRequest, CatalogSearchRequest};

    let tmp = TempDir::new().unwrap();
    let mut state = CatalogState::new("dsl-parity").unwrap();
    let actor = ActorId::parse("ui-dsl-test").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 2_000_000);

    let a1_id = AssetId::from_bytes([0x11; 32]);
    let a2_id = AssetId::from_bytes([0x22; 32]);
    let events = vec![
        CatalogEvent::new(
            clock.tick(2_000_001),
            CatalogOp::UpsertAsset {
                asset_id: a1_id,
                byte_len: Some(25_000_000),
                format: Some("RAF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_002),
            CatalogOp::SetRating {
                asset_id: a1_id,
                rating: Rating::new(5).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_003),
            CatalogOp::SetFlag {
                asset_id: a1_id,
                flag: Flag::Pick,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_004),
            CatalogOp::SetTitle {
                asset_id: a1_id,
                title: Some("Mt Fuji Sunrise".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_005),
            CatalogOp::AddTag {
                asset_id: a1_id,
                tag: TagPath::parse("Trip|Japan").unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_006),
            CatalogOp::SetCaptureInfo {
                asset_id: a1_id,
                capture_time: Some("2026-12-30T06:15:00Z".to_owned()),
                camera_make: Some("FUJIFILM".to_owned()),
                camera_model: Some("X-T5".to_owned()),
                lens: None,
                orientation: None,
                gps: Some(GpsCoords {
                    latitude: 35.3606,
                    longitude: 138.7274,
                    altitude_m: None,
                }),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_007),
            CatalogOp::UpsertLocation {
                asset_id: a1_id,
                binding: LocationBinding {
                    endpoint_uri: EndpointUri::parse("file:///photos/raw").unwrap(),
                    rel_path: RelPath::parse("2026/FUJI_001.RAF").unwrap(),
                    role: Default::default(),
                    present: true,
                    byte_len: Some(25_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_008),
            CatalogOp::SetTypedTag {
                asset_id: a1_id,
                key: TagKey::parse_user("exif|iso").unwrap(),
                value: Some(TagValue::Number {
                    value: 400.0,
                    unit: Some("iso".to_owned()),
                }),
                provenance: TagProvenance::Human {
                    actor_id: actor.clone(),
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_009),
            CatalogOp::SetTypedTag {
                asset_id: a1_id,
                key: TagKey::parse_user("person|alice").unwrap(),
                value: Some(TagValue::Keyword {
                    value: "Alice".to_owned(),
                }),
                provenance: TagProvenance::Human {
                    actor_id: actor.clone(),
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_010),
            CatalogOp::UpsertAsset {
                asset_id: a2_id,
                byte_len: Some(30_000_000),
                format: Some("ARW".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_011),
            CatalogOp::SetRating {
                asset_id: a2_id,
                rating: Rating::new(3).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_012),
            CatalogOp::SetTitle {
                asset_id: a2_id,
                title: Some("Indoor Portrait".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_013),
            CatalogOp::SetCaptureInfo {
                asset_id: a2_id,
                capture_time: Some("2026-12-30T12:00:00Z".to_owned()),
                camera_make: Some("SONY".to_owned()),
                camera_model: Some("ILCE-7M4".to_owned()),
                lens: None,
                orientation: None,
                gps: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_014),
            CatalogOp::UpsertLocation {
                asset_id: a2_id,
                binding: LocationBinding {
                    endpoint_uri: EndpointUri::parse("file:///photos/raw").unwrap(),
                    rel_path: RelPath::parse("2026/SONY_002.ARW").unwrap(),
                    role: Default::default(),
                    present: true,
                    byte_len: Some(30_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(2_000_015),
            CatalogOp::SetTypedTag {
                asset_id: a2_id,
                key: TagKey::parse_user("exif|iso").unwrap(),
                value: Some(TagValue::Number {
                    value: 3200.0,
                    unit: Some("iso".to_owned()),
                }),
                provenance: TagProvenance::Human {
                    actor_id: actor.clone(),
                },
            },
        )
        .unwrap(),
    ];
    state.apply_events(&events).unwrap();

    let cat_file = tmp.path().join("dsl.mudroom.cat.json");
    CanonicalCatalogSnapshot::new(state, None)
        .unwrap()
        .write_to_file(&cat_file)
        .unwrap();

    let backend = LocalBackend::new();
    let cat_handle = backend.catalog_handle();
    cat_handle
        .open(&CatalogOpenRequest {
            catalog_path: cat_file.display().to_string(),
            ..Default::default()
        })
        .unwrap();

    // Full SEARCH_DSL query matching a1 only
    let resp = cat_handle
        .search(&CatalogSearchRequest {
            catalog_path: cat_file.display().to_string(),
            query: "rating:>=4 flag:pick camera:fuji iso:100..<1600 near:35.3606,138.7274:25km person:Alice"
                .to_owned(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(resp.total, 1);
    assert_eq!(resp.hits.len(), 1);
    assert_eq!(resp.hits[0].primary_filename, "FUJI_001.RAF");

    // Boolean OR / NOT works identically to mud catalog search
    let bool_resp = cat_handle
        .search(&CatalogSearchRequest {
            catalog_path: cat_file.display().to_string(),
            query: "(camera:sony OR camera:fuji) -flag:pick".to_owned(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(bool_resp.total, 1);
    assert_eq!(bool_resp.hits[0].primary_filename, "SONY_002.ARW");

    // Invalid DSL returns an actionable parse error instead of 0 hits silently
    let bad_err = cat_handle
        .search(&CatalogSearchRequest {
            catalog_path: cat_file.display().to_string(),
            query: "rating:>=".to_owned(),
            ..Default::default()
        })
        .unwrap_err();
    assert!(
        bad_err.contains("query parse error") && bad_err.contains("rating:>="),
        "expected friendly parse error, got: {bad_err}"
    );

    // UI state also surfaces live parse errors before dispatch
    let mut ui = UiState::new(&backend);
    ui.catalog.catalog_path = cat_file.display().to_string();
    ui.catalog.query = "(unclosed".to_owned();
    assert!(ui.catalog.query_parse_error().is_some());
    assert!(ui.catalog.build_search_request().is_err());
}

#[test]
fn layout_class_safe_area_keyboard_and_region_state_contracts() {
    use mudroom_ui_core::{
        KeyboardInset, LayoutClass, PlatformCapabilities, RegionState, SafeAreaInsets, WebView,
        is_short_height,
    };

    assert_eq!(
        LayoutClass::from_safe_viewport(390.0, 844.0),
        LayoutClass::CompactMobile
    );
    assert_eq!(
        LayoutClass::from_safe_viewport(844.0, 390.0),
        LayoutClass::CompactLandscape
    );
    assert_eq!(
        LayoutClass::from_safe_viewport(768.0, 1024.0),
        LayoutClass::Tablet
    );
    assert_eq!(
        LayoutClass::from_safe_viewport(1280.0, 800.0),
        LayoutClass::Desktop
    );
    assert_eq!(LayoutClass::CompactMobile.button_min_height(false), 44.0);
    assert_eq!(LayoutClass::Desktop.button_min_height(false), 28.0);
    assert_eq!(LayoutClass::Desktop.button_min_height(true), 44.0);

    let safe = SafeAreaInsets {
        top: 47.0,
        bottom: 34.0,
        left: 0.0,
        right: 0.0,
    };
    let kb_hidden = KeyboardInset {
        visible: false,
        height_pt: 300.0,
    };
    let kb_shown = KeyboardInset {
        visible: true,
        height_pt: 310.0,
    };
    assert_eq!(safe.effective_bottom(kb_hidden), 34.0);
    assert_eq!(safe.effective_bottom(kb_shown), 310.0);
    assert!(!is_short_height(800.0, kb_hidden));
    assert!(is_short_height(800.0, kb_shown));
    assert!(is_short_height(480.0, kb_hidden));

    assert_eq!(WebView::ALL.len(), 6);
    assert_eq!(WebView::Edit.route(), "/edit");

    let region = RegionState::OfflineStale {
        pending_ops: 3,
        as_of_label: "2m ago".to_owned(),
    };
    let json = serde_json::to_string(&region).unwrap();
    let decoded: RegionState = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, region);

    let caps = PlatformCapabilities {
        has_local_backend: true,
        supports_hdr_edr: true,
        ..Default::default()
    };
    let caps_rt: PlatformCapabilities =
        serde_json::from_str(&serde_json::to_string(&caps).unwrap()).unwrap();
    assert_eq!(caps_rt, caps);
}

#[test]
fn local_backend_multi_source_plan_and_deduped_transfer() {
    use mudroom_core::{EndpointUri, PathTransformConfig, TransferMode, TransportConfig};
    use mudroom_ui_core::{PlanBackendRequest, TransferBackendRequest, TransferRunState};
    use std::fs;

    let tmp = tempfile::TempDir::new().unwrap();
    let src_a = tmp.path().join("card_a");
    let src_b = tmp.path().join("card_b");
    let dst = tmp.path().join("archive");
    fs::create_dir_all(&src_a).unwrap();
    fs::create_dir_all(&src_b).unwrap();
    fs::create_dir_all(&dst).unwrap();

    // Shared duplicate payload across src_a and src_b + unique file in src_b.
    let shared_bytes = b"MUDROOM_MULTI_SOURCE_DUP_PAYLOAD_123456";
    fs::write(src_a.join("IMG_0001.JPG"), shared_bytes).unwrap();
    fs::write(src_b.join("IMG_0001_DUP.JPG"), shared_bytes).unwrap();
    fs::write(src_b.join("IMG_0002.JPG"), b"UNIQUE_FRAME_B_789").unwrap();

    let uri_a = EndpointUri::parse(&format!("file://{}", src_a.display())).unwrap();
    let uri_b = EndpointUri::parse(&format!("file://{}", src_b.display())).unwrap();
    let uri_dst = EndpointUri::parse(&format!("file://{}", dst.display())).unwrap();

    let mut backend = LocalBackend::new();
    let plan_job = backend
        .plan_multi(
            vec![uri_a.clone(), uri_b.clone()],
            PlanBackendRequest {
                source: uri_a.clone(),
                destinations: vec![uri_dst.clone()],
                mode: TransferMode::Copy,
                transform: PathTransformConfig {
                    template: "{stem}.{ext_lower}".to_owned(),
                    ..Default::default()
                },
                transport: TransportConfig::default(),
                cloud: Default::default(),
                nas: Default::default(),
                bearer_token_env: None,
                db_path: None,
                resume: true,
                probe_headers: false,
            },
        )
        .unwrap();

    let mut planned = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        for ev in backend.poll_progress() {
            if let BackendEvent::Planned { job_id, plan, .. } = ev
                && job_id == plan_job
            {
                planned = Some(plan);
            }
        }
        if planned.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let plan = planned.expect("multi-source plan");
    assert_eq!(plan.items.len(), 3);

    let tx_job = backend
        .start_transfer_multi(
            vec![uri_a.clone(), uri_b],
            TransferBackendRequest {
                source: uri_a,
                destinations: vec![uri_dst],
                mode: TransferMode::Copy,
                transform: PathTransformConfig {
                    template: "{stem}.{ext_lower}".to_owned(),
                    ..Default::default()
                },
                transport: TransportConfig::default(),
                cloud: Default::default(),
                nas: Default::default(),
                bearer_token_env: None,
                db_path: Some(tmp.path().join("seen.db").to_string_lossy().into_owned()),
                resume: true,
                entries: None,
            },
        )
        .unwrap();

    let mut finished = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        for ev in backend.poll_progress() {
            if let BackendEvent::Finished { job_id, snapshot } = ev
                && job_id == tx_job
            {
                finished = Some(snapshot);
            }
        }
        if finished.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let snap = finished.expect("multi-source finished");
    assert_eq!(snap.state, TransferRunState::Completed);
    assert!(snap.status_message.contains("2 source(s)"));
    assert!(snap.status_message.contains("1 deduped"));
    assert!(dst.join("IMG_0001.jpg").is_file());
    assert!(dst.join("IMG_0002.jpg").is_file());
}

#[test]
fn catalog_engine_render_edited_preview_preserves_display_p3_and_histogram() {
    use mudroom_catalog::{
        ActorId, CatalogOp, CatalogState, EditDelta, LibraryStore, LocationBinding, LocationRole,
    };
    use mudroom_core::{AssetId, EndpointUri, RelPath};
    use mudroom_ui_core::{
        PreviewOutputFormat, encode_rgba8_to_png_with_icc, icc_looks_like_display_p3,
    };
    use std::fs;

    let tmp = tempfile::TempDir::new().unwrap();
    let media_dir = tmp.path().join("media");
    fs::create_dir_all(&media_dir).unwrap();

    let mut p3_icc = vec![0u8; 160];
    p3_icc[0..4].copy_from_slice(&(160u32).to_be_bytes());
    p3_icc[36..40].copy_from_slice(b"acsp");
    p3_icc[128..138].copy_from_slice(b"Display P3");

    let mut rgba = vec![0u8; 64 * 48 * 4];
    for px in rgba.as_chunks_mut::<4>().0 {
        px[0] = 180;
        px[1] = 120;
        px[2] = 60;
        px[3] = 255;
    }
    let png_bytes = encode_rgba8_to_png_with_icc(64, 48, &rgba, true, Some(&p3_icc)).unwrap();
    let img_path = media_dir.join("p3_sample.png");
    fs::write(&img_path, &png_bytes).unwrap();

    let lib_path = tmp.path().join("library.sqlite");
    let lib = LibraryStore::open(&lib_path).unwrap();
    let aid = AssetId::from_bytes([7u8; 32]);
    let (mut clock, ms) = lib.next_clock().unwrap();
    let mut state = CatalogState::new(lib.catalog_id().unwrap()).unwrap();
    let ep = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    let events = vec![
        mudroom_catalog::CatalogEvent::new(
            clock.tick(ms),
            CatalogOp::UpsertAsset {
                asset_id: aid,
                byte_len: Some(png_bytes.len() as u64),
                format: Some("png".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        mudroom_catalog::CatalogEvent::new(
            clock.tick(ms),
            CatalogOp::UpsertLocation {
                asset_id: aid,
                binding: LocationBinding {
                    endpoint_uri: ep,
                    rel_path: RelPath::parse("p3_sample.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(png_bytes.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ];
    state.apply_events(&events).unwrap();
    lib.append_events(&events).unwrap();

    let backend = LocalBackend::new();
    let handle = backend.catalog_handle();
    handle.refresh_from_library(&lib_path, &lib).unwrap();

    let delta = EditDelta {
        ev_delta: Some(0.5),
        ..Default::default()
    };
    let rendered = handle
        .render_edited_preview(
            &aid.to_hex(),
            None,
            Some(&delta),
            PreviewOutputFormat::Jpeg,
            Some(48),
            false,
        )
        .unwrap();
    assert_eq!(rendered.color_space, "Display P3");
    assert_eq!(rendered.content_type, "image/jpeg");
    assert_eq!(rendered.histogram.bins, 64);
    let total_r: u32 = rendered.histogram.r.iter().sum();
    assert_eq!(total_r, rendered.width * rendered.height);

    let probed = libimg_codec::probe_container_metadata_bytes(
        &rendered.bytes,
        libimg_codec::MetadataProbeOptions {
            exif: false,
            icc: true,
            xmp: false,
        },
        &libimg_core::ResourceBudget::default(),
    )
    .unwrap();
    assert!(
        probed
            .icc_profile
            .as_deref()
            .is_some_and(icc_looks_like_display_p3),
        "expected Display-P3 ICC preserved on live edited JPEG preview"
    );
    let _ = ActorId::parse("unused-check");
}
