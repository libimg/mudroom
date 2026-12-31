use std::{
    fs,
    path::{Path, PathBuf},
};

use libimg_io::deflate::{CompressionLevel, compress_deflate, crc32};
use mudroom_catalog::{
    ActorId, CanonicalJsonAdapter, CaptureOneAdapter, CaptureOnePickMapping, CatalogError,
    CatalogExporter, CatalogFormat, CatalogImporter, ColorLabel, ColorLabelPolicy,
    ConversionPolicy, ConversionReport, ExportOptions, ExportTarget, FidelityTier, Flag,
    ImportOptions, ImportSource, LightroomAdapter, ParametricEditPolicy, PickRejectPolicy, Rating,
    SidecarNaming, SmartPredicate, TagPath, VirtualCopyPolicy, XmpSidecar, convert_catalog,
};
use mudroom_core::AssetId;
use rusqlite::{Connection, params};
use tempfile::TempDir;

fn actor(s: &str) -> ActorId {
    ActorId::parse(s).unwrap()
}

fn hash_file(path: &Path) -> AssetId {
    AssetId(blake3::hash(&fs::read(path).unwrap()))
}

fn build_synthetic_lrcat(dir: &Path, raw_rel: &str, raw_bytes: &[u8]) -> (PathBuf, AssetId) {
    let media_root = dir.join("photos");
    let media_path = media_root.join(raw_rel);
    fs::create_dir_all(media_path.parent().unwrap()).unwrap();
    fs::write(&media_path, raw_bytes).unwrap();
    let raw_id = AssetId(blake3::hash(raw_bytes));

    // Companion `<stem>.xmp` with Adobe `crs:` attributes + AI mask passthrough.
    let stem = media_path.file_stem().unwrap().to_str().unwrap();
    let xmp_path = media_path.parent().unwrap().join(format!("{stem}.xmp"));
    let xmp_xml = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/">
  <rdf:Description rdf:about=""
   xmp:Rating="4"
   xmp:Label="Green"
   crs:Version="15.4"
   crs:ProcessVersion="11.0"
   crs:Exposure2012="0.75"
   crs:Temperature="5400"
   crs:Tint="8"
   crs:Contrast2012="12"
   crs:Highlights2012="-35"
   crs:Shadows2012="25"
   crs:CropTop="0.05"
   crs:CropLeft="0.1"
   crs:CropBottom="0.95"
   crs:CropRight="0.9"
   crs:CropAngle="1.5"
   crs:HasCrop="True">
   <crs:ToneCurvePV2012>
    <rdf:Seq>
     <rdf:li>0, 0</rdf:li>
     <rdf:li>128, 140</rdf:li>
     <rdf:li>255, 255</rdf:li>
    </rdf:Seq>
   </crs:ToneCurvePV2012>
   <crs:MaskGroupBasedCorrections><rdf:Seq><rdf:li>SkyMask</rdf:li></rdf:Seq></crs:MaskGroupBasedCorrections>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
    fs::write(&xmp_path, xmp_xml).unwrap();

    let lrcat_path = dir.join("studio.lrcat");
    let conn = Connection::open(&lrcat_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE AgLibraryRootFolder (
             id_local INTEGER PRIMARY KEY, id_global TEXT, absolutePath TEXT, name TEXT, relativePathFromCatalog TEXT
         );
         CREATE TABLE AgLibraryFolder (
             id_local INTEGER PRIMARY KEY, id_global TEXT, pathFromRoot TEXT, rootFolder INTEGER
         );
         CREATE TABLE AgLibraryFile (
             id_local INTEGER PRIMARY KEY, id_global TEXT, baseName TEXT, extension TEXT, folder INTEGER, idx_filename TEXT
         );
         CREATE TABLE Adobe_images (
             id_local INTEGER PRIMARY KEY, id_global TEXT, rootFile INTEGER, masterImage INTEGER, copyName TEXT,
             rating REAL, pick REAL, colorLabels TEXT, fileFormat TEXT, orientation TEXT, captureTime TEXT
         );
         CREATE TABLE AgInternedExifCameraMake (id_local INTEGER PRIMARY KEY, value TEXT);
         CREATE TABLE AgInternedExifCameraModel (id_local INTEGER PRIMARY KEY, value TEXT);
         CREATE TABLE AgInternedExifLens (id_local INTEGER PRIMARY KEY, value TEXT);
         CREATE TABLE AgHarvestedExifMetadata (
             id_local INTEGER PRIMARY KEY, image INTEGER, cameraMakeRef INTEGER, cameraModelRef INTEGER, lensRef INTEGER, gpsLatitude REAL, gpsLongitude REAL
         );
         CREATE TABLE AgLibraryKeyword (id_local INTEGER PRIMARY KEY, id_global TEXT, name TEXT, parent INTEGER);
         CREATE TABLE AgLibraryKeywordImage (id_local INTEGER PRIMARY KEY, image INTEGER, tag INTEGER);
         CREATE TABLE AgLibraryCollection (id_local INTEGER PRIMARY KEY, creationId TEXT, name TEXT, parent INTEGER, systemOnly INTEGER);
         CREATE TABLE AgLibraryCollectionImage (id_local INTEGER PRIMARY KEY, collection INTEGER, image INTEGER, positionInCollection REAL);
         CREATE TABLE AgLibraryCollectionContent (id_local INTEGER PRIMARY KEY, collection INTEGER, owningModule TEXT, content TEXT);
         CREATE TABLE AgLibraryFolderStackImage (id_local INTEGER PRIMARY KEY, stack INTEGER, image INTEGER);",
    )
    .unwrap();

    let rel_p = Path::new(raw_rel);
    let folder_rel = rel_p
        .parent()
        .and_then(|p| p.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(String::new, |s| format!("{s}/"));
    let file_name = rel_p.file_name().unwrap().to_str().unwrap();
    let base_name = rel_p.file_stem().unwrap().to_str().unwrap();
    let ext = rel_p.extension().unwrap().to_str().unwrap();

    conn.execute(
        "INSERT INTO AgLibraryRootFolder VALUES (1, 'r1', ?1, 'photos', 'photos')",
        params![media_root.to_string_lossy().as_ref()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgLibraryFolder VALUES (10, 'f1', ?1, 1)",
        params![folder_rel],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgLibraryFile VALUES (100, 'file-1', ?1, ?2, 10, ?3)",
        params![base_name, ext, file_name],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO Adobe_images VALUES (1000, 'img-master', 100, NULL, NULL, 4.0, 1.0, 'Green', 'RAW', 'AB', '2026-12-29T10:15:30Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO Adobe_images VALUES (1001, 'img-vc', 100, 1000, 'B&W Print', 4.0, 1.0, 'Green', 'RAW', 'AB', '2026-12-29T10:15:30Z')",
        [],
    )
    .unwrap();

    conn.execute(
        "INSERT INTO AgInternedExifCameraMake VALUES (1, 'Canon')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgInternedExifCameraModel VALUES (1, 'EOS R5')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgInternedExifLens VALUES (1, 'RF 50mm F1.2L')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgHarvestedExifMetadata VALUES (1, 1000, 1, 1, 1, 35.0116, 135.7681)",
        [],
    )
    .unwrap();

    conn.execute(
        "INSERT INTO AgLibraryKeyword VALUES (1, 'k1', 'Trip', NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgLibraryKeyword VALUES (2, 'k2', 'Japan', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgLibraryKeyword VALUES (3, 'k3', 'Kyoto', 2)",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO AgLibraryKeywordImage VALUES (1, 1000, 3)", [])
        .unwrap();

    conn.execute(
        "INSERT INTO AgLibraryCollection VALUES (1, 'com.adobe.ag.library.group', '2026 Shoots', NULL, 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgLibraryCollection VALUES (2, 'com.adobe.ag.library.collection', 'Favorites', 1, 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgLibraryCollection VALUES (3, 'com.adobe.ag.library.smart_collection', '5-Star Picks', 1, 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgLibraryCollectionImage VALUES (1, 2, 1000, 0.0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgLibraryCollectionImage VALUES (2, 2, 1001, 1.0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgLibraryCollectionContent VALUES (1, 3, 'ag.smart', '{\"op\":\"rating_gte\",\"arg\":5}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO AgLibraryFolderStackImage VALUES (1, 77, 1000)",
        [],
    )
    .unwrap();

    (lrcat_path, raw_id)
}

/// Minimal clean-room ZIP builder for testing Capture One `.eip` containers (`Stored` & `Deflate`).
fn build_zip_archive(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    struct Rec {
        name: Vec<u8>,
        method: u16,
        crc: u32,
        comp_len: u32,
        uncomp_len: u32,
        lfh_offset: u32,
    }
    let mut out = Vec::new();
    let mut recs = Vec::new();

    for &(name, data, deflate) in entries {
        let crc = crc32(data);
        let (method, payload) = if deflate {
            (8u16, compress_deflate(data, CompressionLevel::Default))
        } else {
            (0u16, data.to_vec())
        };
        let lfh_offset = out.len() as u32;
        let name_bytes = name.as_bytes();

        // LFH (30 bytes + name)
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&payload);

        recs.push(Rec {
            name: name_bytes.to_vec(),
            method,
            crc,
            comp_len: payload.len() as u32,
            uncomp_len: data.len() as u32,
            lfh_offset,
        });
    }

    let cd_offset = out.len() as u32;
    for r in &recs {
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&(3u16 << 8 | 20u16).to_le_bytes()); // unix made_by
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&r.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&r.crc.to_le_bytes());
        out.extend_from_slice(&r.comp_len.to_le_bytes());
        out.extend_from_slice(&r.uncomp_len.to_le_bytes());
        out.extend_from_slice(&(r.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(0o100_644u32 << 16).to_le_bytes()); // regular file mode
        out.extend_from_slice(&r.lfh_offset.to_le_bytes());
        out.extend_from_slice(&r.name);
    }
    let cd_size = (out.len() as u32) - cd_offset;

    // EOCD (22 bytes)
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(recs.len() as u16).to_le_bytes());
    out.extend_from_slice(&(recs.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn conversion_policy_emits_all_six_judgment_calls_in_report() {
    let policy = ConversionPolicy::default();
    let notes = policy.judgment_call_notes();
    let topics: Vec<&str> = notes.iter().map(|n| n.topic.as_str()).collect();
    assert_eq!(
        topics,
        vec![
            "pick_reject_flags",
            "color_labels",
            "folders_vs_collections",
            "virtual_copies_variants",
            "sidecar_naming_collision_guard",
            "parametric_edits_vs_passthrough",
        ]
    );

    let mut report = ConversionReport::new(
        "lightroom",
        mudroom_catalog::ConversionDirection::Import,
        false,
    );
    report.attach_policy(&policy);
    let json = serde_json::to_string(&report).unwrap();
    let back: ConversionReport = serde_json::from_str(&json).unwrap();
    assert_eq!(back.policy.unwrap(), policy);
    assert_eq!(back.judgment_calls.len(), 6);
}

#[test]
fn lightroom_lrcat_lock_safety_readonly_and_opt_in_copy_export() {
    let tmp = TempDir::new().unwrap();
    let raw_bytes = b"SYNTHETIC-CANON-CR3-PAYLOAD-0001";
    let (lrcat_path, raw_id) = build_synthetic_lrcat(tmp.path(), "Day1/IMG_0001.CR3", raw_bytes);
    let lrcat_hash_before = hash_file(&lrcat_path);
    let raw_hash_before = hash_file(&tmp.path().join("photos/Day1/IMG_0001.CR3"));

    // 1. Fail closed on `.lrcat-lock`, `.lrcat.lock`, and non-empty `-wal`.
    let lock1 = tmp.path().join("studio.lrcat-lock");
    fs::write(&lock1, b"pid=1234").unwrap();
    let err = LightroomAdapter
        .import(
            &ImportSource::Path(lrcat_path.clone()),
            &ImportOptions::new(actor("lr-test"), "studio"),
        )
        .unwrap_err();
    assert!(matches!(err, CatalogError::Conflict(_)));

    // 2. `--ignore-locks` bypasses via isolated read-only snapshot copy + warning.
    let mut ignore_opts = ImportOptions::new(actor("lr-test"), "studio");
    ignore_opts.ignore_locks = true;
    ignore_opts.include_lossless_diagnostics = true;
    let out = LightroomAdapter
        .import(&ImportSource::Path(lrcat_path.clone()), &ignore_opts)
        .unwrap();
    assert!(!out.report.warnings.is_empty());
    fs::remove_file(&lock1).unwrap();

    let wal_lock = tmp.path().join("studio.lrcat-wal");
    fs::write(&wal_lock, b"dirty-wal-bytes").unwrap();
    assert!(matches!(
        LightroomAdapter.import(
            &ImportSource::Path(lrcat_path.clone()),
            &ImportOptions::new(actor("lr-test"), "studio"),
        ),
        Err(CatalogError::Conflict(_))
    ));
    fs::remove_file(&wal_lock).unwrap();

    // 3. Verify imported asset, virtual copy, EXIF, keywords, collections, edits, and passthrough.
    assert_eq!(out.state.active_assets().len(), 1);
    let asset = out.state.get_asset(raw_id).unwrap();
    assert_eq!(asset.metadata.rating, Rating::new(4).unwrap());
    assert_eq!(asset.metadata.flag, Flag::Pick);
    assert_eq!(
        asset.metadata.color_label,
        Some(ColorLabel::parse("Green").unwrap())
    );
    assert_eq!(asset.metadata.camera_make.as_deref(), Some("Canon"));
    assert_eq!(asset.metadata.camera_model.as_deref(), Some("EOS R5"));
    assert_eq!(asset.metadata.lens.as_deref(), Some("RF 50mm F1.2L"));
    assert!(asset.metadata.gps.is_some());
    assert!(
        asset
            .metadata
            .tags
            .contains(&TagPath::parse("Trip|Japan|Kyoto").unwrap())
    );
    assert_eq!(asset.variants.len(), 2);
    let master = asset
        .variants
        .get(&mudroom_catalog::VariantId::master())
        .unwrap();
    assert_eq!(master.edit_delta.ev_delta, Some(0.75));
    assert_eq!(master.edit_delta.wb_temp_k, Some(5400.0));
    assert!(master.edit_delta.crop.is_some());
    assert!(master.foreign_passthrough.contains_key("crs"));
    assert!(out.report.count_tier(FidelityTier::Approximate) > 0);
    assert!(out.report.count_tier(FidelityTier::Passthrough) > 0);
    assert_eq!(out.state.active_collections().len(), 3);

    // Source files were NEVER mutated.
    assert_eq!(hash_file(&lrcat_path), lrcat_hash_before);
    assert_eq!(
        hash_file(&tmp.path().join("photos/Day1/IMG_0001.CR3")),
        raw_hash_before
    );

    // 4. Direct `.lrcat` export requires opt-in, supports dry-run, and creates verified backup.
    let copy_lrcat = tmp.path().join("exported.lrcat");
    assert!(matches!(
        LightroomAdapter.export(
            &out.state,
            &ExportTarget::Path(copy_lrcat.clone()),
            &ExportOptions::default(),
        ),
        Err(CatalogError::Conflict(_))
    ));
    let dry = LightroomAdapter
        .export(
            &out.state,
            &ExportTarget::Path(copy_lrcat.clone()),
            &ExportOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(dry.dry_run);
    assert!(!copy_lrcat.exists());

    let db_opts = ExportOptions {
        allow_db_copy_write: true,
        ..Default::default()
    };
    LightroomAdapter
        .export(
            &out.state,
            &ExportTarget::Path(copy_lrcat.clone()),
            &db_opts,
        )
        .unwrap();
    assert!(copy_lrcat.exists());
    // Second write to existing `.lrcat` produces a verified `.mudroom.bak` backup.
    let second_rep = LightroomAdapter
        .export(
            &out.state,
            &ExportTarget::Path(copy_lrcat.clone()),
            &db_opts,
        )
        .unwrap();
    assert!(tmp.path().join("exported.lrcat.mudroom.bak").exists());
    assert!(second_rep.warnings.iter().any(|w| w.contains("backup")));
}

#[test]
fn lightroom_xmp_export_guards_raw_jpeg_collisions_and_preserves_foreign_crs() {
    let tmp = TempDir::new().unwrap();
    let xmp_dir = tmp.path().join("xmp_out");

    // Create a state with RAW + JPEG sharing stem `Day1/IMG_0001`.
    let raw_id = AssetId(blake3::hash(b"RAW-BYTES"));
    let jpg_id = AssetId(blake3::hash(b"JPG-BYTES"));
    let mut state = mudroom_catalog::CatalogState::new("pair-test").unwrap();
    let mut clock = mudroom_catalog::HlcClock::new(actor("w"), 1_000);
    let ep = mudroom_core::EndpointUri::parse("file:///shoots").unwrap();

    for (id, rel_s, rating) in [
        (raw_id, "Day1/IMG_0001.CR3", 5),
        (jpg_id, "Day1/IMG_0001.JPG", 3),
    ] {
        for op in [
            mudroom_catalog::CatalogOp::UpsertAsset {
                asset_id: id,
                byte_len: Some(100),
                format: None,
                pair_key: None,
            },
            mudroom_catalog::CatalogOp::SetRating {
                asset_id: id,
                rating: Rating::new(rating).unwrap(),
            },
            mudroom_catalog::CatalogOp::UpsertLocation {
                asset_id: id,
                binding: mudroom_catalog::LocationBinding {
                    endpoint_uri: ep.clone(),
                    rel_path: mudroom_core::RelPath::parse(rel_s).unwrap(),
                    role: Default::default(),
                    present: true,
                    byte_len: Some(100),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        ] {
            let ev = mudroom_catalog::CatalogEvent::new(clock.tick(1_001), op).unwrap();
            state.apply_event(&ev).unwrap();
        }
    }

    let rep = LightroomAdapter
        .export(
            &state,
            &ExportTarget::Path(xmp_dir.clone()),
            &ExportOptions::default(),
        )
        .unwrap();
    assert_eq!(rep.sidecars_written, 2);
    // Both assets promoted to collision-safe `<file>.<ext>.xmp`!
    assert!(xmp_dir.join("Day1/IMG_0001.CR3.xmp").is_file());
    assert!(xmp_dir.join("Day1/IMG_0001.JPG.xmp").is_file());
    let cr3_xmp = XmpSidecar::read_file(&xmp_dir.join("Day1/IMG_0001.CR3.xmp")).unwrap();
    let jpg_xmp = XmpSidecar::read_file(&xmp_dir.join("Day1/IMG_0001.JPG.xmp")).unwrap();
    assert_eq!(cr3_xmp.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(jpg_xmp.metadata.rating, Rating::new(3).unwrap());

    // Foreign multi-line `crs:` passthrough (MaskGroupBasedCorrections with wrapped attr, Version)
    // and exact ToneCurvePV2012 survive `Lightroom -> Canonical -> XMP` cleanly into valid XML.
    let src_dir = tmp.path().join("lr_xmp_src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("A.NEF"), b"RAW-A-NEF").unwrap();
    fs::write(
        src_dir.join("A.NEF.xmp"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/">
  <rdf:Description rdf:about=""
   xmp:Rating="4"
   crs:Version="15.4"
   crs:Exposure2012="0.6">
   <crs:ToneCurvePV2012>
    <rdf:Seq>
     <rdf:li>0, 0</rdf:li>
     <rdf:li>128, 150</rdf:li>
     <rdf:li>255, 255</rdf:li>
    </rdf:Seq>
   </crs:ToneCurvePV2012>
   <crs:ToneCurvePV2012Blue>
    <rdf:Seq>
     <rdf:li>0, 10</rdf:li>
     <rdf:li>255, 240</rdf:li>
    </rdf:Seq>
   </crs:ToneCurvePV2012Blue>
   <crs:MaskGroupBasedCorrections>
    <rdf:Seq>
     <rdf:li>
      <rdf:Description
       crs:What="Mask/Image"
       crs:CorrectionName="SubjectMask"/>
     </rdf:li>
    </rdf:Seq>
   </crs:MaskGroupBasedCorrections>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#,
    )
    .unwrap();
    let lr_in = LightroomAdapter
        .import(
            &ImportSource::Path(src_dir),
            &ImportOptions::new(actor("w"), "crs-rt"),
        )
        .unwrap();
    let a = lr_in
        .state
        .get_asset(AssetId(blake3::hash(b"RAW-A-NEF")))
        .unwrap();
    let mv = a
        .variants
        .get(&mudroom_catalog::VariantId::master())
        .unwrap();
    assert_eq!(mv.edit_delta.ev_delta, Some(0.6));
    assert_eq!(mv.edit_delta.tone_curve.len(), 3);
    assert_eq!(mv.edit_delta.tone_curve[1].y, 150.0);

    let fresh_xmp_dir = tmp.path().join("fresh_xmp_out");
    let mut pass_opts = ExportOptions::default();
    pass_opts.policy.parametric_edits = ParametricEditPolicy::PassthroughOnly;
    LightroomAdapter
        .export(
            &lr_in.state,
            &ExportTarget::Path(fresh_xmp_dir.clone()),
            &pass_opts,
        )
        .unwrap();
    let exported_xml = fs::read_to_string(fresh_xmp_dir.join("A.xmp")).unwrap();
    assert!(
        XmpSidecar::parse(&exported_xml).is_ok(),
        "exported XMP must remain valid XML: {exported_xml}"
    );
    assert_eq!(
        exported_xml
            .matches("<crs:MaskGroupBasedCorrections>")
            .count(),
        1
    );
    assert_eq!(exported_xml.matches("<crs:ToneCurvePV2012>").count(), 1);
    assert!(exported_xml.contains("SubjectMask"));
    assert!(exported_xml.contains("Mask/Image"));
    assert!(exported_xml.contains("15.4"));
    assert!(!exported_xml.contains("crs:crs:What"));
}

#[test]
fn capture_one_session_cos_seven_colors_and_pick_policies() {
    let tmp = TempDir::new().unwrap();
    let session = tmp.path().join("Session1");
    let selects_dir = session.join("Selects");
    let trash_dir = session.join("Trash");
    let settings_dir = session.join("CaptureOne/Settings150");
    fs::create_dir_all(&selects_dir).unwrap();
    fs::create_dir_all(&trash_dir).unwrap();
    fs::create_dir_all(&settings_dir).unwrap();

    fs::write(selects_dir.join("A001.IIQ"), b"PHASE-ONE-IIQ-A001").unwrap();
    fs::write(trash_dir.join("A002.IIQ"), b"PHASE-ONE-IIQ-A002").unwrap();
    fs::write(
        settings_dir.join("A001.IIQ.cos"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<IMG>
 <DL>
  <SL Engine="1500">
   <E K="Rating" V="5" />
   <E K="ColorTag" V="2" />
   <E K="Exposure" V="0.5" />
   <E K="ColorBalanceKelvin" V="6100" />
   <E K="ColorBalanceTint" V="-4" />
   <E K="Contrast" V="10" />
   <E K="Crop" V="0.1,0.1,0.9,0.9" />
  </SL>
  <LAYER Name="Skin Heal"><MASK Id="m1" /></LAYER>
 </DL>
</IMG>"#,
    )
    .unwrap();

    let mut opts = ImportOptions::new(actor("c1-test"), "c1-session");
    let out = CaptureOneAdapter
        .import(&ImportSource::Path(session.clone()), &opts)
        .unwrap();
    assert_eq!(out.state.active_assets().len(), 2);

    let a1 = out
        .state
        .get_asset(AssetId(blake3::hash(b"PHASE-ONE-IIQ-A001")))
        .unwrap();
    assert_eq!(a1.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(
        a1.metadata.color_label,
        Some(ColorLabel::parse("Orange").unwrap())
    );
    assert_eq!(a1.metadata.flag, Flag::Pick);
    let m1 = a1
        .variants
        .get(&mudroom_catalog::VariantId::master())
        .unwrap();
    assert_eq!(m1.edit_delta.ev_delta, Some(0.5));
    assert_eq!(m1.edit_delta.wb_temp_k, Some(6100.0));
    assert!(
        m1.foreign_passthrough
            .get("cos")
            .unwrap()
            .contains("Skin Heal")
    );

    let a2 = out
        .state
        .get_asset(AssetId(blake3::hash(b"PHASE-ONE-IIQ-A002")))
        .unwrap();
    assert_eq!(a2.metadata.flag, Flag::Reject);

    // Policy override: `ExplicitFlagOnly` suppresses Selects/Trash inference.
    opts.policy.capture_one_pick = CaptureOnePickMapping::ExplicitFlagOnly;
    let out_explicit = CaptureOneAdapter
        .import(&ImportSource::Path(session.clone()), &opts)
        .unwrap();
    let a1_exp = out_explicit
        .state
        .get_asset(AssetId(blake3::hash(b"PHASE-ONE-IIQ-A001")))
        .unwrap();
    assert_eq!(a1_exp.metadata.flag, Flag::None);

    // Exporting 7-color `Orange` to Lightroom with `StrictFiveColor` collapses `Orange -> Yellow`.
    let lr_xmp_dir = tmp.path().join("lr_strict5");
    let mut strict_exp = ExportOptions::default();
    strict_exp.policy.color_labels = ColorLabelPolicy::StrictFiveColor;
    let rep = LightroomAdapter
        .export(
            &out.state,
            &ExportTarget::Path(lr_xmp_dir.clone()),
            &strict_exp,
        )
        .unwrap();
    assert!(
        rep.diagnostics.iter().any(|d| {
            d.tier == FidelityTier::Approximate && d.message.contains("StrictFiveColor")
        })
    );
    let a1_xmp = XmpSidecar::read_file(&lr_xmp_dir.join("Selects/A001.xmp")).unwrap();
    assert_eq!(
        a1_xmp.metadata.color_label,
        Some(ColorLabel::parse("Yellow").unwrap())
    );
}

#[test]
fn capture_one_eip_hashes_inner_raw_and_rejects_traversal_and_zip_bombs() {
    let tmp = TempDir::new().unwrap();
    let raw_payload = b"PHASE-ONE-IQ4-150MP-RAW-DATA-STREAM-XYZ".repeat(32);
    let expected_id = AssetId(blake3::hash(&raw_payload));

    let cos_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<IMG><DL><SL Engine="1500"><E K="Rating" V="4" /><E K="ColorTag" V="6" /><E K="Exposure" V="-0.25" /></SL><LAYER Name="L1" /></DL></IMG>"#;

    // 1. Valid `.eip` with Stored RAW and Deflated `.cos` + `.icc` + `.comask` shares identity with unpacked RAW.
    let valid_eip = build_zip_archive(&[
        ("IMG_0042.IIQ", &raw_payload, false),
        ("Settings150/IMG_0042.IIQ.cos", cos_xml, true),
        ("profile.icc", b"ICC-DATA", false),
        ("mask.comask", b"COMASK-DATA", false),
    ]);
    let eip_path = tmp.path().join("IMG_0042.eip");
    fs::write(&eip_path, &valid_eip).unwrap();

    let out = CaptureOneAdapter
        .import(
            &ImportSource::Path(eip_path),
            &ImportOptions::new(actor("eip"), "c1"),
        )
        .unwrap();
    let asset = out
        .state
        .get_asset(expected_id)
        .expect("inner RAW blake3 must match");
    assert_eq!(asset.metadata.rating, Rating::new(4).unwrap());
    assert_eq!(
        asset.metadata.color_label,
        Some(ColorLabel::parse("Pink").unwrap())
    );
    assert_eq!(
        asset
            .variants
            .get(&mudroom_catalog::VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(-0.25)
    );
    assert!(
        out.report
            .diagnostics
            .iter()
            .any(|d| d.field.contains("mask.comask"))
    );

    // 2. Deflated RAW inside `.eip` also yields exact inner `blake3`.
    let deflated_eip = build_zip_archive(&[("IMG_0042.IIQ", &raw_payload, true)]);
    let out_deflate = CaptureOneAdapter
        .import(
            &ImportSource::Bytes {
                name: "IMG_0042.eip".to_owned(),
                data: deflated_eip,
            },
            &ImportOptions::new(actor("eip"), "c1"),
        )
        .unwrap();
    assert!(out_deflate.state.get_asset(expected_id).is_some());

    // 3. Reject path traversal `../evil.iiq`.
    let traversal_eip = build_zip_archive(&[("../evil.iiq", b"bad", false)]);
    assert!(
        CaptureOneAdapter
            .import(
                &ImportSource::Bytes {
                    name: "traversal.eip".to_owned(),
                    data: traversal_eip,
                },
                &ImportOptions::new(actor("eip"), "c1"),
            )
            .is_err()
    );

    // 4. Reject absolute path `/etc/passwd`.
    let abs_eip = build_zip_archive(&[("/etc/passwd", b"bad", false)]);
    assert!(
        CaptureOneAdapter
            .import(
                &ImportSource::Bytes {
                    name: "abs.eip".to_owned(),
                    data: abs_eip,
                },
                &ImportOptions::new(actor("eip"), "c1"),
            )
            .is_err()
    );

    // 5. Reject ratio zip-bomb (patch uncompressed_size in LFH + CD to 100 MiB while compressed is small).
    let mut bomb_eip = build_zip_archive(&[("bomb.iiq", b"0123456789", true)]);
    let huge = 100 * 1024 * 1024u32;
    bomb_eip[22..26].copy_from_slice(&huge.to_le_bytes());
    let cd_pos = bomb_eip
        .windows(4)
        .position(|w| w == 0x0201_4b50u32.to_le_bytes())
        .unwrap();
    bomb_eip[cd_pos + 24..cd_pos + 28].copy_from_slice(&huge.to_le_bytes());
    let bomb_err = CaptureOneAdapter
        .import(
            &ImportSource::Bytes {
                name: "bomb.eip".to_owned(),
                data: bomb_eip,
            },
            &ImportOptions::new(actor("eip"), "c1"),
        )
        .unwrap_err()
        .to_string();
    assert!(
        bomb_err.to_ascii_lowercase().contains("ratio"),
        "unexpected bomb error: {bomb_err}"
    );

    // 6. Reject header-lying deflate stream (declares 500 bytes, actually inflates to 4096 bytes).
    let real_big = vec![b'Z'; 4096];
    let fake_small_crc = crc32(&real_big);
    let mut crafted_lie = build_zip_archive(&[("lie.iiq", &real_big, true)]);
    let fake_uncomp = 500u32;
    crafted_lie[22..26].copy_from_slice(&fake_uncomp.to_le_bytes());
    crafted_lie[14..18].copy_from_slice(&fake_small_crc.to_le_bytes());
    let lie_cd = crafted_lie
        .windows(4)
        .position(|w| w == 0x0201_4b50u32.to_le_bytes())
        .unwrap();
    crafted_lie[lie_cd + 24..lie_cd + 28].copy_from_slice(&fake_uncomp.to_le_bytes());
    crafted_lie[lie_cd + 16..lie_cd + 20].copy_from_slice(&fake_small_crc.to_le_bytes());
    assert!(
        CaptureOneAdapter
            .import(
                &ImportSource::Bytes {
                    name: "lie.eip".to_owned(),
                    data: crafted_lie,
                },
                &ImportOptions::new(actor("eip"), "c1"),
            )
            .is_err()
    );

    // 7. Reject symlink entry (Unix S_IFLNK mode in CD external file attributes).
    let mut sym_eip = build_zip_archive(&[("link.iiq", b"/etc/passwd", false)]);
    let sym_cd = sym_eip
        .windows(4)
        .position(|w| w == 0x0201_4b50u32.to_le_bytes())
        .unwrap();
    sym_eip[4..6].copy_from_slice(&3u16.to_le_bytes());
    sym_eip[sym_cd + 4..sym_cd + 6].copy_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
    let symlink_attr = 0o120777u32 << 16;
    sym_eip[sym_cd + 38..sym_cd + 42].copy_from_slice(&symlink_attr.to_le_bytes());
    assert!(
        CaptureOneAdapter
            .import(
                &ImportSource::Bytes {
                    name: "sym.eip".to_owned(),
                    data: sym_eip,
                },
                &ImportOptions::new(actor("eip"), "c1"),
            )
            .is_err()
    );

    // 8. Reject overlapping ZIP entry spans.
    let mut overlap_eip =
        build_zip_archive(&[("a.iiq", b"AAAA", false), ("b.iiq", b"BBBB", false)]);
    let second_cd = overlap_eip
        .windows(4)
        .rposition(|w| w == 0x0201_4b50u32.to_le_bytes())
        .unwrap();
    // Point second CD entry LFH offset back to 0 (overlapping first entry).
    overlap_eip[second_cd + 42..second_cd + 46].copy_from_slice(&0u32.to_le_bytes());
    assert!(
        CaptureOneAdapter
            .import(
                &ImportSource::Bytes {
                    name: "overlap.eip".to_owned(),
                    data: overlap_eip,
                },
                &ImportOptions::new(actor("eip"), "c1"),
            )
            .is_err()
    );
}

#[test]
fn star_topology_roundtrip_lightroom_canonical_capture_one_canonical_lightroom() {
    let tmp = TempDir::new().unwrap();
    let raw_bytes = b"STAR-ROUNDTRIP-RAW-MASTER-IMAGE";
    let (lr_src, raw_id) = build_synthetic_lrcat(tmp.path(), "Day1/IMG_0001.CR3", raw_bytes);
    let lr_src_hash = hash_file(&lr_src);

    let canon1_path = tmp.path().join("step1.mudroom.cat.json");
    let c1_bundle_dir = tmp.path().join("c1_bundle");
    fs::create_dir_all(&c1_bundle_dir).unwrap();
    let c1_db_path = c1_bundle_dir.join("step2.cocatalogdb");
    let canon2_path = tmp.path().join("step3.mudroom.cat.json");
    let lr_dst_dir = tmp.path().join("lr_dst");
    fs::create_dir_all(&lr_dst_dir).unwrap();
    let lr_dst_path = lr_dst_dir.join("step4.lrcat");

    let mut imp_opts = ImportOptions::new(actor("star"), "star-cat");
    imp_opts.policy.pick_reject = PickRejectPolicy::PreserveCanonicalFlag;
    imp_opts.policy.virtual_copies = VirtualCopyPolicy::MultiVariant;
    let exp_opts = ExportOptions {
        sidecar_naming: SidecarNaming::Auto,
        dry_run: false,
        allow_db_copy_write: true,
        include_lossless_diagnostics: true,
        policy: imp_opts.policy.clone(),
    };

    // 1. Lightroom -> Canonical
    let (_, rep1) = convert_catalog(
        CatalogFormat::Lightroom,
        &lr_src,
        CatalogFormat::Canonical,
        &canon1_path,
        &imp_opts,
        &exp_opts,
    )
    .unwrap();
    assert_eq!(rep1.import.assets_processed, 1);
    assert!(!rep1.import.judgment_calls.is_empty());

    // Remove the original photos directory before step 2 so nothing in steps 2..4 can silently read disk `.xmp`!
    fs::remove_dir_all(tmp.path().join("photos")).unwrap();

    // 2. Canonical -> Capture One (.cocatalogdb + companion .cos)
    let (_, rep2) = convert_catalog(
        CatalogFormat::Canonical,
        &canon1_path,
        CatalogFormat::CaptureOne,
        &c1_db_path,
        &imp_opts,
        &exp_opts,
    )
    .unwrap();
    assert_eq!(rep2.export.assets_processed, 1);
    assert!(c1_db_path.is_file());

    // 3. Capture One -> Canonical (assert `canon2` preserves `edit_delta` + 2 variants without original disk `.xmp`!)
    let (canon2_state, rep3) = convert_catalog(
        CatalogFormat::CaptureOne,
        &c1_db_path,
        CatalogFormat::Canonical,
        &canon2_path,
        &imp_opts,
        &exp_opts,
    )
    .unwrap();
    assert_eq!(rep3.import.assets_processed, 1);
    let c2_asset = canon2_state.get_asset(raw_id).unwrap();
    assert_eq!(c2_asset.variants.len(), 2);
    let c2_master = c2_asset
        .variants
        .get(&mudroom_catalog::VariantId::master())
        .unwrap();
    assert_eq!(c2_master.edit_delta.ev_delta, Some(0.75));
    assert_eq!(c2_master.edit_delta.wb_temp_k, Some(5400.0));

    // 4. Canonical -> Lightroom (.lrcat)
    let (_, rep4) = convert_catalog(
        CatalogFormat::Canonical,
        &canon2_path,
        CatalogFormat::Lightroom,
        &lr_dst_path,
        &imp_opts,
        &exp_opts,
    )
    .unwrap();
    assert_eq!(rep4.export.assets_processed, 1);
    assert!(lr_dst_path.is_file());

    // Re-import final Lightroom catalog and verify semantic preservation across the 4-hop star!
    let final_out = LightroomAdapter
        .import(&ImportSource::Path(lr_dst_path), &imp_opts)
        .unwrap();
    let final_asset = final_out.state.get_asset(raw_id).unwrap();
    assert_eq!(final_asset.metadata.rating, Rating::new(4).unwrap());
    assert_eq!(final_asset.metadata.flag, Flag::Pick);
    assert_eq!(
        final_asset.metadata.color_label,
        Some(ColorLabel::parse("Green").unwrap())
    );
    assert!(
        final_asset
            .metadata
            .tags
            .contains(&TagPath::parse("Trip|Japan|Kyoto").unwrap())
    );
    assert_eq!(final_asset.variants.len(), 2);
    let master = final_asset
        .variants
        .get(&mudroom_catalog::VariantId::master())
        .unwrap();
    assert_eq!(master.edit_delta.ev_delta, Some(0.75));
    assert_eq!(master.edit_delta.wb_temp_k, Some(5400.0));
    assert_eq!(final_out.state.active_collections().len(), 3);

    // Canonical JSON roundtrip check as well.
    let c2_out = CanonicalJsonAdapter
        .import(&ImportSource::Path(canon2_path), &imp_opts)
        .unwrap();
    assert_eq!(c2_out.state.active_assets().len(), 1);

    // Source `.lrcat` untouched!
    assert_eq!(hash_file(&lr_src), lr_src_hash);
}

#[test]
fn regression_edge_cases_for_c1_lr_smart_collections_spaces_and_variants() {
    let tmp = TempDir::new().unwrap();

    // P1.3: Capture One ancestor dir named `CaptureOne` must not skip media inside `Session1`.
    let c1_ancestor = tmp.path().join("CaptureOne/Session1");
    fs::create_dir_all(&c1_ancestor).unwrap();
    fs::write(c1_ancestor.join("SHOT_1.IIQ"), b"C1-ANCESTOR-RAW").unwrap();
    let c1_anc_out = CaptureOneAdapter
        .import(
            &ImportSource::Path(c1_ancestor),
            &ImportOptions::new(actor("r"), "anc"),
        )
        .unwrap();
    assert_eq!(c1_anc_out.state.active_assets().len(), 1);

    // P1.4: `.cos` local `<LAYER>` / `<MASK>` `<E>` adjustments do NOT overwrite global `<SL>`.
    let cos_layers = r#"<?xml version="1.0" encoding="UTF-8"?>
<IMG><DL>
 <SL Engine="1500"><E K="Exposure" V="0.5"/></SL>
 <LAYER Name="Shadow"><E K="Exposure" V="-2.0"/><MASK/></LAYER>
</DL></IMG>"#;
    let cos_out = CaptureOneAdapter
        .import(
            &ImportSource::Bytes {
                name: "IMG_1.IIQ.cos".to_owned(),
                data: cos_layers.as_bytes().to_vec(),
            },
            &ImportOptions::new(actor("r"), "cos"),
        )
        .unwrap();
    let cos_asset = &cos_out.state.active_assets()[0];
    let cos_var = cos_asset
        .variants
        .get(&mudroom_catalog::VariantId::master())
        .unwrap();
    assert_eq!(cos_var.edit_delta.ev_delta, Some(0.5));

    // P1.2 + P1.10: VariantId sorting before `"master"` (`"bw"`) + space in root folder path round-trip cleanly.
    let space_root = tmp.path().join("My Photos");
    fs::create_dir_all(space_root.join("Day 1")).unwrap();
    fs::write(space_root.join("Day 1/IMG_10.CR3"), b"SPACE-RAW-10").unwrap();
    let space_id = AssetId(blake3::hash(b"SPACE-RAW-10"));
    let mut state = mudroom_catalog::CatalogState::new("space-var").unwrap();
    let mut clock = mudroom_catalog::HlcClock::new(actor("r"), 2_000);
    let ep = mudroom_core::EndpointUri::parse(&format!(
        "file://{}",
        space_root.to_string_lossy().replace(' ', "%20")
    ))
    .unwrap();
    for op in [
        mudroom_catalog::CatalogOp::UpsertAsset {
            asset_id: space_id,
            byte_len: Some(12),
            format: Some("CR3".to_owned()),
            pair_key: None,
        },
        mudroom_catalog::CatalogOp::UpsertLocation {
            asset_id: space_id,
            binding: mudroom_catalog::LocationBinding {
                endpoint_uri: ep,
                rel_path: mudroom_core::RelPath::parse("Day 1/IMG_10.CR3").unwrap(),
                role: Default::default(),
                present: true,
                byte_len: Some(12),
                mtime_ns: None,
                sidecar_path: None,
                sidecar_blake3: None,
            },
        },
        mudroom_catalog::CatalogOp::UpsertVariant {
            asset_id: space_id,
            variant: mudroom_catalog::Variant {
                id: mudroom_catalog::VariantId::master(),
                name: None,
                is_master: true,
                look_profile_id: None,
                edit_delta: mudroom_catalog::EditDelta {
                    ev_delta: Some(0.35),
                    ..Default::default()
                },
                foreign_passthrough: Default::default(),
            },
            base_revs: Vec::new(),
        },
        mudroom_catalog::CatalogOp::UpsertVariant {
            asset_id: space_id,
            variant: mudroom_catalog::Variant {
                id: mudroom_catalog::VariantId::parse("bw").unwrap(),
                name: Some("B&W".to_owned()),
                is_master: false,
                look_profile_id: None,
                edit_delta: Default::default(),
                foreign_passthrough: Default::default(),
            },
            base_revs: Vec::new(),
        },
    ] {
        let ev = mudroom_catalog::CatalogEvent::new(clock.tick(2_001), op).unwrap();
        state.apply_event(&ev).unwrap();
    }
    let space_c1 = tmp.path().join("space.cocatalogdb");
    let exp_db = ExportOptions {
        allow_db_copy_write: true,
        ..Default::default()
    };
    CaptureOneAdapter
        .export(&state, &ExportTarget::Path(space_c1.clone()), &exp_db)
        .unwrap();
    let c1_re = CaptureOneAdapter
        .import(
            &ImportSource::Path(space_c1.clone()),
            &ImportOptions::new(actor("r"), "space-var"),
        )
        .unwrap();
    let re_asset = c1_re.state.get_asset(space_id).unwrap();
    assert_eq!(re_asset.variants.len(), 2);
    assert!(re_asset.locations[0].present);
    assert_eq!(
        re_asset
            .variants
            .get(&mudroom_catalog::VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(0.35)
    );

    // P1.6: Unrecognized Lightroom smart collection fails closed (`Or([])`, matches 0 assets).
    let smart_lr = tmp.path().join("smart.lrcat");
    let sconn = Connection::open(&smart_lr).unwrap();
    sconn
        .execute_batch(
            "CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, id_global TEXT, pathFromRoot TEXT, rootFolder INTEGER);
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, id_global TEXT, baseName TEXT, extension TEXT, folder INTEGER, idx_filename TEXT);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, id_global TEXT, rootFile INTEGER, masterImage INTEGER, copyName TEXT, rating REAL, pick REAL, colorLabels TEXT, fileFormat TEXT, orientation TEXT, captureTime TEXT);
             CREATE TABLE AgLibraryCollection (id_local INTEGER PRIMARY KEY, creationId TEXT, name TEXT, parent INTEGER, systemOnly INTEGER);
             CREATE TABLE AgLibraryCollectionContent (id_local INTEGER PRIMARY KEY, collection INTEGER, owningModule TEXT, content TEXT);
             INSERT INTO AgLibraryFolder VALUES (1, 'f1', '', 1);
             INSERT INTO AgLibraryFile VALUES (1, 'g1', 'A', 'NEF', 1, 'A.NEF');
             INSERT INTO Adobe_images VALUES (1, 'i1', 1, NULL, NULL, 0.0, -1.0, NULL, 'NEF', 'AB', NULL);
             INSERT INTO AgLibraryCollection VALUES (1, 'com.adobe.ag.library.smart_collection', 'Rejected', NULL, 0);
             INSERT INTO AgLibraryCollectionContent VALUES (1, 1, 's', 's = { combine = \"intersect\", { criteria = \"pick\", operation = \"==\", value = -1 }, { criteria = \"captureDate\", value = \"2025-01-01\" } }');",
        )
        .unwrap();
    drop(sconn);
    let smart_out = LightroomAdapter
        .import(
            &ImportSource::Path(smart_lr.clone()),
            &ImportOptions::new(actor("r"), "sm"),
        )
        .unwrap();
    let col = &smart_out.state.active_collections()[0];
    match &col.kind {
        mudroom_catalog::CollectionKind::Smart { query } => {
            assert_eq!(query, &SmartPredicate::Or(vec![]));
            assert_eq!(
                smart_out
                    .state
                    .evaluate_smart_collection(&col.id)
                    .unwrap()
                    .len(),
                0
            );
        }
        other => panic!("expected Smart collection, got {other:?}"),
    }

    // P2.1: `convert_catalog` refuses overwriting source DB in place.
    assert!(
        convert_catalog(
            CatalogFormat::Lightroom,
            &smart_lr,
            CatalogFormat::Lightroom,
            &smart_lr,
            &ImportOptions::new(actor("r"), "sm"),
            &exp_db,
        )
        .is_err()
    );

    // P2.6 + P1.11: `.eip` export rejected; C1 directory export puts `.cos` per subfolder & re-imports sidecar-only dir.
    assert!(
        CaptureOneAdapter
            .export(
                &state,
                &ExportTarget::Path(tmp.path().join("bad.eip")),
                &exp_db
            )
            .is_err()
    );
    let c1_tree = tmp.path().join("c1_tree_out");
    CaptureOneAdapter
        .export(&state, &ExportTarget::Path(c1_tree.clone()), &exp_db)
        .unwrap();
    assert!(
        c1_tree
            .join("Day 1/CaptureOne/Settings150/IMG_10.CR3.cos")
            .is_file()
    );
    let c1_tree_re = CaptureOneAdapter
        .import(
            &ImportSource::Path(c1_tree),
            &ImportOptions::new(actor("r"), "c1-re"),
        )
        .unwrap();
    assert_eq!(c1_tree_re.state.active_assets().len(), 1);
}
