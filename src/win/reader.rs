//! Reads the used blocks of a volume (or snapshot) as fast as the disk allows,
//! hashing every block on worker threads the way the real pipeline will.

use anyhow::{Context, Result, bail};
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::os::windows::fs::FileExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_NO_BUFFERING, FILE_FLAGS_AND_ATTRIBUTES, ReadFile,
};
use windows::Win32::System::IO::{DeviceIoControl, OVERLAPPED};
use windows::Win32::System::Ioctl::{
    FSCTL_SET_SPARSE, GET_LENGTH_INFORMATION, IOCTL_DISK_GET_LENGTH_INFO,
};

use super::bitmap;
use super::{human, ioctl_grow, open_device, read_struct};

pub struct Options {
    pub block_size: u64,
    pub read_size: u64,
    pub threads: usize,
    pub readers: usize,
    pub use_bitmap: bool,
    pub out: Option<PathBuf>,
    pub manifest: Option<PathBuf>,
    pub limit: Option<u64>,
}

pub struct Stats {
    pub volume_bytes: u64,
    pub cluster_size: Option<u64>,
    pub used_bytes: u64,
    pub read_bytes: u64,
    pub blocks: u64,
    pub unique_blocks: u64,
    pub elapsed: Duration,
    pub digest: blake3::Hash,
}

/// Sector-aligned heap buffer, as FILE_FLAG_NO_BUFFERING requires.
struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
}

// The buffer is uniquely owned and moved between threads, never shared.
unsafe impl Send for AlignedBuf {}

impl AlignedBuf {
    const ALIGN: usize = 4096;
    fn new(len: usize) -> Self {
        let layout = Layout::from_size_align(len, Self::ALIGN).unwrap();
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).expect("out of memory");
        AlignedBuf { ptr, len }
    }
    fn as_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
    fn as_ref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe {
            dealloc(
                self.ptr.as_ptr(),
                Layout::from_size_align(self.len, Self::ALIGN).unwrap(),
            )
        }
    }
}

/// (offset, length, BLAKE3) for one block.
type BlockHash = (u64, u32, [u8; 32]);

struct Job {
    offset: u64,
    len: usize,
    buf: AlignedBuf,
}

/// A contiguous range of used blocks to read in one go.
struct Range {
    offset: u64,
    len: u64,
}

fn plan(
    volume_bytes: u64,
    alloc: Option<&bitmap::Allocation>,
    opts: &Options,
) -> (Vec<Range>, u64) {
    let bs = opts.block_size;
    let mut ranges: Vec<Range> = Vec::new();
    let mut total = 0u64;
    let mut off = 0u64;
    while off < volume_bytes {
        let end = (off + bs).min(volume_bytes);
        if alloc.is_none_or(|a| a.any_used(off, end)) {
            let len = end - off;
            match ranges.last_mut() {
                Some(r) if r.offset + r.len == off && r.len + len <= opts.read_size => r.len += len,
                _ => ranges.push(Range { offset: off, len }),
            }
            total += len;
            if opts.limit.is_some_and(|l| total >= l) {
                break;
            }
        }
        off = end;
    }
    (ranges, total)
}

fn create_sparse(path: &PathBuf, len: u64) -> Result<File> {
    let f = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut ret = 0u32;
    unsafe {
        DeviceIoControl(
            HANDLE(f.as_raw_handle()),
            FSCTL_SET_SPARSE,
            None,
            0,
            None,
            0,
            Some(&mut ret),
            None,
        )
    }
    .context("marking output file sparse")?;
    f.set_len(len)?;
    Ok(f)
}

