use std::{fs, str::FromStr};

use libimg_codec::{encode_png, encode_tiff};
use libimg_core::{BitDepth, ChannelLayout, ImageSpec, PixelFormat, SampleType};
use mudroom_catalog::{
    ActorId, CatalogError, CatalogExporter, CatalogFormat, CatalogImporter, CollectionKind,
    CollectionRole, ExportOptions, ExportTarget, FidelityTier, Flag, ImportOptions, ImportSource,
    IngestActionKind, IngestOptions, LightroomAdapter, LocationRole, Orientation,
    PreviewImportMode, Rating, RegionSubject, RelinkOptions, SidecarConflictPolicy, SmartPredicate,
    TagPath, VariantId, VariantRef, import_with_format, ingest_paths_into_state,
    lightroom::import_lightroom_downloader_into_state, relink_catalog_paths,
};
use mudroom_core::AssetId;
use rusqlite::Connection;
use tempfile::TempDir;

fn actor(s: &str) -> ActorId {
    ActorId::parse(s).unwrap()
}

fn make_textured_rgb8(w: usize, h: usize, bias: u8, alt: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let wave = if alt {
                ((x * 11 + y * 3) ^ (y * 5)) % 200
            } else {
                ((x * 7 + y * 13) + (x * y) % 47) % 210
            } as u8;
            let r = wave.saturating_add(bias);
            let g = (wave / 2).saturating_add((x % 60) as u8);
            let b = (220u8.saturating_sub(wave)).saturating_add(bias / 2);
            buf.extend_from_slice(&[r, g, b]);
        }
    }
    buf
}

fn encode_test_tiff(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let fmt = PixelFormat::new(ChannelLayout::Rgb, SampleType::U8, BitDepth::B8, false).unwrap();
    let spec = ImageSpec::new(w, h, fmt).unwrap();
    encode_tiff(&spec, rgb).unwrap()
}

fn encode_test_png(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let fmt = PixelFormat::new(ChannelLayout::Rgb, SampleType::U8, BitDepth::B8, false).unwrap();
    let spec = ImageSpec::new(w, h, fmt).unwrap();
    encode_png(&spec, rgb).unwrap()
}

