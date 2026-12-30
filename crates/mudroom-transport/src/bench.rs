use std::fs;
use std::io::{BufWriter, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use mudroom_core::{
    DEFAULT_TEMPLATE, EndpointUri, EntryMeta, FastCopyMode, PathTransform, ResourcePreset, Result,
    TransferError, TransferMode, TransportConfig, TransportStats,
};
use serde::Serialize;
use tempfile::TempDir;
use tiny_http::{Header, Method, Request, Response, Server};

use crate::{
    BatchTransferRequest, CancellationToken, DestEndpoint, FileEndpoint, HttpConfig, HttpEndpoint,
    SourceEndpoint, TransportEngine, io_err,
};

const HTTP_WORKERS: usize = 8;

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
    pub fast_copy_hits: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_mbps: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub throttle_err_pct: Option<f64>,
    #[serde(flatten)]
    pub stats: TransportStats,
}
#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub preset: ResourcePreset,
    pub threads: usize,
    pub chunk_size: usize,
    pub max_ram_bytes: u64,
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
        fs::write(dir.join(format!("f_{i:04}.bin")), &buf).map_err(|e| io_err("write", e))?;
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
    tx: Arc<PathTransform>,
    iters: usize,
}
impl Runner<'_> {
    fn run(
        &self,
        eng: &TransportEngine,
        name: &str,
        src: &Arc<dyn SourceEndpoint>,
        fanout: usize,
        (files, bytes): (usize, u64),
        target_mbps: Option<u64>,
    ) -> Result<BenchCase> {
        let (mut times, mut stats) = (Vec::with_capacity(self.iters), TransportStats::default());
        for it in 0..self.iters {
            let (mut dirs, mut dests) = (Vec::new(), Vec::<Arc<dyn DestEndpoint>>::new());
            for d in 0..fanout {
                let p = self.root.join(format!("dst_{name}_{it}_{d}"));
                dests.push(Arc::new(FileEndpoint::from_path(&p)?));
                dirs.push(p);
            }
            let t0 = Instant::now();
            let rep = eng.transfer_batch(BatchTransferRequest {
                source: Arc::clone(src),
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
            stats = rep.stats;
            dirs.iter().for_each(|d| drop(fs::remove_dir_all(d)));
        }
        let median_ms = median(times).max(1e-3);
        let secs = median_ms / 1000.0;
        let mb_per_s = bytes as f64 / 1_000_000.0 / secs;
        let throttle_err_pct = target_mbps.map(|t| (mb_per_s - t as f64) / t as f64 * 100.0);
        Ok(BenchCase {
            name: name.into(),
            files,
            bytes,
            median_ms,
            mb_per_s,
            files_per_s: files as f64 / secs,
            fast_copy_hits: stats.kernel_copies,
            target_mbps,
            throttle_err_pct,
            stats,
        })
    }
}

fn hdr(k: &str, v: impl AsRef<[u8]>) -> Header {
    Header::from_bytes(k, v.as_ref()).unwrap()
}
fn parse_range(req: &Request, len: usize) -> Option<(usize, usize)> {
    let h = req.headers().iter().find(|h| h.field.equiv("Range"))?;
    let (a, b) = h.value.as_str().strip_prefix("bytes=")?.split_once('-')?;
    let (s, e) = (
        a.parse::<usize>().ok()?,
        b.parse::<usize>().ok()?.min(len.checked_sub(1)?),
    );
    (s <= e).then_some((s, e))
}
fn serve(srv: &Server, pay: &[u8], list: &[u8], stop: &CancellationToken) {
    while !stop.is_cancelled() {
        let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(20)) else {
            continue;
        };
        let (ver, head) = (req.http_version().clone(), *req.method() == Method::Head);
        let (code, sl, extra) = if req.url() == "/" {
            (200, list, hdr("Content-Type", "application/json"))
        } else if !head && let Some((s, e)) = parse_range(&req, pay.len()) {
            let cr = format!("bytes {s}-{e}/{}", pay.len());
            (206, &pay[s..=e], hdr("Content-Range", cr))
        } else {
            (200, pay, hdr("Accept-Ranges", "bytes"))
        };
        let hs = vec![hdr("ETag", "\"v1\""), extra];
        let r = Response::new(code.into(), hs, Cursor::new(sl), Some(sl.len()), None)
            .with_chunked_threshold(usize::MAX);
        let cap = if head { 0 } else { sl.len().min(4 << 20) } + 512;
        let mut w = BufWriter::with_capacity(cap, req.into_writer());
        let ok = r.raw_print(&mut w, ver, &[], head, None);
        let _ = ok.and_then(|()| w.flush());
    }
}

