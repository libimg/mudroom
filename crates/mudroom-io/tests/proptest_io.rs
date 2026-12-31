use std::fs;
use std::sync::Arc;

use mudroom_core::{
    CloudConfig, CollisionPolicy, EndpointUri, NasConfig, PathTransform, PathTransformConfig,
    RelPath, TransferMode, TransportConfig,
};
use mudroom_io::{
    BatchTransferRequest, DestEndpoint, FileEndpoint, HttpConfig, SeenStore, SourceEndpoint,
    TransportEngine, hash_file, open_dest_with, open_source_with,
};
use proptest::prelude::*;
use tempfile::TempDir;

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&n| (1..=500).contains(&n))
        .unwrap_or(12)
}

fn safe_name_strategy() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9][a-zA-Z0-9_-]{0,8}\\.(jpg|JPG|cr3|dng)"
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_io_fanout_transfer_and_seen_store_resume_idempotency(
        files in prop::collection::btree_map(safe_name_strategy(), prop::collection::vec(any::<u8>(), 1..=2048), 1..=5),
        collision_idx in 0usize..=2,
        n_dests in 1usize..=2,
    ) {
        let tmp = TempDir::new().unwrap();
        let src_dir = tmp.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        for (name, bytes) in &files {
            fs::write(src_dir.join(name), bytes).unwrap();
        }

        let mut dest_dirs = Vec::new();
        let mut dests: Vec<Arc<dyn DestEndpoint>> = Vec::new();
        for idx in 0..n_dests {
            let d = tmp.path().join(format!("dst-{idx}"));
            fs::create_dir_all(&d).unwrap();
            let ep = FileEndpoint::from_path(d.clone()).unwrap();
            dest_dirs.push(d);
            dests.push(Arc::new(ep));
        }

        let store = SeenStore::open(tmp.path().join("seen.db")).unwrap();
        let cfg = TransportConfig {
            threads: Some(2),
            ..TransportConfig::default()
        };
        let engine = TransportEngine::new(cfg, Some(store)).unwrap();
        let collision = match collision_idx {
            0 => CollisionPolicy::SkipIfSameHash,
            1 => CollisionPolicy::AutoSuffix,
            _ => CollisionPolicy::Overwrite,
        };
        let transform = Arc::new(
            PathTransform::compile(PathTransformConfig {
                template: "{blake3_8}/{stem}.{ext_lower}".to_owned(),
                collision,
                ..Default::default()
            })
            .unwrap(),
        );
        let source: Arc<dyn SourceEndpoint> =
            Arc::new(FileEndpoint::from_path(src_dir.clone()).unwrap());

        let rep1 = engine
            .transfer_batch(BatchTransferRequest {
                source: Arc::clone(&source),
                destinations: dests.clone(),
                entries: None,
                transform: Arc::clone(&transform),
                mode: TransferMode::Copy,
                resume: true,
            })
            .unwrap();
        prop_assert_eq!(rep1.files_failed, 0);
        prop_assert_eq!(rep1.files_succeeded, files.len());

        // Every destination has bit-identical content for every transferred file.
        for (name, bytes) in &files {
            let (src_hash, src_len) = hash_file(&src_dir.join(name)).unwrap();
            prop_assert_eq!(src_len, bytes.len() as u64);
            let rel_in = RelPath::parse(name).unwrap();
            let (stem, ext) = rel_in.stem_and_ext();
            let expected_rel = format!("{}/{}.{}", src_hash.short_hex_8(), stem, ext.to_ascii_lowercase());
            for d in &dest_dirs {
                let out_path = d.join(&expected_rel);
                prop_assert!(out_path.is_file(), "missing dest file {}", out_path.display());
                let (dst_hash, dst_len) = hash_file(&out_path).unwrap();
                prop_assert_eq!(dst_hash, src_hash);
                prop_assert_eq!(dst_len, src_len);
            }
        }

        // Second run with resume=true skips already-journaled items cleanly (0 bytes read).
        let rep2 = engine
            .transfer_batch(BatchTransferRequest {
                source,
                destinations: dests,
                entries: None,
                transform,
                mode: TransferMode::Copy,
                resume: true,
            })
            .unwrap();
        prop_assert_eq!(rep2.files_failed, 0);
        prop_assert_eq!(rep2.files_succeeded, files.len());
        prop_assert_eq!(rep2.total_bytes_read, 0);
    }

    #[test]
    fn prop_io_open_source_and_dest_supported_schemes(
        bucket in "[a-z][a-z0-9]{2,10}",
        prefix in "[a-z]{1,8}",
    ) {
        let http_cfg = HttpConfig::default();
        let mut cloud_cfg = CloudConfig::default();
        cloud_cfg.s3.anonymous = true;
        cloud_cfg.gcs.anonymous = true;
        cloud_cfg.azure.anonymous = true;
        let nas_cfg = NasConfig::default();

        let uris = [
            format!("https://cdn.example.com/{prefix}"),
            format!("s3://{bucket}/{prefix}"),
            format!("gs://{bucket}/{prefix}"),
            format!("az://{bucket}/container/{prefix}"),
        ];
        for raw in uris {
            let uri = EndpointUri::parse(&raw).unwrap();
            prop_assert!(
                open_source_with(&uri, &http_cfg, &cloud_cfg, &nas_cfg).is_ok(),
                "open_source_with failed for {raw}"
            );
            prop_assert!(
                open_dest_with(&uri, &http_cfg, &cloud_cfg, &nas_cfg).is_ok(),
                "open_dest_with failed for {raw}"
            );
        }

        // Unauthenticated non-anonymous cloud endpoints fail closed when no env credentials are set.
        if std::env::var_os("AWS_ACCESS_KEY_ID").is_none()
            && std::env::var_os("AWS_SECRET_ACCESS_KEY").is_none()
        {
            let s3_uri = EndpointUri::parse(&format!("s3://{bucket}/{prefix}")).unwrap();
            prop_assert!(
                open_source_with(&s3_uri, &http_cfg, &CloudConfig::default(), &nas_cfg).is_err()
            );
        }
    }
}
