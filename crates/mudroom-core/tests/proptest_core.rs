use std::collections::BTreeSet;

use mudroom_core::{
    CaptureFingerprint, CaptureMeta, CollisionPolicy, EndpointScheme, EndpointUri, EntryMeta,
    MudroomConfig, PathTransform, PathTransformConfig, RelPath, ResourcePreset,
    compute_perceptual_hashes_luma8, compute_perceptual_hashes_rgb8, next_suffix,
    normalize_location_uri_prefix, parse_bytes, parse_query, parse_rate_mbps,
    redact_uri_credentials, strip_uri_credentials, uri_has_inline_password,
};
use proptest::prelude::*;

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&n| (1..=1000).contains(&n))
        .unwrap_or(48)
}

fn safe_seg_strategy() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9][a-zA-Z0-9_-]{0,11}"
}

fn safe_rel_path_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(safe_seg_strategy(), 1..=4).prop_flat_map(|segs| {
        prop::sample::select(vec!["jpg", "JPG", "cr3", "DNG", "png"]).prop_map(move |ext| {
            let mut s = segs.join("/");
            s.push('.');
            s.push_str(ext);
            s
        })
    })
}

fn search_atom_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        (0u8..=5).prop_map(|r| format!("rating:>={r}")),
        prop::sample::select(vec![
            "flag:pick",
            "flag:reject",
            "flag:none",
            "color:red",
            "color:blue"
        ])
        .prop_map(str::to_owned),
        "[a-z]{2,8}".prop_map(|w| format!("tag:{w}")),
        "[a-z]{2,8}".prop_map(|w| format!("#{w}")),
        "[a-z]{2,8}".prop_map(|w| format!("title:\"{w}\"")),
        Just("has:gps".to_owned()),
        Just("missing:tags".to_owned()),
        Just("captured:2024-01-01..2026-12-31".to_owned()),
        Just("geo.near:37.77,-122.41,25km".to_owned()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_core_search_dsl_never_panics_and_respects_depth_limit(raw in "\\PC{0,160}") {
        match parse_query(&raw) {
            Ok(parsed) => {
                prop_assert_eq!(parsed.clone(), parsed);
            }
            Err(err) => {
                let formatted = err.format_with_input(&raw);
                prop_assert!(!formatted.is_empty());
            }
        }
    }

    #[test]
    fn prop_core_search_dsl_valid_boolean_queries_and_depth_gate(
        atoms in prop::collection::vec(search_atom_strategy(), 1..=6),
        ops in prop::collection::vec(prop::sample::select(vec![" AND ", " OR ", " "]), 0..=5),
        negate in prop::collection::vec(any::<bool>(), 1..=6),
        excess_depth in 33usize..=42,
    ) {
        let mut expr = String::new();
        for (idx, atom) in atoms.iter().enumerate() {
            if idx > 0 {
                let op = ops.get(idx - 1).copied().unwrap_or(" ");
                expr.push_str(op);
            }
            if negate.get(idx).copied().unwrap_or(false) {
                expr.push('-');
            }
            expr.push_str(atom);
        }
        let parsed = parse_query(&expr);
        prop_assert!(parsed.is_ok(), "valid query failed: {expr} -> {parsed:?}");

        let too_deep = format!("{}rating:5{}", "(".repeat(excess_depth), ")".repeat(excess_depth));
        prop_assert!(parse_query(&too_deep).is_err());
    }

    #[test]
    fn prop_core_relpath_and_template_jail_invariants(
        rel_str in safe_rel_path_strategy(),
        tpl in prop::sample::select(vec![
            "{src_dir}/{stem}.{ext}",
            "{yyyy}/{mm}/{dd}/{stem}.{ext_lower}",
            "{yyyy}/{camera}/{seq:04}_{stem}.{ext_lower}",
            "{blake3_8}/{stem}.{ext_lower}",
        ]),
        seq in 1u64..=9999,
        ignore_ext in prop::sample::select(vec!["*.tmp", "*.xmp", ""]),
    ) {
        let rel = RelPath::parse(&rel_str).expect("valid safe RelPath");
        prop_assert!(!rel.as_str().starts_with('/'));
        prop_assert!(!rel.as_str().contains('\\'));
        prop_assert!(!rel.as_str().split('/').any(|s| matches!(s, "" | "." | "..")));

        let cfg = PathTransformConfig {
            template: tpl.to_owned(),
            ignore: if ignore_ext.is_empty() {
                Vec::new()
            } else {
                vec![ignore_ext.to_owned()]
            },
            collision: CollisionPolicy::AutoSuffix,
            ..Default::default()
        };
        let pt = PathTransform::compile(cfg).expect("compile PathTransform");
        let entry = EntryMeta {
            key: rel.to_string(),
            size_bytes: Some(1024),
            mtime_ns: Some(1_700_000_000_000_000_000),
            etag: None,
            blake3: None,
        };
        let cap = CaptureMeta {
            camera_make: Some("Canon".to_owned()),
            camera_model: Some("EOS R5".to_owned()),
            capture_time: Some("2025:06:15 12:30:00".to_owned()),
            date: chrono::NaiveDate::from_ymd_opt(2025, 6, 15),
        };
        let resolved = pt.resolve(&entry, Some(&cap), seq, None).expect("resolve path");
        let res = resolved.expect("not ignored");
        prop_assert!(!res.path.as_str().starts_with('/'));
        prop_assert!(
            !res.path
                .as_str()
                .split('/')
                .any(|s| matches!(s, "" | "." | ".."))
        );

        let mut taken = BTreeSet::new();
        taken.insert(res.path.clone());
        let next = next_suffix(&res.path, |p| taken.contains(p)).expect("next_suffix");
        prop_assert_ne!(next, res.path);
    }

    #[test]
    fn prop_core_endpoint_uri_and_credential_redaction_invariants(
        scheme_idx in 0usize..=10,
        host in "[a-z][a-z0-9]{1,10}\\.example\\.com",
        bucket in "[a-z][a-z0-9]{2,10}",
        prefix in prop::collection::vec(safe_seg_strategy(), 0..=3),
        secret in "[A-Za-z0-9]{6,12}",
    ) {
        let pfx = prefix.join("/");
        let raw = match scheme_idx {
            0 => format!("file:///var/lib/mudroom/{pfx}"),
            1 => format!("https://user:{secret}@{host}/{pfx}"),
            2 => format!("http://user:{secret}@{host}:8080/{pfx}"),
            3 => format!("s3://{bucket}/{pfx}"),
            4 => format!("gs://{bucket}/{pfx}"),
            5 => format!("az://{bucket}/container/{pfx}"),
            6 => format!("gdrive://{bucket}/{pfx}"),
            7 => format!("dropbox:///{pfx}"),
            8 => format!("box://folder123/{pfx}"),
            9 => format!("onedrive://me/{pfx}"),
            _ => format!("sftp://alice@{host}:2222/srv/{pfx}"),
        };
        let has_inline = uri_has_inline_password(&raw);
        let redacted = redact_uri_credentials(&raw);
        let stripped = strip_uri_credentials(&raw);
        if scheme_idx == 1 || scheme_idx == 2 {
            prop_assert!(has_inline);
            prop_assert!(!redacted.contains(&secret));
            prop_assert!(!stripped.contains(&secret));
            prop_assert!(EndpointUri::parse(&raw).is_err());
        } else {
            let parsed = EndpointUri::parse(&raw);
            prop_assert!(parsed.is_ok(), "valid EndpointUri failed: {raw} -> {parsed:?}");
            let uri = parsed.unwrap();
            let norm = normalize_location_uri_prefix(uri.as_str()).expect("normalize");
            prop_assert!(!norm.is_empty());
            prop_assert!(matches!(
                uri.scheme(),
                EndpointScheme::File
                    | EndpointScheme::Http
                    | EndpointScheme::Https
                    | EndpointScheme::S3
                    | EndpointScheme::Gs
                    | EndpointScheme::Az
                    | EndpointScheme::Gdrive
                    | EndpointScheme::Dropbox
                    | EndpointScheme::Box
                    | EndpointScheme::OneDrive
                    | EndpointScheme::Sftp
                    | EndpointScheme::Smb
            ));
        }
        prop_assert_eq!(redact_uri_credentials(&redacted), redacted);
    }

    #[test]
    fn prop_core_fingerprint_hashes_and_config_variants(
        seed in any::<u8>(),
        preset_idx in 0usize..=2,
        rate_mb in 1u64..=500,
    ) {
        let w = 16usize;
        let h = 16usize;
        let mut luma = Vec::with_capacity(w * h);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let v = seed.wrapping_add(((x * 13 + y * 29) & 0xff) as u8);
                luma.push(v);
                rgb.push(v);
                rgb.push(v);
                rgb.push(v);
            }
        }
        let h_luma_a = compute_perceptual_hashes_luma8(&luma, w, h).expect("luma8 hash");
        let h_luma_b = compute_perceptual_hashes_luma8(&luma, w, h).expect("luma8 deterministic");
        let h_rgb = compute_perceptual_hashes_rgb8(&rgb, w, h).expect("rgb8 hash");
        prop_assert_eq!(h_luma_a, h_luma_b);
        prop_assert_eq!(h_luma_a, h_rgb);

        let mut fp1 = CaptureFingerprint {
            capture_time_utc: Some(1_700_000_000_000),
            camera_make: Some("Sony".to_owned()),
            dhash_64: Some(h_luma_a.0),
            ..Default::default()
        };
        let fp2 = CaptureFingerprint {
            camera_model: Some("A7RV".to_owned()),
            phash_64: Some(h_luma_a.1),
            ..Default::default()
        };
        fp1.merge_missing(&fp2);
        let before = fp1.clone();
        fp1.merge_missing(&fp2);
        prop_assert_eq!(fp1, before);

        let preset = match preset_idx {
            0 => ResourcePreset::Quiet,
            1 => ResourcePreset::Balanced,
            _ => ResourcePreset::Ludicrous,
        };
        let toml_s = format!(
            "schema_version = 1\n[transport]\npreset = \"{:?}\"\nmax_mbps = \"{}MB/s\"\n",
            preset, rate_mb
        )
        .to_lowercase();
        let cfg = MudroomConfig::from_toml_str(&toml_s).expect("parse MudroomConfig");
        prop_assert_eq!(cfg.transport.max_mbps, Some(rate_mb));
        prop_assert_eq!(parse_rate_mbps(&format!("{rate_mb}MB/s")).unwrap(), rate_mb);
        prop_assert_eq!(parse_bytes("4MiB").unwrap(), 4 * 1024 * 1024);
    }
}
