use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use mudroom_core::{
    DEFAULT_TEMPLATE, EndpointUri, EntryMeta, PathTransform, Result, TransferError, TransferMode,
    TransportConfig,
};
use serde::Serialize;
use tempfile::TempDir;
use tiny_http::{Header, Method, Response, Server};

use crate::{
    BatchTransferRequest, DestEndpoint, FileEndpoint, HttpConfig, HttpEndpoint, SourceEndpoint,
    TransportEngine, io_err,
};

#[derive(Debug, Clone)]
pub struct BenchConfig {
    pub work_dir: Option<PathBuf>,
    pub iterations: usize,
    pub quick: bool,
    pub transport: TransportConfig,
}
#[derive(Debug, Clone, Serialize)]
pub struct BenchCase {
    pub name: String,
    pub files: usize,
    pub bytes: u64,
    pub median_ms: f64,
    pub mb_per_s: f64,
    pub files_per_s: f64,
}
#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub threads: usize,
    pub chunk_size: usize,
    pub iterations: usize,
    pub quick: bool,
    pub cases: Vec<BenchCase>,
}

fn pattern(len: usize, mut s: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for c in out.chunks_mut(8) {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        c.copy_from_slice(&s.to_le_bytes()[..c.len()]);
    }
    out
}
fn fixture(dir: &Path, n: usize, sz: usize, seed: u64) -> Result<Arc<dyn SourceEndpoint>> {
    fs::create_dir_all(dir).map_err(|e| io_err("mkdir", e))?;
    let buf = pattern(sz, seed);
    for i in 0..n {
        let p = dir.join(format!("f_{i:04}.bin"));
        fs::write(p, &buf).map_err(|e| io_err("write", e))?;
    }
    Ok(Arc::new(FileEndpoint::from_path(dir)?))
}
fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    let m = v.len() / 2;
    if v.len().is_multiple_of(2) {
        (v[m - 1] + v[m]) * 0.5
    } else {
        v[m]
    }
}

struct Runner<'a> {
    root: &'a Path,
    eng: &'a TransportEngine,
    tx: Arc<PathTransform>,
    iters: usize,
}
impl Runner<'_> {
    fn run(
        &self,
        name: &str,
        src: Arc<dyn SourceEndpoint>,
        fanout: usize,
        files: usize,
        bytes: u64,
    ) -> Result<BenchCase> {
        let mut times = Vec::with_capacity(self.iters);
        for it in 0..self.iters {
            let mut dirs = Vec::with_capacity(fanout);
            let mut dests: Vec<Arc<dyn DestEndpoint>> = Vec::with_capacity(fanout);
            for d in 0..fanout {
                let p = self.root.join(format!("dst_{name}_{it}_{d}"));
                dests.push(Arc::new(FileEndpoint::from_path(&p)?));
                dirs.push(p);
            }
            let t0 = Instant::now();
            let rep = self.eng.transfer_batch(BatchTransferRequest {
                source: Arc::clone(&src),
                destinations: dests,
                entries: None,
                transform: Arc::clone(&self.tx),
                mode: TransferMode::Copy,
                resume: false,
            })?;
            times.push(t0.elapsed().as_secs_f64() * 1000.0);
            if rep.files_succeeded != files || rep.total_bytes_read != bytes {
                let m = format!(
                    "{name}: {}/{files}, {}B",
                    rep.files_succeeded, rep.total_bytes_read
                );
                return Err(TransferError::Io(m, false));
            }
            dirs.iter().for_each(|d| drop(fs::remove_dir_all(d)));
        }
        let median_ms = median(times).max(1e-3);
        let secs = median_ms / 1000.0;
        Ok(BenchCase {
            name: name.into(),
            files,
            bytes,
            median_ms,
            mb_per_s: bytes as f64 / 1_000_000.0 / secs,
            files_per_s: files as f64 / secs,
        })
    }
}

fn serve(srv: Arc<Server>, pay: Arc<Vec<u8>>, list: Vec<u8>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(20)) else {
            continue;
        };
        let _ = if req.url() == "/" {
            let h = Header::from_bytes("Content-Type", "application/json").unwrap();
            req.respond(Response::from_data(list.clone()).with_header(h))
        } else if *req.method() == Method::Head {
            let h = Header::from_bytes("Content-Length", pay.len().to_string()).unwrap();
            req.respond(Response::empty(200).with_header(h))
        } else {
            let h = vec![Header::from_bytes("ETag", "\"v1\"").unwrap()];
            let r = Response::new(
                200.into(),
                h,
                Cursor::new(pay.as_slice()),
                Some(pay.len()),
                None,
            );
            req.respond(r)
        };
    }
}

pub fn run_bench(cfg: &BenchConfig) -> Result<BenchReport> {
    if cfg.iterations == 0 {
        return Err(TransferError::InvalidConfig("iterations >= 1".into()));
    }
    let iters = cfg.iterations;
    let wd = cfg.work_dir.as_deref();
    let tmp = wd.map_or_else(TempDir::new, TempDir::new_in);
    let root = tmp.map_err(|e| io_err("bench tmp", e))?;
    let (sn, ln, lsz, hsz) = match cfg.quick {
        true => (64, 2, 4 << 20, 4 << 20),
        false => (2_000, 4, 64 << 20, 64 << 20),
    };
    let eng = TransportEngine::new(cfg.transport.clone(), None)?;
    let tx = Arc::new(PathTransform::from_template(DEFAULT_TEMPLATE)?);
    let r = Runner {
        root: root.path(),
        eng: &eng,
        tx,
        iters,
    };
    let small = fixture(&root.path().join("s"), sn, 4096, 0x9e37_79b9_7f4a_7c15)?;
    let large = fixture(&root.path().join("l"), ln, lsz, 0x243f_6a88_85a3_08d3)?;
    let mut cases = vec![
        r.run("small_1to1", small, 1, sn, (sn * 4096) as u64)?,
        r.run("large_1to1", Arc::clone(&large), 1, ln, (ln * lsz) as u64)?,
        r.run("large_1to2", large, 2, ln, (ln * lsz) as u64)?,
    ];
    let pay = Arc::new(pattern(hsz, 0x1319_8a2e_0370_7344));
    let s = Server::http("127.0.0.1:0").map_err(|e| TransferError::Io(e.to_string(), false))?;
    let srv = Arc::new(s);
    let url = format!("http://{}", srv.server_addr().to_ip().unwrap());
    let entry = EntryMeta {
        key: "blob.dng".into(),
        size_bytes: Some(hsz as u64),
        etag: Some("\"v1\"".into()),
        ..Default::default()
    };
    let list = serde_json::to_vec(&[entry]).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let (sw, stw) = (Arc::clone(&srv), Arc::clone(&stop));
    let ep = HttpEndpoint::new(EndpointUri::parse(&url)?, HttpConfig::default())?;
    let sh = thread::spawn(move || serve(sw, pay, list, stw));
    let res = r.run("http_1to1", Arc::new(ep), 1, 1, hsz as u64);
    stop.store(true, Ordering::Release);
    srv.unblock();
    let _ = sh.join();
    cases.push(res?);
    Ok(BenchReport {
        threads: eng.threads(),
        chunk_size: cfg.transport.chunk_size,
        iterations: iters,
        quick: cfg.quick,
        cases,
    })
}
