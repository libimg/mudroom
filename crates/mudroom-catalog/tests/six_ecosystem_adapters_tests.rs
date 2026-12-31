use std::{
    fs,
    path::{Path, PathBuf},
    str::FromStr,
};

use mudroom_catalog::{
    APPLE_PHOTOS_MANIFEST_NAME, ActorId, ApplePhotosAdapter, ApplePhotosManifest,
    ApplePhotosManifestAsset, CatalogError, CatalogExporter, CatalogFormat, CatalogImporter,
    CollectionKind, CollectionRole, ColorLabel, ColorLabelPolicy, DarktableAdapter, DigiKamAdapter,
    ExportOptions, ExportTarget, FidelityTier, Flag, FolderCollectionPolicy, ImportOptions,
    ImportSource, NS_DIGIKAM, Orientation, PairKind, PhotoMechanicAdapter, Rating, TagPath,
    XmpSidecar, convert_catalog,
    crdt::{CatalogEvent, CatalogOp, CatalogState, HlcClock},
    darktable_code_from_color, darktable_color_from_code, digikam_code_from_color,
    digikam_code_from_flag, digikam_color_from_code, digikam_pick_from_code,
    photo_mechanic_color_from_urgency, photo_mechanic_urgency_from_color,
};
use mudroom_core::{AssetId, RelPath};
use rusqlite::{Connection, params};
use tempfile::TempDir;

fn actor(s: &str) -> ActorId {
    ActorId::parse(s).unwrap()
}

fn hash_file(path: &Path) -> AssetId {
    AssetId(blake3::hash(&fs::read(path).unwrap()))
}

fn build_synthetic_darktable(dir: &Path) -> (PathBuf, PathBuf, PathBuf, AssetId, AssetId) {
    let media_dir = dir.join("filmroll_kyoto");
    fs::create_dir_all(&media_dir).unwrap();

    let raw_bytes = b"CR3_DARKTABLE_RAW_BYTES_001";
    let jpg_bytes = b"JPG_DARKTABLE_COMPANION_001";
    let raw_path = media_dir.join("IMG_0001.CR3");
    let jpg_path = media_dir.join("IMG_0001.JPG");
    fs::write(&raw_path, raw_bytes).unwrap();
    fs::write(&jpg_path, jpg_bytes).unwrap();
    let raw_id = AssetId(blake3::hash(raw_bytes));
    let jpg_id = AssetId(blake3::hash(jpg_bytes));

    // Master sidecar: IMG_0001.CR3.xmp with multi-color labels (0=Red, 2=Green), internal darktable|* tag, and verbatim history
    let raw_xmp = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:dc="http://purl.org/dc/elements/1.1/"
          xmlns:lr="http://ns.adobe.com/lightroom/1.0/"
          xmlns:darktable="http://darktable.sf.net/">
  <rdf:Description rdf:about=""
   xmp:Rating="4"
   darktable:xmp_version="5"
   darktable:raw_params="0"
   darktable:auto_presets_applied="1"
   darktable:history_end="2"
   darktable:iop_order_version="2"
   darktable:iop_order_list="rawprepare,0,exposure,0,colorbalancergb,0">
   <darktable:colorlabels>
    <rdf:Seq>
     <rdf:li>0</rdf:li>
     <rdf:li>2</rdf:li>
    </rdf:Seq>
   </darktable:colorlabels>
   <darktable:masks_history>
    <rdf:Seq/>
   </darktable:masks_history>
   <darktable:history>
    <rdf:Seq>
     <rdf:li darktable:num="0" darktable:operation="exposure" darktable:enabled="1" darktable:modversion="6" darktable:params="000000000000803f0000000000000000"/>
     <rdf:li darktable:num="1" darktable:operation="colorbalancergb" darktable:enabled="1" darktable:modversion="5" darktable:params="deadbeefcafebabe01020304"/>
    </rdf:Seq>
   </darktable:history>
   <dc:subject><rdf:Bag><rdf:li>Kyoto</rdf:li><rdf:li>changed</rdf:li></rdf:Bag></dc:subject>
   <lr:hierarchicalSubject><rdf:Bag><rdf:li>Trip|Japan|Kyoto</rdf:li><rdf:li>darktable|changed</rdf:li></rdf:Bag></lr:hierarchicalSubject>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
    fs::write(media_dir.join("IMG_0001.CR3.xmp"), raw_xmp).unwrap();

    // Duplicate virtual copy sidecar: IMG_0001_01.CR3.xmp
    let dup_xmp = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:darktable="http://darktable.sf.net/">
  <rdf:Description rdf:about=""
   xmp:Rating="5"
   darktable:xmp_version="5"
   darktable:history_end="1"
   darktable:iop_order_version="2">
   <darktable:history>
    <rdf:Seq>
     <rdf:li darktable:num="0" darktable:operation="channelmixerrgb" darktable:enabled="1" darktable:modversion="3" darktable:params="feedface12345678"/>
    </rdf:Seq>
   </darktable:history>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
    fs::write(media_dir.join("IMG_0001_01.CR3.xmp"), dup_xmp).unwrap();

    // Companion JPEG sidecar with darktable reject rating=-1
    let jpg_xmp = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:darktable="http://darktable.sf.net/">
  <rdf:Description rdf:about="" xmp:Rating="-1" darktable:xmp_version="5"/>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
    fs::write(media_dir.join("IMG_0001.JPG.xmp"), jpg_xmp).unwrap();

    // Separate data.db for tags
    let data_db = dir.join("data.db");
    {
        let conn = Connection::open(&data_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             INSERT INTO tags VALUES (1, 'Trip|Japan|Kyoto');
             INSERT INTO tags VALUES (2, 'darktable|style|film');",
        )
        .unwrap();
    }

    // library.db
    let lib_db = dir.join("library.db");
    {
        let conn = Connection::open(&lib_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE film_rolls (id INTEGER PRIMARY KEY, folder TEXT NOT NULL);
             CREATE TABLE images (
                 id INTEGER PRIMARY KEY, film_id INTEGER NOT NULL, filename TEXT NOT NULL,
                 version INTEGER NOT NULL, flags INTEGER NOT NULL, rating INTEGER,
                 datetime_taken TEXT, maker TEXT, model TEXT, lens TEXT,
                 orientation INTEGER, longitude REAL, latitude REAL, version_name TEXT
             );
             CREATE TABLE color_labels (imgid INTEGER NOT NULL, color INTEGER NOT NULL);
             CREATE TABLE tagged_images (imgid INTEGER NOT NULL, tagid INTEGER NOT NULL);
             CREATE TABLE meta_data (id INTEGER NOT NULL, key INTEGER NOT NULL, value TEXT NOT NULL);
             CREATE TABLE history (
                 imgid INTEGER NOT NULL, num INTEGER NOT NULL, module INTEGER NOT NULL,
                 operation TEXT, enabled INTEGER NOT NULL, op_params BLOB,
                 multi_priority INTEGER NOT NULL, multi_name TEXT
             );",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO film_rolls VALUES (1, ?1)",
            params![media_dir.to_string_lossy().as_ref()],
        )
        .unwrap();
        // Master CR3 (id=10, version=0, rating=4)
        conn.execute(
            "INSERT INTO images VALUES (10, 1, 'IMG_0001.CR3', 0, 4, 4, '2026:12:28 16:40:00', 'Canon', 'EOS R5', 'RF 35mm', 1, 135.7681, 35.0116, NULL)",
            [],
        )
        .unwrap();
        // Duplicate virtual copy CR3 (id=11, version=1)
        conn.execute(
            "INSERT INTO images VALUES (11, 1, 'IMG_0001.CR3', 1, 5, 5, '2026:12:28 16:40:00', 'Canon', 'EOS R5', 'RF 35mm', 1, 135.7681, 35.0116, 'Monochrome')",
            [],
        )
        .unwrap();
        // Paired JPEG rejected (id=12, version=0, flags=8, rating=-1)
        conn.execute(
            "INSERT INTO images VALUES (12, 1, 'IMG_0001.JPG', 0, 8, -1, '2026:12:28 16:40:00', 'Canon', 'EOS R5', 'RF 35mm', 1, NULL, NULL, NULL)",
            [],
        )
        .unwrap();

        conn.execute("INSERT INTO color_labels VALUES (10, 0), (10, 2)", [])
            .unwrap();
        conn.execute("INSERT INTO tagged_images VALUES (10, 1), (10, 2)", [])
            .unwrap();
        conn.execute("INSERT INTO meta_data VALUES (10, 2, 'Arashiyama Bamboo'), (10, 3, 'Morning walk'), (10, 0, 'Alice Photographer'), (10, 4, 'CC-BY-4.0')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO history VALUES (10, 0, 1, 'exposure', 1, X'deadbeef', 0, '0')",
            [],
        )
        .unwrap();
    }

    (lib_db, data_db, media_dir, raw_id, jpg_id)
}

