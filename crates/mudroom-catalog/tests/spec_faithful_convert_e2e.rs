use std::fs;

use libimg_codec::{encode_jpeg, encode_tiff};
use libimg_core::{BitDepth, ChannelLayout, ImageSpec, PixelFormat, SampleType};
use mudroom_catalog::{
    ActorId, CatalogError, CatalogFormat, CatalogImporter, CollectionRole, ColorLabelPolicy,
    ExportOptions, Flag, FolderCollectionPolicy, ImportOptions, ImportSource, LightroomAdapter,
    LocationRole, Orientation, PreviewImportMode, Rating, RegionSubject, VariantId,
    convert_catalog,
};
use rusqlite::Connection;
use tempfile::TempDir;

fn actor(s: &str) -> ActorId {
    ActorId::parse(s).unwrap()
}

fn textured_rgb8(w: usize, h: usize, bias: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let v = (((x * 7 + y * 11) ^ (x * y)) % 200) as u8;
            out.push(v.saturating_add(bias));
            out.push(v / 2);
            out.push(210u8.saturating_sub(v));
        }
    }
    out
}

#[test]
fn spec_faithful_cross_ecosystem_convert_all_eight_formats() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("SpecLrSource");
    let media_dir = src_dir.join("Shoot/Café 東京");
    let sp_dir = src_dir.join("Studio Smart Previews.lrdata");
    let std_dir = src_dir.join("Studio Previews.lrdata");
    fs::create_dir_all(&media_dir).unwrap();
    fs::create_dir_all(sp_dir.join("A")).unwrap();
    fs::create_dir_all(std_dir.join("B")).unwrap();

    let fmt = PixelFormat::new(ChannelLayout::Rgb, SampleType::U8, BitDepth::B8, false).unwrap();
    let tiff_bytes = encode_tiff(
        &ImageSpec::new(32, 24, fmt).unwrap(),
        &textured_rgb8(32, 24, 5),
    )
    .unwrap();
    let jpg_bytes = encode_jpeg(
        &ImageSpec::new(32, 24, fmt).unwrap(),
        &textured_rgb8(32, 24, 15),
    )
    .unwrap();

    // Online RAW+JPEG pair with Unicode filename + offline RAW with SmartPreview + PreviewCache
    fs::write(media_dir.join("Été_0001.NEF"), &tiff_bytes).unwrap();
    fs::write(media_dir.join("Été_0001.JPG"), &jpg_bytes).unwrap();
    fs::write(sp_dir.join("A/file-off-2.dng"), &tiff_bytes).unwrap();
    let mut lrprev = b"AgHg\x00\x01\x00\x00".to_vec();
    lrprev.extend_from_slice(&jpg_bytes);
    fs::write(std_dir.join("B/img-off-2-deadbeef01234567.lrprev"), &lrprev).unwrap();

    {
        let sp_conn = Connection::open(sp_dir.join("root-pixels.db")).unwrap();
        sp_conn
            .execute_batch(
                "CREATE TABLE RootPixels (uuid TEXT, digest TEXT);
                 INSERT INTO RootPixels VALUES ('file-off-2', '1234');",
            )
            .unwrap();
        let std_conn = Connection::open(std_dir.join("previews.db")).unwrap();
        std_conn
            .execute_batch(
                "CREATE TABLE ImageCacheEntry (imageId INTEGER, uuid TEXT, digest TEXT);
                 INSERT INTO ImageCacheEntry VALUES (102, 'img-off-2', 'deadbeef01234567');",
            )
            .unwrap();
    }

    let lrcat = src_dir.join("Studio.lrcat");
    {
        let conn = Connection::open(&lrcat).unwrap();
        conn.execute_batch(
            "CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath TEXT, relativePathFromCatalog TEXT, name TEXT);
             CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder INTEGER, pathFromRoot TEXT);
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, folder INTEGER, baseName TEXT, extension TEXT, idx_filename TEXT, lc_idx_filename TEXT, id_global TEXT);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, rootFile INTEGER, id_global TEXT, masterImage INTEGER, copyName TEXT, captureTime TEXT, rating REAL, pick REAL, colorLabels TEXT, orientation TEXT);
             CREATE TABLE AgLibraryIPTC (id_local INTEGER PRIMARY KEY, image INTEGER, caption TEXT, copyright TEXT);
             CREATE TABLE AgInternedExifCameraMake (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgInternedExifCameraModel (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgInternedExifLens (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgHarvestedExifMetadata (id_local INTEGER PRIMARY KEY, image INTEGER, cameraMakeRef INTEGER, cameraModelRef INTEGER, lensRef INTEGER, focalLength REAL, aperture REAL, shutterSpeed REAL, isoSpeedRating REAL, gpsLatitude REAL, gpsLongitude REAL);
             CREATE TABLE Adobe_imageDevelopSettings (id_local INTEGER PRIMARY KEY, image INTEGER, text TEXT);
             CREATE TABLE AgLibraryKeyword (id_local INTEGER PRIMARY KEY, name TEXT, parent INTEGER, geneology TEXT, includeOnExport INTEGER);
             CREATE TABLE AgLibraryKeywordImage (id_local INTEGER PRIMARY KEY, image INTEGER, tag INTEGER);
             CREATE TABLE AgLibraryFace (id_local INTEGER PRIMARY KEY, image INTEGER, tl_x REAL, tl_y REAL, br_x REAL, br_y REAL);
             CREATE TABLE AgLibraryKeywordFace (id_local INTEGER PRIMARY KEY, face INTEGER, tag INTEGER, userReject INTEGER, userPick INTEGER);
             CREATE TABLE AgLibraryCollection (id_local INTEGER PRIMARY KEY, name TEXT, parent INTEGER, creationId TEXT);
             CREATE TABLE AgLibraryCollectionImage (id_local INTEGER PRIMARY KEY, collection INTEGER, image INTEGER, positionInCollection REAL);
             CREATE TABLE AgLibraryFolderStack (id_local INTEGER PRIMARY KEY, id_global TEXT);
             CREATE TABLE AgLibraryFolderStackImage (id_local INTEGER PRIMARY KEY, stack INTEGER, image INTEGER, position INTEGER, collapsed INTEGER);

             INSERT INTO AgLibraryRootFolder VALUES (1, ?1, 'Shoot/', 'Shoot');
             INSERT INTO AgLibraryRootFolder VALUES (2, '/offline/Archive', NULL, 'Archive');
             INSERT INTO AgLibraryFolder VALUES (10, 1, 'Café 東京/');
             INSERT INTO AgLibraryFolder VALUES (20, 2, '2026/');
             INSERT INTO AgLibraryFile VALUES (1, 10, 'Été_0001', 'NEF', 'Été_0001.NEF', 'été_0001.nef', 'file-raw-1');
             INSERT INTO AgLibraryFile VALUES (2, 10, 'Été_0001', 'JPG', 'Été_0001.JPG', 'été_0001.jpg', 'file-jpg-1');
             INSERT INTO AgLibraryFile VALUES (3, 20, 'OFF_0002', 'ARW', 'OFF_0002.ARW', 'off_0002.arw', 'file-off-2');

             INSERT INTO Adobe_images VALUES (100, 1, 'img-raw-1', NULL, NULL, '2026-07-04T09:15:00Z', 5, 1, 'Red', 'AB');
             INSERT INTO Adobe_images VALUES (101, 1, 'img-vc-1', 100, 'BW Print', '2026-07-04T09:15:00Z', 4, 0, 'Yellow', 'AB');
             INSERT INTO Adobe_images VALUES (102, 3, 'img-off-2', NULL, NULL, '2026-07-05T10:00:00Z', 3, -1, 'Blue', 'BC');
             INSERT INTO Adobe_images VALUES (103, 2, 'img-jpg-1', NULL, NULL, '2026-07-04T09:15:00Z', 5, 1, 'Red', 'AB');

             INSERT INTO AgLibraryIPTC VALUES (1, 100, 'Tokyo café', '© 2026 Spec');
             INSERT INTO AgInternedExifCameraMake VALUES (1, 'NIKON CORPORATION');
             INSERT INTO AgInternedExifCameraModel VALUES (1, 'NIKON Z f');
             INSERT INTO AgInternedExifLens VALUES (1, 'NIKKOR Z 40mm f/2');
             INSERT INTO AgHarvestedExifMetadata VALUES (1, 100, 1, 1, 1, 40.0, 2.0, 0.008, 400.0, 35.68, 139.76);
             INSERT INTO Adobe_imageDevelopSettings VALUES (1, 100, 's = { Exposure2012 = 0.5, Contrast2012 = 10, CropLeft = 0.05, CropTop = 0.05, CropRight = 0.95, CropBottom = 0.95, CropAngle = 0.0 }');
             INSERT INTO Adobe_imageDevelopSettings VALUES (2, 101, 's = { Exposure2012 = -0.25, Saturation = -100 }');

             INSERT INTO AgLibraryKeyword VALUES (10, 'Travel', NULL, '/10', 1);
             INSERT INTO AgLibraryKeyword VALUES (11, 'Japan', 10, '/10/11', 1);
             INSERT INTO AgLibraryKeyword VALUES (12, 'Kenji', NULL, '/12', 1);
             INSERT INTO AgLibraryKeywordImage VALUES (1, 100, 11);
             INSERT INTO AgLibraryFace VALUES (201, 100, 0.25, 0.15, 0.45, 0.45);
             INSERT INTO AgLibraryKeywordFace VALUES (1, 201, 12, 0, 1);

             INSERT INTO AgLibraryCollection VALUES (300, 'Selects', NULL, 'com.adobe.ag.library.collection');
             INSERT INTO AgLibraryCollectionImage VALUES (1, 300, 100, 1.0);
             INSERT INTO AgLibraryCollectionImage VALUES (2, 300, 101, 2.0);
             INSERT INTO AgLibraryFolderStack VALUES (400, 'stack-1');
             INSERT INTO AgLibraryFolderStackImage VALUES (1, 400, 100, 1, 1);
             INSERT INTO AgLibraryFolderStackImage VALUES (2, 400, 103, 2, 0);",
        )
        .unwrap();
        conn.execute(
            "UPDATE AgLibraryRootFolder SET absolutePath = ?1 WHERE id_local = 1",
            [src_dir.join("Shoot").to_string_lossy().as_ref()],
        )
        .unwrap();
    }

    // 1. Dry-run convert writes zero output files
    let dry_out = tmp.path().join("dry.mudroom.cat.json");
    let dry_exp = ExportOptions {
        dry_run: true,
        ..Default::default()
    };
    let (_, dry_rep) = convert_catalog(
        CatalogFormat::Lightroom,
        &lrcat,
        CatalogFormat::Canonical,
        &dry_out,
        &ImportOptions::new(actor("spec"), "spec"),
        &dry_exp,
    )
    .unwrap();
    assert!(!dry_out.exists());
    assert!(dry_rep.import.assets_processed >= 2);

    // 2. Full conversion `Lightroom -> Canonical` converts originals, virtual copy, offline surrogate + ALL previews
    let canon_path = tmp.path().join("canon.mudroom.cat.json");
    let (canon_state, _) = convert_catalog(
        CatalogFormat::Lightroom,
        &lrcat,
        CatalogFormat::Canonical,
        &canon_path,
        &ImportOptions::new(actor("spec"), "spec"),
        &ExportOptions::default(),
    )
    .unwrap();
    assert!(canon_path.is_file());
    let assets = canon_state.active_assets();
    assert!(assets.len() >= 2);

    let raw_asset = assets
        .iter()
        .find(|a| {
            a.fingerprint
                .original_filename
                .as_deref()
                .is_some_and(|n| n == "Été_0001.NEF")
        })
        .unwrap();
    assert_eq!(raw_asset.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(raw_asset.metadata.flag, Flag::Pick);
    assert_eq!(
        raw_asset.metadata.description.as_deref(),
        Some("Tokyo café")
    );
    assert_eq!(raw_asset.metadata.rights.as_deref(), Some("© 2026 Spec"));
    assert_eq!(
        raw_asset.metadata.camera_model.as_deref(),
        Some("NIKON Z f")
    );
    assert_eq!(raw_asset.metadata.face_regions.len(), 1);
    assert_eq!(
        raw_asset.metadata.face_regions[0].display_name.as_deref(),
        Some("Kenji")
    );
    assert!(matches!(
        raw_asset.metadata.face_regions[0].subject,
        RegionSubject::Named(_)
    ));
    assert!(raw_asset.variants.len() >= 2);
    let master_ev = raw_asset
        .variants
        .get(&VariantId::master())
        .unwrap()
        .edit_delta
        .ev_delta
        .unwrap();
    assert!((master_ev - 0.5).abs() < 1e-4);

    let off_asset = assets.iter().find(|a| a.is_surrogate).unwrap();
    assert!(
        off_asset
            .locations
            .iter()
            .any(|l| l.role == LocationRole::SmartPreview && l.present)
    );
    assert!(
        off_asset
            .locations
            .iter()
            .any(|l| l.role == LocationRole::PreviewCache && l.present)
    );
    assert_eq!(off_asset.metadata.flag, Flag::Reject);
    assert_eq!(
        off_asset.metadata.orientation,
        Some(Orientation::new(6).unwrap())
    );

    // 3. Star-topology fan-out from Canonical to all 6 other formats (sidecar/manifest + DB-copy opt-in)
    for (fmt, sub) in [
        (CatalogFormat::Xmp, "out_xmp"),
        (CatalogFormat::PhotoMechanic, "out_pm"),
        (CatalogFormat::ApplePhotos, "out_ap"),
        (CatalogFormat::Darktable, "out_dt_xmp"),
        (CatalogFormat::DigiKam, "out_dk_xmp"),
        (CatalogFormat::CaptureOne, "out_c1_xmp"),
    ] {
        let out_dir = tmp.path().join(sub);
        let (_, rep) = convert_catalog(
            CatalogFormat::Canonical,
            &canon_path,
            fmt,
            &out_dir,
            &ImportOptions::new(actor("fan"), "fan"),
            &ExportOptions::default(),
        )
        .unwrap();
        assert!(out_dir.exists());
        assert!(rep.import.assets_processed >= 2);
    }

    // DB-copy export gated behind `allow_db_copy_write`
    let db_gated = tmp.path().join("gated.cocatalogdb");
    let gated_err = convert_catalog(
        CatalogFormat::Canonical,
        &canon_path,
        CatalogFormat::CaptureOne,
        &db_gated,
        &ImportOptions::new(actor("gate"), "gate"),
        &ExportOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(gated_err, CatalogError::Conflict(_)));

    let mut db_exp = ExportOptions {
        allow_db_copy_write: true,
        ..Default::default()
    };
    db_exp.policy.color_labels = ColorLabelPolicy::StrictFiveColor;
    db_exp.policy.folders_vs_collections = FolderCollectionPolicy::MirrorFoldersAsCollections;
    for (fmt, fname) in [
        (CatalogFormat::CaptureOne, "out.cocatalogdb"),
        (CatalogFormat::Darktable, "out_library.db"),
        (CatalogFormat::DigiKam, "out_digikam4.db"),
    ] {
        let dst = tmp.path().join(fname);
        convert_catalog(
            CatalogFormat::Canonical,
            &canon_path,
            fmt,
            &dst,
            &ImportOptions::new(actor("db"), "db"),
            &db_exp,
        )
        .unwrap();
        assert!(dst.is_file(), "expected DB output {fname}");
    }

    // Verify src == dst refusal
    let same_err = convert_catalog(
        CatalogFormat::Canonical,
        &canon_path,
        CatalogFormat::Canonical,
        &canon_path,
        &ImportOptions::new(actor("same"), "same"),
        &ExportOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(same_err, CatalogError::Conflict(_)));

    // Verify `CollectionRole::Album` preserved on Lightroom import
    assert!(
        canon_state
            .active_collections()
            .iter()
            .any(|c| c.name == "Selects" && c.role == CollectionRole::Album)
    );
}

#[test]
fn adversarial_malformed_db_and_xml_and_preview_modes() {
    let tmp = TempDir::new().unwrap();

    // 1. Truncated/corrupt SQLite `.lrcat` returns clean error without panic
    let bad_lrcat = tmp.path().join("corrupt.lrcat");
    fs::write(&bad_lrcat, b"NOT_A_SQLITE_DATABASE_HEADER").unwrap();
    let err = LightroomAdapter
        .import(
            &ImportSource::Path(bad_lrcat),
            &ImportOptions::new(actor("bad"), "bad"),
        )
        .unwrap_err();
    assert!(!err.to_string().is_empty());

    // 2. DTD / DOCTYPE in XMP sidecar is rejected cleanly
    let bad_xmp_dir = tmp.path().join("bad_xmp");
    fs::create_dir_all(&bad_xmp_dir).unwrap();
    fs::write(bad_xmp_dir.join("A.NEF"), b"RAW_DATA").unwrap();
    fs::write(
        bad_xmp_dir.join("A.NEF.xmp"),
        r#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"/></x:xmpmeta>"#,
    )
    .unwrap();
    let xmp_err = mudroom_catalog::XmpSidecarAdapter
        .import(
            &ImportSource::Path(bad_xmp_dir),
            &ImportOptions::new(actor("xxe"), "xxe"),
        )
        .unwrap_err();
    assert!(!xmp_err.to_string().is_empty());

    // 3. PreviewImportMode::All default sanity
    assert_eq!(PreviewImportMode::default(), PreviewImportMode::All);
}
