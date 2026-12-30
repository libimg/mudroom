#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use mudroom_core::*;
use mudroom_transport::*;
use russh::keys::known_hosts::learn_known_hosts_path;
use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};
use russh::keys::ssh_key::{Cipher, Kdf, LineEnding, PrivateKey, PublicKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use russh_sftp::extensions::{self, FsyncExtension, HardlinkExtension, LimitsExtension};
use russh_sftp::protocol::{
    Attrs, Data, ExtendedReply, File as SftpFile, FileAttributes, Handle, Name, OpenFlags, Packet,
    Status, StatusCode, Version,
};
use smb_server::{Access, LocalFsBackend, Share, ShutdownHandle, SmbServer};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use walkdir::WalkDir;

const TEST_USER: &str = "alice";
const TEST_PASS: &str = "hunter2-nas-test";
const POSIX_RENAME_EXT: &str = "posix-rename@openssh.com";

fn make_key(seed_byte: u8) -> PrivateKey {
    let mut seed = [0u8; 32];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = seed_byte.wrapping_mul(31).wrapping_add(i as u8);
    }
    let kp = Ed25519Keypair::from_seed(&seed);
    PrivateKey::new(KeypairData::Ed25519(kp), "test").unwrap()
}

fn env_map<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |k| {
        pairs
            .iter()
            .find(|(ek, _)| *ek == k)
            .map(|(_, v)| (*v).to_owned())
    }
}

fn pattern_bytes(len: usize, salt: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ u64::from(salt);
    for chunk in out.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let b = x.to_le_bytes();
        chunk.copy_from_slice(&b[..chunk.len()]);
    }
    out
}

fn staging_files(root: &Path) -> Vec<PathBuf> {
    if !root.exists() {
        return Vec::new();
    }
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(std::result::Result::ok)
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(STAGING_PREFIX))
        })
        .map(|e| e.into_path())
        .collect()
}

fn test_rt() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

// ---------------------------------------------------------------------------
// Embedded pure-Rust SSH/SFTP loopback server (russh + russh-sftp)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SftpStats {
    fsyncs: AtomicUsize,
    posix_renames: AtomicUsize,
    max_read_req: AtomicUsize,
    max_write_req_plus_handle: AtomicUsize,
    read_offsets: Mutex<Vec<u64>>,
    fail_writes: AtomicBool,
    fail_renames: AtomicBool,
}

struct SftpServerOpts {
    root: PathBuf,
    user: String,
    password: String,
    allowed_key: PublicKey,
    advertise_posix_rename: bool,
    /// `(max_packet_len, max_read_len, max_write_len)` advertised by `limits@openssh.com`.
    limits: (u64, u64, u64),
    stats: Arc<SftpStats>,
}

struct SftpHarness {
    addr: SocketAddr,
    host_pub: PublicKey,
    user_key: PrivateKey,
    stats: Arc<SftpStats>,
    _rt: Runtime,
}

impl SftpHarness {
    fn start(root: &Path, advertise_posix_rename: bool) -> Self {
        Self::start_with_limits(
            root,
            advertise_posix_rename,
            (256 * 1024, 64 * 1024, 64 * 1024),
        )
    }

    fn start_with_limits(
        root: &Path,
        advertise_posix_rename: bool,
        limits: (u64, u64, u64),
    ) -> Self {
        let host_key = make_key(1);
        let host_pub = host_key.public_key().clone();
        let user_key = make_key(2);
        let stats = Arc::new(SftpStats::default());
        let opts = Arc::new(SftpServerOpts {
            root: root.to_path_buf(),
            user: TEST_USER.into(),
            password: TEST_PASS.into(),
            allowed_key: user_key.public_key().clone(),
            advertise_posix_rename,
            limits,
            stats: Arc::clone(&stats),
        });
        let rt = test_rt();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = Arc::new(russh::server::Config {
            auth_rejection_time: Duration::from_millis(10),
            auth_rejection_time_initial: Some(Duration::ZERO),
            keys: vec![host_key],
            nodelay: true,
            ..Default::default()
        });
        rt.spawn(async move {
            let mut srv = TestSshServer(opts);
            let _ = srv.run_on_socket(cfg, &listener).await;
        });
        Self {
            addr,
            host_pub,
            user_key,
            stats,
            _rt: rt,
        }
    }

    fn uri(&self, path: &str) -> EndpointUri {
        EndpointUri::parse(&format!(
            "sftp://{TEST_USER}@127.0.0.1:{}{path}",
            self.addr.port()
        ))
        .unwrap()
    }

    fn write_known_hosts(&self, path: &Path, key: &PublicKey) {
        learn_known_hosts_path("127.0.0.1", self.addr.port(), key, path).unwrap();
    }

    fn connect_pw(&self, path: &str, kh: &Path) -> SftpEndpoint {
        let cfg = SftpConfig {
            password_env: Some("SFTP_PW".into()),
            known_hosts_path: Some(kh.to_path_buf()),
            timeout_secs: 10,
            ..Default::default()
        };
        SftpEndpoint::with_env(self.uri(path), cfg, env_map(&[("SFTP_PW", TEST_PASS)])).unwrap()
    }
}

struct TestSshServer(Arc<SftpServerOpts>);
impl russh::server::Server for TestSshServer {
    type Handler = TestSshHandler;
    fn new_client(&mut self, _: Option<SocketAddr>) -> Self::Handler {
        TestSshHandler {
            opts: Arc::clone(&self.0),
            channels: HashMap::new(),
        }
    }
}

