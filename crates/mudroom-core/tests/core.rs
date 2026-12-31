use chrono::NaiveDate;
use mudroom_core::*;

#[test]
fn asset_id_round_trip() {
    let mut bytes = [0u8; 32];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = i as u8;
    }
    let id = AssetId::from_bytes(bytes);
    let hex = id.to_hex();
    assert_eq!(hex.len(), 64);
    assert_eq!(id.short_hex_8(), "00010203");
    assert_eq!(AssetId::from_hex(&hex.to_ascii_uppercase()).unwrap(), id);
    assert!(AssetId::from_hex("deadbeef").is_err());
    assert!(AssetId::from_hex(&"z".repeat(64)).is_err());
}

#[test]
fn endpoint_uri_validation_and_normalization() {
    let a = EndpointUri::parse("file:///tmp/photos/").unwrap();
    let b = EndpointUri::parse("file:///tmp/photos").unwrap();
    assert_eq!(a, b);
    assert_eq!(a.file_path_str().unwrap(), "/tmp/photos");

    let http = EndpointUri::parse("https://example.com/bucket/").unwrap();
    let key = RelPath::parse("2026/my photo.jpg").unwrap();
    assert_eq!(
        http.join_key(&key).unwrap(),
        "https://example.com/bucket/2026/my%20photo.jpg"
    );
    let full = EndpointUri::parse("https://example.com/bucket/2026/my%20photo.jpg?v=1").unwrap();
    let (base, leaf) = full.split_last_segment().unwrap();
    assert_eq!(base.as_str(), "https://example.com/bucket/2026?v=1");
    assert_eq!(leaf.as_str(), "my photo.jpg");
    assert_eq!(base.join_key(&leaf).unwrap(), full.as_str());
    assert_eq!(
        full.http_origin(),
        Some((EndpointScheme::Https, "example.com".to_owned(), 443))
    );
    assert_eq!(a.http_origin(), None);
    assert!(
        EndpointUri::parse("https://example.com/bucket/a%2Fb.jpg")
            .unwrap()
            .split_last_segment()
            .is_err()
    );

    assert!(EndpointUri::parse("https://user:secret@example.com/x").is_err());
    assert!(EndpointUri::parse("file://evil.host/share").is_err());
    assert!(EndpointUri::parse("file:///tmp/%00bad").is_err());
    assert!(EndpointUri::parse("ftp://example.com/x").is_err());
    assert_eq!(
        EndpointUri::parse("s3://my-bucket/prefix")
            .unwrap()
            .scheme(),
        EndpointScheme::S3
    );
}

#[test]
fn rel_path_jail_rejects_escapes() {
    for bad in [
        "",
        ".",
        "..",
        "../etc/passwd",
        "a/../../etc/passwd",
        "a/./b",
        "a//b",
        "/abs/path",
        "//server/share",
        "\\\\server\\share",
        "a\\b",
        "..\\etc\\passwd",
        "C:foo",
        "C:/Windows/System32",
        "dir/C:foo",
        "foo\0bar",
        "foo\nbar",
        "trailing/",
    ] {
        assert!(
            RelPath::parse(bad).is_err(),
            "expected rejection for {bad:?}"
        );
    }

    let ok = RelPath::parse("DCIM/100RICOH/R0001234.DNG").unwrap();
    assert_eq!(ok.parent_dir(), "DCIM/100RICOH");
    assert_eq!(ok.file_name(), "R0001234.DNG");
    assert_eq!(ok.stem_and_ext(), ("R0001234", "DNG"));
    assert_eq!(
        ok.with_numeric_suffix(2).unwrap().as_str(),
        "DCIM/100RICOH/R0001234_2.DNG"
    );

    let dot = RelPath::parse(".hidden").unwrap();
    assert_eq!(dot.stem_and_ext(), (".hidden", ""));
    assert_eq!(dot.with_numeric_suffix(1).unwrap().as_str(), ".hidden_1");
}

#[test]
fn capture_date_parsing() {
    assert_eq!(
        parse_capture_date("2026:12:29 15:30:00"),
        NaiveDate::from_ymd_opt(2026, 12, 29)
    );
    assert_eq!(
        parse_capture_date("2026-02-28T10:00:00Z"),
        NaiveDate::from_ymd_opt(2026, 2, 28)
    );
    assert_eq!(parse_capture_date("2026-02-30"), None);
    assert_eq!(
        date_from_unix_ns(0),
        NaiveDate::from_ymd_opt(1970, 1, 1).unwrap()
    );
}

#[test]
fn transfer_record_is_completed_for_requires_fingerprint_and_checks_blake3() {
    let h1 = AssetId::from_bytes([1; 32]);
    let h2 = AssetId::from_bytes([2; 32]);
    let mut rec = TransferRecord {
        source_uri: EndpointUri::parse("https://example.com/src").unwrap(),
        source: EntryMeta::new("a.jpg"),
        outcome: DestTransferOutcome {
            dest_uri: EndpointUri::parse("file:///dst").unwrap(),
            dest_key: Some(RelPath::parse("a.jpg").unwrap()),
            status: TransferStatus::Committed,
            bytes_written: 10,
            retryable: false,
            error: None,
        },
        blake3: Some(h1),
        attempts: 1,
        updated_at_ns: 0,
    };

    let mut entry = EntryMeta::new("a.jpg");
    assert!(!rec.is_completed_for(&entry));

    entry.blake3 = Some(h1);
    assert!(rec.is_completed_for(&entry));
    entry.blake3 = Some(h2);
    assert!(!rec.is_completed_for(&entry));

    rec.source.size_bytes = Some(10);
    rec.source.etag = Some("\"v1\"".to_owned());
    entry.size_bytes = Some(10);
    entry.etag = Some("\"v1\"".to_owned());
    assert!(!rec.is_completed_for(&entry));
    entry.blake3 = None;
    assert!(rec.is_completed_for(&entry));
}