#[test]
fn offline_lrcat_with_lrdata_smart_preview_promotes_on_late_raw_ingest() {
    let tmp = TempDir::new().unwrap();
    let cat_dir = tmp.path().join("studio");
    fs::create_dir_all(&cat_dir).unwrap();
    let lrcat_path = cat_dir.join("studio.lrcat");

    let img_uuid = "A1B2C3D4-E5F6-4789-ABCD-0123456789EF";
    let pyramid_uuid = "PYR-A1B2C3D4-0001";

    // Build synthetic `<Catalog> Smart Previews.lrdata` with root-pixels.db + Smart Preview DNG
    // (TIFF raster + embedded XMP packet with crs:Exposure2012 & crs:Temperature).
    let lrdata_dir = cat_dir.join("studio Smart Previews.lrdata");
    let sp_sub = lrdata_dir.join("P/PYR-");
    fs::create_dir_all(&sp_sub).unwrap();
    let sp_dng_path = sp_sub.join(format!("{pyramid_uuid}.dng"));

    let rgb = make_textured_rgb8(64, 48, 0, false);
    let mut dng_bytes = encode_test_tiff(64, 48, &rgb);
    // Append an embedded XMP packet to verify embedded XMP extraction alongside raster dHash.
    dng_bytes.extend_from_slice(
        br#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
          xmlns:xmpMM="http://ns.adobe.com/xap/1.0/mm/">
  <rdf:Description rdf:about=""
   xmpMM:DocumentID="xmp.did:smart-preview-doc-1"
   crs:Exposure2012="0.85"
   crs:Temperature="5400"
   crs:Version="16.0"/>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#,
    );
    fs::write(&sp_dng_path, &dng_bytes).unwrap();

    // Also create root-pixels.db mapping AgLibraryFile.id_global -> pyramidUuid.
    {
        let rp_conn = Connection::open(lrdata_dir.join("root-pixels.db")).unwrap();
        rp_conn
            .execute_batch(
                "CREATE TABLE Pyramid (uuid TEXT, pyramidUuid TEXT, relativePath TEXT);
                 INSERT INTO Pyramid VALUES ('A1B2C3D4-E5F6-4789-ABCD-0123456789EF', 'PYR-A1B2C3D4-0001', 'P/PYR-/PYR-A1B2C3D4-0001.dng');",
            )
            .unwrap();
    }

    // Build offline `.lrcat` where the RAW original (`IMG_4200.tif`) is NOT on disk at `/offline_nas/2026`.
    {
        let conn = Connection::open(&lrcat_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath TEXT, relativePathFromCatalog TEXT, name TEXT);
             CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder INTEGER, pathFromRoot TEXT);
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, id_global TEXT, folder INTEGER, baseName TEXT, extension TEXT, idx_filename TEXT);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, id_global TEXT, rootFile INTEGER, masterImage INTEGER, copyName TEXT, rating REAL, pick REAL, colorLabels TEXT, fileFormat TEXT, orientation TEXT, captureTime TEXT);
             CREATE TABLE AgInternedExifCameraMake (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgInternedExifCameraModel (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgInternedExifLens (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgHarvestedExifMetadata (id_local INTEGER PRIMARY KEY, image INTEGER, cameraMakeRef INTEGER, cameraModelRef INTEGER, lensRef INTEGER, gpsLatitude REAL, gpsLongitude REAL);
             CREATE TABLE AgLibraryKeyword (id_local INTEGER PRIMARY KEY, parent INTEGER, name TEXT);
             CREATE TABLE AgLibraryKeywordImage (id_local INTEGER PRIMARY KEY, image INTEGER, tag INTEGER);
             CREATE TABLE AgLibraryCollection (id_local INTEGER PRIMARY KEY, creationId TEXT, name TEXT, parent INTEGER, systemOnly INTEGER);
             CREATE TABLE AgLibraryCollectionContent (id_local INTEGER PRIMARY KEY, collection INTEGER, owningModule TEXT, content TEXT);
             CREATE TABLE AgLibraryCollectionImage (id_local INTEGER PRIMARY KEY, collection INTEGER, image INTEGER, positionInCollection REAL);
             CREATE TABLE AgLibraryPublishedCollection (id_local INTEGER PRIMARY KEY, creationId TEXT, name TEXT, parent INTEGER, systemOnly INTEGER);
             CREATE TABLE AgLibraryPublishedCollectionContent (id_local INTEGER PRIMARY KEY, collection INTEGER, owningModule TEXT, content TEXT);
             CREATE TABLE AgLibraryPublishedCollectionImage (id_local INTEGER PRIMARY KEY, collection INTEGER, image INTEGER, positionInCollection REAL);
             CREATE TABLE AgLibraryFolderStackImage (id_local INTEGER PRIMARY KEY, stack INTEGER, image INTEGER);
             CREATE TABLE Adobe_libraryImageDevelopSnapshot (id_local INTEGER PRIMARY KEY, id_global TEXT, image INTEGER, name TEXT, snapshotID TEXT, digest TEXT);

             INSERT INTO AgLibraryRootFolder VALUES (1, '/offline_nas/Photos', NULL, 'Photos');
             INSERT INTO AgLibraryFolder VALUES (10, 1, '2026/Kyoto/');
             INSERT INTO AgLibraryFile VALUES (100, 'A1B2C3D4-E5F6-4789-ABCD-0123456789EF', 10, 'IMG_4200', 'tif', 'IMG_4200.tif');
             INSERT INTO Adobe_images VALUES (200, 'IMG-UUID-200', 100, NULL, NULL, 5.0, 1.0, 'Green', 'TIFF', 'AB', '2026-08-12T09:15:00Z');
             INSERT INTO Adobe_images VALUES (201, 'IMG-UUID-201', 100, 200, 'B&W Alt', 4.0, 0.0, NULL, 'TIFF', 'AB', '2026-08-12T09:15:00Z');
             INSERT INTO AgInternedExifCameraMake VALUES (1, 'Canon');
             INSERT INTO AgInternedExifCameraModel VALUES (1, 'Canon EOS R5');
             INSERT INTO AgInternedExifLens VALUES (1, 'RF 50mm F1.2L');
             INSERT INTO AgHarvestedExifMetadata VALUES (1, 200, 1, 1, 1, NULL, NULL);
             INSERT INTO AgLibraryKeyword VALUES (1, NULL, 'Travel');
             INSERT INTO AgLibraryKeyword VALUES (2, 1, 'Kyoto');
             INSERT INTO AgLibraryKeywordImage VALUES (1, 200, 2);
             INSERT INTO AgLibraryFolderStackImage VALUES (1, 55, 200);
             INSERT INTO Adobe_libraryImageDevelopSnapshot VALUES (1, 'snap-1', 201, 'High Contrast B&W', 'SNAP-ID-1', 'abc123');

             INSERT INTO AgLibraryCollection VALUES (1, 'com.adobe.ag.library.collection', 'Portfolio', NULL, 0);
             INSERT INTO AgLibraryCollectionImage VALUES (1, 1, 200, 1.0);
             INSERT INTO AgLibraryCollection VALUES (2, 'com.adobe.ag.library.smart_collection', '5-Star Picks', NULL, 0);
             INSERT INTO AgLibraryCollectionContent VALUES (1, 2, 'ag.smart', 's = { combine = \"intersect\", { criteria = \"rating\", operation = \">=\", value = 4 }, { criteria = \"pick\", operation = \"==\", value = 1 } }');
             INSERT INTO AgLibraryCollection VALUES (3, 'com.adobe.ag.library.smart_collection', 'Unknown Custom', NULL, 0);
             INSERT INTO AgLibraryCollectionContent VALUES (2, 3, 'ag.smart', 's = { combine = \"intersect\", { criteria = \"customPluginCriterion\", operation = \"==\", value = \"xyz\" } }');

             INSERT INTO AgLibraryPublishedCollection VALUES (10, 'com.adobe.ag.library.published_collection', 'Flickr Portfolio', NULL, 0);
             INSERT INTO AgLibraryPublishedCollectionImage VALUES (1, 10, 200, 0.0);",
        )
        .unwrap();
    }

    // Lock check on `.lrdata` must fail closed unless `--ignore-locks` is set.
    let lrdata_lock = lrdata_dir.join(".lock");
    fs::write(&lrdata_lock, b"active").unwrap();
    assert!(matches!(
        LightroomAdapter.import(
            &ImportSource::Path(lrcat_path.clone()),
            &ImportOptions::new(actor("lr-imp"), "studio"),
        ),
        Err(CatalogError::Conflict(_))
    ));
    fs::remove_file(&lrdata_lock).unwrap();

    // Import offline `.lrcat` + `.lrdata`.
    let out = LightroomAdapter
        .import(
            &ImportSource::Path(lrcat_path),
            &ImportOptions::new(actor("lr-imp"), "studio"),
        )
        .unwrap();
    let mut state = out.state;
    assert_eq!(state.active_assets().len(), 1);
    let surr = &state.active_assets()[0];
    let surr_id = surr.id;

    // Edge case 2: Smart Preview must NEVER mask an offline original.
    assert!(surr.is_surrogate);
    assert!(surr.is_offline());
    assert!(!surr.has_present_original());
    assert_eq!(surr.locations.len(), 2);
    assert!(
        surr.locations
            .iter()
            .any(|l| l.role == LocationRole::Original && !l.present)
    );
    assert!(
        surr.locations
            .iter()
            .any(|l| l.role == LocationRole::SmartPreview && l.present)
    );

    // Perceptual hashes & metadata extracted from Smart Preview DNG + .lrcat.
    assert!(surr.fingerprint.dhash_64.is_some());
    assert!(surr.fingerprint.phash_64.is_some());
    assert_eq!(surr.fingerprint.external_id.as_deref(), Some(img_uuid));
    assert_eq!(
        surr.fingerprint.xmp_document_id.as_deref(),
        Some("xmp.did:smart-preview-doc-1")
    );
    assert_eq!(surr.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(surr.metadata.flag, Flag::Pick);
    assert!(
        surr.metadata
            .tags
            .contains(&TagPath::parse("Travel|Kyoto").unwrap())
    );
    let master_var = surr.variants.get(&VariantId::master()).unwrap();
    assert_eq!(master_var.edit_delta.ev_delta, Some(0.85));
    assert_eq!(master_var.edit_delta.wb_temp_k, Some(5400.0));
    let vc_var = surr
        .variants
        .get(&VariantId::parse("vc-201").unwrap())
        .unwrap();
    assert!(
        vc_var
            .foreign_passthrough
            .contains_key("lr_develop_snapshots")
    );

    // Multi-rule Lua smart collection & published collection imported cleanly.
    let cols = state.active_collections();
    let smart_col = cols.iter().find(|c| c.name == "5-Star Picks").unwrap();
    assert_eq!(
        smart_col.kind,
        CollectionKind::Smart {
            query: SmartPredicate::And(vec![
                SmartPredicate::RatingGte(Rating::new(4).unwrap()),
                SmartPredicate::FlagIs(Flag::Pick),
            ])
        }
    );
    let unknown_smart = cols.iter().find(|c| c.name == "Unknown Custom").unwrap();
    assert_eq!(
        unknown_smart.kind,
        CollectionKind::Smart {
            query: SmartPredicate::Or(vec![])
        }
    );
    assert!(out.report.diagnostics.iter().any(|d| {
        d.tier == FidelityTier::Passthrough && d.field == "AgLibraryCollectionContent"
    }));
    assert!(cols.iter().any(|c| c.name == "Flickr Portfolio"));

    // Later ingest of the full original raster (different bytes, same visual content -> dHash match!).
    let restored_dir = tmp.path().join("restored_originals");
    fs::create_dir_all(&restored_dir).unwrap();
    let real_orig_path = restored_dir.join("IMG_4200.tif");
    let full_rgb = make_textured_rgb8(64, 48, 3, false);
    let full_tiff = encode_test_tiff(64, 48, &full_rgb);
    fs::write(&real_orig_path, &full_tiff).unwrap();
    let real_id = AssetId(blake3::hash(&full_tiff));

    let (_, ingest_rep) = ingest_paths_into_state(
        &mut state,
        &actor("ingest-worker"),
        &[real_orig_path],
        &IngestOptions {
            role: LocationRole::Original,
            root_dir: Some(restored_dir),
            ..IngestOptions::default()
        },
    )
    .unwrap();
    assert_eq!(ingest_rep.surrogates_promoted, 1);
    assert_eq!(
        ingest_rep.items[0].action,
        IngestActionKind::PromotedSurrogate
    );
    assert_eq!(state.active_assets().len(), 1);
    assert_eq!(state.resolve_alias_id(surr_id), real_id);

    let promoted = state.get_asset(real_id).unwrap();
    assert!(!promoted.is_surrogate);
    assert!(promoted.has_present_original());
    assert!(!promoted.is_offline());
    assert!(
        promoted
            .locations
            .iter()
            .any(|l| l.role == LocationRole::Original && l.present)
    );
    assert!(
        promoted
            .locations
            .iter()
            .any(|l| l.role == LocationRole::SmartPreview && l.present)
    );
    assert_eq!(promoted.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(promoted.metadata.flag, Flag::Pick);
    assert_eq!(
        promoted
            .variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(0.85)
    );
    let pub_col = state
        .active_collections()
        .into_iter()
        .find(|c| c.name == "Flickr Portfolio")
        .unwrap();
    assert_eq!(
        pub_col.kind,
        CollectionKind::Static {
            items: vec![VariantRef {
                asset_id: real_id,
                variant_id: VariantId::master(),
            }]
        }
    );
}

#[test]
fn lrlibrary_package_import_mixed_originals_and_preview_surrogates_and_safety() {
    let tmp = TempDir::new().unwrap();
    let pkg_dir = tmp.path().join("Lightroom Library.lrlibrary");
    let account_dir = pkg_dir.join("acct-1234");
    fs::create_dir_all(account_dir.join("originals")).unwrap();
    fs::create_dir_all(account_dir.join("smart_previews")).unwrap();

    // Asset 1: Original present + Smart Preview present.
    let rgb1 = make_textured_rgb8(64, 48, 0, false);
    let orig1_bytes = encode_test_tiff(64, 48, &rgb1);
    let orig1_id = AssetId(blake3::hash(&orig1_bytes));
    fs::write(account_dir.join("originals/uuid-1.tif"), &orig1_bytes).unwrap();
    let sp1_bytes = encode_test_png(64, 48, &rgb1);
    fs::write(account_dir.join("smart_previews/uuid-1.png"), &sp1_bytes).unwrap();

    // Asset 2: Original offline/missing on disk; only Smart Preview DNG present (TIFF-encoded DNG).
    let rgb2 = make_textured_rgb8(64, 48, 10, true);
    let sp2_dng = encode_test_tiff(64, 48, &rgb2);
    fs::write(account_dir.join("smart_previews/uuid-2.dng"), &sp2_dng).unwrap();

    // Create `managed catalog.mcat` SQLite metadata DB.
    {
        let conn = Connection::open(account_dir.join("managed catalog.mcat")).unwrap();
        conn.execute_batch(
            "CREATE TABLE assets (
                id TEXT PRIMARY KEY,
                original_filename TEXT,
                original_rel_path TEXT,
                smart_preview_path TEXT,
                capture_time TEXT,
                rating INTEGER,
                pick INTEGER,
                color_label TEXT,
                camera_make TEXT,
                camera_model TEXT,
                crs_json TEXT
             );
             CREATE TABLE asset_keywords (asset_id TEXT, keyword TEXT);
             CREATE TABLE albums (id TEXT PRIMARY KEY, name TEXT, parent_id TEXT, is_folder INTEGER);
             CREATE TABLE album_assets (album_id TEXT, asset_id TEXT, order_index INTEGER);

             INSERT INTO assets VALUES (
                'uuid-1', 'DSC_1001.tif', 'originals/uuid-1.tif', 'smart_previews/uuid-1.png',
                '2026-09-01T14:00:00Z', 5, 1, 'Red', 'Sony', 'ILCE-7RV',
                '{\"Exposure2012\": 0.5, \"Contrast2012\": 12}'
             );
             INSERT INTO assets VALUES (
                'uuid-2', 'DSC_1002.tif', 'originals/DSC_1002.tif', 'smart_previews/uuid-2.dng',
                '2026-09-01T14:05:00Z', 4, -1, 'Blue', 'Sony', 'ILCE-7RV',
                '{\"Exposure2012\": -0.35}'
             );
             INSERT INTO asset_keywords VALUES ('uuid-1', 'Studio|Portrait');
             INSERT INTO albums VALUES ('f1', '2026 Client', NULL, 1);
             INSERT INTO albums VALUES ('a1', 'Hero Selects', 'f1', 0);
             INSERT INTO album_assets VALUES ('a1', 'uuid-1', 0);
             INSERT INTO album_assets VALUES ('a1', 'uuid-2', 1);",
        )
        .unwrap();
    }

    // Format auto-detection & CLI alias parsing.
    assert_eq!(
        CatalogFormat::infer_from_path(&pkg_dir).unwrap(),
        CatalogFormat::Lightroom
    );
    assert_eq!(
        CatalogFormat::from_str("lrlibrary").unwrap(),
        CatalogFormat::Lightroom
    );
    assert_eq!(
        CatalogFormat::from_str("lightroom-cloud").unwrap(),
        CatalogFormat::Lightroom
    );

    // Lock safety: active `.lrlibrary-lock` fails closed unless `--ignore-locks`.
    let pkg_lock = account_dir.join("managed catalog.mcat-lock");
    fs::write(&pkg_lock, b"locked").unwrap();
    assert!(matches!(
        import_with_format(
            CatalogFormat::Lightroom,
            &pkg_dir,
            &ImportOptions::new(actor("cloud-imp"), "cloud-lib"),
        ),
        Err(CatalogError::Conflict(_))
    ));
    let mut ignore_opts = ImportOptions::new(actor("cloud-imp"), "cloud-lib");
    ignore_opts.ignore_locks = true;
    let out = import_with_format(CatalogFormat::Lightroom, &pkg_dir, &ignore_opts).unwrap();
    assert!(!out.report.warnings.is_empty());
    fs::remove_file(&pkg_lock).unwrap();

    let mut state = out.state;
    assert_eq!(state.active_assets().len(), 2);

    let a1 = state.get_asset(orig1_id).unwrap();
    assert!(!a1.is_surrogate);
    assert!(a1.has_present_original());
    assert!(!a1.is_offline());
    assert_eq!(a1.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(a1.metadata.flag, Flag::Pick);
    assert!(
        a1.metadata
            .tags
            .contains(&TagPath::parse("Studio|Portrait").unwrap())
    );
    assert_eq!(
        a1.variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(0.5)
    );

    let a2 = state
        .active_assets()
        .into_iter()
        .find(|a| a.id != orig1_id)
        .unwrap()
        .clone();
    assert!(a2.is_surrogate);
    assert!(a2.is_offline());
    assert!(!a2.has_present_original());
    assert!(
        a2.locations
            .iter()
            .any(|l| l.role == LocationRole::SmartPreview && l.present)
    );
    assert!(a2.fingerprint.dhash_64.is_some());
    assert_eq!(a2.metadata.rating, Rating::new(4).unwrap());
    assert_eq!(a2.metadata.flag, Flag::Reject);
    assert_eq!(
        a2.variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(-0.35)
    );

    // Late ingest of Asset 2's full original promotes surrogate cleanly.
    let late_dir = tmp.path().join("sd_card");
    fs::create_dir_all(&late_dir).unwrap();
    let real2_bytes = encode_test_tiff(64, 48, &make_textured_rgb8(64, 48, 12, true));
    let real2_id = AssetId(blake3::hash(&real2_bytes));
    let real2_path = late_dir.join("DSC_1002.tif");
    fs::write(&real2_path, &real2_bytes).unwrap();
    let (_, ing_rep) = ingest_paths_into_state(
        &mut state,
        &actor("ingester"),
        &[real2_path],
        &IngestOptions {
            role: LocationRole::Original,
            root_dir: Some(late_dir),
            ..IngestOptions::default()
        },
    )
    .unwrap();
    assert_eq!(ing_rep.surrogates_promoted, 1);
    assert_eq!(state.resolve_alias_id(a2.id), real2_id);
    let promoted2 = state.get_asset(real2_id).unwrap();
    assert!(!promoted2.is_surrogate);
    assert!(promoted2.has_present_original());

    // Edge case 3: Path traversal in manifest must fail cleanly.
    let bad_pkg = tmp.path().join("bad.lrlibrary");
    fs::create_dir_all(&bad_pkg).unwrap();
    fs::write(
        bad_pkg.join("manifest.json"),
        r#"{"assets":[{"id":"x1","original_path":"../../etc/passwd"}]}"#,
    )
    .unwrap();
    assert!(matches!(
        LightroomAdapter.import(
            &ImportSource::Path(bad_pkg),
            &ImportOptions::new(actor("sec"), "bad"),
        ),
        Err(CatalogError::InvalidPath(_))
    ));
}

#[test]
fn downloader_split_folder_xmp_tree_albums_and_late_original_linking() {
    let tmp = TempDir::new().unwrap();
    let dl_root = tmp.path().join("adobe-downloader-export");
    let orig_album = dl_root.join("Originals/2026/Japan/Kyoto");
    let set_album = dl_root.join("Settings/2026/Japan/Kyoto");
    fs::create_dir_all(&orig_album).unwrap();
    fs::create_dir_all(&set_album).unwrap();

    // Photo 1: Original present in Originals/ + XMP in Settings/.
    let rgb1 = make_textured_rgb8(64, 48, 4, false);
    let tif1 = encode_test_tiff(64, 48, &rgb1);
    let id1 = AssetId(blake3::hash(&tif1));
    fs::write(orig_album.join("KYOTO_01.tif"), &tif1).unwrap();
    fs::write(
        set_album.join("KYOTO_01.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:exif="http://ns.adobe.com/exif/1.0/"
          xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/">
  <rdf:Description rdf:about=""
   xmp:Rating="5"
   xmp:Label="Green"
   exif:DateTimeOriginal="2026-10-10T08:00:00Z"
   crs:Exposure2012="0.4"
   crs:Vibrance="15"/>
 </rdf:RDF>
</x:xmpmeta>"#,
    )
    .unwrap();

    // Photo 2: Orphan XMP in Settings/ only (original not yet downloaded -> offline surrogate).
    let rgb2 = make_textured_rgb8(64, 48, 8, true);
    let tif2 = encode_test_tiff(64, 48, &rgb2);
    let id2_expected = AssetId(blake3::hash(&tif2));
    fs::write(
        set_album.join("KYOTO_02.tif.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:exif="http://ns.adobe.com/exif/1.0/"
          xmlns:xmpMM="http://ns.adobe.com/xap/1.0/mm/"
          xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/">
  <rdf:Description rdf:about=""
   xmp:Rating="4"
   exif:DateTimeOriginal="2026-10-10T08:05:00Z"
   xmpMM:DocumentID="xmp.did:kyoto-02-doc"
   crs:Exposure2012="-0.25"/>
 </rdf:RDF>
</x:xmpmeta>"#,
    )
    .unwrap();

    // Format auto-detection & CLI `--from` aliases.
    assert_eq!(
        CatalogFormat::infer_from_path(&dl_root).unwrap(),
        CatalogFormat::Lightroom
    );
    assert_eq!(
        CatalogFormat::from_str("lightroom-downloader").unwrap(),
        CatalogFormat::Lightroom
    );

    // Works under both `--from lightroom` and `--from xmp`.
    let xmp_out = import_with_format(
        CatalogFormat::Xmp,
        &dl_root,
        &ImportOptions::new(actor("xmp-imp"), "dl-xmp"),
    )
    .unwrap();
    assert_eq!(xmp_out.state.active_assets().len(), 2);

    let out = import_with_format(
        CatalogFormat::Lightroom,
        &dl_root,
        &ImportOptions::new(actor("dl-imp"), "dl"),
    )
    .unwrap();
    let mut state = out.state;
    assert_eq!(state.active_assets().len(), 2);

    let a1 = state.get_asset(id1).unwrap();
    assert!(!a1.is_surrogate);
    assert_eq!(a1.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(
        a1.variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(0.4)
    );

    let a2 = state
        .active_assets()
        .into_iter()
        .find(|a| a.id != id1)
        .unwrap()
        .clone();
    assert!(a2.is_surrogate);
    assert!(a2.is_offline());
    assert_eq!(a2.metadata.rating, Rating::new(4).unwrap());
    assert_eq!(
        a2.variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(-0.25)
    );

    // Folder-derived album hierarchy: `2026` (Set) -> `Japan` (Set) -> `Kyoto` (Album with 2 items).
    let cols = state.active_collections();
    let c_2026 = cols.iter().find(|c| c.name == "2026").unwrap();
    let c_japan = cols.iter().find(|c| c.name == "Japan").unwrap();
    let c_kyoto = cols.iter().find(|c| c.name == "Kyoto").unwrap();
    assert_eq!(c_2026.role, CollectionRole::Set);
    assert_eq!(c_japan.parent_id, Some(c_2026.id.clone()));
    assert_eq!(c_kyoto.parent_id, Some(c_japan.id.clone()));
    assert_eq!(c_kyoto.role, CollectionRole::Album);
    if let CollectionKind::Static { ref items } = c_kyoto.kind {
        assert_eq!(items.len(), 2);
    } else {
        panic!("expected static Kyoto album");
    }

    // Late original linking via `relink_catalog_paths` promotes `a2` to `id2_expected`!
    let backup_dir = tmp.path().join("camera_card");
    fs::create_dir_all(&backup_dir).unwrap();
    fs::write(backup_dir.join("KYOTO_02.tif"), &tif2).unwrap();
    fs::write(
        backup_dir.join("KYOTO_02.tif.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:exif="http://ns.adobe.com/exif/1.0/" xmlns:xmpMM="http://ns.adobe.com/xap/1.0/mm/"><rdf:Description rdf:about="" exif:DateTimeOriginal="2026-10-10T08:05:00Z" xmpMM:DocumentID="xmp.did:kyoto-02-doc"/></rdf:RDF></x:xmpmeta>"#,
    )
    .unwrap();
    let (_, relink_rep) = relink_catalog_paths(
        &mut state,
        &actor("relinker"),
        &[backup_dir],
        &RelinkOptions {
            role: LocationRole::Original,
            replace_missing: true,
            ..RelinkOptions::default()
        },
    )
    .unwrap();
    assert_eq!(relink_rep.surrogates_promoted, 1);
    assert_eq!(state.resolve_alias_id(a2.id), id2_expected);
    let promoted = state.get_asset(id2_expected).unwrap();
    assert!(!promoted.is_surrogate);
    assert!(promoted.has_present_original());
    assert_eq!(promoted.metadata.rating, Rating::new(4).unwrap());

    // Re-importing another Downloader tree directly into existing `CatalogState` links without duplicating.
    let second_dl = tmp.path().join("second_downloader_export/Trip");
    fs::create_dir_all(&second_dl).unwrap();
    fs::write(second_dl.join("KYOTO_01_copy.tif"), &tif1).unwrap();
    let mut rep = mudroom_catalog::ConversionReport::new(
        "lightroom",
        mudroom_catalog::ConversionDirection::Import,
        false,
    );
    import_lightroom_downloader_into_state(
        second_dl.parent().unwrap(),
        &mut state,
        &ImportOptions::new(actor("dl-merge"), "dl"),
        &mut rep,
    )
    .unwrap();
    assert_eq!(state.active_assets().len(), 2);
    assert!(state.active_collections().iter().any(|c| c.name == "Trip"));
}

#[test]
fn lrlibrary_json_manifest_and_non_split_downloader_tree_cover_all_variants() {
    let tmp = TempDir::new().unwrap();

    // 1. JSON-manifest-only `.lrlibrary` package (no SQLite `.mcat`) with `payload` Oz style.
    let cloud_dir = tmp.path().join("CloudExport.lrlibrary");
    fs::create_dir_all(cloud_dir.join("previews")).unwrap();
    let rgb = make_textured_rgb8(64, 48, 2, false);
    let preview_png = encode_test_png(64, 48, &rgb);
    fs::write(cloud_dir.join("previews/oz-1.png"), &preview_png).unwrap();
    fs::write(
        cloud_dir.join("manifest.json"),
        r#"{
          "assets": [
            {
              "id": "oz-1",
              "payload": {
                "importSource": { "fileName": "IMG_8888.CR3" },
                "captureDate": "2026-11-02T12:00:00Z",
                "rating": 5,
                "flag": "pick",
                "develop": { "Exposure2012": 0.65, "Highlights2012": -20 }
              },
              "preview_path": "previews/oz-1.png",
              "keywords": ["Architecture|Minimal"]
            }
          ],
          "albums": [
            { "id": "alb-arch", "name": "Minimalism", "asset_ids": ["oz-1"] }
          ]
        }"#,
    )
    .unwrap();

    let cloud_out = LightroomAdapter
        .import(
            &ImportSource::Path(cloud_dir),
            &ImportOptions::new(actor("oz-imp"), "cloud-json"),
        )
        .unwrap();
    assert_eq!(cloud_out.state.active_assets().len(), 1);
    let oz_asset = &cloud_out.state.active_assets()[0];
    assert!(oz_asset.is_surrogate);
    assert!(oz_asset.is_offline());
    assert!(oz_asset.fingerprint.dhash_64.is_some());
    assert_eq!(oz_asset.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(oz_asset.metadata.flag, Flag::Pick);
    assert_eq!(
        oz_asset
            .variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(0.65)
    );
    assert!(
        cloud_out
            .state
            .active_collections()
            .iter()
            .any(|c| c.name == "Minimalism")
    );

    // 2. Non-split Downloader folder+XMP tree (`<root>/Travel/IMG_9001.tif` + `IMG_9001.xmp`).
    let flat_dl = tmp.path().join("takeout_flat");
    let album_dir = flat_dl.join("Travel");
    fs::create_dir_all(&album_dir).unwrap();
    let tif = encode_test_tiff(64, 48, &make_textured_rgb8(64, 48, 6, true));
    let tif_id = AssetId(blake3::hash(&tif));
    fs::write(album_dir.join("IMG_9001.tif"), &tif).unwrap();
    fs::write(
        album_dir.join("IMG_9001.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/">
  <rdf:Description rdf:about="" xmp:Rating="3" crs:Clarity2012="25"/>
 </rdf:RDF>
</x:xmpmeta>"#,
    )
    .unwrap();
    assert_eq!(
        CatalogFormat::infer_from_path(&flat_dl).unwrap(),
        CatalogFormat::Lightroom
    );
    let flat_out = import_with_format(
        CatalogFormat::Lightroom,
        &flat_dl,
        &ImportOptions::new(actor("flat-dl"), "takeout"),
    )
    .unwrap();
    let a = flat_out.state.get_asset(tif_id).unwrap();
    assert_eq!(a.metadata.rating, Rating::new(3).unwrap());
    assert_eq!(
        a.variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .clarity,
        Some(25.0)
    );
    assert!(
        flat_out
            .state
            .active_collections()
            .iter()
            .any(|c| c.name == "Travel")
    );
}

#[rustfmt::skip]
const TEST_JPEG_BYTES: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xFE, 0x00, 0x10, 0x4C, 0x61, 0x76, 0x63, 0x36, 0x33, 0x2E, 0x32, 0x34, 0x2E,
    0x31, 0x30, 0x30, 0x00, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0x08, 0x10, 0x10, 0x13, 0x10, 0x13, 0x16,
    0x16, 0x16, 0x16, 0x16, 0x16, 0x1A, 0x18, 0x1A, 0x1B, 0x1B, 0x1B, 0x1A, 0x1A, 0x1A, 0x1A, 0x1B,
    0x1B, 0x1B, 0x1D, 0x1D, 0x1D, 0x22, 0x22, 0x22, 0x1D, 0x1D, 0x1D, 0x1B, 0x1B, 0x1D, 0x1D, 0x20,
    0x20, 0x22, 0x22, 0x25, 0x26, 0x25, 0x23, 0x23, 0x22, 0x23, 0x26, 0x26, 0x28, 0x28, 0x28, 0x30,
    0x30, 0x2E, 0x2E, 0x38, 0x38, 0x3A, 0x45, 0x45, 0x53, 0xFF, 0xC4, 0x00, 0x85, 0x00, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x07,
    0x06, 0x03, 0x04, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x06, 0x07, 0x04, 0x05, 0x02, 0x01, 0x03, 0x10, 0x00, 0x01, 0x03, 0x03,
    0x03, 0x03, 0x04, 0x03, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x01, 0x02, 0x00,
    0x31, 0x04, 0x21, 0x81, 0x11, 0x51, 0x61, 0x22, 0x32, 0xD1, 0x91, 0xC1, 0xB1, 0x71, 0x41, 0x52,
    0x12, 0x11, 0x00, 0x01, 0x03, 0x03, 0x03, 0x00, 0x08, 0x04, 0x07, 0x01, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x01, 0x03, 0x02, 0x11, 0x00, 0x04, 0x31, 0x21, 0x41, 0x51, 0x13, 0xF0, 0xD1, 0x23,
    0x93, 0x91, 0xB1, 0x82, 0x71, 0x12, 0x53, 0x05, 0x42, 0x14, 0xA1, 0xC1, 0x73, 0x32, 0x61, 0x52,
    0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x20, 0x00, 0x20, 0x03, 0x01, 0x12, 0x00, 0x02, 0x12, 0x00,
    0x03, 0x12, 0x00, 0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3F,
    0x00, 0x98, 0xDA, 0x82, 0x93, 0x5F, 0x6A, 0x0A, 0x4F, 0xD5, 0x54, 0x29, 0x92, 0xA8, 0x56, 0xE2,
    0x8D, 0x29, 0x28, 0xD2, 0xD6, 0xA0, 0xA4, 0x6C, 0x64, 0x18, 0xB1, 0xE4, 0xEE, 0x13, 0xE5, 0x68,
    0x9F, 0x7D, 0x24, 0x99, 0x54, 0x29, 0xEB, 0xAC, 0x9C, 0xFD, 0xA0, 0x72, 0x7F, 0x6A, 0x1A, 0x51,
    0xAD, 0x37, 0x77, 0x88, 0x5B, 0x48, 0x9E, 0x91, 0xE3, 0xF0, 0xB7, 0x63, 0xAF, 0xF6, 0x38, 0x1A,
    0x88, 0x39, 0x23, 0x8A, 0xD4, 0xDA, 0x82, 0x93, 0xC2, 0x37, 0x10, 0xCB, 0x9C, 0x37, 0xF9, 0x4A,
    0x6B, 0xCE, 0xB2, 0x36, 0xAA, 0x15, 0x55, 0x75, 0x9B, 0x59, 0xB4, 0x9E, 0x7A, 0xE2, 0xB9, 0xA5,
    0x1A, 0x05, 0x77, 0x72, 0xB5, 0xD1, 0x32, 0x4B, 0x59, 0xB3, 0x06, 0x23, 0x4C, 0xFF, 0x00, 0xD6,
    0x27, 0x5D, 0xF1, 0x15, 0x22, 0x19, 0x86, 0x34, 0xD9, 0xBD, 0xEE, 0xE9, 0xE3, 0xAA, 0xFA, 0x4E,
    0x56, 0xA0, 0xA4, 0xE3, 0xBA, 0xC5, 0xCE, 0xC8, 0xF9, 0x47, 0xEB, 0xD7, 0xE3, 0x54, 0xF5, 0x50,
    0xAB, 0xAD, 0xDF, 0xDC, 0x11, 0x44, 0x10, 0x9C, 0x2A, 0xFD, 0xA3, 0x56, 0x03, 0xA6, 0x5D, 0xBF,
    0xB6, 0x71, 0x1A, 0x51, 0x22, 0x8D, 0x1E, 0xC2, 0xBC, 0xD8, 0x4E, 0xC6, 0xF0, 0x95, 0x5F, 0xCA,
    0xFE, 0xE2, 0xD6, 0xA3, 0x6E, 0x32, 0x9E, 0xF0, 0x2B, 0xAC, 0x5A, 0xCD, 0x72, 0x7A, 0xE2, 0x97,
    0x2A, 0xA5, 0xB7, 0xD6, 0x47, 0xC4, 0x67, 0x6D, 0x74, 0x6F, 0x2F, 0x56, 0xB9, 0x1F, 0x28, 0x1D,
    0x1B, 0x38, 0x69, 0x32, 0x64, 0x44, 0x39, 0xDA, 0x48, 0xCE, 0x90, 0x07, 0x33, 0x5A, 0x0A, 0x07,
    0x83, 0xE5, 0x4C, 0xDA, 0x82, 0x93, 0x57, 0x6A, 0x36, 0xE3, 0x29, 0xEF, 0x26, 0xCA, 0xA1, 0x48,
    0xD5, 0x52, 0xDB, 0xEB, 0x23, 0xE2, 0x33, 0xB6, 0x85, 0x14, 0x69, 0x61, 0xB7, 0x3C, 0x1F, 0x2A,
    0x6A, 0xD4, 0x14, 0x88, 0x8E, 0xE4, 0x23, 0x4D, 0x9A, 0xE6, 0xBD, 0xDD, 0x17, 0xB7, 0x55, 0xF4,
    0x93, 0x65, 0x50, 0xA6, 0x0E, 0x62, 0x0E, 0xCA, 0xC9, 0x34, 0x7F, 0x23, 0x27, 0xD6, 0x85, 0x94,
    0x6B, 0xED, 0xDD, 0xF2, 0x48, 0x82, 0x13, 0xEF, 0x5F, 0xB4, 0x6A, 0xC0, 0x74, 0xCB, 0xB7, 0xF6,
    0xCE, 0x23, 0x4A, 0x8D, 0xDB, 0x05, 0x11, 0x37, 0x5C, 0x22, 0x42, 0x44, 0xE7, 0x19, 0x53, 0xFD,
    0x3D, 0x36, 0xE3, 0x7C, 0x26, 0x9F, 0x35, 0x9E, 0x55, 0xB7, 0x9D, 0xAA, 0x8E, 0xFF, 0x00, 0xCA,
    0x33, 0x0A, 0xA3, 0xF1, 0xE9, 0x19, 0x3E, 0xB5, 0x5F, 0x7A, 0x61, 0xA0, 0x93, 0x00, 0x0D, 0x49,
    0x3A, 0x00, 0x39, 0x35, 0x3E, 0xB9, 0x52, 0xE2, 0xE8, 0xF7, 0x85, 0xC4, 0x6C, 0xD0, 0x21, 0xA3,
    0x38, 0x1F, 0xE4, 0xC4, 0x99, 0x31, 0xBD, 0x7F, 0xFF, 0xD9,
];

#[test]
fn dispatch_locks_export_guards_and_manifest_isolation() {
    let tmp = TempDir::new().unwrap();

    // P1.1A: Split Downloader tree with Originals/ + Settings/ + Previews/ must NOT be hijacked by is_lrlibrary_dir.
    let split = tmp.path().join("split_with_previews");
    fs::create_dir_all(split.join("Originals/Trip")).unwrap();
    fs::create_dir_all(split.join("Settings/Trip")).unwrap();
    fs::create_dir_all(split.join("Previews/Trip")).unwrap();
    let t1 = encode_test_tiff(32, 24, &make_textured_rgb8(32, 24, 1, false));
    fs::write(split.join("Originals/Trip/A.tif"), &t1).unwrap();
    fs::write(
        split.join("Settings/Trip/A.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"><rdf:Description rdf:about="" xmp:Rating="4" crs:Exposure2012="0.5"/></rdf:RDF></x:xmpmeta>"#,
    )
    .unwrap();
    assert_eq!(
        CatalogFormat::infer_from_path(&split).unwrap(),
        CatalogFormat::Lightroom
    );
    let split_out = LightroomAdapter
        .import(
            &ImportSource::Path(split),
            &ImportOptions::new(actor("split"), "split"),
        )
        .unwrap();
    let a = &split_out.state.active_assets()[0];
    assert_eq!(a.metadata.rating, Rating::new(4).unwrap());
    assert!(
        split_out
            .state
            .active_collections()
            .iter()
            .any(|c| c.name == "Trip")
    );

    // P1.1B: Dir with studio.lrcat + generic manifest.json must import studio.lrcat, not be hijacked as .lrlibrary.
    let cat_dir = tmp.path().join("lrcat_and_manifest");
    fs::create_dir_all(&cat_dir).unwrap();
    fs::write(cat_dir.join("manifest.json"), r#"{"mudroom_store":true}"#).unwrap();
    let db_path = cat_dir.join("studio.lrcat");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath TEXT, relativePathFromCatalog TEXT, name TEXT);
             CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder INTEGER, pathFromRoot TEXT);
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, folder INTEGER, baseName TEXT, extension TEXT, idx_filename TEXT, id_global TEXT);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, rootFile INTEGER, id_global TEXT, captureTime TEXT, rating REAL, pick REAL, colorLabels TEXT, copyName TEXT);
             INSERT INTO AgLibraryRootFolder VALUES (1, '/nonexistent', NULL, 'Root');
             INSERT INTO AgLibraryFolder VALUES (10, 1, '');
             INSERT INTO AgLibraryFile VALUES (100, 10, 'LRCAT_ONLY', 'CR3', 'LRCAT_ONLY.CR3', 'lrcat-uuid-1');
             INSERT INTO Adobe_images VALUES (1000, 100, 'img-1', '2026-01-01T00:00:00Z', 5.0, 1.0, 'Red', NULL);",
        )
        .unwrap();
    }
    let cat_out = LightroomAdapter
        .import(
            &ImportSource::Path(cat_dir),
            &ImportOptions::new(actor("lrcat"), "lrcat"),
        )
        .unwrap();
    assert_eq!(cat_out.state.active_assets().len(), 1);
    assert_eq!(
        cat_out.state.active_assets()[0].metadata.rating,
        Rating::new(5).unwrap()
    );

    // P1.2: Parent dir holding a child `.lrdata` (no `.lrcat`) respects lock & imports as SmartPreview surrogate.
    let parent_lrdata = tmp.path().join("parent_with_lrdata");
    let lrdata = parent_lrdata.join("studio Smart Previews.lrdata/A/AAAA");
    fs::create_dir_all(&lrdata).unwrap();
    fs::write(lrdata.join("sp-uuid.dng"), &t1).unwrap();
    let lrdata_lock = parent_lrdata.join("studio Smart Previews.lrdata-lock");
    fs::write(&lrdata_lock, b"locked").unwrap();
    assert!(matches!(
        LightroomAdapter.import(
            &ImportSource::Path(parent_lrdata.clone()),
            &ImportOptions::new(actor("p"), "p"),
        ),
        Err(CatalogError::Conflict(_))
    ));
    let mut ignore_opts = ImportOptions::new(actor("p"), "p");
    ignore_opts.ignore_locks = true;
    let lrdata_out = LightroomAdapter
        .import(&ImportSource::Path(parent_lrdata), &ignore_opts)
        .unwrap();
    assert_eq!(lrdata_out.state.active_assets().len(), 1);
    let sp = &lrdata_out.state.active_assets()[0];
    assert!(sp.is_surrogate);
    assert!(sp.is_offline());

    // P1.6: Trailing slash on `.lrlibrary/` and nested `acct-1/managed catalog.mcat` both enforce outer `.lrlibrary-lock`.
    let pkg_parent = tmp.path().join("parent_with_lrlibrary");
    let pkg = pkg_parent.join("Lib.lrlibrary");
    let acct = pkg.join("acct-1234");
    fs::create_dir_all(&acct).unwrap();
    let mcat = acct.join("managed catalog.mcat");
    Connection::open(&mcat).unwrap();
    fs::write(pkg_parent.join("Lib.lrlibrary-lock"), b"locked").unwrap();
    let pkg_with_slash = std::path::PathBuf::from(format!("{}/", pkg.display()));
    assert!(matches!(
        LightroomAdapter.import(
            &ImportSource::Path(pkg_with_slash),
            &ImportOptions::new(actor("l"), "l"),
        ),
        Err(CatalogError::Conflict(_))
    ));
    assert!(matches!(
        LightroomAdapter.import(
            &ImportSource::Path(mcat),
            &ImportOptions::new(actor("l"), "l"),
        ),
        Err(CatalogError::Conflict(_))
    ));

    // P1.6: Export rejects `.lrlibrary`, `.lrdata`, and `.mcat`.
    for bad_target in [
        tmp.path().join("out.lrlibrary"),
        tmp.path().join("out.lrdata"),
        tmp.path().join("managed catalog.mcat"),
    ] {
        assert!(matches!(
            LightroomAdapter.export(
                &cat_out.state,
                &ExportTarget::Path(bad_target),
                &ExportOptions::default(),
            ),
            Err(CatalogError::Conflict(_))
        ));
    }
}

#[test]
fn downloader_preserves_metadata_prevents_xmp_cross_attach_and_suppresses_distinct_autolink() {
    let tmp = TempDir::new().unwrap();

    // Seed catalog with an existing asset having rich metadata & edits + an `.lrcat` surrogate.
    let base_dir = tmp.path().join("seed");
    fs::create_dir_all(&base_dir).unwrap();
    let raw_bytes = encode_test_tiff(48, 36, &make_textured_rgb8(48, 36, 3, false));
    let raw_id = AssetId(blake3::hash(&raw_bytes));
    let jpg_bytes = encode_test_tiff(48, 36, &make_textured_rgb8(48, 36, 4, false));
    let jpg_id = AssetId(blake3::hash(&jpg_bytes));
    assert_ne!(raw_id, jpg_id);

    // Build initial Downloader import with RAW+JPEG pair + IMG_0001.CR3.xmp.
    // P1.5: IMG_0001.CR3.xmp MUST NOT cross-attach to IMG_0001.JPG!
    let dl1 = tmp.path().join("dl1");
    fs::create_dir_all(&dl1).unwrap();
    fs::write(dl1.join("IMG_0001.CR3"), &raw_bytes).unwrap();
    fs::write(dl1.join("IMG_0001.JPG"), &jpg_bytes).unwrap();
    fs::write(
        dl1.join("IMG_0001.CR3.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:exif="http://ns.adobe.com/exif/1.0/"
          xmlns:tiff="http://ns.adobe.com/tiff/1.0/"
          xmlns:xmpMM="http://ns.adobe.com/xap/1.0/mm/"
          xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/">
  <rdf:Description rdf:about=""
   xmp:Rating="5"
   tiff:Orientation="6"
   exif:DateTimeOriginal="2026-08-01T10:00:00Z"
   xmpMM:DocumentID="xmp.did:raw-only-doc"
   crs:Exposure2012="0.85"
   crs:Temperature="5400"/>
 </rdf:RDF>
</x:xmpmeta>"#,
    )
    .unwrap();

    let mut state = LightroomAdapter
        .import(
            &ImportSource::Path(dl1),
            &ImportOptions::new(actor("dl1"), "dl1"),
        )
        .unwrap()
        .state;
    // Both RAW and JPEG remain distinct assets; JPEG did NOT inherit RAW's rating=5 or DocumentID.
    assert_eq!(state.active_assets().len(), 2);
    let raw_asset = state.get_asset(raw_id).unwrap();
    let jpg_asset = state.get_asset(jpg_id).unwrap();
    assert_eq!(raw_asset.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(
        raw_asset.metadata.orientation,
        Some(mudroom_catalog::Orientation::new(6).unwrap())
    );
    assert_eq!(jpg_asset.metadata.rating, Rating::UNRATED);
    assert_eq!(jpg_asset.fingerprint.xmp_document_id, None);

    // Seed `camera_make = "Sony"` & `gps` on `raw_id` to verify P1.3 non-clobbering merge.
    {
        let mut clock = mudroom_catalog::HlcClock::new(actor("seed"), 1_800_000_000_000);
        for wm in state.actor_watermarks.values() {
            clock.receive(1_800_000_000_000, wm);
        }
        let ev = mudroom_catalog::CatalogEvent::new(
            clock.tick(1_800_000_000_000),
            mudroom_catalog::CatalogOp::SetCaptureInfo {
                asset_id: raw_id,
                capture_time: raw_asset.metadata.capture_time.clone(),
                camera_make: Some("Sony".to_owned()),
                camera_model: Some("ILCE-7M4".to_owned()),
                lens: Some("FE 35mm F1.4 GM".to_owned()),
                orientation: raw_asset.metadata.orientation,
                gps: Some(mudroom_catalog::GpsCoords {
                    latitude: 35.0,
                    longitude: 135.7,
                    altitude_m: None,
                }),
            },
        )
        .unwrap();
        state.apply_event(&ev).unwrap();
        assert_eq!(
            state
                .get_asset(raw_id)
                .unwrap()
                .metadata
                .camera_make
                .as_deref(),
            Some("Sony")
        );
    }

    // P1.3: Re-importing exact RAW with a partial XMP (only DocumentID + DateTimeOriginal) must NOT wipe
    // existing `wb_temp_k = 5400`, `ev_delta = 0.85`, `orientation = 6`, `gps`, or `camera_make = "Sony"`.
    let dl2 = tmp.path().join("dl2");
    fs::create_dir_all(&dl2).unwrap();
    fs::write(dl2.join("RENAMED_COPY.CR3"), &raw_bytes).unwrap();
    fs::write(
        dl2.join("RENAMED_COPY.CR3.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:exif="http://ns.adobe.com/exif/1.0/"
          xmlns:xmpMM="http://ns.adobe.com/xap/1.0/mm/">
  <rdf:Description rdf:about=""
   exif:DateTimeOriginal="2026-08-01T10:00:00Z"
   xmpMM:DocumentID="xmp.did:raw-only-doc"/>
 </rdf:RDF>
</x:xmpmeta>"#,
    )
    .unwrap();
    let mut rep2 = mudroom_catalog::ConversionReport::new(
        "lightroom",
        mudroom_catalog::ConversionDirection::Import,
        false,
    );
    import_lightroom_downloader_into_state(
        &dl2,
        &mut state,
        &ImportOptions::new(actor("dl2"), "dl1"),
        &mut rep2,
    )
    .unwrap();
    let raw_after = state.get_asset(raw_id).unwrap();
    assert_eq!(raw_after.metadata.camera_make.as_deref(), Some("Sony"));
    assert!(raw_after.metadata.gps.is_some());
    assert_eq!(
        raw_after.metadata.orientation,
        Some(mudroom_catalog::Orientation::new(6).unwrap())
    );
    let master_after = raw_after.variants.get(&VariantId::master()).unwrap();
    assert_eq!(master_after.edit_delta.ev_delta, Some(0.85));
    assert_eq!(master_after.edit_delta.wb_temp_k, Some(5400.0));
    // P1.4: Exact match must NOT overwrite original_filename with `RENAMED_COPY.CR3`.
    assert_eq!(
        raw_after.fingerprint.original_filename.as_deref(),
        Some("IMG_0001.CR3")
    );

    // P1.4: Distinct-blake3 original matching on EXIF/filename against a present original creates a new asset + LinkSuggestion
    // instead of silently merging as BackupCopy.
    let mut reexport_bytes = encode_test_tiff(48, 36, &make_textured_rgb8(48, 36, 3, false));
    reexport_bytes.extend_from_slice(b"\0padding-distinct-blake3");
    let reexport_id = AssetId(blake3::hash(&reexport_bytes));
    assert_ne!(reexport_id, raw_id);
    let dl3 = tmp.path().join("dl3");
    fs::create_dir_all(&dl3).unwrap();
    fs::write(dl3.join("IMG_0001.CR3"), &reexport_bytes).unwrap();
    fs::write(
        dl3.join("IMG_0001.CR3.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:exif="http://ns.adobe.com/exif/1.0/"
          xmlns:tiff="http://ns.adobe.com/tiff/1.0/">
  <rdf:Description rdf:about=""
   tiff:Make="Sony"
   tiff:Model="ILCE-7M4"
   exif:DateTimeOriginal="2026-08-01T10:00:00Z"/>
 </rdf:RDF>
</x:xmpmeta>"#,
    )
    .unwrap();
    let mut rep3 = mudroom_catalog::ConversionReport::new(
        "lightroom",
        mudroom_catalog::ConversionDirection::Import,
        false,
    );
    import_lightroom_downloader_into_state(
        &dl3,
        &mut state,
        &ImportOptions::new(actor("dl3"), "dl1"),
        &mut rep3,
    )
    .unwrap();
    assert!(state.get_asset(reexport_id).is_some());
    assert!(
        state
            .link_suggestions()
            .into_iter()
            .any(|s| s.incoming_asset_id == reexport_id && s.target_asset_id == raw_id),
        "distinct-blake3 original matching on EXIF/filename should propose a LinkSuggestion instead of silent BackupCopy merge"
    );
}

#[test]
fn embedded_jpeg_app1_thumbnail_and_lrlibrary_same_stem_and_sqlite_preview_regressions() {
    let tmp = TempDir::new().unwrap();

    // P1.7: Build an embedded JPEG with an APP1 EXIF thumbnail (`FF D8 ... FF D9`) inside it,
    // plus a no-EOI `FF D8 FF` tail, embedded inside a `.dng` Smart Preview.
    let mut jpeg_with_app1_thumb = Vec::new();
    jpeg_with_app1_thumb.extend_from_slice(&TEST_JPEG_BYTES[..2]); // FF D8
    let app1_payload: &[u8] = &[0x45, 0x78, 0x69, 0x66, 0x00, 0x00, 0xFF, 0xD8, 0xFF, 0xD9];
    let app1_len = (app1_payload.len() + 2) as u16;
    jpeg_with_app1_thumb.extend_from_slice(&[0xFF, 0xE1]);
    jpeg_with_app1_thumb.extend_from_slice(&app1_len.to_be_bytes());
    jpeg_with_app1_thumb.extend_from_slice(app1_payload);
    jpeg_with_app1_thumb.extend_from_slice(&TEST_JPEG_BYTES[2..]);

    let mut dng_container = vec![0x49, 0x49, 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00];
    // Adversarial repeated `FF D8 FF` without EOI followed by the real JPEG+APP1 thumbnail:
    for _ in 0..32 {
        dng_container.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00]);
    }
    dng_container.extend_from_slice(&jpeg_with_app1_thumb);

    let sp_pkg = tmp.path().join("ThumbTest Smart Previews.lrdata");
    fs::create_dir_all(&sp_pkg).unwrap();
    fs::write(sp_pkg.join("sp-app1.dng"), &dng_container).unwrap();
    let sp_out = LightroomAdapter
        .import(
            &ImportSource::Path(sp_pkg),
            &ImportOptions::new(actor("sp"), "sp"),
        )
        .unwrap();
    let sp_asset = &sp_out.state.active_assets()[0];
    assert_eq!(sp_asset.fingerprint.pixel_width, Some(32));
    assert_eq!(sp_asset.fingerprint.pixel_height, Some(32));
    assert!(sp_asset.fingerprint.dhash_64.is_some());
    assert!(sp_asset.fingerprint.phash_64.is_some());

    // P1.8A: `.lrlibrary` directory scan must retain same-stem files in different folders (`2025/IMG_0001.tif` & `2026/IMG_0001.tif`).
    let lib_dir_scan = tmp.path().join("SameStem.lrlibrary");
    fs::create_dir_all(lib_dir_scan.join("originals/2025")).unwrap();
    fs::create_dir_all(lib_dir_scan.join("originals/2026")).unwrap();
    let f25 = encode_test_tiff(32, 24, &make_textured_rgb8(32, 24, 1, false));
    let f26 = encode_test_tiff(32, 24, &make_textured_rgb8(32, 24, 9, true));
    fs::write(lib_dir_scan.join("originals/2025/IMG_0001.tif"), &f25).unwrap();
    fs::write(lib_dir_scan.join("originals/2026/IMG_0001.tif"), &f26).unwrap();
    let scan_out = LightroomAdapter
        .import(
            &ImportSource::Path(lib_dir_scan),
            &ImportOptions::new(actor("scan"), "scan"),
        )
        .unwrap();
    assert_eq!(scan_out.state.active_assets().len(), 2);

    // P1.8B + P1.8C: SQLite row with smart_preview_path = NULL, preview_path = 'previews/u2.png'
    // + on-disk UUID filename overridden by original_filename = 'DSC_1001.tif'.
    let lib_sql = tmp.path().join("SqliteCols.lrlibrary");
    fs::create_dir_all(lib_sql.join("originals")).unwrap();
    fs::create_dir_all(lib_sql.join("previews")).unwrap();
    fs::write(lib_sql.join("originals/uuid-1.tif"), &f25).unwrap();
    let prev_png = encode_test_png(32, 24, &make_textured_rgb8(32, 24, 5, true));
    fs::write(lib_sql.join("previews/u2.png"), &prev_png).unwrap();
    {
        let conn = Connection::open(lib_sql.join("managed catalog.mcat")).unwrap();
        conn.execute_batch(
            "CREATE TABLE OzAsset (id TEXT PRIMARY KEY, original_filename TEXT, original_path TEXT, smart_preview_path TEXT, preview_path TEXT);
             CREATE TABLE OzAlbum (id TEXT PRIMARY KEY, name TEXT, parent_id TEXT, is_folder INTEGER);
             INSERT INTO OzAsset VALUES ('u1', 'DSC_1001.tif', 'originals/uuid-1.tif', NULL, NULL);
             INSERT INTO OzAsset VALUES ('u2', 'DSC_1002.tif', 'originals/missing.tif', NULL, 'previews/u2.png');
             INSERT INTO OzAlbum VALUES ('a/b', 'Slash', NULL, 0);
             INSERT INTO OzAlbum VALUES ('a:b', 'Colon', NULL, 0);",
        )
        .unwrap();
    }
    let sql_out = LightroomAdapter
        .import(
            &ImportSource::Path(lib_sql),
            &ImportOptions::new(actor("sql"), "sql"),
        )
        .unwrap();
    assert_eq!(sql_out.state.active_assets().len(), 2);
    let a_u1 = sql_out
        .state
        .get_asset(AssetId(blake3::hash(&f25)))
        .unwrap();
    assert_eq!(
        a_u1.fingerprint.original_filename.as_deref(),
        Some("DSC_1001.tif")
    );
    let a_u2 = sql_out
        .state
        .active_assets()
        .into_iter()
        .find(|a| a.id != a_u1.id)
        .unwrap()
        .clone();
    assert!(a_u2.is_surrogate);
    assert!(
        a_u2.locations
            .iter()
            .any(|l| l.role == LocationRole::PreviewCache
                && l.rel_path.as_str() == "previews/u2.png")
    );
    // P2.5: `a/b` and `a:b` album IDs must not collide.
    assert_eq!(sql_out.state.active_collections().len(), 2);

    // P2.1: Nested smart-collection group must NOT drop outer `exclude` negation;
    // nested `Look = { Parameters = { Saturation = -80 } }` must NOT shadow global Saturation.
    let cat_p2 = tmp.path().join("lua_nesting.lrcat");
    {
        let conn = Connection::open(&cat_p2).unwrap();
        conn.execute_batch(
            "CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath TEXT, relativePathFromCatalog TEXT, name TEXT);
             CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder INTEGER, pathFromRoot TEXT);
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, folder INTEGER, baseName TEXT, extension TEXT, idx_filename TEXT, id_global TEXT);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, rootFile INTEGER, id_global TEXT, captureTime TEXT, rating REAL, pick REAL, colorLabels TEXT, copyName TEXT);
             CREATE TABLE Adobe_imageDevelopSettings (image INTEGER, text TEXT);
             CREATE TABLE AgLibraryCollection (id_local INTEGER PRIMARY KEY, name TEXT, parent INTEGER, creationId TEXT);
             CREATE TABLE AgLibraryCollectionContent (collection INTEGER, content TEXT, owningModule TEXT);
             INSERT INTO AgLibraryRootFolder VALUES (1, '/nonexistent', NULL, 'R');
             INSERT INTO AgLibraryFolder VALUES (10, 1, '');
             INSERT INTO AgLibraryFile VALUES (100, 10, 'P', 'CR3', 'P.CR3', 'p-1');
             INSERT INTO Adobe_images VALUES (1000, 100, 'img-p', NULL, 0, 0, NULL, NULL);
             INSERT INTO Adobe_imageDevelopSettings VALUES (1000, 's = { Saturation = 15, Look = { Parameters = { Saturation = -80 } } }');
             INSERT INTO AgLibraryCollection VALUES (50, 'Nested Exclude', NULL, 'com.adobe.ag.library.smart_collection');
             INSERT INTO AgLibraryCollectionContent VALUES (50, 's = { { { criteria = \"rating\", operation = \">=\", value = 4 }, combine = \"intersect\" }, combine = \"exclude\" }', 'com.adobe.ag.library');",
        )
        .unwrap();
    }
    let p2_out = LightroomAdapter
        .import(
            &ImportSource::Path(cat_p2),
            &ImportOptions::new(actor("p2"), "p2"),
        )
        .unwrap();
    let p2_asset = &p2_out.state.active_assets()[0];
    assert_eq!(
        p2_asset
            .variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .saturation,
        Some(15.0)
    );
    let nested_col = p2_out
        .state
        .active_collections()
        .into_iter()
        .find(|c| c.name == "Nested Exclude")
        .unwrap();
    assert!(
        matches!(
            nested_col.kind,
            CollectionKind::Smart {
                query: SmartPredicate::Or(ref items)
            } if items.is_empty()
        ),
        "nested smart-collection group must fall back to fail-closed empty SmartAlbum predicate rather than dropping outer negation"
    );
}

#[test]
fn r2_regression_guards_utf8_lua_split_conflicts_apple_manifest_and_no_eoi() {
    let tmp = TempDir::new().unwrap();

    // P1.1: Non-ASCII UTF-8 bytes outside quotes in Lua develop settings must not panic.
    let utf8_cat = tmp.path().join("utf8_lua.lrcat");
    {
        let conn = Connection::open(&utf8_cat).unwrap();
        conn.execute_batch(
            "CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath TEXT, relativePathFromCatalog TEXT, name TEXT);
             CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder INTEGER, pathFromRoot TEXT);
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, folder INTEGER, baseName TEXT, extension TEXT, idx_filename TEXT, id_global TEXT);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, rootFile INTEGER, id_global TEXT, captureTime TEXT, rating REAL, pick REAL, colorLabels TEXT, copyName TEXT);
             CREATE TABLE Adobe_imageDevelopSettings (image INTEGER, text TEXT);
             INSERT INTO AgLibraryRootFolder VALUES (1, '/nonexistent', NULL, 'R');
             INSERT INTO AgLibraryFolder VALUES (10, 1, '');
             INSERT INTO AgLibraryFile VALUES (100, 10, 'U', 'CR3', 'U.CR3', 'u-1');
             INSERT INTO Adobe_images VALUES (1000, 100, 'img-u', NULL, 0, 0, NULL, NULL);
             INSERT INTO Adobe_imageDevelopSettings VALUES (1000, 's = { -- café 東京\n Exposure2012 = +0.5 }');",
        )
        .unwrap();
    }
    let utf8_out = LightroomAdapter
        .import(
            &ImportSource::Path(utf8_cat),
            &ImportOptions::new(actor("u"), "u"),
        )
        .unwrap();
    assert_eq!(
        utf8_out.state.active_assets()[0]
            .variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(0.5)
    );

    // P1.2: Split Downloader tree divergent stem vs file-with-ext XMP triggers conflict policy.
    let split_div = tmp.path().join("split_divergent");
    fs::create_dir_all(split_div.join("Originals/2026")).unwrap();
    fs::create_dir_all(split_div.join("Settings/2026")).unwrap();
    let t = encode_test_tiff(32, 24, &make_textured_rgb8(32, 24, 2, false));
    fs::write(split_div.join("Originals/2026/IMG_0001.CR3"), &t).unwrap();
    fs::write(
        split_div.join("Settings/2026/IMG_0001.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"><rdf:Description rdf:about="" xmp:Rating="5" crs:Exposure2012="0.2"/></rdf:RDF></x:xmpmeta>"#,
    )
    .unwrap();
    fs::write(
        split_div.join("Settings/2026/IMG_0001.CR3.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"><rdf:Description rdf:about="" xmp:Rating="1" crs:Exposure2012="0.2"/></rdf:RDF></x:xmpmeta>"#,
    )
    .unwrap();
    let mut pref_stem_opts = ImportOptions::new(actor("s"), "s");
    pref_stem_opts.policy.sidecar_conflict = SidecarConflictPolicy::PreferStem;
    let stem_out = LightroomAdapter
        .import(&ImportSource::Path(split_div.clone()), &pref_stem_opts)
        .unwrap();
    assert_eq!(stem_out.state.active_assets().len(), 1);
    assert_eq!(
        stem_out.state.active_assets()[0].metadata.rating,
        Rating::new(5).unwrap()
    );
    assert!(
        stem_out
            .report
            .warnings
            .iter()
            .any(|w| w.contains("Settings/2026/IMG_0001.xmp"))
    );

    let mut fail_div_opts = ImportOptions::new(actor("f"), "f");
    fail_div_opts.policy.sidecar_conflict = SidecarConflictPolicy::FailOnDivergence;
    let fail_out = LightroomAdapter
        .import(&ImportSource::Path(split_div), &fail_div_opts)
        .unwrap();
    assert_eq!(fail_out.report.conflicts.len(), 1);

    // P1.3: ApplePhotosManifest saved as `manifest.json` must NOT be misclassified as `.lrlibrary`.
    let apple_dir = tmp.path().join("apple_manifest_dir");
    fs::create_dir_all(&apple_dir).unwrap();
    fs::write(
        apple_dir.join("manifest.json"),
        r#"{"schema_version":1,"albums":[{"id":"a1","title":"Trip","asset_refs":["x.jpg"]}],"assets":[{"rel_path":"x.jpg","uuid":"1"}]}"#,
    )
    .unwrap();
    assert_eq!(
        CatalogFormat::infer_from_path(&apple_dir).unwrap(),
        CatalogFormat::Xmp
    );

    // P2.5: Export rejects nested path inside `.lrlibrary`.
    assert!(matches!(
        LightroomAdapter.export(
            &utf8_out.state,
            &ExportTarget::Path(tmp.path().join("Nested.lrlibrary/sub/out")),
            &ExportOptions::default(),
        ),
        Err(CatalogError::Conflict(_))
    ));

    // P3.1: Standalone no-EOI `.dng` terminates immediately without hanging and leaves hashes None.
    let no_eoi_pkg = tmp.path().join("NoEoi Smart Previews.lrdata");
    fs::create_dir_all(&no_eoi_pkg).unwrap();
    let mut no_eoi = vec![0x49, 0x49, 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00];
    for _ in 0..256 {
        no_eoi.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00]);
    }
    fs::write(no_eoi_pkg.join("no-eoi.dng"), &no_eoi).unwrap();
    let no_eoi_out = LightroomAdapter
        .import(
            &ImportSource::Path(no_eoi_pkg),
            &ImportOptions::new(actor("ne"), "ne"),
        )
        .unwrap();
    assert_eq!(no_eoi_out.state.active_assets().len(), 1);
    assert!(
        no_eoi_out.state.active_assets()[0]
            .fingerprint
            .dhash_64
            .is_none()
    );
}