struct TestSshHandler {
    opts: Arc<SftpServerOpts>,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl russh::server::Handler for TestSshHandler {
    type Error = russh::Error;

    async fn auth_password(
        &mut self,
        user: &str,
        password: &str,
    ) -> std::result::Result<Auth, Self::Error> {
        if user == self.opts.user && password == self.opts.password {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> std::result::Result<Auth, Self::Error> {
        if user == self.opts.user && key.public_key.key_data() == self.opts.allowed_key.key_data() {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> std::result::Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> std::result::Result<(), Self::Error> {
        if name == "sftp"
            && let Some(ch) = self.channels.remove(&channel_id)
        {
            session.channel_success(channel_id)?;
            let handler = LocalSftpHandler {
                opts: Arc::clone(&self.opts),
                next_id: 1,
                files: HashMap::new(),
                dirs: HashMap::new(),
            };
            let pkt_cap = if self.opts.limits.0 == 0 {
                256 * 1024
            } else {
                self.opts.limits.0.min(256 * 1024) as u32
            };
            let scfg = russh_sftp::server::Config {
                max_client_packet_len: pkt_cap,
            };
            tokio::spawn(russh_sftp::server::run_with_config(
                ch.into_stream(),
                handler,
                scfg,
            ));
        } else {
            session.channel_failure(channel_id)?;
        }
        Ok(())
    }
}

struct LocalSftpHandler {
    opts: Arc<SftpServerOpts>,
    next_id: u64,
    files: HashMap<String, File>,
    dirs: HashMap<String, Vec<SftpFile>>,
}

impl LocalSftpHandler {
    fn resolve(&self, p: &str) -> std::result::Result<PathBuf, StatusCode> {
        let mut out = self.opts.root.clone();
        for seg in p.split('/').filter(|s| !s.is_empty()) {
            if seg == ".." || seg == "." {
                return Err(StatusCode::PermissionDenied);
            }
            out.push(seg);
        }
        Ok(out)
    }

    fn alloc(&mut self) -> String {
        let id = self.next_id;
        self.next_id += 1;
        format!("h{id}")
    }
}

fn ok_status(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "ok".into(),
        language_tag: "en".into(),
    }
}

fn map_io(e: std::io::Error) -> StatusCode {
    match e.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    }
}

impl russh_sftp::server::Handler for LocalSftpHandler {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> std::result::Result<Version, Self::Error> {
        let mut v = Version::new();
        v.extensions.insert(extensions::FSYNC.into(), "1".into());
        v.extensions.insert(extensions::LIMITS.into(), "1".into());
        if self.opts.advertise_posix_rename {
            v.extensions.insert(POSIX_RENAME_EXT.into(), "1".into());
        }
        Ok(v)
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> std::result::Result<Handle, Self::Error> {
        let path = self.resolve(&filename)?;
        let opts: fs::OpenOptions = pflags.into();
        let f = opts.open(path).map_err(map_io)?;
        let handle = self.alloc();
        self.files.insert(handle.clone(), f);
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: String) -> std::result::Result<Status, Self::Error> {
        if self.files.remove(&handle).is_some() || self.dirs.remove(&handle).is_some() {
            Ok(ok_status(id))
        } else {
            Err(StatusCode::Failure)
        }
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> std::result::Result<Data, Self::Error> {
        self.opts.stats.read_offsets.lock().unwrap().push(offset);
        self.opts
            .stats
            .max_read_req
            .fetch_max(len as usize, Ordering::Release);
        let f = self.files.get_mut(&handle).ok_or(StatusCode::Failure)?;
        f.seek(SeekFrom::Start(offset)).map_err(map_io)?;
        let mut buf = vec![0u8; len as usize];
        let n = f.read(&mut buf).map_err(map_io)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> std::result::Result<Status, Self::Error> {
        if self.opts.stats.fail_writes.load(Ordering::Acquire) {
            return Err(StatusCode::Failure);
        }
        self.opts
            .stats
            .max_write_req_plus_handle
            .fetch_max(data.len() + handle.len(), Ordering::Release);
        let f = self.files.get_mut(&handle).ok_or(StatusCode::Failure)?;
        f.seek(SeekFrom::Start(offset)).map_err(map_io)?;
        f.write_all(&data).map_err(map_io)?;
        Ok(ok_status(id))
    }

    async fn lstat(&mut self, id: u32, path: String) -> std::result::Result<Attrs, Self::Error> {
        let m = fs::symlink_metadata(self.resolve(&path)?).map_err(map_io)?;
        Ok(Attrs {
            id,
            attrs: FileAttributes::from(&m),
        })
    }

    async fn stat(&mut self, id: u32, path: String) -> std::result::Result<Attrs, Self::Error> {
        let m = fs::metadata(self.resolve(&path)?).map_err(map_io)?;
        Ok(Attrs {
            id,
            attrs: FileAttributes::from(&m),
        })
    }

    async fn fstat(&mut self, id: u32, handle: String) -> std::result::Result<Attrs, Self::Error> {
        let f = self.files.get(&handle).ok_or(StatusCode::Failure)?;
        let m = f.metadata().map_err(map_io)?;
        Ok(Attrs {
            id,
            attrs: FileAttributes::from(&m),
        })
    }

    async fn opendir(&mut self, id: u32, path: String) -> std::result::Result<Handle, Self::Error> {
        let p = self.resolve(&path)?;
        let mut items = vec![
            SftpFile::new(
                ".",
                FileAttributes::from(&fs::metadata(&p).map_err(map_io)?),
            ),
            SftpFile::new("..", FileAttributes::empty()),
        ];
        for ent in fs::read_dir(&p).map_err(map_io)? {
            let ent = ent.map_err(map_io)?;
            let name = ent.file_name().to_string_lossy().into_owned();
            let m = fs::symlink_metadata(ent.path()).map_err(map_io)?;
            items.push(SftpFile::new(name, FileAttributes::from(&m)));
        }
        let handle = self.alloc();
        self.dirs.insert(handle.clone(), items);
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> std::result::Result<Name, Self::Error> {
        let items = self.dirs.get_mut(&handle).ok_or(StatusCode::Failure)?;
        if items.is_empty() {
            return Err(StatusCode::Eof);
        }
        // Return in small batches of 2 to exercise multi-packet readdir pagination.
        let take = items.len().min(2);
        let files: Vec<_> = items.drain(..take).collect();
        Ok(Name { id, files })
    }

    async fn remove(
        &mut self,
        id: u32,
        filename: String,
    ) -> std::result::Result<Status, Self::Error> {
        fs::remove_file(self.resolve(&filename)?).map_err(map_io)?;
        Ok(ok_status(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _attrs: FileAttributes,
    ) -> std::result::Result<Status, Self::Error> {
        fs::create_dir(self.resolve(&path)?).map_err(map_io)?;
        Ok(ok_status(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> std::result::Result<Status, Self::Error> {
        if self.opts.stats.fail_renames.load(Ordering::Acquire) {
            return Err(StatusCode::Failure);
        }
        let (src, dst) = (self.resolve(&oldpath)?, self.resolve(&newpath)?);
        // SFTP v3 SSH_FXP_RENAME refuses to overwrite an existing destination.
        fs::hard_link(&src, &dst).map_err(map_io)?;
        fs::remove_file(&src).map_err(map_io)?;
        Ok(ok_status(id))
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> std::result::Result<Packet, Self::Error> {
        match request.as_str() {
            extensions::FSYNC => {
                let req: FsyncExtension = russh_sftp::de::from_bytes(&mut data.into())
                    .map_err(|_| StatusCode::BadMessage)?;
                let f = self.files.get(&req.handle).ok_or(StatusCode::Failure)?;
                f.sync_data().map_err(map_io)?;
                self.opts.stats.fsyncs.fetch_add(1, Ordering::Release);
                Ok(ok_status(id).into())
            }
            extensions::LIMITS => {
                let (max_packet_len, max_read_len, max_write_len) = self.opts.limits;
                let lim = LimitsExtension {
                    max_packet_len,
                    max_read_len,
                    max_write_len,
                    max_open_handles: 256,
                };
                let bytes = russh_sftp::ser::to_bytes(&lim).map_err(|_| StatusCode::Failure)?;
                Ok(ExtendedReply {
                    id,
                    data: bytes.to_vec(),
                }
                .into())
            }
            POSIX_RENAME_EXT if self.opts.advertise_posix_rename => {
                if self.opts.stats.fail_renames.load(Ordering::Acquire) {
                    return Err(StatusCode::Failure);
                }
                let req: HardlinkExtension = russh_sftp::de::from_bytes(&mut data.into())
                    .map_err(|_| StatusCode::BadMessage)?;
                let (src, dst) = (self.resolve(&req.oldpath)?, self.resolve(&req.newpath)?);
                fs::rename(src, dst).map_err(map_io)?;
                self.opts
                    .stats
                    .posix_renames
                    .fetch_add(1, Ordering::Release);
                Ok(ok_status(id).into())
            }
            _ => Err(StatusCode::OpUnsupported),
        }
    }
}

// ---------------------------------------------------------------------------
// Embedded pure-Rust SMB2/3 loopback server (smb-server)
// ---------------------------------------------------------------------------

struct SmbHarness {
    addr: SocketAddr,
    shutdown: ShutdownHandle,
    _rt: Runtime,
}

impl SmbHarness {
    fn start(rw_root: &Path, ro_root: &Path) -> Self {
        let rt = test_rt();
        let rw = LocalFsBackend::new(rw_root).unwrap();
        let ro = LocalFsBackend::new(ro_root).unwrap();
        let server = SmbServer::builder()
            .listen("127.0.0.1:0".parse().unwrap())
            .user(TEST_USER, TEST_PASS)
            .share(
                Share::new("photos", rw)
                    .user(TEST_USER, Access::ReadWrite)
                    .leases(false),
            )
            .share(
                Share::new("readonly", ro)
                    .user(TEST_USER, Access::Read)
                    .leases(false),
            )
            .max_read_size(128 * 1024)
            .max_write_size(128 * 1024)
            .build()
            .unwrap();
        let addr = rt.block_on(server.bind()).unwrap();
        let shutdown = server.shutdown_handle();
        rt.spawn(async move {
            let _ = server.serve().await;
        });
        Self {
            addr,
            shutdown,
            _rt: rt,
        }
    }

    fn uri(&self, share_and_path: &str) -> EndpointUri {
        EndpointUri::parse(&format!(
            "smb://{TEST_USER}@127.0.0.1:{}/{share_and_path}",
            self.addr.port()
        ))
        .unwrap()
    }

    fn connect(&self, share_and_path: &str) -> SmbEndpoint {
        let cfg = SmbConfig {
            password_env: Some("SMB_PW".into()),
            timeout_secs: 10,
            ..Default::default()
        };
        SmbEndpoint::with_env(
            self.uri(share_and_path),
            cfg,
            env_map(&[("SMB_PW", TEST_PASS)]),
        )
        .unwrap()
    }
}

impl Drop for SmbHarness {
    fn drop(&mut self) {
        self.shutdown.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Shared NAS contract & Watcher suites
// ---------------------------------------------------------------------------

fn run_nas_contract(
    src_dir: &Path,
    dst_dir: &Path,
    src: Arc<dyn SourceEndpoint>,
    dst_as_src: Arc<dyn SourceEndpoint>,
    dst: Arc<dyn DestEndpoint>,
    open_single: impl FnOnce(&str) -> (Arc<dyn SourceEndpoint>, Arc<dyn DestEndpoint>),
) {
    let big = pattern_bytes(1536 * 1024 + 137, 0x42);
    let small = b"small-photo-bytes".to_vec();
    fs::create_dir_all(src_dir.join("sub/deep")).unwrap();
    fs::create_dir_all(src_dir.join("empty")).unwrap();
    fs::write(src_dir.join("big.dng"), &big).unwrap();
    fs::write(src_dir.join("sub/deep/small.jpg"), &small).unwrap();
    fs::write(src_dir.join("zero.bin"), b"").unwrap();
    fs::write(src_dir.join(".mudroom-part-stale"), b"hidden").unwrap();

    // 1. list (sorted, skips staging files, handles empty subdirs) + synthetic ETag
    let ListingResult::Entries { entries, etag } = src.list(None).unwrap() else {
        panic!("expected entries");
    };
    let keys: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
    assert_eq!(keys, vec!["big.dng", "sub/deep/small.jpg", "zero.bin"]);
    assert_eq!(entries[0].size_bytes, Some(big.len() as u64));
    assert!(entries[0].mtime_ns.is_some());
    let etag = etag.expect("synthetic etag");
    assert_eq!(src.list(Some(&etag)).unwrap(), ListingResult::NotModified);

    // 2. stat (file, dir, missing)
    let st = src
        .stat(&RelPath::parse("big.dng").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(st.size_bytes, Some(big.len() as u64));
    assert_eq!(src.stat(&RelPath::parse("sub").unwrap()).unwrap(), None);
    assert_eq!(
        src.stat(&RelPath::parse("nope.dng").unwrap()).unwrap(),
        None
    );

    // 3. Single-file endpoint
    let (s_src, s_dst) = open_single("sub/deep/small.jpg");
    let ListingResult::Entries { entries: se, .. } = s_src.list(None).unwrap() else {
        panic!("expected single entry");
    };
    assert_eq!(se.len(), 1);
    assert_eq!(se[0].key, "small.jpg");
    let mut buf = Vec::new();
    s_src
        .open_stream(&RelPath::parse("small.jpg").unwrap())
        .unwrap()
        .reader
        .read_to_end(&mut buf)
        .unwrap();
    assert_eq!(buf, small);
    assert!(matches!(
        s_dst.open_staged(&RelPath::parse("x.jpg").unwrap()),
        Err(TransferError::InvalidConfig(_))
    ));

    // 4. Concurrent positional read_at on a single ByteSource + EOF edge
    let raw = src
        .open_random(&RelPath::parse("big.dng").unwrap())
        .unwrap();
    assert!(raw.is_seekable());
    assert_eq!(raw.len(), Some(big.len() as u64));
    let mut eof_buf = [0u8; 16];
    assert_eq!(raw.read_at(big.len() as u64, &mut eof_buf).unwrap(), 0);
    assert_eq!(raw.read_at(big.len() as u64 + 99, &mut eof_buf).unwrap(), 0);
    thread::scope(|sc| {
        let handles: Vec<_> = (0..8usize)
            .map(|tid| {
                let raw = Arc::clone(&raw);
                let big = &big;
                sc.spawn(move || {
                    for iter in 0..4usize {
                        let off = ((tid * 190_000) + iter * 17_321) % (big.len() - 1);
                        let want = 100_000usize;
                        let mut got = vec![0u8; want];
                        let n = raw.read_at(off as u64, &mut got).unwrap();
                        let exp = &big[off..(off + want).min(big.len())];
                        assert_eq!(&got[..n], exp, "tid={tid} iter={iter} off={off}");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    });
    drop(raw);

    // 5. TransportEngine StripedReader (1 -> 1 and 1 -> 2) + preview_remote
    let local_tmp = TempDir::new().unwrap();
    let local_dst = Arc::new(FileEndpoint::from_path(local_tmp.path().join("out")).unwrap());
    let tcfg = TransportConfig {
        threads: Some(4),
        chunk_size: 128 * 1024,
        stripe_threshold_bytes: 256 * 1024,
        source_concurrency: Some(4),
        ..Default::default()
    };
    let eng = TransportEngine::new(tcfg, None).unwrap();
    let prev = eng
        .preview_remote(Arc::clone(&src), RelPath::parse("big.dng").unwrap(), 4096)
        .unwrap();
    assert_eq!(prev.size_bytes, Some(big.len() as u64));
    assert_eq!(prev.probe_bytes_read, 4096);
    assert_eq!(prev.header_blake3_8, hash_bytes(&big[..4096]).short_hex_8());

    let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());
    let rep = eng
        .transfer_one(TransferRequest {
            source: Arc::clone(&src),
            destinations: vec![Arc::clone(&dst), local_dst.clone()],
            entry: entries[0].clone(),
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(rep.is_ok(), "{rep:?}");
    assert_eq!(rep.method, Some(TransferMethod::Striped));
    assert_eq!(rep.blake3, Some(hash_bytes(&big)));
    assert_eq!(fs::read(dst_dir.join("big.dng")).unwrap(), big);
    assert_eq!(fs::read(local_tmp.path().join("out/big.dng")).unwrap(), big);
    assert!(staging_files(dst_dir).is_empty());

    // 6. Staged visibility + abort / drop / SizeMismatch cleanup + cross-dir commit
    let hint = RelPath::parse("staged/item.bin").unwrap();
    let mut sink = dst.open_staged(&hint).unwrap();
    sink.write_chunk(b"partial").unwrap();
    assert_eq!(staging_files(dst_dir).len(), 1);
    let ListingResult::Entries { entries: de, .. } = dst_as_src.list(None).unwrap() else {
        panic!("expected entries");
    };
    assert!(de.iter().all(|e| !e.key.contains(STAGING_PREFIX)));
    sink.abort();
    assert!(staging_files(dst_dir).is_empty());

    {
        let mut dropped = dst.open_staged(&hint).unwrap();
        dropped.write_chunk(b"drop-me").unwrap();
        assert_eq!(staging_files(dst_dir).len(), 1);
    }
    assert!(staging_files(dst_dir).is_empty());

    let mut bad_len = dst.open_staged(&hint).unwrap();
    bad_len.write_chunk(b"abc").unwrap();
    assert!(matches!(
        bad_len.commit(&hint, 99, hash_bytes(b"abc"), CollisionPolicy::Fail),
        Err(TransferError::SizeMismatch(_))
    ));
    assert!(staging_files(dst_dir).is_empty());

    let final_key = RelPath::parse("moved/sub/item.bin").unwrap();
    let mut cross = dst.open_staged(&hint).unwrap();
    cross.write_chunk(b"v1-data").unwrap();
    cross.finish().unwrap();
    assert_eq!(
        cross
            .commit(&final_key, 7, hash_bytes(b"v1-data"), CollisionPolicy::Fail)
            .unwrap(),
        CommitOutcome::Committed(final_key.clone(), 7)
    );
    assert_eq!(
        fs::read(dst_dir.join("moved/sub/item.bin")).unwrap(),
        b"v1-data"
    );
    assert!(staging_files(dst_dir).is_empty());

    // 7. All 4 CollisionPolicy modes
    let put = |data: &[u8], col: CollisionPolicy| {
        let mut s = dst.open_staged(&final_key).unwrap();
        s.write_chunk(data).unwrap();
        s.finish().unwrap();
        s.commit(&final_key, data.len() as u64, hash_bytes(data), col)
    };
    assert!(matches!(
        put(b"v2-data", CollisionPolicy::Fail),
        Err(TransferError::Collision(_))
    ));
    assert_eq!(
        fs::read(dst_dir.join("moved/sub/item.bin")).unwrap(),
        b"v1-data"
    );
    assert!(staging_files(dst_dir).is_empty());

    assert_eq!(
        put(b"v1-data", CollisionPolicy::SkipIfSameHash).unwrap(),
        CommitOutcome::SkippedSameHash(final_key.clone())
    );
    assert!(staging_files(dst_dir).is_empty());

    assert!(matches!(
        put(b"v2-data", CollisionPolicy::SkipIfSameHash),
        Err(TransferError::Collision(_))
    ));
    assert!(staging_files(dst_dir).is_empty());

    assert_eq!(
        put(b"v2-data", CollisionPolicy::AutoSuffix).unwrap(),
        CommitOutcome::Committed(RelPath::parse("moved/sub/item_1.bin").unwrap(), 7)
    );
    assert_eq!(
        put(b"v3-data", CollisionPolicy::AutoSuffix).unwrap(),
        CommitOutcome::Committed(RelPath::parse("moved/sub/item_2.bin").unwrap(), 7)
    );
    assert_eq!(
        put(b"v4-overwritten", CollisionPolicy::Overwrite).unwrap(),
        CommitOutcome::Committed(final_key.clone(), 14)
    );
    assert_eq!(
        fs::read(dst_dir.join("moved/sub/item.bin")).unwrap(),
        b"v4-overwritten"
    );
    assert!(staging_files(dst_dir).is_empty());

    // 8. Zero-byte + Move removes source, and ETag changes after removal
    let mv = eng
        .transfer_one(TransferRequest {
            source: Arc::clone(&src),
            destinations: vec![Arc::clone(&dst)],
            entry: entries[2].clone(),
            transform: tx,
            mode: TransferMode::Move,
            sequence: 2,
            resume: false,
        })
        .unwrap();
    assert!(mv.is_ok() && mv.source_removed, "{mv:?}");
    assert!(!src_dir.join("zero.bin").exists());
    assert_eq!(fs::read(dst_dir.join("zero.bin")).unwrap(), b"");
    assert!(matches!(
        src.list(Some(&etag)).unwrap(),
        ListingResult::Entries { .. }
    ));
}

fn recv_event(h: &WatcherHandle, timeout: Duration) -> WatchEvent {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(e) = h.errors().try_recv() {
            panic!("unexpected watcher error: {e}");
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for watch event");
        if let Ok(ev) = h.events().recv_timeout(rem.min(Duration::from_millis(50))) {
            return ev;
        }
    }
}

fn run_watcher_contract(dir: &Path, src: Arc<dyn SourceEndpoint>) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("a.jpg"), b"one").unwrap();
    let db_dir = TempDir::new().unwrap();
    let store = SeenStore::open(db_dir.path().join("seen.db")).unwrap();
    let cfg = WatchConfig {
        quiescence: Duration::from_millis(80),
        poll_interval: Duration::from_millis(50),
        check_interval: Duration::from_millis(25),
        emit_initial: true,
        ..Default::default()
    };
    let h = Watcher::start_remote(Arc::clone(&src), cfg, store.clone()).unwrap();

    let ev = recv_event(&h, Duration::from_secs(5));
    assert_eq!(
        (ev.entry.key.as_str(), ev.kind),
        ("a.jpg", WatchEventKind::Created)
    );
    h.mark_seen(&ev.entry, None).unwrap();

    fs::write(dir.join("b.jpg"), b"two-bytes").unwrap();
    let ev = recv_event(&h, Duration::from_secs(5));
    assert_eq!(
        (ev.entry.key.as_str(), ev.kind),
        ("b.jpg", WatchEventKind::Created)
    );
    h.mark_seen(&ev.entry, None).unwrap();

    fs::write(dir.join("a.jpg"), b"one-modified-longer").unwrap();
    let ev = recv_event(&h, Duration::from_secs(5));
    assert_eq!(
        (ev.entry.key.as_str(), ev.kind),
        ("a.jpg", WatchEventKind::Modified)
    );
    assert_eq!(ev.entry.size_bytes, Some(19));
    h.mark_seen(&ev.entry, None).unwrap();

    fs::remove_file(dir.join("b.jpg")).unwrap();
    let ev = recv_event(&h, Duration::from_secs(5));
    assert_eq!(
        (ev.entry.key.as_str(), ev.kind),
        ("b.jpg", WatchEventKind::Removed)
    );
    h.mark_removed("b.jpg").unwrap();
    h.stop();

    // Restart with same SeenStore must not re-emit unchanged a.jpg.
    let h2 = Watcher::start_remote(src, cfg, store).unwrap();
    assert!(
        h2.events()
            .recv_timeout(Duration::from_millis(300))
            .is_err()
    );
    assert!(h2.errors().try_recv().is_err());
    h2.stop();
}

// ---------------------------------------------------------------------------
// SFTP tests
// ---------------------------------------------------------------------------

#[test]
fn sftp_host_key_and_auth_modes() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    let srv = SftpHarness::start(&root, true);
    let uri = srv.uri("/");
    let pw_env = env_map(&[("SFTP_PW", TEST_PASS)]);

    // Missing known_hosts -> fail closed, non-retryable.
    let missing_kh = tmp.path().join("missing_kh");
    let err = SftpEndpoint::with_env(
        uri.clone(),
        SftpConfig {
            password_env: Some("SFTP_PW".into()),
            known_hosts_path: Some(missing_kh),
            timeout_secs: 5,
            ..Default::default()
        },
        &pw_env,
    )
    .unwrap_err();
    assert!(
        !err.is_retryable() && err.to_string().contains("known_hosts"),
        "{err}"
    );

    // Empty known_hosts (unknown host key) -> fail closed, non-retryable.
    let empty_kh = tmp.path().join("empty_kh");
    fs::write(&empty_kh, "").unwrap();
    let err = SftpEndpoint::with_env(
        uri.clone(),
        SftpConfig {
            password_env: Some("SFTP_PW".into()),
            known_hosts_path: Some(empty_kh),
            timeout_secs: 5,
            ..Default::default()
        },
        &pw_env,
    )
    .unwrap_err();
    assert!(
        !err.is_retryable() && err.to_string().contains("untrusted"),
        "{err}"
    );

    // Mismatched host key -> fail closed, non-retryable.
    let bad_kh = tmp.path().join("bad_kh");
    srv.write_known_hosts(&bad_kh, make_key(99).public_key());
    let err = SftpEndpoint::with_env(
        uri.clone(),
        SftpConfig {
            password_env: Some("SFTP_PW".into()),
            known_hosts_path: Some(bad_kh),
            timeout_secs: 5,
            ..Default::default()
        },
        &pw_env,
    )
    .unwrap_err();
    assert!(
        !err.is_retryable() && err.to_string().contains("verification failed"),
        "{err}"
    );

    // Explicit insecure opt-in succeeds without known_hosts.
    let _ = SftpEndpoint::with_env(
        uri.clone(),
        SftpConfig {
            password_env: Some("SFTP_PW".into()),
            insecure_skip_host_key: true,
            timeout_secs: 5,
            ..Default::default()
        },
        &pw_env,
    )
    .unwrap();

    // Trusted known_hosts + password auth + Debug redaction.
    let good_kh = tmp.path().join("good_kh");
    srv.write_known_hosts(&good_kh, &srv.host_pub);
    let ep = srv.connect_pw("/", &good_kh);
    assert!(!format!("{ep:?}").contains(TEST_PASS));
    drop(ep);

    // Missing / empty password env -> InvalidConfig.
    for pairs in [&[][..], &[("SFTP_PW", "")][..]] {
        let err = SftpEndpoint::with_env(
            uri.clone(),
            SftpConfig {
                password_env: Some("SFTP_PW".into()),
                known_hosts_path: Some(good_kh.clone()),
                ..Default::default()
            },
            env_map(pairs),
        )
        .unwrap_err();
        assert!(matches!(err, TransferError::InvalidConfig(_)), "{err}");
    }

    // Wrong password -> fail closed, non-retryable, no leak.
    let err = SftpEndpoint::with_env(
        uri.clone(),
        SftpConfig {
            password_env: Some("SFTP_PW".into()),
            known_hosts_path: Some(good_kh.clone()),
            timeout_secs: 5,
            ..Default::default()
        },
        env_map(&[("SFTP_PW", "wrong-secret-pw")]),
    )
    .unwrap_err();
    assert!(
        !err.is_retryable() && !err.to_string().contains("wrong-secret-pw"),
        "{err}"
    );

    // Unencrypted SSH key auth (with USER fallback from env).
    let key_path = tmp.path().join("id_ed25519");
    fs::write(
        &key_path,
        srv.user_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    let no_user_uri =
        EndpointUri::parse(&format!("sftp://127.0.0.1:{}/", srv.addr.port())).unwrap();
    let _ = SftpEndpoint::with_env(
        no_user_uri,
        SftpConfig {
            key_path: Some(key_path),
            known_hosts_path: Some(good_kh.clone()),
            timeout_secs: 5,
            ..Default::default()
        },
        env_map(&[("USER", TEST_USER)]),
    )
    .unwrap();

    // Passphrase-encrypted SSH key auth.
    let enc_key = srv
        .user_key
        .encrypt_with(
            Cipher::Aes256Ctr,
            Kdf::Bcrypt {
                salt: vec![7u8; 16],
                rounds: 1,
            },
            0x1234_5678,
            "key-pass-123",
        )
        .unwrap();
    let enc_path = tmp.path().join("id_ed25519_enc");
    fs::write(
        &enc_path,
        enc_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    let enc_cfg = SftpConfig {
        key_path: Some(enc_path),
        key_passphrase_env: Some("KEY_PW".into()),
        known_hosts_path: Some(good_kh.clone()),
        timeout_secs: 5,
        ..Default::default()
    };
    let _ = SftpEndpoint::with_env(
        uri.clone(),
        enc_cfg.clone(),
        env_map(&[("KEY_PW", "key-pass-123")]),
    )
    .unwrap();
    assert!(matches!(
        SftpEndpoint::with_env(uri.clone(), enc_cfg, env_map(&[("KEY_PW", "nope")])),
        Err(TransferError::InvalidConfig(_))
    ));

    // SSH_AUTH_SOCK agent auth via embedded russh agent server.
    #[cfg(unix)]
    {
        use russh::keys::agent::client::AgentClient;
        let sock = tmp.path().join("agent.sock");
        let rt = test_rt();
        let listener = rt
            .block_on(async { tokio::net::UnixListener::bind(&sock) })
            .unwrap();
        rt.spawn(async move {
            let stream = futures_util::stream::unfold(listener, |l| async move {
                let res = l.accept().await.map(|(s, _)| s);
                Some((res, l))
            });
            let _ = russh::keys::agent::server::serve(Box::pin(stream), ()).await;
        });
        rt.block_on(async {
            let mut ac = AgentClient::connect_uds(&sock).await.unwrap();
            ac.add_identity(&srv.user_key, &[]).await.unwrap();
        });
        let sock_str = sock.to_str().unwrap();
        let _ = SftpEndpoint::with_env(
            uri.clone(),
            SftpConfig {
                known_hosts_path: Some(good_kh.clone()),
                timeout_secs: 5,
                ..Default::default()
            },
            env_map(&[("SSH_AUTH_SOCK", sock_str)]),
        )
        .unwrap();
        assert!(matches!(
            SftpEndpoint::with_env(
                uri,
                SftpConfig {
                    known_hosts_path: Some(good_kh),
                    use_agent: false,
                    ..Default::default()
                },
                env_map(&[("SSH_AUTH_SOCK", sock_str)]),
            ),
            Err(TransferError::InvalidConfig(_))
        ));
    }
}

#[test]
fn sftp_crud_striped_collision_faults_and_watcher() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    let src_dir = root.join("src");
    let dst_dir = root.join("dst");
    let watch_dir = root.join("watch");
    fs::create_dir_all(&src_dir).unwrap();

    let srv = SftpHarness::start(&root, true);
    let kh = tmp.path().join("kh");
    srv.write_known_hosts(&kh, &srv.host_pub);

    #[cfg(unix)]
    {
        fs::write(tmp.path().join("outside.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside.txt"), src_dir.join("escape.txt"))
            .unwrap();
    }

    let src = Arc::new(srv.connect_pw("/src", &kh));
    let dst = Arc::new(srv.connect_pw("/dst", &kh));

    #[cfg(unix)]
    assert!(matches!(
        SourceEndpoint::stat(&*src, &RelPath::parse("escape.txt").unwrap()),
        Err(TransferError::PathTraversal(_))
    ));

    run_nas_contract(
        &src_dir,
        &dst_dir,
        src.clone(),
        dst.clone(),
        dst.clone(),
        |rel| {
            let ep = Arc::new(srv.connect_pw(&format!("/src/{rel}"), &kh));
            (ep.clone(), ep)
        },
    );

    assert!(
        srv.stats.fsyncs.load(Ordering::Acquire) >= 1,
        "expected fsync@openssh.com"
    );
    assert!(
        srv.stats.posix_renames.load(Ordering::Acquire) >= 1,
        "expected posix-rename@openssh.com"
    );
    let offsets = srv.stats.read_offsets.lock().unwrap().clone();
    assert!(
        offsets.iter().any(|&o| o >= 128 * 1024),
        "expected positional reads: {offsets:?}"
    );

    // Mid-write and rename fault injection both clean up .mudroom-part-* + 1->N Move isolation.
    let local_src_dir = tmp.path().join("lsrc");
    let local_dst_dir = tmp.path().join("ldst");
    fs::create_dir_all(&local_src_dir).unwrap();
    fs::write(local_src_dir.join("iso.bin"), b"isolated-payload").unwrap();
    let lsrc = Arc::new(FileEndpoint::from_path(&local_src_dir).unwrap());
    let ldst = Arc::new(FileEndpoint::from_path(&local_dst_dir).unwrap());
    let store = SeenStore::open(tmp.path().join("iso.db")).unwrap();
    let eng = TransportEngine::new(TransportConfig::default(), Some(store)).unwrap();
    let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());
    let entry = SourceEndpoint::stat(&*lsrc, &RelPath::parse("iso.bin").unwrap())
        .unwrap()
        .unwrap();

    srv.stats.fail_writes.store(true, Ordering::Release);
    let rep = eng
        .transfer_one(TransferRequest {
            source: lsrc.clone(),
            destinations: vec![ldst.clone(), dst.clone()],
            entry: entry.clone(),
            transform: tx.clone(),
            mode: TransferMode::Move,
            sequence: 1,
            resume: true,
        })
        .unwrap();
    assert!(!rep.is_ok() && !rep.source_removed, "{rep:?}");
    assert_eq!(rep.destinations[0].status, TransferStatus::Committed);
    assert_eq!(rep.destinations[1].status, TransferStatus::Failed);
    assert!(local_src_dir.join("iso.bin").exists());
    assert!(staging_files(&dst_dir).is_empty());

    srv.stats.fail_writes.store(false, Ordering::Release);
    srv.stats.fail_renames.store(true, Ordering::Release);
    let rep2 = eng
        .transfer_one(TransferRequest {
            source: lsrc.clone(),
            destinations: vec![ldst.clone(), dst.clone()],
            entry: entry.clone(),
            transform: tx.clone(),
            mode: TransferMode::Move,
            sequence: 1,
            resume: true,
        })
        .unwrap();
    assert!(!rep2.is_ok() && !rep2.source_removed);
    assert_eq!(rep2.destinations[0].status, TransferStatus::Skipped);
    assert_eq!(rep2.destinations[1].status, TransferStatus::Failed);
    assert!(staging_files(&dst_dir).is_empty());

    srv.stats.fail_renames.store(false, Ordering::Release);
    let rep3 = eng
        .transfer_one(TransferRequest {
            source: lsrc,
            destinations: vec![ldst, dst],
            entry,
            transform: tx,
            mode: TransferMode::Move,
            sequence: 1,
            resume: true,
        })
        .unwrap();
    assert!(rep3.is_ok() && rep3.source_removed, "{rep3:?}");
    assert!(!local_src_dir.join("iso.bin").exists());
    assert_eq!(
        fs::read(dst_dir.join("iso.bin")).unwrap(),
        b"isolated-payload"
    );
    assert!(staging_files(&dst_dir).is_empty());

    // Server without posix-rename@openssh.com refuses non-atomic overwrite and keeps original.
    let no_pr = SftpHarness::start(&root, false);
    let kh2 = tmp.path().join("kh2");
    no_pr.write_known_hosts(&kh2, &no_pr.host_pub);
    let dst_no_pr = no_pr.connect_pw("/dst", &kh2);
    let k = RelPath::parse("iso.bin").unwrap();
    let mut s = dst_no_pr.open_staged(&k).unwrap();
    s.write_chunk(b"new").unwrap();
    s.finish().unwrap();
    assert!(matches!(
        s.commit(&k, 3, hash_bytes(b"new"), CollisionPolicy::Overwrite),
        Err(TransferError::Unsupported(_))
    ));
    assert_eq!(
        fs::read(dst_dir.join("iso.bin")).unwrap(),
        b"isolated-payload"
    );
    assert!(staging_files(&dst_dir).is_empty());

    // Watcher polling
    fs::create_dir_all(&watch_dir).unwrap();
    let watch_src = Arc::new(srv.connect_pw("/watch", &kh));
    run_watcher_contract(&watch_dir, watch_src);
}

// ---------------------------------------------------------------------------
// SMB2/3 tests
// ---------------------------------------------------------------------------

#[test]
fn smb_auth_and_encryption() {
    let tmp = TempDir::new().unwrap();
    let rw = tmp.path().join("rw");
    let ro = tmp.path().join("ro");
    fs::create_dir_all(&rw).unwrap();
    fs::create_dir_all(&ro).unwrap();
    let srv = SmbHarness::start(&rw, &ro);
    let uri = srv.uri("photos");

    // Missing password_env field, unset env, and empty env -> InvalidConfig.
    assert!(matches!(
        SmbEndpoint::with_env(uri.clone(), SmbConfig::default(), env_map(&[])),
        Err(TransferError::InvalidConfig(_))
    ));
    for pairs in [&[][..], &[("SMB_PW", "")][..]] {
        assert!(matches!(
            SmbEndpoint::with_env(
                uri.clone(),
                SmbConfig {
                    password_env: Some("SMB_PW".into()),
                    ..Default::default()
                },
                env_map(pairs),
            ),
            Err(TransferError::InvalidConfig(_))
        ));
    }

    // Wrong password -> fail closed, non-retryable, no leak.
    let err = SmbEndpoint::with_env(
        uri.clone(),
        SmbConfig {
            password_env: Some("SMB_PW".into()),
            timeout_secs: 5,
            ..Default::default()
        },
        env_map(&[("SMB_PW", "bad-smb-secret")]),
    )
    .unwrap_err();
    assert!(
        !err.is_retryable() && !err.to_string().contains("bad-smb-secret"),
        "{err}"
    );

    // Valid user + password + Debug redaction.
    let ep = srv.connect("photos");
    assert!(!format!("{ep:?}").contains(TEST_PASS));
    drop(ep);

    // Domain in URI (`smb://WORKGROUP;alice@host:port/photos`) and in SmbConfig.
    let dom_uri = EndpointUri::parse(&format!(
        "smb://WORKGROUP;{TEST_USER}@127.0.0.1:{}/photos",
        srv.addr.port()
    ))
    .unwrap();
    let _ = SmbEndpoint::with_env(
        dom_uri,
        SmbConfig {
            password_env: Some("SMB_PW".into()),
            timeout_secs: 5,
            ..Default::default()
        },
        env_map(&[("SMB_PW", TEST_PASS)]),
    )
    .unwrap();

    // SMB3 required encryption + config domain/user fallback.
    let bare_uri =
        EndpointUri::parse(&format!("smb://127.0.0.1:{}/photos", srv.addr.port())).unwrap();
    let enc_ep = SmbEndpoint::with_env(
        bare_uri,
        SmbConfig {
            domain: Some("WORKGROUP".into()),
            user: Some(TEST_USER.into()),
            password_env: Some("SMB_PW".into()),
            require_encryption: true,
            timeout_secs: 5,
            ..Default::default()
        },
        env_map(&[("SMB_PW", TEST_PASS)]),
    )
    .unwrap();
    assert!(matches!(
        enc_ep.list(None).unwrap(),
        ListingResult::Entries { .. }
    ));
}

#[test]
fn smb_crud_striped_collision_isolation_and_watcher() {
    let tmp = TempDir::new().unwrap();
    let rw = tmp.path().join("rw");
    let ro = tmp.path().join("ro");
    let src_dir = rw.join("src");
    let dst_dir = rw.join("dst");
    let watch_dir = rw.join("watch");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&ro).unwrap();

    let srv = SmbHarness::start(&rw, &ro);
    let src = Arc::new(srv.connect("photos/src"));
    let dst = Arc::new(srv.connect("photos/dst"));

    run_nas_contract(&src_dir, &dst_dir, src, dst.clone(), dst.clone(), |rel| {
        let ep = Arc::new(srv.connect(&format!("photos/src/{rel}")));
        (ep.clone(), ep)
    });

    // 1 -> N error isolation: rw share commits, readonly share fails, Move keeps source.
    let local_src_dir = tmp.path().join("lsrc");
    fs::create_dir_all(&local_src_dir).unwrap();
    fs::write(local_src_dir.join("iso.bin"), b"smb-isolated").unwrap();
    let lsrc = Arc::new(FileEndpoint::from_path(&local_src_dir).unwrap());
    let ro_dst = Arc::new(srv.connect("readonly"));
    let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
    let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());
    let entry = SourceEndpoint::stat(&*lsrc, &RelPath::parse("iso.bin").unwrap())
        .unwrap()
        .unwrap();
    let rep = eng
        .transfer_one(TransferRequest {
            source: lsrc,
            destinations: vec![dst, ro_dst],
            entry,
            transform: tx,
            mode: TransferMode::Move,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(!rep.is_ok() && !rep.source_removed, "{rep:?}");
    assert_eq!(rep.destinations[0].status, TransferStatus::Committed);
    assert_eq!(rep.destinations[1].status, TransferStatus::Failed);
    assert!(local_src_dir.join("iso.bin").exists());
    assert_eq!(fs::read(dst_dir.join("iso.bin")).unwrap(), b"smb-isolated");
    assert!(staging_files(&dst_dir).is_empty());
    assert!(staging_files(&ro).is_empty());

    // Watcher polling
    fs::create_dir_all(&watch_dir).unwrap();
    let watch_src = Arc::new(srv.connect("photos/watch"));
    run_watcher_contract(&watch_dir, watch_src);
}

#[test]
fn open_with_nas_reads_real_process_env() {
    if std::env::var("MUDROOM_NAS_ENV_CHILD").as_deref() == Ok("1") {
        let sftp_uri = EndpointUri::parse(&std::env::var("MUDROOM_NAS_SFTP_URI").unwrap()).unwrap();
        let smb_uri = EndpointUri::parse(&std::env::var("MUDROOM_NAS_SMB_URI").unwrap()).unwrap();
        let kh = PathBuf::from(std::env::var("MUDROOM_NAS_KH").unwrap());
        let nas = NasConfig {
            sftp: SftpConfig {
                password_env: Some("MUDROOM_NAS_SFTP_PW".into()),
                known_hosts_path: Some(kh),
                timeout_secs: 5,
                ..Default::default()
            },
            smb: SmbConfig {
                password_env: Some("MUDROOM_NAS_SMB_PW".into()),
                timeout_secs: 5,
                ..Default::default()
            },
        };
        let hc = HttpConfig::default();
        let src = open_source_with_nas(&sftp_uri, &hc, &nas).unwrap();
        let dst = open_dest_with_nas(&smb_uri, &hc, &nas).unwrap();
        let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
        let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());
        let rep = eng
            .transfer_batch(BatchTransferRequest {
                source: src,
                destinations: vec![dst],
                entries: None,
                transform: tx,
                mode: TransferMode::Copy,
                resume: false,
            })
            .unwrap();
        assert_eq!((rep.files_succeeded, rep.files_failed), (1, 0));
        return;
    }

    let tmp = TempDir::new().unwrap();
    let sftp_root = tmp.path().join("sftp");
    let smb_rw = tmp.path().join("smb_rw");
    let smb_ro = tmp.path().join("smb_ro");
    fs::create_dir_all(&sftp_root).unwrap();
    fs::create_dir_all(&smb_rw).unwrap();
    fs::create_dir_all(&smb_ro).unwrap();
    let payload = pattern_bytes(300_000, 0x99);
    fs::write(sftp_root.join("bridge.dng"), &payload).unwrap();

    let sftp = SftpHarness::start(&sftp_root, true);
    let kh = tmp.path().join("kh");
    sftp.write_known_hosts(&kh, &sftp.host_pub);
    let smb = SmbHarness::start(&smb_rw, &smb_ro);

    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "open_with_nas_reads_real_process_env"])
        .env("MUDROOM_NAS_ENV_CHILD", "1")
        .env("MUDROOM_NAS_SFTP_URI", sftp.uri("/").as_str())
        .env("MUDROOM_NAS_SMB_URI", smb.uri("photos").as_str())
        .env("MUDROOM_NAS_KH", &kh)
        .env("MUDROOM_NAS_SFTP_PW", TEST_PASS)
        .env("MUDROOM_NAS_SMB_PW", TEST_PASS)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(smb_rw.join("bridge.dng")).unwrap(), payload);
}

#[test]
fn sftp_packet_limits_respect_framing_overhead() {
    for (limits, size, pkt_cap) in [
        (
            (256 * 1024, 256 * 1024, 256 * 1024),
            512 * 1024 + 17,
            256 * 1024,
        ),
        (
            (1024 * 1024, 1024 * 1024, 1024 * 1024),
            512 * 1024 + 17,
            256 * 1024,
        ),
        ((4096, 0, 0), 64 * 1024 + 5, 4096),
    ] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("src")).unwrap();
        let data = pattern_bytes(size, 0x5A);
        fs::write(root.join("src/blob.bin"), &data).unwrap();

        let srv = SftpHarness::start_with_limits(&root, true, limits);
        let kh = tmp.path().join("kh");
        srv.write_known_hosts(&kh, &srv.host_pub);
        let src = Arc::new(srv.connect_pw("/src", &kh));
        let dst = Arc::new(srv.connect_pw("/dst", &kh));

        let tcfg = TransportConfig {
            threads: Some(2),
            chunk_size: 512 * 1024,
            stripe_threshold_bytes: 256 * 1024,
            ..Default::default()
        };
        let eng = TransportEngine::new(tcfg, None).unwrap();
        let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());
        let rep = eng
            .transfer_batch(BatchTransferRequest {
                source: src,
                destinations: vec![dst],
                entries: None,
                transform: tx,
                mode: TransferMode::Copy,
                resume: false,
            })
            .unwrap();
        assert_eq!(
            (rep.files_succeeded, rep.files_failed),
            (1, 0),
            "{limits:?}: {rep:?}"
        );
        assert_eq!(fs::read(root.join("dst/blob.bin")).unwrap(), data);
        let mr = srv.stats.max_read_req.load(Ordering::Acquire);
        let mw = srv.stats.max_write_req_plus_handle.load(Ordering::Acquire);
        assert_eq!(mr, pkt_cap - 13, "{limits:?}: max_read_req={mr}");
        assert_eq!(mw, pkt_cap - 25, "{limits:?}: max_write+handle={mw}");
    }
}

#[test]
fn nas_self_move_preserves_only_copy() {
    let tmp = TempDir::new().unwrap();
    let sftp_root = tmp.path().join("sftp");
    fs::create_dir_all(sftp_root.join("a+b")).unwrap();
    let payload = b"precious-only-copy";
    fs::write(sftp_root.join("a+b/keep.dng"), payload).unwrap();

    let sftp = SftpHarness::start(&sftp_root, true);
    let kh = tmp.path().join("kh");
    sftp.write_known_hosts(&kh, &sftp.host_pub);
    let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();

    let dst_uri =
        EndpointUri::parse(&format!("sftp://127.0.0.1:{}/a+b", sftp.addr.port())).unwrap();
    let sftp_dst = Arc::new(
        SftpEndpoint::with_env(
            dst_uri,
            SftpConfig {
                user: Some(TEST_USER.into()),
                password_env: Some("SFTP_PW".into()),
                known_hosts_path: Some(kh.clone()),
                timeout_secs: 5,
                ..Default::default()
            },
            env_map(&[("SFTP_PW", TEST_PASS)]),
        )
        .unwrap(),
    );

    // Dir URI with userinfo + percent-encoding diff, and single-file URI -> parent dir.
    for (src_path, col) in [
        ("/a%2Bb", CollisionPolicy::SkipIfSameHash),
        ("/a%2Bb", CollisionPolicy::Overwrite),
        ("/a%2Bb/keep.dng", CollisionPolicy::SkipIfSameHash),
    ] {
        let src = Arc::new(sftp.connect_pw(src_path, &kh));
        let entry = SourceEndpoint::stat(&*src, &RelPath::parse("keep.dng").unwrap())
            .unwrap()
            .unwrap();
        let tx = Arc::new(
            PathTransform::compile(PathTransformConfig {
                collision: col,
                ..Default::default()
            })
            .unwrap(),
        );
        let rep = eng
            .transfer_one(TransferRequest {
                source: src,
                destinations: vec![sftp_dst.clone()],
                entry,
                transform: tx,
                mode: TransferMode::Move,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert!(
            rep.is_ok() && !rep.source_removed,
            "{src_path} {col:?}: {rep:?}"
        );
        assert_eq!(fs::read(sftp_root.join("a+b/keep.dng")).unwrap(), payload);
    }

    // SMB self-Move: domain;user + uppercase share -> user + lowercase share.
    let rw = tmp.path().join("rw");
    let ro = tmp.path().join("ro");
    fs::create_dir_all(rw.join("dir")).unwrap();
    fs::create_dir_all(&ro).unwrap();
    fs::write(rw.join("dir/keep.dng"), payload).unwrap();
    let smb = SmbHarness::start(&rw, &ro);
    let smb_src_uri = EndpointUri::parse(&format!(
        "smb://WORKGROUP;{TEST_USER}@127.0.0.1:{}/PHOTOS/dir",
        smb.addr.port()
    ))
    .unwrap();
    let smb_src = Arc::new(
        SmbEndpoint::with_env(
            smb_src_uri,
            SmbConfig {
                password_env: Some("SMB_PW".into()),
                timeout_secs: 5,
                ..Default::default()
            },
            env_map(&[("SMB_PW", TEST_PASS)]),
        )
        .unwrap(),
    );
    let smb_dst = Arc::new(smb.connect("photos/dir"));
    let entry = SourceEndpoint::stat(&*smb_src, &RelPath::parse("keep.dng").unwrap())
        .unwrap()
        .unwrap();
    let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());
    let rep = eng
        .transfer_one(TransferRequest {
            source: smb_src,
            destinations: vec![smb_dst],
            entry,
            transform: tx,
            mode: TransferMode::Move,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(rep.is_ok() && !rep.source_removed, "{rep:?}");
    assert_eq!(fs::read(rw.join("dir/keep.dng")).unwrap(), payload);
    assert!(staging_files(&rw).is_empty());
}

#[test]
fn nas_probe_dir_single_and_missing() {
    let tmp = TempDir::new().unwrap();
    let sftp_root = tmp.path().join("sftp");
    fs::create_dir_all(sftp_root.join("dir")).unwrap();
    fs::write(sftp_root.join("dir/shot.dng"), b"raw").unwrap();

    let sftp = SftpHarness::start(&sftp_root, true);
    let kh = tmp.path().join("kh");
    sftp.write_known_hosts(&kh, &sftp.host_pub);

    sftp.connect_pw("/dir", &kh).probe().unwrap();
    sftp.connect_pw("/dir/shot.dng", &kh).probe().unwrap();
    assert!(sftp.connect_pw("/missing_dir", &kh).probe().is_err());

    let rw = tmp.path().join("rw");
    let ro = tmp.path().join("ro");
    fs::create_dir_all(rw.join("dir")).unwrap();
    fs::create_dir_all(&ro).unwrap();
    fs::write(rw.join("dir/shot.dng"), b"raw").unwrap();
    let smb = SmbHarness::start(&rw, &ro);

    smb.connect("photos/dir").probe().unwrap();
    smb.connect("photos/dir/shot.dng").probe().unwrap();
    assert!(smb.connect("photos/missing_dir").probe().is_err());
}