#[test]
fn mudroom_config_toml_round_trip_and_strict_validation() {
    let cfg = MudroomConfig::default();
    let text = toml::to_string_pretty(&cfg).unwrap();
    let parsed = MudroomConfig::from_toml_str(&text).unwrap();
    assert_eq!(parsed, cfg);

    assert!(MudroomConfig::from_toml_str("schema_version = 99").is_err());
    assert!(MudroomConfig::from_toml_str("unknown_key = true").is_err());
    assert!(MudroomConfig::from_toml_str("[transport]\nin_flight_chunks = 0").is_err());
    assert!(MudroomConfig::from_toml_str("[transport]\nthreads = 0").is_err());
    assert!(MudroomConfig::from_toml_str("[transport]\nchunk_size = 0").is_err());
    assert!(MudroomConfig::from_toml_str("[transport]\nsource_concurrency = 0").is_err());
    assert!(MudroomConfig::from_toml_str("[transport]\nsource_concurrency = 33").is_err());
    assert!(MudroomConfig::from_toml_str("[watch]\npoll_interval_ms = 0").is_err());
}

#[test]
fn renders_all_placeholders_and_transforms() {
    let cfg = PathTransformConfig {
        template: "{yyyy}/{mm}/{dd}/{camera}/{src_dir}/{stem}_{seq:04}_{blake3_8}.{ext_lower}"
            .to_owned(),
        transforms: vec![
            TransformStep::new(TransformTarget::Camera, TextTransform::Slugify),
            TransformStep::new(
                TransformTarget::SrcDir,
                TextTransform::StripPrefix {
                    prefix: "DCIM".to_owned(),
                },
            ),
            TransformStep::new(TransformTarget::SrcDir, TextTransform::Lower),
            TransformStep::new(
                TransformTarget::Stem,
                TextTransform::RegexReplace {
                    pattern: "^IMG_".to_owned(),
                    replacement: "shot_".to_owned(),
                },
            ),
            TransformStep::new(TransformTarget::Stem, TextTransform::Upper),
        ],
        ..Default::default()
    };
    let tx = PathTransform::compile(cfg).unwrap();
    let entry = EntryMeta {
        key: "DCIM/100RICOH/IMG_42.DNG".to_owned(),
        size_bytes: Some(1024),
        blake3: Some(AssetId::from_bytes([0xab; 32])),
        ..Default::default()
    };
    let capture = CaptureMeta {
        camera_model: Some("RICOH GR IIIx".to_owned()),
        capture_time: Some("2026:12:29 09:15:00".to_owned()),
        ..Default::default()
    };
    let r = tx
        .resolve(&entry, Some(&capture), 7, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        r.path.as_str(),
        "2026/12/29/ricoh-gr-iiix/100ricoh/SHOT_42_0007_abababab.dng"
    );
    assert!(!r.hash_pending);
}

#[test]
fn root_file_and_extensionless_file_render_cleanly() {
    let tx = PathTransform::from_template(DEFAULT_TEMPLATE).unwrap();
    let out = tx
        .resolve(&EntryMeta::new("README"), None, 0, None)
        .unwrap();
    assert_eq!(
        out,
        Some(ResolvedPath {
            path: RelPath::parse("README").unwrap(),
            hash_pending: false,
            matched_route: None,
        })
    );
    let mid = PathTransform::from_template("a/{src_dir}/{stem}.{ext}").unwrap();
    assert_eq!(
        mid.resolve(&EntryMeta::new("x.jpg"), None, 0, None)
            .unwrap()
            .unwrap()
            .path
            .as_str(),
        "a/x.jpg"
    );
}

