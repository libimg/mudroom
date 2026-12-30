use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tiny_http::{Header, Method, Response, Server, StatusCode};

fn mudroom_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mudroom"))
}

fn json_hdr() -> Header {
    Header::from_bytes("Content-Type", "application/json").unwrap()
}

fn auth_of(req: &tiny_http::Request) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .map(|h| h.value.as_str().to_owned())
}

#[test]
fn cli_box_to_onedrive_copy_preview_and_credential_isolation() {
    let box_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let od_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let box_url = format!("http://{}", box_srv.server_addr().to_ip().unwrap());
    let od_url = format!("http://{}", od_srv.server_addr().to_ip().unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let box_auths = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let od_auths = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let uploaded = Arc::new(Mutex::new(Vec::<u8>::new()));
    let data = b"hello-box-to-onedrive";

    let bh = {
        let (srv, stop, auths) = (
            Arc::clone(&box_srv),
            Arc::clone(&stop),
            Arc::clone(&box_auths),
        );
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(25)) else {
                    continue;
                };
                auths.lock().unwrap().push(auth_of(&req));
                let path = req.url().split('?').next().unwrap_or("").to_owned();
                match path.as_str() {
                    "/2.0/events" => {
                        let b = json!({ "next_stream_position": 1, "entries": [] }).to_string();
                        let _ = req.respond(Response::from_string(b).with_header(json_hdr()));
                    }
                    "/2.0/folders/0/items" => {
                        let b = json!({
                            "entries": [{
                                "id": "42",
                                "type": "file",
                                "name": "a.bin",
                                "size": data.len(),
                                "etag": "v1"
                            }]
                        })
                        .to_string();
                        let _ = req.respond(Response::from_string(b).with_header(json_hdr()));
                    }
                    "/2.0/files/42/content" => {
                        let range = req
                            .headers()
                            .iter()
                            .find(|h| h.field.equiv("Range"))
                            .map(|h| h.value.as_str().to_owned());
                        if let Some(r) = range {
                            let (a, b) = r.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                            let (s, e): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
                            let e = e.min(data.len() - 1);
                            let cr = format!("bytes {s}-{e}/{}", data.len());
                            let _ = req.respond(
                                Response::from_data(data[s..=e].to_vec())
                                    .with_status_code(StatusCode(206))
                                    .with_header(Header::from_bytes("Content-Range", cr).unwrap())
                                    .with_header(Header::from_bytes("ETag", "v1").unwrap()),
                            );
                        } else {
                            let _ = req.respond(
                                Response::from_data(data.to_vec())
                                    .with_header(Header::from_bytes("ETag", "v1").unwrap()),
                            );
                        }
                    }
                    _ => {
                        let _ = req.respond(Response::empty(StatusCode(404)));
                    }
                }
            }
        })
    };

    let oh = {
        let (srv, stop, auths, up) = (
            Arc::clone(&od_srv),
            Arc::clone(&stop),
            Arc::clone(&od_auths),
            Arc::clone(&uploaded),
        );
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let Ok(Some(mut req)) = srv.recv_timeout(Duration::from_millis(25)) else {
                    continue;
                };
                auths.lock().unwrap().push(auth_of(&req));
                let path = req.url().split('?').next().unwrap_or("").to_owned();
                match (req.method().clone(), path.as_str()) {
                    (Method::Get, "/me/drive/root:/Out/a.bin") => {
                        let _ = req.respond(Response::empty(StatusCode(404)));
                    }
                    (Method::Put, "/me/drive/root:/Out/a.bin:/content") => {
                        let mut buf = Vec::new();
                        req.as_reader().read_to_end(&mut buf).unwrap();
                        let len = buf.len();
                        *up.lock().unwrap() = buf;
                        let b = json!({ "id": "od-1", "size": len }).to_string();
                        let _ = req.respond(
                            Response::from_string(b)
                                .with_status_code(StatusCode(201))
                                .with_header(json_hdr()),
                        );
                    }
                    _ => {
                        let _ = req.respond(Response::empty(StatusCode(404)));
                    }
                }
            }
        })
    };

    let out = mudroom_bin()
        .args([
            "io",
            "copy",
            "--json",
            "box://0",
            "onedrive://me/Out",
            "--box-endpoint",
            &box_url,
            "--box-upload-endpoint",
            &box_url,
            "--box-token-env",
            "CUSTOM_BOX_TOK",
            "--onedrive-endpoint",
            &od_url,
            "--onedrive-token-env",
            "CUSTOM_OD_TOK",
            "--bearer-token-env",
            "HTTP_ONLY_TOK",
        ])
        .env("CUSTOM_BOX_TOK", "cli-box-secret")
        .env("CUSTOM_OD_TOK", "cli-od-secret")
        .env("HTTP_ONLY_TOK", "cli-http-secret")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(&*uploaded.lock().unwrap(), data);

    let prev = mudroom_bin()
        .args([
            "io",
            "preview-remote",
            "--json",
            "box://0/a.bin",
            "--probe-bytes",
            "5",
            "--box-endpoint",
            &box_url,
        ])
        .env("MUDROOM_BOX_TOKEN", "cli-box-secret")
        .output()
        .unwrap();
    assert!(
        prev.status.success(),
        "{}",
        String::from_utf8_lossy(&prev.stderr)
    );
    let pv: Value = serde_json::from_slice(&prev.stdout).unwrap();
    assert_eq!(pv["probe_bytes_read"], 5);

    let bad = mudroom_bin()
        .args([
            "io",
            "copy",
            "box://0",
            "onedrive://me/Out",
            "--box-token-env",
            "Bearer not-an-env-var",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(!String::from_utf8_lossy(&bad.stderr).contains("not-an-env-var"));

    stop.store(true, Ordering::Release);
    box_srv.unblock();
    od_srv.unblock();
    bh.join().unwrap();
    oh.join().unwrap();

    assert!(
        box_auths
            .lock()
            .unwrap()
            .iter()
            .all(|a| a.as_deref() == Some("Bearer cli-box-secret"))
    );
    assert!(
        od_auths
            .lock()
            .unwrap()
            .iter()
            .all(|a| a.as_deref() == Some("Bearer cli-od-secret"))
    );
}