#[test]
fn lrcat_converts_all_previews_iptc_develop_exif_faces_and_modes() {
    use libimg_codec::encode_jpeg;

    let tmp = TempDir::new().unwrap();
    let cat_dir = tmp.path().join("LrAllPreviews");
    fs::create_dir_all(&cat_dir).unwrap();

    let lrcat = cat_dir.join("Master.lrcat");
    let sp_dir = cat_dir.join("Master Smart Previews.lrdata");
    let std_dir = cat_dir.join("Master Previews.lrdata");
    fs::create_dir_all(sp_dir.join("A/B")).unwrap();
    fs::create_dir_all(std_dir.join("1234/1")).unwrap();

    let sp_dng = encode_test_tiff(48, 36, &make_textured_rgb8(48, 36, 9, false));
    fs::write(sp_dir.join("A/B/file-uuid-1.dng"), &sp_dng).unwrap();
    {
        let sp_conn = Connection::open(sp_dir.join("root-pixels.db")).unwrap();
        sp_conn
            .execute_batch(
                "CREATE TABLE RootPixels (uuid TEXT, digest TEXT, orientation TEXT);
                 INSERT INTO RootPixels VALUES ('file-uuid-1', 'abcd1234', 'AB');",
            )
            .unwrap();
    }

    let fmt = PixelFormat::new(ChannelLayout::Rgb, SampleType::U8, BitDepth::B8, false).unwrap();
    let small_jpg = encode_jpeg(
        &ImageSpec::new(24, 18, fmt).unwrap(),
        &make_textured_rgb8(24, 18, 12, false),
    )
    .unwrap();
    let big_jpg = encode_jpeg(
        &ImageSpec::new(64, 48, fmt).unwrap(),
        &make_textured_rgb8(64, 48, 22, true),
    )
    .unwrap();

    let mut lrprev_bytes = b"AgHg\x00\x01\x00\x00header_meta".to_vec();
    lrprev_bytes.extend_from_slice(&small_jpg);
    lrprev_bytes.extend_from_slice(b"\x00\x00level2");
    lrprev_bytes.extend_from_slice(&big_jpg);
    let lrprev_rel = "1234/1/12345678-aaaa-bbbb-cccc-ddddeeeeffff-deadbeef01234567.lrprev";
    fs::write(std_dir.join(lrprev_rel), &lrprev_bytes).unwrap();
    {
        let prev_conn = Connection::open(std_dir.join("previews.db")).unwrap();
        prev_conn
            .execute_batch(
                "CREATE TABLE ImageCacheEntry (imageId INTEGER, uuid TEXT, digest TEXT, orientation TEXT);
                 INSERT INTO ImageCacheEntry VALUES (1000, '12345678-aaaa-bbbb-cccc-ddddeeeeffff', 'deadbeef01234567', 'BC');",
            )
            .unwrap();
    }

    {
        let conn = Connection::open(&lrcat).unwrap();
        conn.execute_batch(
            "CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath TEXT, relativePathFromCatalog TEXT, name TEXT);
             CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder INTEGER, pathFromRoot TEXT);
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, folder INTEGER, baseName TEXT, extension TEXT, idx_filename TEXT, lc_idx_filename TEXT, id_global TEXT);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, rootFile INTEGER, id_global TEXT, captureTime TEXT, rating REAL, pick REAL, colorLabels TEXT, copyName TEXT, orientation TEXT);
             CREATE TABLE AgLibraryIPTC (id_local INTEGER PRIMARY KEY, image INTEGER, caption TEXT, copyright TEXT);
             CREATE TABLE AgInternedExifCameraMake (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgInternedExifCameraModel (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgInternedExifLens (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgHarvestedExifMetadata (id_local INTEGER PRIMARY KEY, image INTEGER, cameraMakeRef INTEGER, cameraModelRef INTEGER, lensRef INTEGER, focalLength REAL, aperture REAL, shutterSpeed REAL, isoSpeedRating REAL, gpsLatitude REAL, gpsLongitude REAL);
             CREATE TABLE Adobe_imageDevelopSettings (id_local INTEGER PRIMARY KEY, image INTEGER, text TEXT);
             CREATE TABLE AgLibraryFace (id_local INTEGER PRIMARY KEY, image INTEGER, tl_x REAL, tl_y REAL, br_x REAL, br_y REAL, cluster INTEGER);
             CREATE TABLE AgLibraryFaceCluster (id_local INTEGER PRIMARY KEY, keyFace INTEGER);
             CREATE TABLE AgLibraryKeyword (id_local INTEGER PRIMARY KEY, name TEXT, parent INTEGER, geneology TEXT, includeOnExport INTEGER);
             CREATE TABLE AgLibraryKeywordFace (id_local INTEGER PRIMARY KEY, face INTEGER, tag INTEGER, rankOrder REAL, userPick INTEGER);
             INSERT INTO AgLibraryRootFolder VALUES (1, '/offline_nas/Shoot', NULL, 'Shoot');
             INSERT INTO AgLibraryFolder VALUES (10, 1, '2026/');
             INSERT INTO AgLibraryFile VALUES (100, 10, 'DSC_0001', 'NEF', 'DSC_0001.NEF', 'dsc_0001.nef', 'file-uuid-1');
             INSERT INTO Adobe_images VALUES (1000, 100, 'img-uuid-1', '2026-08-15T12:34:56Z', 5, 1, 'Red', NULL, 'BC');
             INSERT INTO AgLibraryIPTC VALUES (1, 1000, 'Alpine dawn', 'Copyright 2026 Tester');
             INSERT INTO AgInternedExifCameraMake VALUES (1, 'NIKON CORPORATION');
             INSERT INTO AgInternedExifCameraModel VALUES (1, 'NIKON Z 8');
             INSERT INTO AgInternedExifLens VALUES (1, 'NIKKOR Z 24-70mm f/2.8 S');
             INSERT INTO AgHarvestedExifMetadata VALUES (1, 1000, 1, 1, 1, 50.0, 2.8, 0.004, 200.0, 46.577, 7.909);
             INSERT INTO Adobe_imageDevelopSettings VALUES (1, 1000, 's = { Exposure2012 = 0.75, Contrast2012 = 15, Highlights2012 = -20, Shadows2012 = 30, Whites2012 = 10, Blacks2012 = -10, Clarity2012 = 12, Dehaze = 8, Vibrance = 14, Saturation = 5, Temperature = 5600, Tint = 4, CropLeft = 0.1, CropTop = 0.1, CropRight = 0.9, CropBottom = 0.9, CropAngle = 1.5, Orientation = \"BC\" }');
             INSERT INTO AgLibraryKeyword VALUES (1, 'Alice', NULL, '/1', 1);
             INSERT INTO AgLibraryKeyword VALUES (2, 'AutoSuggest', NULL, '/2', 1);
             INSERT INTO AgLibraryFace VALUES (501, 1000, 0.2, 0.1, 0.5, 0.4, 701);
             INSERT INTO AgLibraryFace VALUES (502, 1000, 0.6, 0.2, 0.8, 0.5, 702);
             INSERT INTO AgLibraryFaceCluster VALUES (701, 501);
             INSERT INTO AgLibraryKeywordFace VALUES (1, 501, 1, 1.0, 1);
             INSERT INTO AgLibraryKeywordFace VALUES (2, 502, 2, 0.0, 0);",
        )
        .unwrap();
    }

    // 1. Default `PreviewImportMode::All` attaches BOTH SmartPreview and PreviewCache + full metadata
    let out_all = LightroomAdapter
        .import(
            &ImportSource::Path(lrcat.clone()),
            &ImportOptions::new(actor("lr-all"), "lr-all"),
        )
        .unwrap();
    assert_eq!(out_all.state.active_assets().len(), 1);
    let a = &out_all.state.active_assets()[0];
    assert!(a.is_surrogate);
    assert!(
        a.locations
            .iter()
            .any(|l| l.role == LocationRole::SmartPreview && l.present)
    );
    assert!(
        a.locations
            .iter()
            .any(|l| l.role == LocationRole::PreviewCache && l.present)
    );
    assert_eq!(a.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(a.metadata.flag, Flag::Pick);
    assert_eq!(
        a.metadata.color_label.as_ref().map(|c| c.as_str()),
        Some("Red")
    );
    assert_eq!(a.metadata.description.as_deref(), Some("Alpine dawn"));
    assert_eq!(a.metadata.rights.as_deref(), Some("Copyright 2026 Tester"));
    assert_eq!(a.metadata.camera_make.as_deref(), Some("NIKON CORPORATION"));
    assert_eq!(a.metadata.camera_model.as_deref(), Some("NIKON Z 8"));
    assert_eq!(a.metadata.lens.as_deref(), Some("NIKKOR Z 24-70mm f/2.8 S"));
    assert_eq!(a.metadata.orientation, Some(Orientation::new(6).unwrap()));
    assert!(a.metadata.gps.is_some());
    assert!(a.fingerprint.dhash_64.is_some());
    assert_eq!(a.metadata.face_regions.len(), 2);
    let fr = &a.metadata.face_regions[0];
    assert_eq!(fr.display_name.as_deref(), Some("Alice"));
    assert!(matches!(fr.subject, RegionSubject::Named(_)));
    let fr_unconfirmed = &a.metadata.face_regions[1];
    assert_eq!(fr_unconfirmed.display_name, None);
    assert!(matches!(fr_unconfirmed.subject, RegionSubject::Unassigned));
    let master_edit = &a.variants.get(&VariantId::master()).unwrap().edit_delta;
    assert!((master_edit.ev_delta.unwrap() - 0.75).abs() < 1e-4);
    assert!((master_edit.contrast.unwrap() - 15.0).abs() < 1e-4);
    assert!((master_edit.wb_temp_k.unwrap() - 5600.0).abs() < 1e-4);
    assert!(master_edit.crop.is_some());

    // 2. PreviewImportMode::Smart / Standard / None filtering
    let mut opt_smart = ImportOptions::new(actor("lr-smart"), "lr-smart");
    opt_smart.previews = PreviewImportMode::Smart;
    let out_smart = LightroomAdapter
        .import(&ImportSource::Path(lrcat.clone()), &opt_smart)
        .unwrap();
    let s_locs = &out_smart.state.active_assets()[0].locations;
    assert!(s_locs.iter().any(|l| l.role == LocationRole::SmartPreview));
    assert!(!s_locs.iter().any(|l| l.role == LocationRole::PreviewCache));

    let mut opt_std = ImportOptions::new(actor("lr-std"), "lr-std");
    opt_std.previews = PreviewImportMode::Standard;
    let out_std = LightroomAdapter
        .import(&ImportSource::Path(lrcat.clone()), &opt_std)
        .unwrap();
    let p_locs = &out_std.state.active_assets()[0].locations;
    assert!(!p_locs.iter().any(|l| l.role == LocationRole::SmartPreview));
    assert!(p_locs.iter().any(|l| l.role == LocationRole::PreviewCache));

    let mut opt_none = ImportOptions::new(actor("lr-none"), "lr-none");
    opt_none.previews = PreviewImportMode::None;
    let out_none = LightroomAdapter
        .import(&ImportSource::Path(lrcat), &opt_none)
        .unwrap();
    let n_locs = &out_none.state.active_assets()[0].locations;
    assert!(!n_locs.iter().any(|l| l.role == LocationRole::SmartPreview));
    assert!(!n_locs.iter().any(|l| l.role == LocationRole::PreviewCache));

    // 3. Mudroom -> Lrcat -> Mudroom roundtrip preserves IPTC + Develop + ColorLabel + Orientation
    let rt_lrcat = tmp.path().join("roundtrip.lrcat");
    let exp_opts = ExportOptions {
        allow_db_copy_write: true,
        ..Default::default()
    };
    LightroomAdapter
        .export(
            &out_all.state,
            &ExportTarget::Path(rt_lrcat.clone()),
            &exp_opts,
        )
        .unwrap();
    let rt_in = LightroomAdapter
        .import(
            &ImportSource::Path(rt_lrcat),
            &ImportOptions::new(actor("rt"), "rt"),
        )
        .unwrap();
    let rt_asset = &rt_in.state.active_assets()[0];
    assert_eq!(
        rt_asset.metadata.description.as_deref(),
        Some("Alpine dawn")
    );
    assert_eq!(
        rt_asset.metadata.rights.as_deref(),
        Some("Copyright 2026 Tester")
    );
    assert_eq!(
        rt_asset.metadata.color_label.as_ref().map(|c| c.as_str()),
        Some("Red")
    );
    assert_eq!(
        rt_asset.metadata.orientation,
        Some(Orientation::new(6).unwrap())
    );
    assert!(
        (rt_asset
            .variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta
            .unwrap()
            - 0.75)
            .abs()
            < 1e-4
    );

    // 4. Standalone Previews.lrdata import deduplicates index aliases and creates 1 PreviewCache asset
    let standalone_std = LightroomAdapter
        .import(
            &ImportSource::Path(std_dir),
            &ImportOptions::new(actor("std-only"), "std-only"),
        )
        .unwrap();
    assert_eq!(standalone_std.state.active_assets().len(), 1);
    assert_eq!(standalone_std.report.assets_processed, 1);
    assert!(
        standalone_std.state.active_assets()[0]
            .locations
            .iter()
            .any(|l| l.role == LocationRole::PreviewCache && l.present)
    );
}