pub fn run(device: &str, opts: &Options) -> Result<Stats> {
    let meta = open_device(device, FILE_FLAGS_AND_ATTRIBUTES(0))?;
    let len_info = ioctl_grow(&meta, IOCTL_DISK_GET_LENGTH_INFO, 64)?;
    let volume_bytes = unsafe { read_struct::<GET_LENGTH_INFORMATION>(&len_info, 0) }.Length as u64;

    let alloc = if opts.use_bitmap {
        bitmap::read(&meta)?
    } else {
        None
    };
    let mut opts_bs = opts.block_size;
    if let Some(a) = &alloc {
        opts_bs = opts_bs.max(a.cluster_size);
    }
    let opts = Options {
        block_size: opts_bs,
        read_size: opts.read_size.max(opts_bs),
        ..clone_opts(opts)
    };
    let (ranges, to_read) = plan(volume_bytes, alloc.as_ref(), &opts);
    let used_bytes = alloc.as_ref().map_or(volume_bytes, |a| a.used_bytes());
    match &alloc {
        Some(a) => eprintln!(
            "NTFS: {} clusters of {} B, {} in use; reading {} in {} ranges",
            a.total_clusters,
            a.cluster_size,
            human(used_bytes),
            human(to_read),
            ranges.len()
        ),
        None => eprintln!(
            "No NTFS bitmap: reading all {} sector by sector",
            human(to_read)
        ),
    }

    let out = match &opts.out {
        Some(p) => Some(Arc::new(create_sparse(p, volume_bytes)?)),
        None => None,
    };

    let threads = opts.threads.max(1);
    let readers = opts.readers.max(1);
    let pool_size = (threads + readers) * 2;
    let (free_tx, free_rx): (SyncSender<AlignedBuf>, Receiver<AlignedBuf>) =
        sync_channel(pool_size);
    for _ in 0..pool_size {
        free_tx
            .send(AlignedBuf::new(opts.read_size as usize))
            .unwrap();
    }
    let free_rx = Arc::new(Mutex::new(free_rx));
    let (job_tx, job_rx) = sync_channel::<Job>(pool_size);
    let job_rx = Arc::new(Mutex::new(job_rx));
    let results: Arc<Mutex<Vec<BlockHash>>> = Arc::new(Mutex::new(Vec::new()));
    let next = AtomicUsize::new(0);
    let done = AtomicU64::new(0);
    let abort = AtomicBool::new(false);

    let start = Instant::now();
    let read_result = std::thread::scope(|s| -> Result<u64> {
        let mut workers = Vec::new();
        for _ in 0..threads {
            let job_rx = Arc::clone(&job_rx);
            let free_tx = free_tx.clone();
            let results = Arc::clone(&results);
            let out = out.clone();
            let bs = opts.block_size as usize;
            workers.push(s.spawn(move || -> Result<()> {
                loop {
                    let job = { job_rx.lock().unwrap().recv() };
                    let Ok(job) = job else { return Ok(()) };
                    let data = &job.buf.as_ref()[..job.len];
                    let mut local = Vec::with_capacity(job.len / bs + 1);
                    for (i, chunk) in data.chunks(bs).enumerate() {
                        local.push((
                            job.offset + (i * bs) as u64,
                            chunk.len() as u32,
                            *blake3::hash(chunk).as_bytes(),
                        ));
                    }
                    if let Some(f) = &out {
                        f.seek_write(data, job.offset).context("writing image")?;
                    }
                    results.lock().unwrap().extend(local);
                    let _ = free_tx.send(job.buf);
                }
            }));
        }
        drop(free_tx);

        // Several readers keep more than one I/O in flight: NVMe drives only
        // reach full speed with a queue depth above 1.
        let mut reader_handles = Vec::new();
        for _ in 0..readers {
            let free_rx = Arc::clone(&free_rx);
            let job_tx = job_tx.clone();
            let (ranges, next, done, abort) = (&ranges, &next, &done, &abort);
            let dev = open_device(device, FILE_FLAG_NO_BUFFERING)?;
            reader_handles.push(s.spawn(move || -> Result<()> {
                let dev = dev; // capture the whole owned Handle, not just its raw field
                let result = (|| -> Result<()> {
                    loop {
                        if abort.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(r) = ranges.get(i) else {
                            return Ok(());
                        };
                        let buf = { free_rx.lock().unwrap().recv() };
                        let mut buf = buf.context("buffer pool closed (a worker failed)")?;
                        let len = r.len as usize;
                        let mut ov = OVERLAPPED::default();
                        ov.Anonymous.Anonymous.Offset = r.offset as u32;
                        ov.Anonymous.Anonymous.OffsetHigh = (r.offset >> 32) as u32;
                        let mut got = 0u32;
                        unsafe {
                            ReadFile(
                                dev.0,
                                Some(&mut buf.as_mut()[..len]),
                                Some(&mut got),
                                Some(&mut ov),
                            )
                        }
                        .with_context(|| format!("read {len} bytes at {}", r.offset))?;
                        if got as usize != len {
                            bail!("short read at {}: wanted {len}, got {got}", r.offset);
                        }
                        done.fetch_add(r.len, Ordering::Relaxed);
                        if job_tx
                            .send(Job {
                                offset: r.offset,
                                len,
                                buf,
                            })
                            .is_err()
                        {
                            bail!("worker pool closed (a worker failed)");
                        }
                    }
                })();
                if result.is_err() {
                    abort.store(true, Ordering::Relaxed);
                }
                result
            }));
        }
        drop(job_tx);

        let mut last = Instant::now();
        while !reader_handles.iter().all(|h| h.is_finished()) {
            std::thread::sleep(Duration::from_millis(100));
            if last.elapsed() >= Duration::from_secs(2) {
                let d = done.load(Ordering::Relaxed);
                let secs = start.elapsed().as_secs_f64();
                eprint!(
                    "\r  {:>5.1}%  {} of {}  {:.0} MB/s   ",
                    d as f64 * 100.0 / to_read.max(1) as f64,
                    human(d),
                    human(to_read),
                    d as f64 / secs / 1e6
                );
                last = Instant::now();
            }
        }
        let mut first_err = None;
        for h in reader_handles {
            if let Err(e) = h.join().expect("reader panicked") {
                first_err.get_or_insert(e);
            }
        }
        for w in workers {
            if let Err(e) = w.join().expect("worker panicked") {
                first_err.get_or_insert(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(done.load(Ordering::Relaxed)),
        }
    });
    let read_bytes = read_result?;
    let elapsed = start.elapsed();
    eprintln!();

    let mut entries = std::mem::take(&mut *results.lock().unwrap());
    entries.sort_unstable_by_key(|e| e.0);
    let mut hasher = blake3::Hasher::new();
    let mut unique = HashSet::with_capacity(entries.len());
    for (off, len, h) in &entries {
        hasher.update(&off.to_le_bytes());
        hasher.update(&len.to_le_bytes());
        hasher.update(h);
        unique.insert(*h);
    }
    if let Some(p) = &opts.manifest {
        let mut f = std::io::BufWriter::new(
            File::create(p).with_context(|| format!("creating {}", p.display()))?,
        );
        writeln!(f, "offset,length,blake3")?;
        for (off, len, h) in &entries {
            writeln!(f, "{off},{len},{}", blake3::Hash::from_bytes(*h).to_hex())?;
        }
    }

    Ok(Stats {
        volume_bytes,
        cluster_size: alloc.as_ref().map(|a| a.cluster_size),
        used_bytes,
        read_bytes,
        blocks: entries.len() as u64,
        unique_blocks: unique.len() as u64,
        elapsed,
        digest: hasher.finalize(),
    })
}

fn clone_opts(o: &Options) -> Options {
    Options {
        block_size: o.block_size,
        read_size: o.read_size,
        threads: o.threads,
        readers: o.readers,
        use_bitmap: o.use_bitmap,
        out: o.out.clone(),
        manifest: o.manifest.clone(),
        limit: o.limit,
    }
}