#[test]
fn routing_ignore_globs_and_needs_header_probe() {
    assert!(
        !PathTransform::from_template(DEFAULT_TEMPLATE)
            .unwrap()
            .needs_header_probe()
    );
    assert!(
        !PathTransform::from_template("{stem}_{seq:03}_{blake3_8}.{ext_lower}")
            .unwrap()
            .needs_header_probe()
    );
    for tpl in [
        "{yyyy}/{stem}",
        "{mm}/{stem}",
        "{dd}/{stem}",
        "{camera}/{stem}",
    ] {
        assert!(
            PathTransform::from_template(tpl)
                .unwrap()
                .needs_header_probe(),
            "{tpl}"
        );
    }

    let cfg = PathTransformConfig {
        template: "other/{stem}.{ext}".to_owned(),
        ignore: vec!["*.tmp".into(), ".DS_Store".into(), "THM/**".into()],
        routes: vec![
            RouteRule {
                extensions: vec!["dng".into(), ".ARW".into()],
                template: "raw/{stem}.{ext_lower}".into(),
                ..Default::default()
            },
            RouteRule {
                pattern: Some("*.xmp".into()),
                template: "sidecars/{stem}.{ext_lower}".into(),
                ..Default::default()
            },
            RouteRule {
                extensions: vec!["jpg".into()],
                template: "{yyyy}/{camera}/{stem}.{ext_lower}".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let tx = PathTransform::compile(cfg).unwrap();
    assert!(tx.needs_header_probe());
    assert!(!tx.needs_header_probe_for(&RelPath::parse("a/P1.DNG").unwrap()));
    assert!(!tx.needs_header_probe_for(&RelPath::parse("a/P1.bin").unwrap()));
    assert!(tx.needs_header_probe_for(&RelPath::parse("a/P1.JPG").unwrap()));

    assert_eq!(
        tx.resolve(&EntryMeta::new("a/.DS_Store"), None, 0, None)
            .unwrap(),
        None
    );
    assert_eq!(
        tx.resolve(&EntryMeta::new("THM/x.jpg"), None, 0, None)
            .unwrap(),
        None
    );
    let raw = tx
        .resolve(&EntryMeta::new("a/P1.DNG"), None, 0, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        (raw.path.as_str(), raw.matched_route),
        ("raw/P1.dng", Some(0))
    );
    let xmp = tx
        .resolve(&EntryMeta::new("a/P1.xmp"), None, 0, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        (xmp.path.as_str(), xmp.matched_route),
        ("sidecars/P1.xmp", Some(1))
    );
}

#[test]
fn traversal_jail_rejects_malicious_keys_camera_templates_and_regex() {
    let tx = PathTransform::compile(PathTransformConfig {
        template: "{camera}/{stem}.{ext}".to_owned(),
        transforms: vec![TransformStep::new(
            TransformTarget::Camera,
            TextTransform::Slugify,
        )],
        ..Default::default()
    })
    .unwrap();

    for bad_key in [
        "../../etc/passwd",
        "/abs/path",
        "img\0.jpg",
        "C:\\Windows\\win.ini",
        "//unc/share/a.jpg",
        "dir/../secret.jpg",
    ] {
        let err = tx
            .resolve(&EntryMeta::new(bad_key), None, 0, None)
            .unwrap_err();
        assert!(
            matches!(err, TransferError::PathTraversal(_)),
            "{bad_key:?} -> {err:?}"
        );
    }

    for bad_cam in [
        "../../etc/passwd",
        "/abs/path",
        "Canon\0EOS",
        "..",
        "C:evil",
        "a\\b",
    ] {
        let cap = CaptureMeta {
            camera_model: Some(bad_cam.to_owned()),
            ..Default::default()
        };
        let err = tx
            .resolve(&EntryMeta::new("ok.jpg"), Some(&cap), 1, None)
            .unwrap_err();
        assert!(
            matches!(err, TransferError::PathTraversal(_)),
            "{bad_cam:?} -> {err:?}"
        );
    }

    for bad_tpl in [
        "../{stem}",
        "/abs/{stem}",
        "C:/{stem}",
        "{stem}\\{ext}",
        "{stem}\0",
    ] {
        assert!(PathTransform::from_template(bad_tpl).is_err());
    }

    let evil_re = PathTransform::compile(PathTransformConfig {
        template: "out/{stem}.{ext}".to_owned(),
        transforms: vec![TransformStep::new(
            TransformTarget::Stem,
            TextTransform::RegexReplace {
                pattern: ".*".into(),
                replacement: "../../etc/passwd".into(),
            },
        )],
        ..Default::default()
    })
    .unwrap();
    assert!(matches!(
        evil_re
            .resolve(&EntryMeta::new("ok.jpg"), None, 0, None)
            .unwrap_err(),
        TransferError::PathTraversal(_)
    ));
}

#[test]
fn deterministic_plan_batch_and_auto_suffix() {
    let tx = PathTransform::compile(PathTransformConfig {
        template: "flat/{stem}.{ext_lower}".to_owned(),
        collision: CollisionPolicy::AutoSuffix,
        ..Default::default()
    })
    .unwrap();
    let src = EndpointUri::parse("file:///src").unwrap();
    let dst = EndpointUri::parse("file:///dst").unwrap();
    let entries = vec![
        (EntryMeta::new("b/IMG.JPG"), None),
        (EntryMeta::new("a/IMG.jpg"), None),
        (EntryMeta::new("c/IMG.JPG"), None),
    ];
    let plan = tx
        .plan_batch(src, &[dst], TransferMode::Copy, &entries)
        .unwrap();
    let keys: Vec<&str> = plan
        .items
        .iter()
        .map(|i| i.destinations[0].dest_key.as_str())
        .collect();
    assert_eq!(
        keys,
        vec!["flat/IMG.jpg", "flat/IMG_1.jpg", "flat/IMG_2.jpg"]
    );
    assert_eq!(plan.items[0].source_entry.key, "a/IMG.jpg");
}

#[test]
fn human_byte_and_rate_parsers_strict() {
    for (raw, exp) in [
        ("1", 1),
        ("1024", 1024),
        ("1024B", 1024),
        ("1K", 1 << 10),
        ("1Ki", 1 << 10),
        (" 64K ", 64 << 10),
        ("4MiB", 4 << 20),
        ("2 MiB", 2 << 20),
        ("256M", 256 << 20),
        ("256m", 256 << 20),
        ("1G", 1 << 30),
        ("1GiB", 1 << 30),
        ("1T", 1 << 40),
        ("1TiB", 1 << 40),
        ("1KB", 1_000),
        ("50MB", 50_000_000),
        ("1GB", 1_000_000_000),
        ("1TB", 1_000_000_000_000),
    ] {
        assert_eq!(parse_bytes(raw).unwrap(), exp, "{raw}");
    }
    for bad in [
        "",
        "0",
        "0M",
        "M",
        "-1M",
        "+1M",
        "1.5M",
        "2  MiB",
        "2\tMiB",
        "256X",
        "50MB/s",
        "999999999999999T",
        "NaN",
    ] {
        assert!(parse_bytes(bad).is_err(), "should reject {bad:?}");
    }

    for (raw, exp) in [
        ("1", 1),
        ("50", 50),
        ("50MB/s", 50),
        ("50mb/S", 50),
        (" 100MB/s ", 100),
        ("1GB/s", 1_000),
        ("2000KB/s", 2),
        ("50MiB/s", 52),
        ("50M/s", 52),
    ] {
        assert_eq!(parse_rate_mbps(raw).unwrap(), exp, "{raw}");
    }
    for bad in [
        "",
        "0",
        "0MB/s",
        "500KB/s",
        "999999B/s",
        "50/s",
        "50MB",
        "50M",
        "-5",
        "+5",
        "1.5MB/s",
        "50MB /s",
        "50XB/s",
        "18446744073710",
        "99999999999999999999",
    ] {
        assert!(parse_rate_mbps(bad).is_err(), "should reject {bad:?}");
    }
}

#[test]
fn resource_presets_toml_overlay_and_validation() {
    assert_eq!(
        "Quiet".parse::<ResourcePreset>().unwrap(),
        ResourcePreset::Quiet
    );
    assert_eq!(
        "balanced".parse::<ResourcePreset>().unwrap(),
        ResourcePreset::Balanced
    );
    assert_eq!(
        "LUDICROUS".parse::<ResourcePreset>().unwrap(),
        ResourcePreset::Ludicrous
    );
    assert!("turbo".parse::<ResourcePreset>().is_err());
    assert_eq!("auto".parse::<FastCopyMode>().unwrap(), FastCopyMode::Auto);
    assert_eq!(
        "Always".parse::<FastCopyMode>().unwrap(),
        FastCopyMode::Always
    );
    assert_eq!(
        "never".parse::<FastCopyMode>().unwrap(),
        FastCopyMode::Never
    );
    assert!("maybe".parse::<FastCopyMode>().is_err());
    assert_eq!(
        TransportConfig::default(),
        ResourcePreset::Balanced.config()
    );

    for preset in [
        ResourcePreset::Quiet,
        ResourcePreset::Balanced,
        ResourcePreset::Ludicrous,
    ] {
        let cfg = MudroomConfig {
            transport: preset.config(),
            ..Default::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert_eq!(MudroomConfig::from_toml_str(&text).unwrap(), cfg);
    }

    let cfg = MudroomConfig::from_toml_str(
        r#"
[transport]
preset = "quiet"
chunk_size = "512K"
max_ram_bytes = "64M"
max_mbps = "50MB/s"
max_iops = 200
stripe_threshold_bytes = "4MiB"
fast_copy = "never"
"#,
    )
    .unwrap();
    let t = &cfg.transport;
    assert_eq!(t.preset, ResourcePreset::Quiet);
    assert_eq!(t.threads, Some(2));
    assert_eq!(t.in_flight_chunks, 2);
    assert_eq!(t.source_concurrency, Some(2));
    assert_eq!(t.chunk_size, 512 << 10);
    assert_eq!(t.max_ram_bytes, 64 << 20);
    assert_eq!(t.max_mbps, Some(50));
    assert_eq!(t.max_iops, Some(200));
    assert_eq!(t.stripe_threshold_bytes, 4 << 20);
    assert_eq!(t.fast_copy, FastCopyMode::Never);

    for bad in [
        "[transport]\nchunk_size = \"1MiB\"\nmax_ram_bytes = \"1MiB\"",
        "[transport]\nchunk_size = \"128MiB\"\nmax_ram_bytes = \"1GiB\"",
        "[transport]\nmax_mbps = 0",
        "[transport]\nmax_mbps = \"500KB/s\"",
        "[transport]\nmax_iops = 0",
        "[transport]\nstripe_threshold_bytes = 0",
        "[transport]\nmax_ram_bytes = -1",
        "[transport]\nmax_ram_bytes = \"bogus\"",
        "[transport]\nfast_copy = \"nope\"",
        "[transport]\nunknown_knob = 1",
    ] {
        assert!(MudroomConfig::from_toml_str(bad).is_err(), "{bad}");
    }
}

#[test]
fn batch_report_tallies_transfer_methods_and_cancelled_not_retryable() {
    let mk = |method, bytes_read| FileTransferReport {
        source_key: "f.bin".into(),
        bytes_read,
        method: Some(method),
        ..Default::default()
    };
    let rep = BatchTransferReport::from_files(vec![
        mk(TransferMethod::Stream, 10),
        mk(TransferMethod::Striped, 20),
        mk(TransferMethod::KernelCopy, 30),
        mk(TransferMethod::KernelCopy, 40),
        mk(TransferMethod::BufferedFallback, 50),
        FileTransferReport {
            source_key: "skip.tmp".into(),
            ignored: true,
            ..Default::default()
        },
        FileTransferReport {
            source_key: "bad.bin".into(),
            error: Some("boom".into()),
            ..Default::default()
        },
    ]);
    assert_eq!(
        (rep.files_succeeded, rep.files_failed, rep.files_ignored),
        (5, 1, 1)
    );
    assert_eq!(rep.total_bytes_read, 150);
    assert_eq!(rep.stats.streamed_reads, 1);
    assert_eq!(rep.stats.striped_reads, 1);
    assert_eq!(rep.stats.kernel_copies, 2);
    assert_eq!(rep.stats.buffered_fallbacks, 1);
    assert!(!TransferError::Cancelled("stop".into()).is_retryable());
}

#[test]
fn nas_endpoint_uri_parsing_and_secret_rejection() {
    assert!(EndpointScheme::Sftp.is_nas() && EndpointScheme::Sftp.is_remote());
    assert!(EndpointScheme::Smb.is_nas() && EndpointScheme::Smb.is_remote());
    assert!(!EndpointScheme::File.is_nas() && !EndpointScheme::File.is_remote());
    assert!(!EndpointScheme::Https.is_nas() && EndpointScheme::Https.is_remote());

    // sftp:// valid forms
    let s1 = EndpointUri::parse("sftp://alice@NAS.local:2222/photos/2026/").unwrap();
    assert_eq!(
        s1.sftp_location().unwrap(),
        SftpLocation {
            user: Some("alice".into()),
            host: "NAS.local".into(),
            port: 2222,
            path: "/photos/2026".into(),
        }
    );
    assert_eq!(
        s1.nas_origin(),
        Some((EndpointScheme::Sftp, "nas.local".into(), 2222))
    );
    assert_eq!(s1.http_origin(), None);
    assert!(s1.smb_location().is_err());

    let s_root = EndpointUri::parse("sftp://nas.local").unwrap();
    assert_eq!(s_root, EndpointUri::parse("sftp://nas.local/").unwrap());
    assert_eq!(
        s_root.sftp_location().unwrap(),
        SftpLocation {
            user: None,
            host: "nas.local".into(),
            port: DEFAULT_SFTP_PORT,
            path: "/".into(),
        }
    );

    let s_v6 = EndpointUri::parse("sftp://bob@[::1]:2022/my%20dir/a.dng#frag").unwrap();
    assert_eq!(
        s_v6.sftp_location().unwrap(),
        SftpLocation {
            user: Some("bob".into()),
            host: "::1".into(),
            port: 2022,
            path: "/my dir/a.dng".into(),
        }
    );
    let (base, leaf) = s_v6.split_last_segment().unwrap();
    assert_eq!(base.sftp_location().unwrap().path, "/my dir");
    assert_eq!(leaf.as_str(), "a.dng");

    // smb:// valid forms
    let m1 = EndpointUri::parse("smb://WORKGROUP;alice@nas.local:4445/media/raw/2026/").unwrap();
    assert_eq!(
        m1.smb_location().unwrap(),
        SmbLocation {
            domain: Some("WORKGROUP".into()),
            user: Some("alice".into()),
            host: "nas.local".into(),
            port: 4445,
            share: "media".into(),
            path: "raw/2026".into(),
        }
    );
    assert_eq!(
        m1.nas_origin(),
        Some((EndpointScheme::Smb, "nas.local".into(), 4445))
    );
    assert!(m1.sftp_location().is_err());

    let m_root = EndpointUri::parse("smb://nas.local/photos/").unwrap();
    assert_eq!(
        m_root.smb_location().unwrap(),
        SmbLocation {
            domain: None,
            user: None,
            host: "nas.local".into(),
            port: DEFAULT_SMB_PORT,
            share: "photos".into(),
            path: String::new(),
        }
    );
    assert!(
        m_root.split_last_segment().is_err(),
        "share name must not split as a file"
    );
    let m_dom_only = EndpointUri::parse("smb://CORP;@nas.local/share/my%20shot.jpg").unwrap();
    let ml = m_dom_only.smb_location().unwrap();
    assert_eq!(
        (ml.domain.as_deref(), ml.user.as_deref()),
        (Some("CORP"), None)
    );
    assert_eq!(ml.path, "my shot.jpg");
    let (mb, mleaf) = m_dom_only.split_last_segment().unwrap();
    assert_eq!(mb.smb_location().unwrap().share, "share");
    assert_eq!(mb.smb_location().unwrap().path, "");
    assert_eq!(mleaf.as_str(), "my shot.jpg");

    // Embedded passwords must fail closed and never echo the secret.
    for bad_pw in [
        "sftp://alice:s3cr3t@nas.local/photos",
        "sftp://alice:@nas.local/photos",
        "sftp://:s3cr3t@nas.local/photos",
        "sftp://alice%3As3cr3t@nas.local/photos",
        "sftp://alice:s3cr3t@[invalid",
        "sftp://alice%3As3cr3t@[invalid",
        "sftp://alice:s3cr3t\\x@nas.local/photos",
        "smb://alice:s3cr3t@nas.local/share",
        "smb://DOM;alice:s3cr3t@nas.local/share/p",
        "smb://alice:@nas.local/share",
        "smb://alice%3As3cr3t@nas.local/share",
        "smb://alice%3as3cr3t@[invalid",
    ] {
        let err = EndpointUri::parse(bad_pw).expect_err(bad_pw).to_string();
        assert!(
            !err.contains("s3cr3t"),
            "leaked secret in error for {bad_pw}: {err}"
        );
        assert!(
            err.contains("password"),
            "unexpected error for {bad_pw}: {err}"
        );
    }

    // Malformed / traversal / query / missing share / bad port
    for bad in [
        "sftp:///photos",
        "sftp://@nas.local/photos",
        "sftp://nas.local:0/photos",
        "sftp://nas.local/photos?password=x",
        "sftp://nas.local/a/../etc/passwd",
        "sftp://nas.local/a/%2e%2e/etc",
        "sftp://nas.local/a/./b",
        "sftp://nas.local/a//b",
        "sftp://nas.local//a",
        "sftp://nas.local/a%2Fb",
        "sftp://nas.local/a%00b",
        "sftp://nas.local/a\\b",
        "sftp://nas.local\\a",
        "smb://nas.local",
        "smb://nas.local/",
        "smb://@nas.local/share",
        "smb://;alice@nas.local/share",
        "smb://;@nas.local/share",
        "smb://a;b;c@nas.local/share",
        "smb://DOM%5Calice@nas.local/share",
        "smb://DOM;nas.local/share",
        "smb://nas.local:0/share",
        "smb://nas.local/share?token=1",
        "smb://nas.local/share/../other",
        "smb://nas.local/share/%2e%2e/other",
        "smb://nas.local/share/a%00b",
        "smb://nas.local/share/a\\b",
    ] {
        assert!(
            EndpointUri::parse(bad).is_err(),
            "expected rejection for {bad:?}"
        );
    }
}

#[test]
fn cloud_uri_parsing_validation_and_helpers() {
    let s3_a = EndpointUri::parse("s3://my-bucket").unwrap();
    let s3_b = EndpointUri::parse("s3://my-bucket/").unwrap();
    assert_eq!(s3_a, s3_b);
    assert_eq!(s3_a.as_str(), "s3://my-bucket");
    assert_eq!(s3_a.http_origin(), None);
    assert!(s3_a.scheme().is_cloud() && s3_a.scheme().is_remote() && !s3_a.scheme().is_http());
    assert!(!EndpointScheme::File.is_remote() && !EndpointScheme::File.is_cloud());
    assert!(EndpointScheme::Https.is_remote() && !EndpointScheme::Https.is_cloud());
    assert_eq!(
        s3_a.join_key(&RelPath::parse("a/b.jpg").unwrap()).unwrap(),
        "s3://my-bucket/a/b.jpg"
    );
    let (base, leaf) = EndpointUri::parse("s3://my-bucket/photo.jpg")
        .unwrap()
        .split_last_segment()
        .unwrap();
    assert_eq!((base, leaf.as_str()), (s3_a.clone(), "photo.jpg"));
    assert!(s3_a.split_last_segment().is_err());

    let s3_p = EndpointUri::parse("s3://my-bucket/2026/my%20shoot/").unwrap();
    let loc = s3_p.cloud_location().unwrap();
    assert_eq!(
        loc,
        CloudLocation {
            scheme: EndpointScheme::S3,
            account: None,
            bucket: "my-bucket".into(),
            prefix: "2026/my shoot".into(),
        }
    );
    assert_eq!(loc.list_prefix(), "2026/my shoot/");
    assert_eq!(
        loc.object_key(&RelPath::parse("IMG_1.DNG").unwrap()),
        "2026/my shoot/IMG_1.DNG"
    );
    assert_eq!(loc.strip_prefix("2026/my shoot/a.dng"), Some("a.dng"));
    assert_eq!(loc.strip_prefix("2026/my shoot2/a.dng"), None);
    assert_eq!(s3_a.cloud_location().unwrap().list_prefix(), "");
    assert_eq!(
        s3_a.cloud_location().unwrap().strip_prefix("x.jpg"),
        Some("x.jpg")
    );

    let gs = EndpointUri::parse("gs://my_bucket.v1/raw").unwrap();
    assert_eq!(gs.scheme(), EndpointScheme::Gs);
    assert!(gs.scheme().is_cloud() && gs.http_origin().is_none());
    assert_eq!(gs.cloud_location().unwrap().bucket, "my_bucket.v1");
    assert_eq!(gs.cloud_location().unwrap().prefix, "raw");
    assert_eq!(
        EndpointUri::parse("gs://src")
            .unwrap()
            .cloud_location()
            .unwrap()
            .bucket,
        "src"
    );

    let az = EndpointUri::parse("az://devstoreaccount1/photos/2026/12/").unwrap();
    assert_eq!(az.scheme(), EndpointScheme::Az);
    assert!(az.scheme().is_cloud() && az.http_origin().is_none());
    assert_eq!(
        az.cloud_location().unwrap(),
        CloudLocation {
            scheme: EndpointScheme::Az,
            account: Some("devstoreaccount1".into()),
            bucket: "photos".into(),
            prefix: "2026/12".into(),
        }
    );
    assert!(
        EndpointUri::parse("az://acct/photos")
            .unwrap()
            .split_last_segment()
            .is_err()
    );
    let (az_b, az_l) = EndpointUri::parse("az://acct/photos/a.dng")
        .unwrap()
        .split_last_segment()
        .unwrap();
    assert_eq!(
        (az_b.as_str(), az_l.as_str()),
        ("az://acct/photos", "a.dng")
    );
    assert!(
        EndpointUri::parse("https://example.com/x")
            .unwrap()
            .cloud_location()
            .is_err()
    );

    for bad in [
        "s3://ab",
        "s3://MY-BUCKET",
        "s3://a..b",
        "s3://-bad",
        "s3://bad-",
        "s3://user@bucket/x",
        "s3://user:pw@bucket/x",
        "s3://bucket:9000/x",
        "s3://bucket/x?sig=1",
        "s3://bucket/a/../b",
        "s3://bucket/a/%2e%2e/b",
        "s3://bucket/a/./b",
        "s3://bucket/a//b",
        "s3://bucket//a",
        "s3://bucket/a%2Fb",
        "s3://bucket/a%00b",
        "gs://a..b",
        "gs://BAD",
        "gs://bucket?alt=media",
        "az://acct",
        "az://acct/",
        "az://my-acct/cont",
        "az://ACCT/cont",
        "az://acct/my--cont",
        "az://acct/ab",
        "az://acct/cont?sv=1&sig=secret",
        "az://acct/cont/../other",
    ] {
        assert!(
            EndpointUri::parse(bad).is_err(),
            "expected rejection: {bad}"
        );
    }

    assert_eq!(
        EndpointUri::parse_http_base("http://127.0.0.1:9000/")
            .unwrap()
            .as_str(),
        "http://127.0.0.1:9000/"
    );
    for bad in [
        "s3://bucket",
        "http://u@example.com",
        "https://example.com?a=1",
        "file:///tmp",
    ] {
        assert!(
            EndpointUri::parse_http_base(bad).is_err(),
            "bad base: {bad}"
        );
    }
}

#[test]
fn nas_config_toml_validation() {
    let cfg = MudroomConfig::from_toml_str(
        r#"
        schema_version = 1
        [nas.sftp]
        user = "alice"
        key_path = "/etc/keys/id_ed25519"
        key_passphrase_env = "SFTP_KEY_PASS"
        known_hosts_path = "/etc/ssh/known_hosts"
        timeout_secs = 15
        concurrency = 4
        [nas.smb]
        domain = "WORKGROUP"
        user = "alice"
        password_env = "SMB_PASS"
        require_encryption = true
        "#,
    )
    .unwrap();
    assert!(!cfg.nas.sftp.insecure_skip_host_key);
    assert!(cfg.nas.sftp.use_agent);
    assert_eq!(cfg.nas.sftp.concurrency, 4);
    assert_eq!(cfg.nas.smb.domain.as_deref(), Some("WORKGROUP"));
    assert!(cfg.nas.smb.require_encryption);

    for bad in [
        "[nas.sftp]\npassword = \"raw\"",
        "[nas.smb]\npassword = \"raw\"",
        "[nas.sftp]\npassword_env = \"p@ss!\"",
        "[nas.sftp]\npassword_env = \"\"",
        "[nas.sftp]\npassword_env = \"1BAD\"",
        "[nas.sftp]\nkey_passphrase_env = \"PASS\"",
        "[nas.sftp]\ntimeout_secs = 0",
        "[nas.sftp]\nconcurrency = 33",
        "[nas.sftp]\nuser = \"\"",
        "[nas.smb]\npassword_env = \"a=b\"",
        "[nas.smb]\ndomain = \"A\\\\B\"",
        "[nas.smb]\nuser = \"\"",
        "[nas.smb]\nconcurrency = 0",
    ] {
        let err = MudroomConfig::from_toml_str(bad)
            .expect_err(bad)
            .to_string();
        assert!(!err.contains("p@ss!"), "leaked value in error: {err}");
    }
}

#[test]
fn cloud_config_toml_rejects_raw_secrets_and_validates() {
    let cfg = MudroomConfig::from_toml_str(
        r#"
        [cloud]
        part_size = "4MiB"
        max_retries = 3

        [cloud.s3]
        endpoint = "http://127.0.0.1:9000"
        region = "auto"
        path_style = true
        access_key_env = "R2_KEY"
        secret_key_env = "R2_SECRET"

        [cloud.gcs]
        token_env = "MY_GCS_TOK"
        [cloud.gcs.oauth]
        token_url = "https://oauth2.googleapis.com/token"
        scope = "https://www.googleapis.com/auth/devstorage.read_write"

        [cloud.azure]
        sas_env = "MY_AZ_SAS"
        "#,
    )
    .unwrap();
    assert_eq!(cfg.cloud.part_size, 4 << 20);
    assert_eq!(cfg.cloud.max_retries, 3);
    assert_eq!(cfg.cloud.s3.region, "auto");
    assert_eq!(cfg.cloud.s3.path_style, Some(true));
    assert_eq!(cfg.cloud.gcs.token_env, "MY_GCS_TOK");
    assert_eq!(cfg.cloud.azure.sas_env, "MY_AZ_SAS");
    let rt = MudroomConfig::from_toml_str(&toml::to_string(&cfg).unwrap()).unwrap();
    assert_eq!(rt, cfg);

    for bad in [
        "[cloud.s3]\nsecret_access_key = \"raw\"",
        "[cloud.gcs]\ntoken = \"raw\"",
        "[cloud.gcs.oauth]\nclient_secret = \"raw\"",
        "[cloud.gcs.oauth]\nrefresh_token = \"raw\"",
        "[cloud.azure]\nsas = \"?sv=1&sig=raw\"",
        "[cloud.azure]\naccount_key = \"raw\"",
        "[cloud]\npart_size = 0",
        "[cloud]\npart_size = \"128MiB\"",
        "[cloud]\nmax_retries = 11",
        "[cloud.s3]\nregion = \"us east\"",
        "[cloud.s3]\nendpoint = \"s3://bucket\"",
        "[cloud.s3]\nendpoint = \"https://example.com?sig=1\"",
        "[cloud.gcs.oauth]\nscope = \"   \"",
        "[cloud.s3]\naccess_key_env = \"1BAD\"",
        "[cloud.gcs]\ntoken_env = \"\"",
    ] {
        assert!(
            MudroomConfig::from_toml_str(bad).is_err(),
            "should fail: {bad}"
        );
    }

    let leaked = "?sv=2023&sig=SUPERSECRET999";
    let err = validate_env_name(leaked).unwrap_err().to_string();
    assert!(
        !err.contains("SUPERSECRET999"),
        "must not echo secret: {err}"
    );
}

#[test]
fn gdrive_and_dropbox_uri_and_config_validation() {
    let gd = EndpointUri::parse("gdrive://my-drive/Photos/2026/").unwrap();
    assert_eq!(gd.scheme(), EndpointScheme::Gdrive);
    assert!(gd.scheme().is_cloud() && gd.scheme().is_remote() && !gd.scheme().is_http());
    assert_eq!(gd.http_origin(), None);
    let loc = gd.cloud_location().unwrap();
    assert_eq!(
        (loc.bucket.as_str(), loc.prefix.as_str()),
        ("my-drive", "Photos/2026")
    );
    assert_eq!(
        EndpointUri::parse("gdrive://MY-DRIVE").unwrap(),
        EndpointUri::parse("gdrive://my-drive/").unwrap()
    );
    // Shared Drive IDs preserve case; names percent-decode cleanly.
    let sd = EndpointUri::parse("gdrive://0AbCdEf_123/Bob's%20Shots/a.jpg").unwrap();
    let sd_loc = sd.cloud_location().unwrap();
    assert_eq!(
        (sd_loc.bucket.as_str(), sd_loc.prefix.as_str()),
        ("0AbCdEf_123", "Bob's Shots/a.jpg")
    );
    let (base, leaf) = sd.split_last_segment().unwrap();
    assert_eq!(leaf.as_str(), "a.jpg");
    assert_eq!(base.cloud_location().unwrap().prefix, "Bob's Shots");
    let named = EndpointUri::parse("gdrive://Team's%20Drive/2026").unwrap();
    assert_eq!(named.cloud_location().unwrap().bucket, "Team's Drive");

    // Dropbox root and prefix normalization (`dropbox:///` == `dropbox://root/`).
    let db_a = EndpointUri::parse("dropbox:///Photos/2026/").unwrap();
    let db_b = EndpointUri::parse("dropbox://root/Photos/2026").unwrap();
    assert_eq!(
        db_b,
        EndpointUri::parse("dropbox://ROOT/Photos/2026").unwrap()
    );
    assert_eq!(db_a, db_b);
    assert_eq!(db_a.as_str(), "dropbox:///Photos/2026");
    assert_eq!(db_a.scheme(), EndpointScheme::Dropbox);
    assert!(db_a.scheme().is_cloud() && db_a.scheme().is_remote() && !db_a.scheme().is_http());
    assert_eq!(db_a.http_origin(), None);
    let db_loc = db_a.cloud_location().unwrap();
    assert_eq!(
        (db_loc.bucket.as_str(), db_loc.prefix.as_str()),
        ("root", "Photos/2026")
    );
    assert_eq!(
        EndpointUri::parse("dropbox:///").unwrap(),
        EndpointUri::parse("dropbox://root").unwrap()
    );
    assert_eq!(
        EndpointUri::parse("dropbox://root/").unwrap().as_str(),
        "dropbox:///"
    );
    assert_eq!(
        EndpointUri::parse("dropbox://root/")
            .unwrap()
            .cloud_location()
            .unwrap()
            .prefix,
        ""
    );
    let (db_root, db_leaf) = EndpointUri::parse("dropbox:///shot.dng")
        .unwrap()
        .split_last_segment()
        .unwrap();
    assert_eq!(db_root.as_str(), "dropbox:///");
    assert_eq!(db_leaf.as_str(), "shot.dng");

    for bad in [
        "gdrive:///Photos",
        "gdrive:/my-drive/Photos",
        "gdrive:/my-drive#://",
        "gdrive://user@my-drive/Photos",
        "gdrive://user:pw@my-drive/Photos",
        "gdrive://my-drive:443/Photos",
        "gdrive://my-drive/Photos?token=abc",
        "gdrive://my-drive/a/../b",
        "gdrive://my-drive/a/%2e%2e/b",
        "gdrive://my-drive/a/%2fb",
        "gdrive://my-drive/a//b",
        "gdrive://my-drive/%00bad",
        "gdrive://bad%2Fdrive/a",
        "dropbox://Photos/2026",
        "dropbox:/Photos",
        "dropbox://user@root/Photos",
        "dropbox://root:443/Photos",
        "dropbox:///Photos?access_token=x",
        "dropbox:///a/../b",
        "dropbox:///a/%2fb",
        "dropbox:///a//b",
        "dropbox:///%00",
    ] {
        assert!(
            EndpointUri::parse(bad).is_err(),
            "expected rejection for {bad:?}"
        );
    }

    let cfg = MudroomConfig::from_toml_str(
        r#"
        [cloud]
        part_size = "256KiB"
        [cloud.gdrive]
        endpoint = "http://127.0.0.1:9000"
        token_env = "MY_GD_TOKEN"
        [cloud.gdrive.oauth]
        token_url = "http://127.0.0.1:9000/oauth2/token"

        [cloud.dropbox]
        endpoint = "http://127.0.0.1:9001"
        content_endpoint = "http://127.0.0.1:9002"
        notify_endpoint = "http://127.0.0.1:9003"
        token_env = "MY_DB_TOKEN"
        "#,
    )
    .unwrap();
    assert_eq!(cfg.cloud.part_size, GDRIVE_CHUNK_ALIGN);
    assert_eq!(cfg.cloud.gdrive.token_env, "MY_GD_TOKEN");
    assert_eq!(cfg.cloud.dropbox.token_env, "MY_DB_TOKEN");

    for bad_toml in [
        "[cloud.gdrive]\ntoken = \"raw-secret\"",
        "[cloud.gdrive.oauth]\nrefresh_token = \"raw-secret\"",
        "[cloud.gdrive]\nendpoint = \"http://user:pw@127.0.0.1:9000\"",
        "[cloud.gdrive]\ntoken_env = \"bad-name!\"",
        "[cloud.dropbox]\ntoken = \"raw-secret\"",
        "[cloud.dropbox]\nendpoint = \"ftp://example.com\"",
        "[cloud.dropbox]\ncontent_endpoint = \"http://127.0.0.1:9002?tok=1\"",
    ] {
        assert!(
            MudroomConfig::from_toml_str(bad_toml).is_err(),
            "expected rejection for {bad_toml:?}"
        );
    }
}

#[test]
fn validate_workspace_doc_secret_free_checks_auth_contexts() {
    for bad in [
        r#"{"Authorization": "Bearer short1"}"#,
        r#"{"authorization":"Bearer short2"}"#,
        r#"{"authorization" : "Bearer short3"}"#,
        "Authorization: Bearer abc",
    ] {
        assert!(
            validate_workspace_doc_secret_free(bad).is_err(),
            "expected bearer rejection for {bad}"
        );
    }
    for ok in [
        r#"{"Authorization": "Bearer [REDACTED]"}"#,
        r#"{"note": "bearer of good news"}"#,
        r#"{"my_authorization": "bearer short"}"#,
    ] {
        assert!(
            validate_workspace_doc_secret_free(ok).is_ok(),
            "unexpected rejection for {ok}"
        );
    }
}
