//! Opt-in Linux streaming read throughput and latency benchmark for helper mounts.
//!
//! Always run with `--release` (debug builds give meaningless numbers):
//!
//! ```sh
//! cargo test --release --locked --test raw_read_bench \
//!   --features=tokio-runtime,file-lock,unprivileged -- --ignored --nocapture
//! ```
//!
//! This prints measurements and asserts no performance thresholds.
#![cfg(all(
    target_os = "linux",
    feature = "tokio-runtime",
    not(feature = "async-io-runtime"),
    feature = "unprivileged"
))]

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::num::{NonZeroU16, NonZeroU32};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use bytes::Bytes;
use infinidysk_fuse::{FileType, MountOptions, Result, raw::prelude::*};
use tokio::runtime::Builder;

/// Linux `fuse_kernel.h` `FOPEN_DIRECT_IO`: bypasses page cache and readahead for QD=1 tests.
const FOPEN_DIRECT_IO: u32 = 1 << 0;

const ROOT_INO: u64 = 1;
const DIRECT_INO: u64 = 2;
const STREAM_INO_BASE: u64 = 100;

const FILE_SIZE: u64 = 256 * 1024 * 1024;
const STREAM_RUNS: usize = 3;
const QD1_CHUNK: usize = 128 * 1024;
const QD1_SAMPLES: usize = 2000;
const STAT_SAMPLES: usize = 2000;
const READY_TIMEOUT: Duration = Duration::from_secs(10);

struct BenchFs {
    ready_tx: Mutex<Option<mpsc::Sender<()>>>,
    chunk: Bytes,
    read_bytes: AtomicU64,
    read_calls: AtomicU64,
    lookups: AtomicU64,
}

impl BenchFs {
    fn new() -> (Arc<Self>, mpsc::Receiver<()>) {
        let (tx, rx) = mpsc::channel();
        let fs = Arc::new(Self {
            ready_tx: Mutex::new(Some(tx)),
            chunk: Bytes::from(vec![0x5Au8; 1024 * 1024]),
            read_bytes: AtomicU64::new(0),
            read_calls: AtomicU64::new(0),
            lookups: AtomicU64::new(0),
        });
        (fs, rx)
    }

    fn attr(ino: u64, kind: FileType, size: u64) -> FileAttr {
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: UNIX_EPOCH.into(),
            mtime: UNIX_EPOCH.into(),
            ctime: UNIX_EPOCH.into(),
            kind,
            perm: if kind == FileType::Directory {
                0o755
            } else {
                0o444
            },
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
            rdev: 0,
            blksize: 4096,
        }
    }
}

struct SharedBenchFs(Arc<BenchFs>);

