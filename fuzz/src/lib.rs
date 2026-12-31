#![forbid(unsafe_code)]

//! Fuzz harness entrypoints and deterministic seed corpus replay for Mudroom's untrusted parser
//! and boundary surfaces.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use libimg_core::ResourceBudget;
use mudroom_catalog::{
    ActorId, CanonicalCatalogSnapshot, CatalogEvent, CatalogImporter, CatalogOp, CatalogState,
    HlcClock, ImportOptions, ImportSource, LightroomAdapter, SmartPredicate, XmpSidecar,
    decode_events_ndjson_with_limit, parse_cube_lut_str, parse_style_profile_str,
};
use mudroom_core::{
    AssetId, EndpointUri, EntryMeta, MudroomConfig, PathTransform, PathTransformConfig, RelPath,
    normalize_location_uri_prefix, parse_bytes, parse_query, parse_rate_mbps,
    parse_timestamp_utc_ms, percent_decode_utf8, redact_uri_credentials, strip_uri_credentials,
    uri_has_inline_password, validate_single_segment,
};
use mudroom_io::{HttpConfig, open_source};
use rusqlite::Connection;
use tempfile::TempDir;
use url::Url;

pub const MAX_TEXT_FUZZ_BYTES: usize = 64 * 1024;
pub const MAX_STRUCT_FUZZ_BYTES: usize = 256 * 1024;

fn slice_capped(data: &[u8], cap: usize) -> &[u8] {
    &data[..data.len().min(cap)]
}

/// Fuzz target 1: `SEARCH_DSL`, timestamp parser, `SmartPredicate::parse_dsl`, and error formatter.
pub fn fuzz_search_dsl_bytes(data: &[u8]) {
    let raw = slice_capped(data, MAX_TEXT_FUZZ_BYTES);
    let text = String::from_utf8_lossy(raw);
    if let Err(err) = parse_query(&text) {
        let formatted = err.format_with_input(&text);
        assert!(!formatted.is_empty());
    }
    let _ = parse_timestamp_utc_ms(&text);
    if let Ok(Some(pred)) = SmartPredicate::parse_dsl(&text) {
        let mut state = CatalogState::new("fuzz").expect("state");
        let mut clk = HlcClock::new(ActorId::parse("fuzz").expect("actor"), 1_700_000_000_000);
        let aid = AssetId::from_bytes([1u8; 32]);
        let _ = state.apply_event(
            &CatalogEvent::new(
                clk.tick(1_700_000_000_000),
                CatalogOp::UpsertAsset {
                    asset_id: aid,
                    byte_len: Some(1024),
                    format: Some("DNG".to_owned()),
                    pair_key: None,
                },
            )
            .expect("ev"),
        );
        if let Some(asset) = state.get_asset(aid) {
            let _ = pred.matches(&asset);
        }
    }
}

/// Fuzz target 2: `RelPath`, `PathTransform` templates, `EndpointUri`, redaction, and `.mudroom.toml`.
pub fn fuzz_template_and_endpoint_bytes(data: &[u8]) {
    let raw = slice_capped(data, MAX_TEXT_FUZZ_BYTES);
    let text = String::from_utf8_lossy(raw);

    if let Ok(rel) = RelPath::parse(&text) {
        assert!(!rel.as_str().starts_with('/'));
        assert!(!rel.as_str().contains('\\'));
        assert!(
            !rel.as_str()
                .split('/')
                .any(|s| matches!(s, "" | "." | ".."))
        );
    }
    let _ = validate_single_segment(&text);
    let _ = percent_decode_utf8(&text);
    let _ = parse_bytes(&text);
    let _ = parse_rate_mbps(&text);
    let _ = MudroomConfig::from_toml_str(&text);

    let redacted = redact_uri_credentials(&text);
    assert_eq!(redact_uri_credentials(&redacted), redacted);
    let _ = strip_uri_credentials(&text);
    let _ = uri_has_inline_password(&text);
    let _ = normalize_location_uri_prefix(&text);
    let _ = EndpointUri::parse(&text);
    let _ = EndpointUri::parse_http_base(&text);

    if let Ok(pt) = PathTransform::compile(PathTransformConfig {
        template: text.to_string(),
        ..Default::default()
    }) {
        let entry = EntryMeta {
            key: "DCIM/IMG_0001.CR3".to_owned(),
            size_bytes: Some(2048),
            mtime_ns: Some(1_700_000_000_000_000_000),
            etag: None,
            blake3: None,
        };
        if let Ok(Some(resolved)) = pt.resolve(&entry, None, 1, None) {
            assert!(!resolved.path.as_str().starts_with('/'));
            assert!(
                !resolved
                    .path
                    .as_str()
                    .split('/')
                    .any(|s| matches!(s, "" | "." | ".."))
            );
        }
    }
}