fn build_synthetic_digikam(dir: &Path) -> (PathBuf, PathBuf, AssetId) {
    let album_root = dir.join("pictures");
    let album_dir = album_root.join("2026/Rome");
    fs::create_dir_all(&album_dir).unwrap();

    let raw_bytes = b"NEF_DIGIKAM_RAW_BYTES_002";
    let media_path = album_dir.join("DSC_0420.NEF");
    fs::write(&media_path, raw_bytes).unwrap();
    let asset_id = AssetId(blake3::hash(raw_bytes));

    let xmp_xml = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:dc="http://purl.org/dc/elements/1.1/"
          xmlns:digiKam="http://www.digikam.org/ns/1.0/"
          xmlns:mwg-rs="http://www.metadataworkinggroup.com/schemas/regions/"
          xmlns:stDim="http://ns.adobe.com/xap/1.0/sType/Dimensions#">
  <rdf:Description rdf:about=""
   xmp:Rating="3"
   digiKam:ColorLabel="5"
   digiKam:PickLabel="2"> <!-- Blue (5) round-trips across Capture One's 7-color palette (Red..Purple) -->
   <digiKam:TagsList>
    <rdf:Seq>
     <rdf:li>Place/Europe/Italy/Rome</rdf:li>
     <rdf:li>Subject/Architecture</rdf:li>
    </rdf:Seq>
   </digiKam:TagsList>
   <digiKam:ImageHistory><history version="1"><file uuid="abc-123"/></history></digiKam:ImageHistory>
   <mwg-rs:Regions rdf:parseType="Resource"><mwg-rs:AppliedToDimensions stDim:w="6000" stDim:h="4000"/></mwg-rs:Regions>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
    fs::write(album_dir.join("DSC_0420.NEF.xmp"), xmp_xml).unwrap();

    let db_path = dir.join("digikam4.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE AlbumRoots (id INTEGER PRIMARY KEY, label TEXT, status INTEGER, type INTEGER, identifier TEXT, specificPath TEXT);
             CREATE TABLE Albums (id INTEGER PRIMARY KEY, albumRoot INTEGER, relativePath TEXT, date TEXT, caption TEXT, collection TEXT);
             CREATE TABLE Images (id INTEGER PRIMARY KEY, album INTEGER, name TEXT, status INTEGER, category INTEGER, modificationDate TEXT, fileSize INTEGER, uniqueHash TEXT);
             CREATE TABLE ImageInformation (imageid INTEGER PRIMARY KEY, rating INTEGER, creationDate TEXT, orientation INTEGER);
             CREATE TABLE ImageMetadata (imageid INTEGER PRIMARY KEY, make TEXT, model TEXT, lens TEXT);
             CREATE TABLE ImageComments (id INTEGER PRIMARY KEY, imageid INTEGER, type INTEGER, language TEXT, author TEXT, date TEXT, comment TEXT);
             CREATE TABLE ImageCopyright (id INTEGER PRIMARY KEY, imageid INTEGER, property TEXT, value TEXT, extraValue TEXT);
             CREATE TABLE ImagePositions (imageid INTEGER PRIMARY KEY, latitude TEXT, latitudeNumber REAL, longitude TEXT, longitudeNumber REAL, altitude REAL);
             CREATE TABLE Tags (id INTEGER PRIMARY KEY, pid INTEGER, name TEXT NOT NULL);
             CREATE TABLE ImageTags (imageid INTEGER NOT NULL, tagid INTEGER NOT NULL);
             CREATE TABLE ImageHistory (imageid INTEGER PRIMARY KEY, uuid TEXT, history TEXT);",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO AlbumRoots VALUES (1, 'Pictures', 0, 1, 'vol1', ?1)",
            params![album_root.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Albums VALUES (10, 1, '/2026/Rome', '2026-12-28', 'Rome Street', 'Travel')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Images VALUES (100, 10, 'DSC_0420.NEF', 1, 1, '2026-12-28T11:00:00', 25, 'dkhash01')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ImageInformation VALUES (100, 3, '2026-12-28T10:30:00Z', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ImageMetadata VALUES (100, 'Nikon', 'Z8', 'NIKKOR Z 24-70mm')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ImageComments VALUES (1, 100, 3, 'x-default', 'alice', '2026-12-28', 'Pantheon Dome'), (2, 100, 1, 'x-default', 'alice', '2026-12-28', 'Oculus light beam')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ImageCopyright VALUES (1, 100, 'creator', 'Alice Photographer', NULL), (2, 100, 'rights', 'All Rights Reserved', NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ImagePositions VALUES (100, NULL, 41.8986, NULL, 12.4769, 21.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Tags VALUES (1, 0, '_Digikam_root_tag_'), (2, 1, 'Travel'), (3, 2, 'Italy')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO ImageTags VALUES (100, 3)", [])
            .unwrap();
    }

    (db_path, album_root, asset_id)
}

fn build_synthetic_apple_photos_library(dir: &Path) -> (PathBuf, AssetId, AssetId) {
    let lib_dir = dir.join("Studio.photoslibrary");
    let db_dir = lib_dir.join("database");
    let orig_dir = lib_dir.join("originals/2026/12");
    fs::create_dir_all(&db_dir).unwrap();
    fs::create_dir_all(&orig_dir).unwrap();

    let heic_bytes = b"HEIC_LIVE_PHOTO_STILL_003";
    let mov_bytes = b"MOV_LIVE_PHOTO_VIDEO_003";
    fs::write(orig_dir.join("IMG_1001.HEIC"), heic_bytes).unwrap();
    fs::write(orig_dir.join("IMG_1001.MOV"), mov_bytes).unwrap();
    let heic_id = AssetId(blake3::hash(heic_bytes));
    let mov_id = AssetId(blake3::hash(mov_bytes));

    let aae_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>adjustmentFormatIdentifier</key><string>com.apple.photo</string></dict></plist>"#;
    fs::write(orig_dir.join("IMG_1001.aae"), aae_xml).unwrap();

    let db_path = db_dir.join("Photos.sqlite");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ZASSET (
                 Z_PK INTEGER PRIMARY KEY, ZUUID TEXT, ZFILENAME TEXT, ZDIRECTORY TEXT,
                 ZFAVORITE INTEGER, ZHIDDEN INTEGER, ZDATECREATED REAL,
                 ZLATITUDE REAL, ZLONGITUDE REAL, ZMEDIAGROUPUUID TEXT, ZBURSTUUID TEXT
             );
             CREATE TABLE ZASSETDESCRIPTION (Z_PK INTEGER PRIMARY KEY, ZLONGDESCRIPTION TEXT);
             CREATE TABLE ZADDITIONALASSETATTRIBUTES (
                 Z_PK INTEGER PRIMARY KEY, ZASSET INTEGER, ZTITLE TEXT,
                 ZORIGINALFILENAME TEXT, ZASSETDESCRIPTION INTEGER
             );
             CREATE TABLE ZGENERICALBUM (
                 Z_PK INTEGER PRIMARY KEY, ZUUID TEXT, ZTITLE TEXT, ZKIND INTEGER, ZPARENTFOLDER INTEGER
             );
             CREATE TABLE Z_28ASSETS (Z_28ALBUMS INTEGER, Z_3ASSETS INTEGER);
             CREATE TABLE ZKEYWORD (Z_PK INTEGER PRIMARY KEY, ZTITLE TEXT);
             CREATE TABLE Z_1KEYWORDS (Z_1ASSETATTRIBUTES INTEGER, Z_56KEYWORDS INTEGER);",
        )
        .unwrap();

        // 2025-12-29T12:00:00Z in CoreData seconds since 2001-01-01T00:00:00Z
        let cd_ts = 788_702_400.0_f64;
        conn.execute(
            "INSERT INTO ZASSET VALUES (1, 'uuid-heic', 'IMG_1001.HEIC', '2026/12', 1, 0, ?1, 37.7749, -122.4194, 'live-pair-1', NULL)",
            params![cd_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZASSET VALUES (2, 'uuid-mov', 'IMG_1001.MOV', '2026/12', 0, 1, ?1, -180.0, -180.0, 'live-pair-1', NULL)",
            params![cd_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZASSETDESCRIPTION VALUES (10, 'Golden Gate fog')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (100, 1, 'San Francisco', 'IMG_1001.HEIC', 10)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZGENERICALBUM VALUES (5, 'fol-1', 'Trips', 4000, NULL), (6, 'alb-1', 'Bay Area', 2, 5)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO Z_28ASSETS VALUES (6, 1)", [])
            .unwrap();
        conn.execute("INSERT INTO ZKEYWORD VALUES (20, 'Landscape')", [])
            .unwrap();
        conn.execute("INSERT INTO Z_1KEYWORDS VALUES (100, 20)", [])
            .unwrap();
    }

    (lib_dir, heic_id, mov_id)
}

#[test]
fn format_parsing_and_path_inference_cover_all_eight_formats() {
    assert_eq!(
        CatalogFormat::from_str("darktable").unwrap(),
        CatalogFormat::Darktable
    );
    assert_eq!(
        CatalogFormat::from_str("dt").unwrap(),
        CatalogFormat::Darktable
    );
    assert_eq!(
        CatalogFormat::from_str("digikam").unwrap(),
        CatalogFormat::DigiKam
    );
    assert_eq!(
        CatalogFormat::from_str("dk").unwrap(),
        CatalogFormat::DigiKam
    );
    assert_eq!(
        CatalogFormat::from_str("photo-mechanic").unwrap(),
        CatalogFormat::PhotoMechanic
    );
    assert_eq!(
        CatalogFormat::from_str("pm").unwrap(),
        CatalogFormat::PhotoMechanic
    );
    assert_eq!(
        CatalogFormat::from_str("apple-photos").unwrap(),
        CatalogFormat::ApplePhotos
    );
    assert_eq!(
        CatalogFormat::from_str("photoslibrary").unwrap(),
        CatalogFormat::ApplePhotos
    );

    let tmp = TempDir::new().unwrap();
    let dt_dir = tmp.path().join("dt");
    fs::create_dir_all(&dt_dir).unwrap();
    fs::write(dt_dir.join("library.db"), b"").unwrap();
    assert_eq!(
        CatalogFormat::infer_from_path(&dt_dir).unwrap(),
        CatalogFormat::Darktable
    );
    assert_eq!(
        CatalogFormat::infer_from_path(&dt_dir.join("library.db")).unwrap(),
        CatalogFormat::Darktable
    );

    let dk_dir = tmp.path().join("dk");
    fs::create_dir_all(&dk_dir).unwrap();
    fs::write(dk_dir.join("digikam4.db"), b"").unwrap();
    assert_eq!(
        CatalogFormat::infer_from_path(&dk_dir).unwrap(),
        CatalogFormat::DigiKam
    );

    let ap_dir = tmp.path().join("My.photoslibrary");
    fs::create_dir_all(ap_dir.join("database")).unwrap();
    fs::write(ap_dir.join("database/Photos.sqlite"), b"").unwrap();
    assert_eq!(
        CatalogFormat::infer_from_path(&ap_dir).unwrap(),
        CatalogFormat::ApplePhotos
    );

    let ap_bundle = tmp.path().join("ap_bundle");
    fs::create_dir_all(&ap_bundle).unwrap();
    fs::write(ap_bundle.join(APPLE_PHOTOS_MANIFEST_NAME), b"{}").unwrap();
    assert_eq!(
        CatalogFormat::infer_from_path(&ap_bundle).unwrap(),
        CatalogFormat::ApplePhotos
    );
}

#[test]
fn darktable_roundtrip_to_lightroom_and_back_preserves_duplicates_multicolor_and_history() {
    let tmp = TempDir::new().unwrap();
    let dt_dir = tmp.path().join("dt_src");
    let (lib_db, data_db, media_dir, raw_id, jpg_id) = build_synthetic_darktable(&dt_dir);
    let lib_before = hash_file(&lib_db);
    let data_before = hash_file(&data_db);

    // 1. Lock-file safety: `.lock` must fail closed unless `--ignore-locks` is set.
    let lock_path = dt_dir.join("library.db.lock");
    fs::write(&lock_path, b"12345").unwrap();
    let mut opts = ImportOptions::new(actor("dt-test"), "dt-cat");
    let err = DarktableAdapter
        .import(&ImportSource::Path(lib_db.clone()), &opts)
        .unwrap_err();
    assert!(matches!(err, CatalogError::Conflict(_)));
    fs::remove_file(&lock_path).unwrap();

    // 2. Import darktable catalog (read-only + MirrorFoldersAsCollections to verify film_rolls)
    opts.policy.folders_vs_collections = FolderCollectionPolicy::MirrorFoldersAsCollections;
    let imported = DarktableAdapter
        .import(&ImportSource::Path(lib_db.clone()), &opts)
        .unwrap();

    // Verify source DBs were never mutated
    assert_eq!(hash_file(&lib_db), lib_before);
    assert_eq!(hash_file(&data_db), data_before);

    // Verify RAW+JPEG separation, reject=-1, multi-color collapse, stripped internal tag, virtual copy
    let raw_asset = imported.state.get_asset(raw_id).unwrap();
    let jpg_asset = imported.state.get_asset(jpg_id).unwrap();
    assert_eq!(raw_asset.metadata.rating, Rating::new(4).unwrap());
    assert_eq!(
        raw_asset.metadata.color_label,
        Some(ColorLabel::parse("Red").unwrap())
    );
    assert_eq!(
        raw_asset.metadata.title.as_deref(),
        Some("Arashiyama Bamboo")
    );
    assert_eq!(
        raw_asset.metadata.creator,
        vec!["Alice Photographer".to_owned()]
    );
    assert!(
        raw_asset
            .metadata
            .tags
            .contains(&TagPath::parse("Trip|Japan|Kyoto").unwrap())
    );
    // Internal darktable|* tags stripped from canonical tags
    assert!(
        !raw_asset
            .metadata
            .tags
            .iter()
            .any(|t| t.as_str().starts_with("darktable|"))
    );
    // Master + _01 duplicate virtual copy
    assert_eq!(raw_asset.variants.len(), 2);
    let master = raw_asset.variants.values().find(|v| v.is_master).unwrap();
    let vc = raw_asset.variants.values().find(|v| !v.is_master).unwrap();
    assert_eq!(vc.name.as_deref(), Some("Monochrome"));
    assert!(master.foreign_passthrough.contains_key("darktable"));
    assert!(
        master
            .foreign_passthrough
            .contains_key("darktable_colorlabels")
    );
    assert!(
        master
            .foreign_passthrough
            .contains_key("darktable_internal_tags")
    );

    // Paired JPEG rejected (`-1`)
    assert_eq!(jpg_asset.metadata.rating, Rating::REJECTED);
    assert_eq!(jpg_asset.metadata.flag, Flag::Reject);

    // Multi-color collapse & history passthrough diagnostics emitted
    assert!(
        imported
            .report
            .diagnostics
            .iter()
            .any(|d| { d.tier == FidelityTier::Approximate && d.field == "darktable:colorlabels" })
    );
    assert!(
        imported
            .report
            .diagnostics
            .iter()
            .any(|d| { d.tier == FidelityTier::Passthrough && d.field == "darktable:history" })
    );
    assert!(
        imported
            .report
            .diagnostics
            .iter()
            .any(|d| { d.tier == FidelityTier::Passthrough && d.field == "darktable|*" })
    );

    // Direct Darktable -> Darktable XMP export restores stripped darktable|* internal tags
    let dt_direct_dir = tmp.path().join("dt_direct_out");
    DarktableAdapter
        .export(
            &imported.state,
            &ExportTarget::Path(dt_direct_dir.clone()),
            &ExportOptions::default(),
        )
        .unwrap();
    let direct_raw_xml = fs::read_to_string(dt_direct_dir.join("IMG_0001.CR3.xmp")).unwrap();
    assert!(direct_raw_xml.contains("darktable|style|film"));

    // Film roll mirrored as collection
    assert!(!imported.state.active_collections().is_empty());

    // 3. Star conversion: darktable -> canonical -> lightroom (.lrcat copy) -> canonical -> darktable (XMP dir)
    let lr_db = tmp.path().join("roundtrip.lrcat");
    let exp_opts = ExportOptions {
        allow_db_copy_write: true,
        ..Default::default()
    };
    let (_, lr_report) = convert_catalog(
        CatalogFormat::Darktable,
        &lib_db,
        CatalogFormat::Lightroom,
        &lr_db,
        &opts,
        &exp_opts,
    )
    .unwrap();
    assert_eq!(lr_report.export.assets_processed, 2);

    let dt_out_dir = tmp.path().join("dt_out");
    let (re_dt_state, dt_out_report) = convert_catalog(
        CatalogFormat::Lightroom,
        &lr_db,
        CatalogFormat::Darktable,
        &dt_out_dir,
        &opts,
        &ExportOptions::default(),
    )
    .unwrap();
    assert!(dt_out_report.export.sidecars_written >= 3);

    // Verify <file>.<ext>.xmp + _01 duplicate sidecar + non-colliding JPG sidecar exist
    let out_raw_xmp = dt_out_dir.join("IMG_0001.CR3.xmp");
    let out_dup_xmp = dt_out_dir.join("IMG_0001_01.CR3.xmp");
    let out_jpg_xmp = dt_out_dir.join("IMG_0001.JPG.xmp");
    assert!(out_raw_xmp.is_file());
    assert!(out_dup_xmp.is_file());
    assert!(out_jpg_xmp.is_file());

    let raw_xml = fs::read_to_string(&out_raw_xmp).unwrap();
    assert!(raw_xml.contains("<darktable:history>"));
    assert!(raw_xml.contains("deadbeefcafebabe01020304"));
    assert!(raw_xml.contains("<darktable:colorlabels>"));
    assert!(raw_xml.contains("<rdf:li>0</rdf:li>"));
    assert!(raw_xml.contains("<rdf:li>2</rdf:li>"));
    assert!(raw_xml.contains("darktable:iop_order_list="));

    let dup_xml = fs::read_to_string(&out_dup_xmp).unwrap();
    assert!(dup_xml.contains("feedface12345678"));

    let jpg_parsed = XmpSidecar::read_file(&out_jpg_xmp).unwrap();
    assert_eq!(jpg_parsed.metadata.rating, Rating::REJECTED);

    // Re-import exported darktable XMP directory (without DB!) and verify _01 duplicate + multi-color + history survive
    let reimported = DarktableAdapter
        .import(
            &ImportSource::Path(dt_out_dir),
            &ImportOptions::new(actor("re"), "re"),
        )
        .unwrap();
    let re_raw = reimported.state.get_asset(raw_id).unwrap();
    assert_eq!(re_raw.variants.len(), 2);
    assert!(
        re_raw
            .variants
            .values()
            .any(|v| v.foreign_passthrough.contains_key("darktable"))
    );
    assert_eq!(re_dt_state.active_assets().len(), 2);
    let _ = media_dir;
}

#[test]
fn digikam_roundtrip_to_capture_one_and_back_preserves_pending_pick_tags_and_history() {
    let tmp = TempDir::new().unwrap();
    let dk_dir = tmp.path().join("dk_src");
    let (db_path, _root, asset_id) = build_synthetic_digikam(&dk_dir);
    let db_before = hash_file(&db_path);

    // Lock safety check
    let lock_file = dk_dir.join("digikam4.db.lock");
    fs::write(&lock_file, b"locked").unwrap();
    let opts = ImportOptions::new(actor("dk-test"), "dk-cat");
    assert!(matches!(
        DigiKamAdapter.import(&ImportSource::Path(db_path.clone()), &opts),
        Err(CatalogError::Conflict(_))
    ));
    fs::remove_file(&lock_file).unwrap();

    // Import digiKam catalog
    let imported = DigiKamAdapter
        .import(&ImportSource::Path(db_path.clone()), &opts)
        .unwrap();
    assert_eq!(hash_file(&db_path), db_before);

    let asset = imported.state.get_asset(asset_id).unwrap();
    assert_eq!(asset.metadata.rating, Rating::new(3).unwrap());
    assert_eq!(
        asset.metadata.color_label,
        Some(ColorLabel::parse("Blue").unwrap())
    );
    // PickLabel=2 (pending) maps to Flag::None with Approximate diagnostic + lossless passthrough
    assert_eq!(asset.metadata.flag, Flag::None);
    assert!(
        imported
            .report
            .diagnostics
            .iter()
            .any(|d| { d.tier == FidelityTier::Approximate && d.field == "digiKam:PickLabel" })
    );
    assert!(
        imported
            .report
            .diagnostics
            .iter()
            .any(|d| { d.tier == FidelityTier::Passthrough && d.field == "digiKam:ImageHistory" })
    );
    assert!(
        imported
            .report
            .diagnostics
            .iter()
            .any(|d| { d.tier == FidelityTier::Passthrough && d.field == "mwg-rs:Regions" })
    );

    // Hierarchical slash-tags converted to pipe-delimited canonical tags
    assert!(
        asset
            .metadata
            .tags
            .contains(&TagPath::parse("Place|Europe|Italy|Rome").unwrap())
    );
    assert!(
        asset
            .metadata
            .tags
            .contains(&TagPath::parse("Travel|Italy").unwrap())
    );
    assert_eq!(asset.metadata.title.as_deref(), Some("Pantheon Dome"));
    assert_eq!(
        asset.metadata.description.as_deref(),
        Some("Oculus light beam")
    );
    assert!(
        asset
            .locations
            .iter()
            .any(|l| l.present && l.rel_path.as_str() == "2026/Rome/DSC_0420.NEF")
    );

    // Star conversion: digiKam -> canonical -> Capture One (.cocatalogdb) -> canonical -> digiKam (XMP dir)
    let c1_db = tmp.path().join("c1_out/studio.cocatalogdb");
    let c1_exp = ExportOptions {
        allow_db_copy_write: true,
        ..Default::default()
    };
    let (mid_state, c1_rep) = convert_catalog(
        CatalogFormat::DigiKam,
        &db_path,
        CatalogFormat::CaptureOne,
        &c1_db,
        &opts,
        &c1_exp,
    )
    .unwrap();
    assert_eq!(c1_rep.export.assets_processed, 1);
    assert!(mid_state.get_asset(asset_id).is_some());

    let dk_out_dir = tmp.path().join("dk_out");
    let (_, dk_rep) = convert_catalog(
        CatalogFormat::CaptureOne,
        &c1_db,
        CatalogFormat::DigiKam,
        &dk_out_dir,
        &opts,
        &ExportOptions::default(),
    )
    .unwrap();
    assert_eq!(dk_rep.export.sidecars_written, 1);

    let out_xmp = dk_out_dir.join("2026/Rome/DSC_0420.NEF.xmp");
    assert!(out_xmp.is_file());
    let out_xml = fs::read_to_string(&out_xmp).unwrap();
    assert!(out_xml.contains("digiKam:PickLabel=\"2\""));
    assert!(out_xml.contains("digiKam:ColorLabel=\"5\""));
    assert!(out_xml.contains("<rdf:li>Place/Europe/Italy/Rome</rdf:li>"));
    assert!(out_xml.contains("<digiKam:ImageHistory>"));
    assert!(out_xml.contains("<mwg-rs:Regions"));
}

#[test]
fn photo_mechanic_xmp_roundtrip_and_raw_jpeg_collision_guard() {
    let tmp = TempDir::new().unwrap();
    let pm_dir = tmp.path().join("pm_ingest");
    fs::create_dir_all(&pm_dir).unwrap();

    let raw_bytes = b"RAF_PM_INGEST_001";
    let jpg_bytes = b"JPG_PM_INGEST_001";
    fs::write(pm_dir.join("DSCF0100.RAF"), raw_bytes).unwrap();
    fs::write(pm_dir.join("DSCF0100.JPG"), jpg_bytes).unwrap();
    let raw_id = AssetId(blake3::hash(raw_bytes));
    let jpg_id = AssetId(blake3::hash(jpg_bytes));

    let pm_raw_xmp = format!(
        r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:dc="http://purl.org/dc/elements/1.1/"
          xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/"
          xmlns:Iptc4xmpCore="http://iptc.org/std/Iptc4xmpCore/1.0/xmlns/"
          xmlns:xmpRights="http://ns.adobe.com/xap/1.0/rights/"
          xmlns:photomechanic="http://ns.camerabits.com/photomechanic/1.0/"
          xmlns:mudroom="https://libimg.github.io/mudroom/ns/1.0/">
  <rdf:Description rdf:about=""
   mudroom:Blake3="{}"
   xmp:Rating="5"
   photoshop:Urgency="2"
   photoshop:City="Tokyo"
   photoshop:State="Tokyo"
   photoshop:Country="Japan"
   photoshop:Credit="Editorial Press"
   photoshop:Source="Wire"
   photoshop:Headline="Shibuya Crossing"
   photoshop:Instructions="Embargoed until 09:00"
   Iptc4xmpCore:CountryCode="JP"
   xmpRights:Marked="True"
   photomechanic:Tagged="True"
   photomechanic:ColorClass="2"
   photomechanic:PMVersion="6.0"
   photomechanic:Prefs="0:0:0:00001"
   photomechanic:CropTop="0.1"
   photomechanic:CropLeft="0.1"
   photomechanic:CropBottom="0.9"
   photomechanic:CropRight="0.9"
   photomechanic:CropAngle="2.5">
   <dc:description><rdf:Alt><rdf:li xml:lang="x-default">Rainy evening crowd</rdf:li></rdf:Alt></dc:description>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#,
        raw_id.to_hex()
    );
    fs::write(pm_dir.join("DSCF0100.RAF.xmp"), pm_raw_xmp).unwrap();

    let pm_jpg_xmp = format!(
        r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/"
          xmlns:photomechanic="http://ns.camerabits.com/photomechanic/1.0/"
          xmlns:mudroom="https://libimg.github.io/mudroom/ns/1.0/">
  <rdf:Description rdf:about=""
   mudroom:Blake3="{}"
   xmp:Rating="2"
   photoshop:Urgency="4"
   photomechanic:Tagged="False"
   photomechanic:ColorClass="4"/>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#,
        jpg_id.to_hex()
    );
    fs::write(pm_dir.join("DSCF0100.xmp"), pm_jpg_xmp).unwrap();

    let opts = ImportOptions::new(actor("pm-test"), "pm-cat");
    let imported = PhotoMechanicAdapter
        .import(&ImportSource::Path(pm_dir.clone()), &opts)
        .unwrap();

    let raw_asset = imported.state.get_asset(raw_id).unwrap();
    let jpg_asset = imported.state.get_asset(jpg_id).unwrap();
    assert_eq!(raw_asset.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(raw_asset.metadata.flag, Flag::Pick);
    assert_eq!(
        raw_asset.metadata.color_label,
        Some(ColorLabel::parse("Orange").unwrap())
    );
    assert_eq!(raw_asset.metadata.iptc.city.as_deref(), Some("Tokyo"));
    assert_eq!(raw_asset.metadata.iptc.country_code.as_deref(), Some("JP"));
    assert_eq!(
        raw_asset.metadata.iptc.credit.as_deref(),
        Some("Editorial Press")
    );
    assert_eq!(raw_asset.metadata.iptc.rights_marked, Some(true));
    let master = raw_asset.variants.values().find(|v| v.is_master).unwrap();
    assert!(master.edit_delta.crop.is_some());
    assert_eq!(master.edit_delta.rotation_deg, Some(2.5));
    assert!(
        imported
            .report
            .diagnostics
            .iter()
            .any(|d| { d.tier == FidelityTier::Approximate && d.field == "photomechanic:Crop" })
    );
    assert!(
        imported
            .report
            .diagnostics
            .iter()
            .any(|d| { d.tier == FidelityTier::Passthrough && d.field == "photomechanic:*" })
    );

    assert_eq!(jpg_asset.metadata.rating, Rating::new(2).unwrap());
    assert_eq!(jpg_asset.metadata.flag, Flag::None);
    assert_eq!(
        jpg_asset.metadata.color_label,
        Some(ColorLabel::parse("Green").unwrap())
    );

    // Export back out to a new directory via Canonical -> Photo Mechanic; stem collision promotes to <file>.<ext>.xmp!
    let pm_out = tmp.path().join("pm_out");
    let (_, report) = convert_catalog(
        CatalogFormat::PhotoMechanic,
        &pm_dir,
        CatalogFormat::PhotoMechanic,
        &pm_out,
        &opts,
        &ExportOptions::default(),
    )
    .unwrap();
    assert_eq!(report.export.sidecars_written, 2);
    assert!(pm_out.join("DSCF0100.RAF.xmp").is_file());
    assert!(pm_out.join("DSCF0100.JPG.xmp").is_file());

    let out_xml = fs::read_to_string(pm_out.join("DSCF0100.RAF.xmp")).unwrap();
    assert!(out_xml.contains("photomechanic:Tagged=\"True\""));
    assert!(out_xml.contains("photoshop:Urgency=\"2\""));
    assert!(out_xml.contains("photomechanic:PMVersion=\"6.0\""));
    assert!(out_xml.contains("photoshop:City=\"Tokyo\""));
    assert!(out_xml.contains("Iptc4xmpCore:CountryCode=\"JP\""));
}

#[test]
fn apple_photos_readonly_library_and_export_bundle_safety() {
    let tmp = TempDir::new().unwrap();
    let (lib_dir, heic_id, mov_id) = build_synthetic_apple_photos_library(tmp.path());
    let db_path = lib_dir.join("database/Photos.sqlite");
    let db_before = hash_file(&db_path);

    let opts = ImportOptions::new(actor("ap-test"), "ap-cat");
    let imported = ApplePhotosAdapter
        .import(&ImportSource::Path(lib_dir.clone()), &opts)
        .unwrap();
    assert_eq!(hash_file(&db_path), db_before);

    let heic = imported.state.get_asset(heic_id).unwrap();
    let mov = imported.state.get_asset(mov_id).unwrap();
    assert_eq!(heic.metadata.flag, Flag::Pick);
    assert_eq!(mov.metadata.flag, Flag::Reject);
    assert_eq!(
        heic.metadata.capture_time.as_deref(),
        Some("2025-12-29T12:00:00Z")
    );
    assert!(
        heic.locations
            .first()
            .is_some_and(|loc| loc.present && loc.endpoint_uri.as_str().ends_with("/originals"))
    );
    assert_eq!(heic.metadata.title.as_deref(), Some("San Francisco"));
    assert_eq!(
        heic.metadata.description.as_deref(),
        Some("Golden Gate fog")
    );
    assert!(heic.metadata.gps.is_some());
    assert!(mov.metadata.gps.is_none()); // -180.0 sentinel ignored
    assert_eq!(
        heic.pair_key.as_ref().map(|p| p.kind),
        Some(PairKind::LivePhoto)
    );
    assert_eq!(heic.pair_key, mov.pair_key);
    assert!(
        heic.metadata
            .tags
            .contains(&TagPath::parse("Landscape").unwrap())
    );
    assert!(
        heic.variants
            .values()
            .any(|v| v.foreign_passthrough.contains_key("apple_aae"))
    );

    // Albums & folders preserved
    let cols = imported.state.active_collections();
    assert!(
        cols.iter()
            .any(|c| c.name == "Trips" && c.role == CollectionRole::Set)
    );
    assert!(cols.iter().any(|c| {
        c.name == "Bay Area"
            && c.role == CollectionRole::Album
            && matches!(&c.kind, CollectionKind::Static { items } if items.len() == 1)
    }));

    // Fail closed if attempting to write directly into a `.photoslibrary` bundle!
    let refuse = ApplePhotosAdapter.export(
        &imported.state,
        &ExportTarget::Path(lib_dir),
        &ExportOptions::default(),
    );
    assert!(matches!(refuse, Err(CatalogError::Conflict(_))));

    // Export to an offline bundle directory and re-import round-trip!
    let bundle_dir = tmp.path().join("ap_export_bundle");
    let exp_rep = ApplePhotosAdapter
        .export(
            &imported.state,
            &ExportTarget::Path(bundle_dir.clone()),
            &ExportOptions::default(),
        )
        .unwrap();
    assert_eq!(exp_rep.sidecars_written, 2);
    assert!(bundle_dir.join(APPLE_PHOTOS_MANIFEST_NAME).is_file());
    assert!(bundle_dir.join("2026/12/IMG_1001.HEIC.aae").is_file());
    assert!(bundle_dir.join("2026/12/IMG_1001.MOV.aae").is_file());
    assert!(bundle_dir.join("2026/12/IMG_1001.HEIC.xmp").is_file());
    assert!(bundle_dir.join("2026/12/IMG_1001.MOV.xmp").is_file());

    let reimported = ApplePhotosAdapter
        .import(&ImportSource::Path(bundle_dir), &opts)
        .unwrap();
    assert_eq!(reimported.state.active_assets().len(), 2);
    let re_heic = reimported.state.get_asset(heic_id).unwrap();
    assert_eq!(re_heic.metadata.flag, Flag::Pick);
    assert!(
        re_heic
            .variants
            .values()
            .any(|v| v.foreign_passthrough.contains_key("apple_aae"))
    );
}

#[test]
fn mapping_tables_and_in_place_conflict_guard_are_consistent() {
    // darktable color codes 0..=4
    for c in 0..=4 {
        let lbl = darktable_color_from_code(c).unwrap();
        assert_eq!(darktable_code_from_color(&lbl), Some(c as u8));
    }
    assert!(darktable_color_from_code(5).is_none());

    // digiKam ColorLabel 0..=9 and PickLabel 0..=3
    assert!(digikam_color_from_code(0).is_none());
    for c in 1..=9 {
        let lbl = digikam_color_from_code(c).unwrap();
        assert_eq!(digikam_code_from_color(&lbl), Some(c as u8));
    }
    assert_eq!(digikam_pick_from_code(0), (Flag::None, false));
    assert_eq!(digikam_pick_from_code(1), (Flag::Reject, false));
    assert_eq!(digikam_pick_from_code(2), (Flag::None, true));
    assert_eq!(digikam_pick_from_code(3), (Flag::Pick, false));
    assert_eq!(digikam_code_from_flag(Flag::None, Some("2")), 2);

    // Photo Mechanic urgency 0..=8
    assert!(photo_mechanic_color_from_urgency(0).is_none());
    for u in 1..=8 {
        let lbl = photo_mechanic_color_from_urgency(u).unwrap();
        assert_eq!(photo_mechanic_urgency_from_color(&lbl), Some(u as u8));
    }

    // StrictFiveColor policy check across darktable / digiKam / Photo Mechanic
    let mut strict_state = CatalogState::new("strict-five").unwrap();
    let mut clock = HlcClock::new(actor("strict"), 1_000);
    let aid = AssetId(blake3::hash(b"strict-five-asset"));
    let ev = CatalogEvent::new(
        clock.tick(1_000),
        CatalogOp::UpsertAsset {
            asset_id: aid,
            byte_len: Some(128),
            format: Some("CR3".to_owned()),
            pair_key: None,
        },
    )
    .unwrap();
    strict_state.apply_event(&ev).unwrap();
    let ev = CatalogEvent::new(
        clock.tick(1_000),
        CatalogOp::SetColorLabel {
            asset_id: aid,
            label: Some(ColorLabel::parse("Orange").unwrap()),
        },
    )
    .unwrap();
    strict_state.apply_event(&ev).unwrap();
    let strict_dir = TempDir::new().unwrap();
    let mut exp_opts = ExportOptions::default();
    exp_opts.policy.color_labels = ColorLabelPolicy::StrictFiveColor;
    let strict_rep = DarktableAdapter
        .export(
            &strict_state,
            &ExportTarget::Path(strict_dir.path().to_path_buf()),
            &exp_opts,
        )
        .unwrap();
    assert!(
        strict_rep
            .diagnostics
            .iter()
            .any(|d| d.tier == FidelityTier::Approximate && d.message.contains("Yellow"))
    );
    let strict_xmp =
        XmpSidecar::read_file(&strict_dir.path().join(format!("{}.cr3.xmp", aid.to_hex())))
            .unwrap();
    assert_eq!(
        strict_xmp.metadata.color_label,
        Some(ColorLabel::parse("Yellow").unwrap())
    );

    // convert_catalog refuses in-place overwrite on DB files
    let tmp = TempDir::new().unwrap();
    let dt_db = tmp.path().join("library.db");
    fs::write(&dt_db, b"").unwrap();
    let err = convert_catalog(
        CatalogFormat::Darktable,
        &dt_db,
        CatalogFormat::Darktable,
        &dt_db,
        &ImportOptions::new(actor("x"), "x"),
        &ExportOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, CatalogError::Conflict(_)));
}

#[test]
fn regression_r1_xml_safety_db_copy_clear_edits_and_apple_edge_cases() {
    let tmp = TempDir::new().unwrap();

    // P1.1 + P1.10 + P1.11 + P1.12 (digiKam):
    // 1) ImageHistory containing <?xml ...?> and </rdf:Description> injection payload must yield valid XMP
    // 2) rating = -1 in digikam4.db must stay Rating::UNRATED / Flag::None
    // 3) DB-copy round-trip preserves ColorLabel + PickLabel + ImageHistory
    // 4) Clearing tags/color_label/flag removes stale digiKam XML elements/attrs
    let dk_dir = tmp.path().join("dk_p1");
    fs::create_dir_all(dk_dir.join("pics")).unwrap();
    fs::write(dk_dir.join("pics/A.NEF"), b"DK_REGRESSION_A").unwrap();
    let dk_db = dk_dir.join("digikam4.db");
    {
        let conn = Connection::open(&dk_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE AlbumRoots (id INTEGER PRIMARY KEY, label TEXT, status INTEGER, type INTEGER, identifier TEXT, specificPath TEXT);
             CREATE TABLE Albums (id INTEGER PRIMARY KEY, albumRoot INTEGER, relativePath TEXT, date TEXT, caption TEXT, collection TEXT);
             CREATE TABLE Images (id INTEGER PRIMARY KEY, album INTEGER, name TEXT, status INTEGER, category INTEGER, modificationDate TEXT, fileSize INTEGER, uniqueHash TEXT);
             CREATE TABLE ImageInformation (imageid INTEGER PRIMARY KEY, rating INTEGER, creationDate TEXT, orientation INTEGER);
             CREATE TABLE ImageMetadata (imageid INTEGER PRIMARY KEY, make TEXT, model TEXT, lens TEXT);
             CREATE TABLE ImageComments (id INTEGER PRIMARY KEY, imageid INTEGER, type INTEGER, language TEXT, author TEXT, date TEXT, comment TEXT);
             CREATE TABLE ImageCopyright (id INTEGER PRIMARY KEY, imageid INTEGER, property TEXT, value TEXT, extraValue TEXT);
             CREATE TABLE ImagePositions (imageid INTEGER PRIMARY KEY, latitude TEXT, latitudeNumber REAL, longitude TEXT, longitudeNumber REAL, altitude REAL);
             CREATE TABLE Tags (id INTEGER PRIMARY KEY, pid INTEGER, name TEXT NOT NULL);
             CREATE TABLE ImageTags (imageid INTEGER NOT NULL, tagid INTEGER NOT NULL);
             CREATE TABLE ImageHistory (imageid INTEGER PRIMARY KEY, uuid TEXT, history TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO AlbumRoots VALUES (1, 'P', 0, 1, 'v', ?1)",
            params![dk_dir.join("pics").to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute("INSERT INTO Albums VALUES (1, 1, '/', '', '', '')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO Images VALUES (1, 1, 'A.NEF', 1, 1, '', 15, 'h1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ImageInformation VALUES (1, -1, '2026-12-29T10:00:00Z', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ImageHistory VALUES (1, 'u1', '<?xml version=\"1.0\"?></rdf:Description><evil/>')",
            [],
        )
        .unwrap();
    }
    let dk_imp = DigiKamAdapter
        .import(
            &ImportSource::Path(dk_db),
            &ImportOptions::new(actor("dk-p1"), "dk-p1"),
        )
        .unwrap();
    let aid = AssetId(blake3::hash(b"DK_REGRESSION_A"));
    let a = dk_imp.state.get_asset(aid).unwrap();
    assert_eq!(a.metadata.rating, Rating::UNRATED);
    assert_eq!(a.metadata.flag, Flag::None);

    let dk_xmp_out = tmp.path().join("dk_xmp_out");
    DigiKamAdapter
        .export(
            &dk_imp.state,
            &ExportTarget::Path(dk_xmp_out.clone()),
            &ExportOptions::default(),
        )
        .unwrap();
    let parsed_dk_xmp = XmpSidecar::read_file(&dk_xmp_out.join("A.NEF.xmp")).unwrap();
    assert!(
        parsed_dk_xmp
            .foreign_attribute(NS_DIGIKAM, "ImageHistory")
            .is_some()
    );

    // DigiKam DB-copy round-trip preserves ColorLabel + PickLabel + ImageHistory
    let mut dk_state = dk_imp.state.clone();
    let future_ms = 4_000_000_000_000i64;
    let mut clock = HlcClock::new(actor("dk-p1"), future_ms);
    dk_state
        .apply_event(
            &CatalogEvent::new(
                clock.tick(future_ms),
                CatalogOp::SetColorLabel {
                    asset_id: aid,
                    label: Some(ColorLabel::parse("Green").unwrap()),
                },
            )
            .unwrap(),
        )
        .unwrap();
    dk_state
        .apply_event(
            &CatalogEvent::new(
                clock.tick(future_ms),
                CatalogOp::SetFlag {
                    asset_id: aid,
                    flag: Flag::Pick,
                },
            )
            .unwrap(),
        )
        .unwrap();
    let dk_db_copy = tmp.path().join("dk_copy.db");
    let db_copy_exp = ExportOptions {
        allow_db_copy_write: true,
        ..Default::default()
    };
    DigiKamAdapter
        .export(
            &dk_state,
            &ExportTarget::Path(dk_db_copy.clone()),
            &db_copy_exp,
        )
        .unwrap();
    let dk_db_re = DigiKamAdapter
        .import(
            &ImportSource::Path(dk_db_copy),
            &ImportOptions::new(actor("dk-p1-re"), "dk-p1-re"),
        )
        .unwrap();
    let re_a = dk_db_re.state.get_asset(aid).unwrap();
    assert_eq!(
        re_a.metadata.color_label,
        Some(ColorLabel::parse("Green").unwrap())
    );
    assert_eq!(re_a.metadata.flag, Flag::Pick);
    assert_eq!(re_a.metadata.rating, Rating::UNRATED);

    // P1.11 + P2.5 (Darktable DB-copy round-trip + INTEGER datetime_taken)
    let dt_lib = tmp.path().join("dt_int_lib.db");
    {
        let conn = Connection::open(&dt_lib).unwrap();
        conn.execute_batch(
            "CREATE TABLE film_rolls (id INTEGER PRIMARY KEY, folder TEXT NOT NULL);
             CREATE TABLE images (id INTEGER PRIMARY KEY, film_id INTEGER, filename TEXT NOT NULL, version INTEGER DEFAULT 0, flags INTEGER DEFAULT 0, datetime_taken INTEGER, maker TEXT, model TEXT, lens TEXT, longitude REAL, latitude REAL);
             CREATE TABLE color_labels (imgid INTEGER, color INTEGER);
             CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE tagged_images (imgid INTEGER, tagid INTEGER);
             CREATE TABLE meta_data (id INTEGER, key INTEGER, value TEXT);
             CREATE TABLE history (imgid INTEGER, num INTEGER, module INTEGER, operation TEXT, enabled INTEGER, params BLOB, multi_priority INTEGER, multi_name TEXT);",
        )
        .unwrap();
        let pics = tmp.path().join("dt_pics");
        fs::create_dir_all(&pics).unwrap();
        fs::write(pics.join("B.CR3"), b"DT_INT_TS_B").unwrap();
        conn.execute(
            "INSERT INTO film_rolls VALUES (1, ?1)",
            params![pics.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO images VALUES (1, 1, 'B.CR3', 0, 0, 63800000000000000, 'Canon', 'R5', 'RF50', 12.5, 41.9)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO history VALUES (1, 0, 1, 'exposure', 1, X'cafebabe', 0, '0')",
            [],
        )
        .unwrap();
    }
    let dt_int_imp = DarktableAdapter
        .import(
            &ImportSource::Path(dt_lib),
            &ImportOptions::new(actor("dt-int"), "dt-int"),
        )
        .unwrap();
    let dt_copy_db = tmp.path().join("dt_copy.db");
    DarktableAdapter
        .export(
            &dt_int_imp.state,
            &ExportTarget::Path(dt_copy_db.clone()),
            &db_copy_exp,
        )
        .unwrap();
    let dt_copy_re = DarktableAdapter
        .import(
            &ImportSource::Path(dt_copy_db),
            &ImportOptions::new(actor("dt-int-re"), "dt-int-re"),
        )
        .unwrap();
    let bid = AssetId(blake3::hash(b"DT_INT_TS_B"));
    let re_b = dt_copy_re.state.get_asset(bid).unwrap();
    assert!(re_b.variants.values().any(|v| {
        v.foreign_passthrough
            .get("darktable_db_history")
            .is_some_and(|raw| raw.contains("cafebabe"))
    }));

    // P1.12 (Photo Mechanic / digiKam / darktable cleared metadata not resurrected)
    let pm_clear_dir = tmp.path().join("pm_clear");
    fs::create_dir_all(&pm_clear_dir).unwrap();
    let pm_xml = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/"
          xmlns:photomechanic="http://ns.camerabits.com/photomechanic/1.0/">
  <rdf:Description rdf:about=""
   photoshop:Urgency="1"
   photomechanic:ColorClass="1"
   photomechanic:Tagged="True"/>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
    let mut pm_imp = PhotoMechanicAdapter
        .import(
            &ImportSource::Sidecars(vec![(
                RelPath::parse("CLR.RAF.xmp").unwrap(),
                pm_xml.to_owned(),
            )]),
            &ImportOptions::new(actor("pm-clr"), "pm-clr"),
        )
        .unwrap();
    let clr_id = pm_imp.state.active_assets()[0].id;
    let mut pm_clock = HlcClock::new(actor("pm-clr"), future_ms);
    pm_imp
        .state
        .apply_event(
            &CatalogEvent::new(
                pm_clock.tick(future_ms),
                CatalogOp::SetColorLabel {
                    asset_id: clr_id,
                    label: None,
                },
            )
            .unwrap(),
        )
        .unwrap();
    pm_imp
        .state
        .apply_event(
            &CatalogEvent::new(
                pm_clock.tick(future_ms),
                CatalogOp::SetFlag {
                    asset_id: clr_id,
                    flag: Flag::None,
                },
            )
            .unwrap(),
        )
        .unwrap();
    PhotoMechanicAdapter
        .export(
            &pm_imp.state,
            &ExportTarget::Path(pm_clear_dir.clone()),
            &ExportOptions::default(),
        )
        .unwrap();
    let pm_re = PhotoMechanicAdapter
        .import(
            &ImportSource::Path(pm_clear_dir),
            &ImportOptions::new(actor("pm-clr-re"), "pm-clr-re"),
        )
        .unwrap();
    assert_eq!(pm_re.state.active_assets()[0].metadata.color_label, None);
    assert_eq!(pm_re.state.active_assets()[0].metadata.flag, Flag::None);

    // P1.3 + P1.4 + P1.8 + P1.9 (Apple Photos):
    // 1) Symlink and renamed suffixless dir containing database/Photos.sqlite are blocked on export
    // 2) Manifest with sidecar orientation + capture_time + PairKind::Bracket + colliding .aae stems round-trips cleanly
    let (ap_lib, _, _) = build_synthetic_apple_photos_library(tmp.path());
    let renamed_lib = tmp.path().join("renamed_library_dir");
    fs::create_dir_all(renamed_lib.join("database")).unwrap();
    fs::copy(
        ap_lib.join("database/Photos.sqlite"),
        renamed_lib.join("database/Photos.sqlite"),
    )
    .unwrap();
    assert!(matches!(
        ApplePhotosAdapter.export(
            &dk_imp.state,
            &ExportTarget::Path(renamed_lib),
            &ExportOptions::default(),
        ),
        Err(CatalogError::Conflict(_))
    ));
    #[cfg(unix)]
    {
        let link_lib = tmp.path().join("lib_symlink");
        std::os::unix::fs::symlink(&ap_lib, &link_lib).unwrap();
        assert!(matches!(
            ApplePhotosAdapter.export(
                &dk_imp.state,
                &ExportTarget::Path(link_lib),
                &ExportOptions::default(),
            ),
            Err(CatalogError::Conflict(_))
        ));
    }

    let ap_bundle = tmp.path().join("ap_p1_bundle");
    fs::create_dir_all(&ap_bundle).unwrap();
    let raw_bytes = b"BRACKET_RAW_01";
    let jpg_bytes = b"BRACKET_JPG_01";
    fs::write(ap_bundle.join("SHOT.CR3"), raw_bytes).unwrap();
    fs::write(ap_bundle.join("SHOT.JPG"), jpg_bytes).unwrap();
    fs::write(ap_bundle.join("SHOT.CR3.aae"), "<plist>RAW_AAE</plist>").unwrap();
    fs::write(ap_bundle.join("SHOT.JPG.aae"), "<plist>JPG_AAE</plist>").unwrap();
    let mut sc = XmpSidecar::default();
    sc.metadata.orientation = Some(Orientation::new(6).unwrap());
    sc.metadata.capture_time = Some("2026-06-01T12:00:00Z".to_owned());
    sc.write_file(&ap_bundle.join("SHOT.CR3.xmp")).unwrap();

    let manifest = ApplePhotosManifest {
        schema_version: 1,
        albums: vec![],
        assets: vec![
            ApplePhotosManifestAsset {
                rel_path: "SHOT.CR3".to_owned(),
                capture_time: Some("2026-06-01T12:00:00Z".to_owned()),
                pair_id: Some("br-1".to_owned()),
                pair_kind: Some("bracket".to_owned()),
                ..Default::default()
            },
            ApplePhotosManifestAsset {
                rel_path: "SHOT.JPG".to_owned(),
                capture_time: Some("2026-06-01T12:00:00Z".to_owned()),
                pair_id: Some("br-1".to_owned()),
                pair_kind: Some("bracket".to_owned()),
                ..Default::default()
            },
        ],
    };
    fs::write(
        ap_bundle.join(APPLE_PHOTOS_MANIFEST_NAME),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let ap_m_imp = ApplePhotosAdapter
        .import(
            &ImportSource::Path(ap_bundle),
            &ImportOptions::new(actor("ap-m"), "ap-m"),
        )
        .unwrap();
    let cr3_asset = ap_m_imp
        .state
        .get_asset(AssetId(blake3::hash(raw_bytes)))
        .unwrap();
    assert_eq!(
        cr3_asset.metadata.orientation,
        Some(Orientation::new(6).unwrap())
    );
    assert_eq!(
        cr3_asset.metadata.capture_time.as_deref(),
        Some("2026-06-01T12:00:00Z")
    );
    assert_eq!(
        cr3_asset.pair_key.as_ref().map(|p| p.kind),
        Some(PairKind::Bracket)
    );
    let ap_m_exp = tmp.path().join("ap_p1_out");
    ApplePhotosAdapter
        .export(
            &ap_m_imp.state,
            &ExportTarget::Path(ap_m_exp.clone()),
            &ExportOptions::default(),
        )
        .unwrap();
    assert_eq!(
        fs::read_to_string(ap_m_exp.join("SHOT.CR3.aae")).unwrap(),
        "<plist>RAW_AAE</plist>"
    );
    assert_eq!(
        fs::read_to_string(ap_m_exp.join("SHOT.JPG.aae")).unwrap(),
        "<plist>JPG_AAE</plist>"
    );

    // P1.2 + P1.6 (Photos.sqlite malicious identifier + huge finite ZDATECREATED = 1e30)
    let hostile_db = tmp.path().join("hostile_photos.sqlite");
    {
        let conn = Connection::open(&hostile_db).unwrap();
        conn.execute_batch(
            r#"CREATE TABLE ZASSET (
                 Z_PK INTEGER PRIMARY KEY, ZUUID TEXT, ZFILENAME TEXT, ZDIRECTORY TEXT,
                 ZFAVORITE INTEGER, ZHIDDEN INTEGER, ZDATECREATED REAL
               );
               CREATE TABLE ZADDITIONALASSETATTRIBUTES (Z_PK INTEGER PRIMARY KEY, ZASSET INTEGER);
               CREATE TABLE ZKEYWORD (Z_PK INTEGER PRIMARY KEY, ZTITLE TEXT);
               CREATE TABLE "Z_1""EVILKEYWORDS" (Z_1ASSETATTRIBUTES INTEGER, Z_2KEYWORDS INTEGER);"#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZASSET VALUES (1, 'u1', 'IMG_9.HEIC', '2026', 0, 0, 1e30)",
            [],
        )
        .unwrap();
    }
    let hostile_imp = ApplePhotosAdapter
        .import(
            &ImportSource::Path(hostile_db),
            &ImportOptions::new(actor("ap-hostile"), "ap-hostile"),
        )
        .unwrap();
    assert_eq!(hostile_imp.state.active_assets().len(), 1);
    assert_eq!(
        hostile_imp.state.active_assets()[0].metadata.capture_time,
        None
    );

    // P1.5: Bare relative sidecar path (parent() == "") succeeds via non_empty_parent
    let rel_sc_dir = tmp.path().join("bare_rel");
    fs::create_dir_all(&rel_sc_dir).unwrap();
    let mut bare_sc = XmpSidecar::default();
    bare_sc.metadata.rating = Rating::new(4).unwrap();
    bare_sc
        .write_file(&rel_sc_dir.join("BARE.RAF.xmp"))
        .unwrap();
    let prev_cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(&rel_sc_dir).unwrap();
    let bare_res = PhotoMechanicAdapter.import(
        &ImportSource::Path(PathBuf::from("BARE.RAF.xmp")),
        &ImportOptions::new(actor("bare"), "bare"),
    );
    std::env::set_current_dir(prev_cwd).unwrap();
    assert_eq!(bare_res.unwrap().state.active_assets().len(), 1);

    // P1.12 (digiKam cleared color_label + flag removes stale ColorLabel + PickLabel)
    dk_state
        .apply_event(
            &CatalogEvent::new(
                clock.tick(future_ms + 1_000),
                CatalogOp::SetColorLabel {
                    asset_id: aid,
                    label: None,
                },
            )
            .unwrap(),
        )
        .unwrap();
    dk_state
        .apply_event(
            &CatalogEvent::new(
                clock.tick(future_ms + 1_000),
                CatalogOp::SetFlag {
                    asset_id: aid,
                    flag: Flag::None,
                },
            )
            .unwrap(),
        )
        .unwrap();
    let dk_clr_dir = tmp.path().join("dk_clr_out");
    DigiKamAdapter
        .export(
            &dk_state,
            &ExportTarget::Path(dk_clr_dir.clone()),
            &ExportOptions::default(),
        )
        .unwrap();
    let dk_clr_xmp = XmpSidecar::read_file(&dk_clr_dir.join("A.NEF.xmp")).unwrap();
    assert_eq!(dk_clr_xmp.metadata.color_label, None);
    assert!(
        dk_clr_xmp
            .foreign_attribute(NS_DIGIKAM, "ColorLabel")
            .is_none()
    );
    assert!(
        dk_clr_xmp
            .foreign_attribute(NS_DIGIKAM, "PickLabel")
            .is_none()
    );

    // R2 P1.1 + P1.2 (darktable):
    // 1) Non-ASCII UTF-8 ImportSource::Bytes name without .xmp does not panic on byte-index slicing
    // 2) Uppercase .XMP duplicate name with own physical photo on disk stays independent asset
    let mut utf8_sc = XmpSidecar::default();
    utf8_sc.metadata.rating = Rating::new(3).unwrap();
    let utf8_bytes = utf8_sc.to_xml_string().unwrap().into_bytes();
    for bad_name in ["photo_éabc", "写真.a"] {
        let imp = DarktableAdapter
            .import(
                &ImportSource::Bytes {
                    name: bad_name.to_owned(),
                    data: utf8_bytes.clone(),
                },
                &ImportOptions::new(actor("dt-utf8"), "dt-utf8"),
            )
            .unwrap();
        assert_eq!(imp.state.active_assets().len(), 1);
    }

    let upper_dir = tmp.path().join("dt_upper_xmp");
    fs::create_dir_all(&upper_dir).unwrap();
    let master_bytes = b"DT_UPPER_MASTER";
    let own_bytes = b"DT_UPPER_OWN_01";
    fs::write(upper_dir.join("IMG_0001.CR3"), master_bytes).unwrap();
    fs::write(upper_dir.join("IMG_0001_01.CR3"), own_bytes).unwrap();
    utf8_sc
        .write_file(&upper_dir.join("IMG_0001.CR3.XMP"))
        .unwrap();
    utf8_sc
        .write_file(&upper_dir.join("IMG_0001_01.CR3.XMP"))
        .unwrap();
    let upper_imp = DarktableAdapter
        .import(
            &ImportSource::Path(upper_dir),
            &ImportOptions::new(actor("dt-upper"), "dt-upper"),
        )
        .unwrap();
    assert_eq!(upper_imp.state.active_assets().len(), 2);
    assert!(
        upper_imp
            .state
            .get_asset(AssetId(blake3::hash(own_bytes)))
            .is_some()
    );
}

#[test]
fn adapter_schema_parity_apple_faces_c1_coredata_and_darktable_joins() {
    use mudroom_catalog::CaptureOneAdapter;

    let tmp = TempDir::new().unwrap();

    // 1. Apple Photos: ZEXTENDEDATTRIBUTES + -180.0 GPS fallback + ZTRASHEDSTATE=1 exclusion + ZDETECTEDFACE + ZPERSON (named vs unnamed cluster)
    let ap_pkg = tmp.path().join("Parity.photoslibrary");
    fs::create_dir_all(ap_pkg.join("database")).unwrap();
    fs::create_dir_all(ap_pkg.join("originals/0")).unwrap();
    fs::write(ap_pkg.join("originals/0/IMG_10.JPG"), b"AP_KEEP").unwrap();
    fs::write(ap_pkg.join("originals/0/IMG_99.JPG"), b"AP_TRASH").unwrap();
    {
        let conn = Connection::open(ap_pkg.join("database/Photos.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE ZASSET (Z_PK INTEGER PRIMARY KEY, ZUUID TEXT, ZFILENAME TEXT, ZDIRECTORY TEXT, ZFAVORITE INTEGER, ZHIDDEN INTEGER, ZTRASHEDSTATE INTEGER, ZDATECREATED REAL, ZLATITUDE REAL, ZLONGITUDE REAL);
             CREATE TABLE ZADDITIONALASSETATTRIBUTES (Z_PK INTEGER PRIMARY KEY, ZASSET INTEGER, ZORIGINALFILENAME TEXT, ZTITLE TEXT);
             CREATE TABLE ZEXTENDEDATTRIBUTES (Z_PK INTEGER PRIMARY KEY, ZASSET INTEGER, ZCAMERAMAKE TEXT, ZCAMERAMODEL TEXT, ZLENSMODEL TEXT, ZLATITUDE REAL, ZLONGITUDE REAL);
             CREATE TABLE ZPERSON (Z_PK INTEGER PRIMARY KEY, ZDISPLAYNAME TEXT, ZFULLNAME TEXT, ZPERSONUUID TEXT);
             CREATE TABLE ZDETECTEDFACE (Z_PK INTEGER PRIMARY KEY, ZASSETFORFACE INTEGER, ZPERSONFORFACE INTEGER, ZCENTERX REAL, ZCENTERY REAL, ZSIZE REAL, ZSOURCEWIDTH REAL, ZSOURCEHEIGHT REAL);
             INSERT INTO ZASSET VALUES (1, 'ap-keep', 'IMG_10.JPG', '0', 1, 0, 0, 788918400.0, -180.0, -180.0);
             INSERT INTO ZASSET VALUES (2, 'ap-trash', 'IMG_99.JPG', '0', 0, 0, 1, 788918400.0, NULL, NULL);
             INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (1, 1, 'IMG_10.JPG', 'Bridge');
             INSERT INTO ZEXTENDEDATTRIBUTES VALUES (1, 1, 'Apple', 'iPhone 16 Pro', 'Main Camera 24mm f/1.78', 37.77, -122.41);
             INSERT INTO ZPERSON VALUES (10, 'Bob', 'Bob Example', 'person-uuid-bob');
             INSERT INTO ZPERSON VALUES (11, '', '', 'person-uuid-unnamed');
             INSERT INTO ZDETECTEDFACE VALUES (100, 1, 10, 0.5, 0.75, 0.2, 4000.0, 3000.0);
             INSERT INTO ZDETECTEDFACE VALUES (101, 1, 11, 0.3, 0.25, 0.1, 4000.0, 3000.0);",
        )
        .unwrap();
    }
    let ap_out = ApplePhotosAdapter
        .import(
            &ImportSource::Path(ap_pkg),
            &ImportOptions::new(actor("ap-par"), "ap-par"),
        )
        .unwrap();
    assert_eq!(ap_out.state.active_assets().len(), 1);
    let ap_a = &ap_out.state.active_assets()[0];
    assert_eq!(ap_a.metadata.camera_make.as_deref(), Some("Apple"));
    assert_eq!(ap_a.metadata.camera_model.as_deref(), Some("iPhone 16 Pro"));
    assert_eq!(
        ap_a.metadata.lens.as_deref(),
        Some("Main Camera 24mm f/1.78")
    );
    let gps = ap_a
        .metadata
        .gps
        .expect("expected -180.0 sentinel fallback to ZEXTENDEDATTRIBUTES");
    assert!((gps.latitude - 37.77).abs() < 1e-4 && (gps.longitude + 122.41).abs() < 1e-4);
    assert_eq!(ap_a.metadata.face_regions.len(), 2);
    let named_face = ap_a
        .metadata
        .face_regions
        .iter()
        .find(|f| f.display_name.as_deref() == Some("Bob"))
        .unwrap();
    // Non-square 4000x3000: ZSIZE=0.2 normalized to min(4000,3000)=3000 -> h=0.2, w=0.15; Vision Y=0.75 flips to cy=0.25 -> top=0.15
    assert!((named_face.rect.y - 0.15).abs() < 1e-4);
    assert!((named_face.rect.w - 0.15).abs() < 1e-4);
    let unnamed_cluster_face = ap_a
        .metadata
        .face_regions
        .iter()
        .find(|f| f.id.as_str() == "ap_face_101")
        .unwrap();
    assert!(matches!(
        unnamed_cluster_face.subject,
        mudroom_catalog::RegionSubject::Cluster(_)
    ));

    // 2. Capture One: CoreData float ZCAPTUREDATE + integer ZCOLLECTION.ZKIND
    let c1_dir = tmp.path().join("c1_parity");
    fs::create_dir_all(&c1_dir).unwrap();
    let c1_db = c1_dir.join("Par.cocatalogdb");
    fs::write(c1_dir.join("C1_01.RAF"), b"C1_RAF").unwrap();
    {
        let conn = Connection::open(&c1_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE ZPATHLOCATION (Z_PK INTEGER PRIMARY KEY, ZMACROOT TEXT, ZWINROOT TEXT, ZRELATIVEPATH TEXT, ZVOLUMEPATH TEXT);
             CREATE TABLE ZIMAGE (Z_PK INTEGER PRIMARY KEY, ZIMAGEFILENAME TEXT, ZIMAGELOCATION INTEGER, ZUID TEXT, ZCAPTUREDATE REAL);
             CREATE TABLE ZVARIANT (Z_PK INTEGER PRIMARY KEY, ZIMAGE INTEGER, ZISPRIMARY INTEGER, ZRATING INTEGER, ZCOLORLABEL INTEGER);
             CREATE TABLE ZCOLLECTION (Z_PK INTEGER PRIMARY KEY, ZNAME TEXT, ZPARENT INTEGER, ZKIND INTEGER, ZSORTORDER INTEGER);
             INSERT INTO ZPATHLOCATION VALUES (1, '', '', '', '');
             INSERT INTO ZIMAGE VALUES (1, 'C1_01.RAF', 1, 'c1-u1', 788918400.0);
             INSERT INTO ZVARIANT VALUES (1, 1, 1, 4, 3);
             INSERT INTO ZCOLLECTION VALUES (1, 'Projects', NULL, 1, 0);
             INSERT INTO ZCOLLECTION VALUES (2, 'Favs', 1, 4, 1);",
        )
        .unwrap();
    }
    let c1_out = CaptureOneAdapter
        .import(
            &ImportSource::Path(c1_db),
            &ImportOptions::new(actor("c1-par"), "c1-par"),
        )
        .unwrap();
    assert_eq!(
        c1_out.state.active_assets()[0]
            .metadata
            .capture_time
            .as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    let cols = c1_out.state.active_collections();
    assert!(
        cols.iter()
            .any(|c| c.name == "Projects" && c.role == CollectionRole::Project)
    );
    assert!(
        cols.iter()
            .any(|c| c.name == "Favs" && c.role == CollectionRole::Set)
    );

    // 3. darktable: normalized makers/models/lens (singular!) + 0001-01-01 GTimeSpan microseconds datetime_taken
    let dt_dir = tmp.path().join("dt_parity");
    fs::create_dir_all(&dt_dir).unwrap();
    let dt_db = dt_dir.join("library.db");
    fs::write(dt_dir.join("DT_01.ARW"), b"DT_ARW").unwrap();
    {
        let conn = Connection::open(&dt_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE film_rolls (id INTEGER PRIMARY KEY, folder TEXT);
             CREATE TABLE makers (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE models (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE lens (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE images (id INTEGER PRIMARY KEY, film_id INTEGER, filename TEXT, version INTEGER, flags INTEGER, rating INTEGER, datetime_taken INTEGER, maker_id INTEGER, model_id INTEGER, lens_id INTEGER);
             INSERT INTO film_rolls VALUES (1, ?1);
             INSERT INTO makers VALUES (1, 'SONY');
             INSERT INTO models VALUES (1, 'ILCE-7M4');
             INSERT INTO lens VALUES (1, 'FE 35mm F1.4 GM');
             INSERT INTO images VALUES (1, 1, 'DT_01.ARW', 0, 0, 5, 63902822400000000, 1, 1, 1);",
        )
        .unwrap();
        conn.execute(
            "UPDATE film_rolls SET folder = ?1",
            [dt_dir.to_string_lossy().as_ref()],
        )
        .unwrap();
    }
    let dt_out = DarktableAdapter
        .import(
            &ImportSource::Path(dt_db),
            &ImportOptions::new(actor("dt-par"), "dt-par"),
        )
        .unwrap();
    let dt_a = &dt_out.state.active_assets()[0];
    assert_eq!(dt_a.metadata.camera_make.as_deref(), Some("SONY"));
    assert_eq!(dt_a.metadata.camera_model.as_deref(), Some("ILCE-7M4"));
    assert_eq!(dt_a.metadata.lens.as_deref(), Some("FE 35mm F1.4 GM"));
    assert_eq!(
        dt_a.metadata.capture_time.as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
}