impl Filesystem for SharedBenchFs {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        let mut init = ReplyInit::new(NonZeroU32::new(1024 * 1024).expect("1 MiB is non-zero"));
        init.max_background = NonZeroU16::new(64);
        init.congestion_threshold = NonZeroU16::new(48);
        Ok(init)
    }

    async fn ready(&self, _: Notify) {
        if let Some(tx) = self.0.ready_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }

    async fn destroy(&self, _: Request) {}

    #[cfg(feature = "file-lock")]
    async fn getlk(
        &self,
        _: Request,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u32,
        _: u32,
    ) -> Result<ReplyLock> {
        Err(libc::ENOSYS.into())
    }

    #[cfg(feature = "file-lock")]
    async fn setlk(
        &self,
        _: Request,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u32,
        _: u32,
        _: bool,
    ) -> Result<()> {
        Err(libc::ENOSYS.into())
    }

    async fn lookup(&self, _: Request, parent: u64, name: &OsStr) -> Result<ReplyEntry> {
        self.0.lookups.fetch_add(1, Ordering::Relaxed);
        if parent != ROOT_INO {
            return Err(libc::ENOENT.into());
        }
        let Some(name) = name.to_str() else {
            return Err(libc::ENOENT.into());
        };
        if name == "direct.bin" {
            return Ok(ReplyEntry::new(
                Duration::from_secs(60),
                Duration::from_secs(60),
                BenchFs::attr(DIRECT_INO, FileType::RegularFile, FILE_SIZE),
            ));
        }
        if let Some(id) = name.strip_prefix("stream-")
            && let Ok(index) = id.parse::<u64>()
        {
            return Ok(ReplyEntry::new(
                Duration::from_secs(60),
                Duration::from_secs(60),
                BenchFs::attr(STREAM_INO_BASE + index, FileType::RegularFile, FILE_SIZE),
            ));
        }
        Err(libc::ENOENT.into())
    }

    async fn getattr(&self, _: Request, ino: u64, _: Option<u64>, _: u32) -> Result<ReplyAttr> {
        let attr = match ino {
            ROOT_INO => BenchFs::attr(ROOT_INO, FileType::Directory, 0),
            DIRECT_INO => BenchFs::attr(DIRECT_INO, FileType::RegularFile, FILE_SIZE),
            n if n >= STREAM_INO_BASE => BenchFs::attr(n, FileType::RegularFile, FILE_SIZE),
            _ => return Err(libc::ENOENT.into()),
        };
        Ok(ReplyAttr {
            ttl: Duration::ZERO,
            attr,
        })
    }

    async fn open(&self, _: Request, ino: u64, _: u32) -> Result<ReplyOpen> {
        let flags = if ino == DIRECT_INO {
            FOPEN_DIRECT_IO
        } else {
            0
        };
        Ok(ReplyOpen { fh: ino, flags })
    }

    async fn read(&self, _: Request, _: u64, _: u64, offset: u64, size: u32) -> Result<ReplyData> {
        if offset >= FILE_SIZE {
            return Ok(ReplyData { data: Bytes::new() });
        }
        let remaining = (FILE_SIZE - offset) as usize;
        let len = (size as usize).min(remaining);
        let data = if len <= self.0.chunk.len() {
            self.0.chunk.slice(..len)
        } else {
            // Preserve the Filesystem::read contract on hosts whose page size allows reads > 1 MiB.
            Bytes::from(vec![0x5Au8; len])
        };
        self.0.read_bytes.fetch_add(len as u64, Ordering::Relaxed);
        self.0.read_calls.fetch_add(1, Ordering::Relaxed);
        Ok(ReplyData { data })
    }
}