/// Fuzz target 3: `XmpSidecar` XML parser/round-trip, `.cube` LUT parser, and `StyleProfile` parser.
pub fn fuzz_xmp_sidecar_bytes(data: &[u8]) {
    let raw = slice_capped(data, MAX_STRUCT_FUZZ_BYTES);
    let text = String::from_utf8_lossy(raw);
    if let Ok(sidecar) = XmpSidecar::parse(&text)
        && let Ok(re_xml) = sidecar.to_xml_string()
    {
        let reparsed = XmpSidecar::parse(&re_xml);
        assert!(
            reparsed.is_ok(),
            "XmpSidecar::to_xml_string produced unparseable XML: {reparsed:?}"
        );
    }
    let budget = ResourceBudget {
        max_width: 256,
        max_height: 256,
        max_pixels: 65_536,
        max_live_bytes: 2 * 1024 * 1024,
        ..ResourceBudget::default()
    };
    let _ = parse_cube_lut_str(&text, &budget);
    let _ = parse_style_profile_str(&text, true);
    let _ = parse_style_profile_str(&text, false);
}

/// Fuzz target 4: Lightroom `.lrlibrary` JSON/SQLite manifests and `.lrcat` Lua develop settings.
pub fn fuzz_lrlibrary_and_lua_bytes(data: &[u8]) {
    let raw = slice_capped(data, MAX_STRUCT_FUZZ_BYTES);
    let text = String::from_utf8_lossy(raw);
    let Ok(tmp) = TempDir::new() else {
        return;
    };

    let import_opts = ImportOptions::new(ActorId::parse("fuzz").expect("actor"), "fuzz");

    // Exercise `.lrlibrary` manifest importer.
    let lrlib_dir = tmp.path().join("fuzz.lrlibrary");
    if fs::create_dir_all(&lrlib_dir).is_ok() {
        let _ = fs::write(lrlib_dir.join("lrlibrary.json"), raw);
        let _ = LightroomAdapter.import(&ImportSource::Path(lrlib_dir), &import_opts);
    }

    // Exercise `.lrcat` SQLite + `Adobe_imageDevelopSettings` Lua parser.
    let lrcat_path = tmp.path().join("fuzz.lrcat");
    if let Ok(conn) = Connection::open(&lrcat_path) {
        let schema_ok = conn
            .execute_batch(
                "CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath TEXT, relativePathFromCatalog TEXT, name TEXT);
                 CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder INTEGER, pathFromRoot TEXT);
                 CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, id_global TEXT, folder INTEGER, baseName TEXT, extension TEXT, idx_filename TEXT);
                 CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, id_global TEXT, rootFile INTEGER, masterImage INTEGER, copyName TEXT, rating REAL, pick REAL, colorLabels TEXT, fileFormat TEXT, orientation TEXT, captureTime TEXT);
                 CREATE TABLE Adobe_imageDevelopSettings (id_local INTEGER PRIMARY KEY, image INTEGER, text TEXT);
                 INSERT INTO AgLibraryRootFolder VALUES (1, '/tmp', '.', 'root');
                 INSERT INTO AgLibraryFolder VALUES (1, 1, '');
                 INSERT INTO AgLibraryFile VALUES (1, 'f1', 1, 'IMG_0001', 'DNG', 'IMG_0001.DNG');
                 INSERT INTO Adobe_images VALUES (1, 'img1', 1, NULL, NULL, 3.0, 0.0, NULL, 'DNG', 'AB', '2025-01-01T00:00:00');",
            )
            .is_ok();
        if schema_ok {
            let _ = conn.execute(
                "INSERT INTO Adobe_imageDevelopSettings (id_local, image, text) VALUES (1, 1, ?1)",
                [text.as_ref()],
            );
            drop(conn);
            let _ = LightroomAdapter.import(&ImportSource::Path(lrcat_path), &import_opts);
        }
    }
}