pub fn run_bench(cfg: &BenchConfig) -> Result<BenchReport> {
    if cfg.iterations == 0 {
        return Err(TransferError::InvalidConfig("iterations >= 1".into()));
    }
    let wd = cfg.work_dir.as_deref();
    let root = wd.map_or_else(TempDir::new, TempDir::new_in);
    let root = root.map_err(|e| io_err("bench tmp", e))?;
    let (sn, ln, lsz, hsz, tsz) = match cfg.quick {
        true => (64, 2, 4 << 20, 4 << 20, 4 << 20),
        false => (2_000, 4, 64 << 20, 64 << 20, 16 << 20),
    };
    let eng = TransportEngine::new(cfg.transport.clone(), None)?;
    let tx = Arc::new(PathTransform::from_template(DEFAULT_TEMPLATE)?);
    let r = Runner {
        root: root.path(),
        tx,
        iters: cfg.iterations,
    };
    let small = fixture(&root.path().join("s"), sn, 4096, 0x9e37_79b9_7f4a_7c15)?;
    let large = fixture(&root.path().join("l"), ln, lsz, 0x243f_6a88_85a3_08d3)?;
    let throt = fixture(&root.path().join("t"), 1, tsz, 0x6a09_e667_f3bc_c908)?;
    let (sb, lb) = ((sn, (sn * 4096) as u64), (ln, (ln * lsz) as u64));
    let hb = (1, hsz as u64);
    let mut cases = vec![
        r.run(&eng, "small_1to1", &small, 1, sb, None)?,
        r.run(&eng, "large_1to1", &large, 1, lb, None)?,
        r.run(&eng, "large_1to2", &large, 2, lb, None)?,
    ];
    for (nm, pr) in [
        ("preset_quiet", ResourcePreset::Quiet),
        ("preset_balanced", ResourcePreset::Balanced),
        ("preset_ludicrous", ResourcePreset::Ludicrous),
    ] {
        let pe = TransportEngine::new(pr.config(), None)?;
        cases.push(r.run(&pe, nm, &large, 1, lb, None)?);
    }
    let mk = |mbps, thr| {
        let mut t = cfg.transport.clone();
        (t.max_mbps, t.stripe_threshold_bytes, t.fast_copy) = (mbps, thr, FastCopyMode::Auto);
        TransportEngine::new(t, None)
    };
    let t_mbps = cfg.transport.max_mbps.unwrap_or(50);
    let te = mk(Some(t_mbps), cfg.transport.stripe_threshold_bytes)?;
    cases.push(r.run(&te, "throttle", &throt, 1, (1, tsz as u64), Some(t_mbps))?);
    let pay = pattern(hsz, 0x1319_8a2e_0370_7344);
    let srv = Server::http("127.0.0.1:0").map_err(|e| TransferError::Io(e.to_string(), false))?;
    let url = format!("http://{}", srv.server_addr().to_ip().unwrap());
    let entry = EntryMeta {
        key: "blob.dng".into(),
        size_bytes: Some(hsz as u64),
        etag: Some("\"v1\"".into()),
        ..Default::default()
    };
    let (list, stop) = (
        serde_json::to_vec(&[entry]).unwrap(),
        CancellationToken::new(),
    );
    let ep = HttpEndpoint::new(EndpointUri::parse(&url)?, HttpConfig::default())?;
    let ep: Arc<dyn SourceEndpoint> = Arc::new(ep);
    let hs_eng = mk(cfg.transport.max_mbps, u64::MAX)?;
    let hp_eng = mk(
        cfg.transport.max_mbps,
        cfg.transport.stripe_threshold_bytes.min(hsz as u64),
    )?;
    let hres = thread::scope(|sc| {
        (0..HTTP_WORKERS).for_each(|_| drop(sc.spawn(|| serve(&srv, &pay, &list, &stop))));
        let a = r.run(&hs_eng, "http_1to1", &ep, 1, hb, None);
        let b = r.run(&hp_eng, "http_striped", &ep, 1, hb, None);
        stop.cancel();
        (0..HTTP_WORKERS).for_each(|_| srv.unblock());
        Ok::<_, TransferError>((a?, b?))
    })?;
    cases.extend([hres.0, hres.1]);
    Ok(BenchReport {
        preset: cfg.transport.preset,
        threads: eng.threads(),
        chunk_size: cfg.transport.chunk_size,
        max_ram_bytes: cfg.transport.max_ram_bytes,
        iterations: cfg.iterations,
        quick: cfg.quick,
        cases,
    })
}