/// Process CPU time (user + system) in seconds from `getrusage(RUSAGE_SELF)`.
fn process_cpu_secs() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` points to a valid `libc::rusage` buffer owned by this call.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    assert_eq!(rc, 0, "getrusage failed");
    // SAFETY: `getrusage` returned 0 and initialized `usage`.
    let usage = unsafe { usage.assume_init() };
    let user = usage.ru_utime.tv_sec as f64 + usage.ru_utime.tv_usec as f64 / 1e6;
    let sys = usage.ru_stime.tv_sec as f64 + usage.ru_stime.tv_usec as f64 / 1e6;
    user + sys
}

fn percentile(sorted: &[Duration], pct: f64) -> Duration {
    assert!(!sorted.is_empty());
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn median_f64(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

#[test]
#[ignore = "streaming read throughput benchmark; run with --release -- --ignored --nocapture"]
fn linux_helper_mount_read_benchmark() {
    if cfg!(debug_assertions) {
        eprintln!("WARNING: running in debug mode; pass --release for meaningful numbers.");
    }

    let runtime = Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_owned();
    let (fs, ready_rx) = BenchFs::new();

    let mut options = MountOptions::default();
    options
        .fs_name("infinidysk-read-bench")
        .custom_options("max_read=1048576");
    let mut handle = runtime
        .block_on(Session::new(options).mount_with_unprivileged(SharedBenchFs(fs.clone()), &root))
        .expect("explicitly requested benchmark requires working Linux FUSE");
    if let Err(err) = ready_rx.recv_timeout(READY_TIMEOUT) {
        let unmounted = runtime.block_on(tokio::time::timeout(READY_TIMEOUT, handle.unmount()));
        if !matches!(unmounted, Ok(Ok(()))) {
            let _ = std::process::Command::new("fusermount3")
                .args([
                    OsStr::new("-u"),
                    OsStr::new("-z"),
                    OsStr::new("--"),
                    root.as_os_str(),
                ])
                .status();
        }
        panic!("filesystem ready timed out: {err}");
    }

    let bench_root = root.clone();
    let bench_fs = fs.clone();
    let bench_result = thread::spawn(move || {
        eprintln!("\n=== infinidysk-fuse Linux helper-mount read benchmark ===");
        let mut next_stream_id = 0u64;

        for (label, chunk_size) in [("128 KiB", 128 * 1024), ("1 MiB", 1024 * 1024)] {
            let mut mib_per_sec = Vec::with_capacity(STREAM_RUNS);
            let mut cpu_per_gib = Vec::with_capacity(STREAM_RUNS);
            let mut buf = vec![0u8; chunk_size];

            for _ in 0..STREAM_RUNS {
                let path = bench_root.join(format!("stream-{next_stream_id}"));
                next_stream_id += 1;
                let mut file = File::open(&path).expect("open stream file");
                let served_before = bench_fs.read_bytes.load(Ordering::Relaxed);
                let cpu_before = process_cpu_secs();
                let start = Instant::now();

                let mut total = 0u64;
                loop {
                    let n = file.read(&mut buf).expect("read stream file");
                    if n == 0 {
                        break;
                    }
                    total += n as u64;
                }

                let elapsed = start.elapsed();
                let cpu_delta = process_cpu_secs() - cpu_before;
                let served = bench_fs.read_bytes.load(Ordering::Relaxed) - served_before;
                assert_eq!(total, FILE_SIZE, "short stream read");
                assert!(
                    served >= FILE_SIZE,
                    "expected all bytes from FUSE (served={served}, file={FILE_SIZE})"
                );

                let mib = total as f64 / (1024.0 * 1024.0);
                let gib = total as f64 / (1024.0 * 1024.0 * 1024.0);
                mib_per_sec.push(mib / elapsed.as_secs_f64());
                cpu_per_gib.push(cpu_delta / gib);
            }

            let med_mib = median_f64(&mut mib_per_sec);
            let med_cpu = median_f64(&mut cpu_per_gib);
            eprintln!(
                "streaming readahead ({label}, {STREAM_RUNS}x {} MiB): median {:.1} MiB/s | {:.3} CPU s/GiB | runs={:.1?}",
                FILE_SIZE / (1024 * 1024),
                med_mib,
                med_cpu,
                mib_per_sec,
            );
        }

        // QD=1 uncached read latency (FOPEN_DIRECT_IO bypasses page cache and readahead).
        let direct = File::open(bench_root.join("direct.bin")).expect("open direct.bin");
        let mut buf = vec![0u8; QD1_CHUNK];
        let mut qd1_latencies = Vec::with_capacity(QD1_SAMPLES);
        let calls_before = bench_fs.read_calls.load(Ordering::Relaxed);
        for i in 0..QD1_SAMPLES {
            let offset = ((i as u64) * (QD1_CHUNK as u64)) % (FILE_SIZE - QD1_CHUNK as u64);
            let start = Instant::now();
            direct.read_exact_at(&mut buf, offset).expect("pread");
            qd1_latencies.push(start.elapsed());
        }
        let calls = bench_fs.read_calls.load(Ordering::Relaxed) - calls_before;
        assert!(
            calls >= QD1_SAMPLES as u64,
            "direct reads did not all cross FUSE (calls={calls})"
        );
        qd1_latencies.sort_unstable();
        eprintln!(
            "QD=1 direct pread (128 KiB, {QD1_SAMPLES} ops): p50 {:.1} us | p99 {:.1} us",
            percentile(&qd1_latencies, 0.50).as_secs_f64() * 1e6,
            percentile(&qd1_latencies, 0.99).as_secs_f64() * 1e6,
        );

        // Uncached metadata round-trip latency (fresh ENOENT names, TTL=0).
        let mut stat_latencies = Vec::with_capacity(STAT_SAMPLES);
        let lookups_before = bench_fs.lookups.load(Ordering::Relaxed);
        for i in 0..STAT_SAMPLES {
            let path = bench_root.join(format!("stat-probe-{i}"));
            let start = Instant::now();
            let err = std::fs::metadata(&path).expect_err("probe misses");
            stat_latencies.push(start.elapsed());
            assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
        }
        let lookups = bench_fs.lookups.load(Ordering::Relaxed) - lookups_before;
        assert!(
            lookups >= STAT_SAMPLES as u64,
            "stat probes did not all cross FUSE (lookups={lookups})"
        );
        stat_latencies.sort_unstable();
        eprintln!(
            "metadata stat (uncached ENOENT, {STAT_SAMPLES} ops): p50 {:.1} us | p99 {:.1} us\n",
            percentile(&stat_latencies, 0.50).as_secs_f64() * 1e6,
            percentile(&stat_latencies, 0.99).as_secs_f64() * 1e6,
        );
    })
    .join();

    // Always unmount before `dir` drops so a benchmark panic does not delete a live mount.
    let unmount_result = runtime.block_on(handle.unmount());
    if let Err(payload) = bench_result {
        std::panic::resume_unwind(payload);
    }
    unmount_result.expect("unmount");
}
