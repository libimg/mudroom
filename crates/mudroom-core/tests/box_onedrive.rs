use mudroom_core::*;

#[test]
fn box_and_onedrive_uri_validation() {
    let b0 = EndpointUri::parse("box://0/Photos/2026/").unwrap();
    assert_eq!(b0.scheme(), EndpointScheme::Box);
    assert!(b0.scheme().is_cloud() && b0.scheme().is_remote() && !b0.scheme().is_http());
    assert_eq!(b0.http_origin(), None);
    assert_eq!(
        b0.box_location().unwrap(),
        ("0".to_owned(), "Photos/2026".to_owned())
    );
    assert_eq!(
        EndpointUri::parse("box://root/My%20Trips/caf%C3%A9")
            .unwrap()
            .box_location()
            .unwrap(),
        ("0".to_owned(), "My Trips/café".to_owned())
    );
    assert_eq!(
        EndpointUri::parse("box://987654/").unwrap(),
        EndpointUri::parse("box://987654").unwrap()
    );
    assert_eq!(
        EndpointUri::parse("box://987654")
            .unwrap()
            .box_location()
            .unwrap(),
        ("987654".to_owned(), String::new())
    );
    let (bp, bl) = EndpointUri::parse("box://0/Photos/a.dng")
        .unwrap()
        .split_last_segment()
        .unwrap();
    assert_eq!(bp.box_location().unwrap(), ("0".into(), "Photos".into()));
    assert_eq!(bl.as_str(), "a.dng");

    let od_me = EndpointUri::parse("onedrive://me/Photos/2026/").unwrap();
    assert_eq!(od_me.scheme(), EndpointScheme::OneDrive);
    assert!(od_me.scheme().is_cloud() && od_me.scheme().is_remote() && !od_me.scheme().is_http());
    assert_eq!(od_me.http_origin(), None);
    assert_eq!(
        od_me.onedrive_location().unwrap(),
        (OneDriveTarget::Me, "Photos/2026".to_owned())
    );
    assert_eq!(
        EndpointUri::parse("onedrive://me")
            .unwrap()
            .onedrive_location()
            .unwrap(),
        (OneDriveTarget::Me, String::new())
    );
    assert_eq!(
        EndpointUri::parse("onedrive://drives/b!AbCd_123-456/Photos/raw")
            .unwrap()
            .onedrive_location()
            .unwrap(),
        (
            OneDriveTarget::Drive("b!AbCd_123-456".to_owned()),
            "Photos/raw".to_owned()
        )
    );
    assert_eq!(
        EndpointUri::parse("onedrive://b!AbCd_123/Photos")
            .unwrap()
            .onedrive_location()
            .unwrap(),
        (
            OneDriveTarget::Drive("b!AbCd_123".to_owned()),
            "Photos".to_owned()
        )
    );
    assert_eq!(
        EndpointUri::parse("onedrive://drives/me/x")
            .unwrap()
            .onedrive_location()
            .unwrap(),
        (OneDriveTarget::Drive("me".to_owned()), "x".to_owned())
    );
    assert!(
        EndpointUri::parse("onedrive://drives/drv1")
            .unwrap()
            .split_last_segment()
            .is_err()
    );
    let (op, ol) = EndpointUri::parse("onedrive://drives/drv1/frame.jpg")
        .unwrap()
        .split_last_segment()
        .unwrap();
    assert_eq!(
        op.onedrive_location().unwrap(),
        (OneDriveTarget::Drive("drv1".into()), String::new())
    );
    assert_eq!(ol.as_str(), "frame.jpg");

    for bad in [
        "box:///Photos",
        "box://user@0/Photos",
        "box://0:443/Photos",
        "box://0/Photos?x=1",
        "box://0/a/../b",
        "box://0/a/%2e%2e/b",
        "box://0/a/./b",
        "box://0/a//b",
        "box://0/a%2Fb",
        "box://0/a\\b",
        "box://0/a%00b",
        "box://bad.id/a",
        "onedrive:///Photos",
        "onedrive://drives",
        "onedrive://drives/",
        "onedrive://user@me/Photos",
        "onedrive://me:8443/Photos",
        "onedrive://me/Photos?token=1",
        "onedrive://me/a/../b",
        "onedrive://me/a/%2e%2e/b",
        "onedrive://me/a//b",
        "onedrive://me/a%2Fb",
        "onedrive://../Photos",
    ] {
        assert!(EndpointUri::parse(bad).is_err(), "expected err for {bad}");
    }
}

#[test]
fn box_and_onedrive_toml_config_validation() {
    assert_eq!(DEFAULT_ONEDRIVE_CHUNK_BYTES % (320 * 1024), 0);
    let cfg = MudroomConfig::from_toml_str(
        r#"
        [cloud.box]
        endpoint = "http://127.0.0.1:9001"
        upload_endpoint = "http://127.0.0.1:9002/api"
        token_env = "MY_BOX_TOK"
        chunk_threshold_bytes = "32MiB"
        page_limit = 500
        use_marker = false
        oauth = { token_url = "http://127.0.0.1:9001/oauth2/token", refresh_token_env = "MY_BOX_RT" }

        [cloud.onedrive]
        endpoint = "http://127.0.0.1:9003/v1.0"
        token_env = "MY_OD_TOK"
        chunk_threshold_bytes = "8MiB"
        chunk_size_bytes = "10MiB"
        oauth = { scope = "Files.ReadWrite offline_access" }
        "#,
    )
    .unwrap();
    assert_eq!(cfg.cloud.box_drive.token_env, "MY_BOX_TOK");
    assert_eq!(cfg.cloud.box_drive.chunk_threshold_bytes, 32 * 1024 * 1024);
    assert_eq!(cfg.cloud.box_drive.page_limit, 500);
    assert!(!cfg.cloud.box_drive.use_marker);
    assert_eq!(cfg.cloud.onedrive.token_env, "MY_OD_TOK");
    assert_eq!(cfg.cloud.onedrive.chunk_size_bytes, 10 * 1024 * 1024);

    let err = MudroomConfig::from_toml_str(
        r#"[cloud.box]
        token_env = "Bearer raw-secret-123"
        "#,
    )
    .unwrap_err();
    assert!(!err.to_string().contains("raw-secret-123"));

    for bad in [
        "[cloud.box]\ntoken = \"raw\"",
        "[cloud.box]\npage_limit = 0",
        "[cloud.box]\npage_limit = 1001",
        "[cloud.box]\nchunk_threshold_bytes = 0",
        "[cloud.box]\nendpoint = \"http://127.0.0.1:9001?sig=1\"",
        "[cloud.onedrive]\ntoken = \"raw\"",
        "[cloud.onedrive]\nchunk_threshold_bytes = 0",
        "[cloud.onedrive]\nchunk_size_bytes = 0",
        "[cloud.onedrive]\nchunk_size_bytes = \"64MiB\"",
        "[cloud.onedrive]\ntoken_env = \"bad-name\"",
    ] {
        assert!(
            MudroomConfig::from_toml_str(bad).is_err(),
            "expected err for {bad}"
        );
    }
}