/// Fuzz target 5: CRDT NDJSON/snapshot wire codecs and HTTP route/header/URI boundaries.
pub fn fuzz_crdt_and_http_bytes(data: &[u8]) {
    let raw = slice_capped(data, MAX_STRUCT_FUZZ_BYTES);
    let text = String::from_utf8_lossy(raw);

    if let Ok(events) = decode_events_ndjson_with_limit(&text, MAX_STRUCT_FUZZ_BYTES) {
        let mut state = CatalogState::new("fuzz").expect("state");
        if state.apply_events(&events).is_ok() {
            assert_eq!(state.merged(&state), state);
        }
    }
    if let Ok(snap) = serde_json::from_str::<CanonicalCatalogSnapshot>(&text) {
        let mut state = CatalogState::new("fuzz").expect("state");
        state.merge(&snap.state);
        assert_eq!(state.merged(&state), state);
    }
    let _ = serde_json::from_str::<CatalogEvent>(&text);

    // Untrusted HTTP/route/header boundaries.
    let _ = serde_json::from_str::<Vec<EntryMeta>>(&text);
    let http_cfg = HttpConfig::default();
    if let Ok(uri) = EndpointUri::parse_http_base(&text) {
        let _ = open_source(&uri, &http_cfg);
    }
    if let Ok(parsed_url) = Url::parse(&format!(
        "http://127.0.0.1:7878/{}",
        text.trim_start_matches('/')
    )) {
        let mut params = BTreeMap::new();
        for (k, v) in parsed_url.query_pairs() {
            params.insert(k.into_owned(), v.into_owned());
        }
        let decoded_path = percent_decode_utf8(parsed_url.path().trim_start_matches('/'));
        if let Ok(rel) = decoded_path {
            let _ = RelPath::parse(&rel);
        }
    }
}

/// Deterministically replays every file inside `corpus_dir` against `runner`.
pub fn replay_corpus_dir(corpus_dir: &Path, runner: fn(&[u8])) -> usize {
    let mut files: Vec<_> = fs::read_dir(corpus_dir)
        .unwrap_or_else(|e| panic!("missing corpus dir {}: {e}", corpus_dir.display()))
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    assert!(
        !files.is_empty(),
        "seed corpus directory {} must not be empty",
        corpus_dir.display()
    );
    for path in &files {
        let bytes = fs::read(path)
            .unwrap_or_else(|e| panic!("failed reading seed {}: {e}", path.display()));
        runner(&bytes);
    }
    files.len()
}

#[cfg(test)]
mod replay_tests {
    use super::*;

    fn corpus_root(target: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("corpus")
            .join(target)
    }

    #[test]
    fn replay_fuzz_search_dsl_corpus() {
        let count = replay_corpus_dir(&corpus_root("fuzz_search_dsl"), fuzz_search_dsl_bytes);
        assert!(count >= 5);
    }

    #[test]
    fn replay_fuzz_template_and_endpoint_corpus() {
        let count = replay_corpus_dir(
            &corpus_root("fuzz_template_and_endpoint"),
            fuzz_template_and_endpoint_bytes,
        );
        assert!(count >= 5);
    }

    #[test]
    fn replay_fuzz_xmp_sidecar_corpus() {
        let count = replay_corpus_dir(&corpus_root("fuzz_xmp_sidecar"), fuzz_xmp_sidecar_bytes);
        assert!(count >= 5);
    }

    #[test]
    fn replay_fuzz_lrlibrary_and_lua_corpus() {
        let count = replay_corpus_dir(
            &corpus_root("fuzz_lrlibrary_and_lua"),
            fuzz_lrlibrary_and_lua_bytes,
        );
        assert!(count >= 5);
    }

    #[test]
    fn replay_fuzz_crdt_and_http_corpus() {
        let count = replay_corpus_dir(&corpus_root("fuzz_crdt_and_http"), fuzz_crdt_and_http_bytes);
        assert!(count >= 5);
    }
}
