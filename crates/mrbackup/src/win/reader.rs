//! Reads the used blocks of a volume (normally a VSS snapshot) with several I/Os
//! in flight, and hands each block to a sink on worker threads.

use anyhow::{Context, Result};
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_NO_BUFFERING, FILE_FLAGS_AND_ATTRIBUTES, ReadFile,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::Win32::System::Ioctl::{GET_LENGTH_INFORMATION, IOCTL_DISK_GET_LENGTH_INFO};

use super::{bitmap, exclude, human, ioctl_grow, open_device, read_struct};

pub struct Options {
    pub block_size: u64,
    pub read_size: u64,
    pub readers: usize,
    pub threads: usize,
    pub use_bitmap: bool,
    /// Skip the page, swap and hibernation files (stored as zeros).
    pub exclude_system_files: bool,
    pub limit: Option<u64>,
    /// Only read `[start, end)` of the device (raw disk ranges).
    pub start: u64,
    pub end: Option<u64>,
    /// Added to every offset handed to the sink (a partition's place on its disk).
    pub sink_offset: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            block_size: 1 << 20,
            read_size: 8 << 20,
            readers: 4,
            threads: std::thread::available_parallelism().map_or(4, |n| n.get()),
            use_bitmap: true,
            exclude_system_files: true,
            limit: None,
            start: 0,
            end: None,
            sink_offset: 0,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub volume_bytes: u64,
    pub cluster_size: Option<u64>,
    pub used_bytes: u64,
    pub excluded_bytes: u64,
    pub read_bytes: u64,
    pub block_size: u64,
    pub elapsed: Duration,
}

/// Called once per block, from several threads: `(offset, data)`.
pub type Sink<'a> = dyn Fn(u64, &[u8]) -> Result<()> + Sync + 'a;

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

struct Job {
    offset: u64,
    len: usize,
    buf: AlignedBuf,
}

/// A contiguous run of blocks handled together: read from disk, or all zeros.
#[derive(Debug, Clone, Copy)]
struct Range {
    offset: u64,
    len: u64,
    zero: bool,
}

fn plan(
    start: u64,
    volume_bytes: u64,
    alloc: Option<&bitmap::Allocation>,
    excluded: &[(u64, u64)],
    opts: &Options,
) -> (Vec<Range>, u64) {
    let bs = opts.block_size;
    let mut ranges: Vec<Range> = Vec::new();
    let mut total = 0u64;
    let mut off = start;
    while off < volume_bytes {
        let end = (off + bs).min(volume_bytes);
        if alloc.is_none_or(|a| a.any_used(off, end)) {
            let len = end - off;
            let zero = exclude::covers(excluded, off, end);
            match ranges.last_mut() {
                Some(r)
                    if r.zero == zero
                        && r.offset + r.len == off
                        && r.len + len <= opts.read_size =>
                {
                    r.len += len
                }
                _ => ranges.push(Range {
                    offset: off,
                    len,
                    zero,
                }),
            }
            if !zero {
                total += len;
            }
            if opts.limit.is_some_and(|l| total >= l) {
                break;
            }
        }
        off = end;
    }
    (ranges, total)
}

pub fn scan(device: &str, opts: &Options, sink: &Sink) -> Result<Stats> {
    let meta = open_device(device, FILE_FLAGS_AND_ATTRIBUTES(0))?;
    let len_info = ioctl_grow(&meta, IOCTL_DISK_GET_LENGTH_INFO, 64)?;
    let volume_bytes = unsafe { read_struct::<GET_LENGTH_INFORMATION>(&len_info, 0) }.Length as u64;

    let alloc = if opts.use_bitmap {
        match bitmap::read(&meta, device, volume_bytes)? {
            Ok(a) => Some(a),
            Err(why) => {
                eprintln!("Copying every sector: {why}");
                None
            }
        }
    } else {
        None
    };
    let block_size = alloc
        .as_ref()
        .map_or(opts.block_size, |a| opts.block_size.max(a.cluster_size));
    let opts = &Options {
        block_size,
        read_size: opts.read_size.max(block_size),
        limit: opts.limit,
        end: opts.end,
        ..*opts
    };
    let excluded = match &alloc {
        Some(a) if opts.exclude_system_files => exclude::ranges(device, a.base, a.cluster_size)?,
        _ => Vec::new(),
    };
    let readable = readable_end(device, volume_bytes)?;
    if readable < volume_bytes {
        eprintln!(
            "Note: the device reports {volume_bytes} bytes but can only be read up to {readable}; the last {} are left out",
            human(volume_bytes - readable)
        );
    }
    let stop = opts.end.map_or(readable, |e| e.min(readable));
    let (ranges, to_read) = plan(opts.start, stop, alloc.as_ref(), &excluded, opts);
    let used_bytes = alloc.as_ref().map_or(volume_bytes, |a| {
        a.used_bytes() + volume_bytes.saturating_sub(a.base + a.total_clusters * a.cluster_size)
    });
    match &alloc {
        Some(a) => eprintln!(
            "{}: {} in use of {} ({} B clusters); {} excluded (page/swap/hibernation files); reading {}",
            a.file_system,
            human(used_bytes),
            human(volume_bytes),
            a.cluster_size,
            human(exclude::total(&excluded)),
            human(to_read),
        ),
        None => eprintln!("Reading all {} sector by sector", human(to_read)),
    }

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
    let next = AtomicUsize::new(0);
    let done = AtomicU64::new(0);
    let abort = AtomicBool::new(false);
    let excluded = &excluded;
    let sink_offset = opts.sink_offset;

    let start = Instant::now();
    std::thread::scope(|s| -> Result<()> {
        let mut workers = Vec::new();
        for _ in 0..threads {
            let job_rx = Arc::clone(&job_rx);
            let free_tx = free_tx.clone();
            let abort = &abort;
            workers.push(s.spawn(move || -> Result<()> {
                let r = (|| -> Result<()> {
                    loop {
                        let job = { job_rx.lock().unwrap().recv() };
                        let Ok(mut job) = job else { return Ok(()) };
                        let (offset, len) = (job.offset, job.len);
                        let data = &mut job.buf.as_mut()[..len];
                        for (a, b) in exclude::overlaps(excluded, offset, offset + len as u64) {
                            data[(a - offset) as usize..(b - offset) as usize].fill(0);
                        }
                        for (i, chunk) in data.chunks(block_size as usize).enumerate() {
                            sink(sink_offset + offset + i as u64 * block_size, chunk)?;
                        }
                        let _ = free_tx.send(job.buf);
                    }
                })();
                if r.is_err() {
                    abort.store(true, Ordering::Relaxed);
                }
                r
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
                        let Ok(mut buf) = buf else { return Ok(()) }; // workers stopped
                        let len = r.len as usize;
                        if r.zero {
                            buf.as_mut()[..len].fill(0);
                        } else {
                            read_range(&dev, &mut buf.as_mut()[..len], r.offset)?;
                            done.fetch_add(r.len, Ordering::Relaxed);
                        }
                        if job_tx
                            .send(Job {
                                offset: r.offset,
                                len,
                                buf,
                            })
                            .is_err()
                        {
                            return Ok(()); // workers stopped; their error is reported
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
        eprintln!();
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
        first_err.map_or(Ok(()), Err)
    })?;

    Ok(Stats {
        volume_bytes,
        cluster_size: alloc.as_ref().map(|a| a.cluster_size),
        used_bytes,
        excluded_bytes: exclude::total(excluded),
        read_bytes: done.load(Ordering::Relaxed),
        block_size,
        elapsed: start.elapsed(),
    })
}

fn read_at(dev: &super::Handle, buf: &mut [u8], at: u64) -> windows::core::Result<u32> {
    let mut ov = OVERLAPPED::default();
    ov.Anonymous.Anonymous.Offset = at as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (at >> 32) as u32;
    let mut got = 0u32;
    unsafe { ReadFile(dev.0, Some(buf), Some(&mut got), Some(&mut ov)) }?;
    Ok(got)
}

/// Reads exactly `buf.len()` bytes at `offset`; anything less is an error.
fn read_range(dev: &super::Handle, buf: &mut [u8], offset: u64) -> Result<()> {
    let got = read_at(dev, buf, offset)
        .with_context(|| format!("read {} bytes at {offset}", buf.len()))?;
    if got as usize != buf.len() {
        anyhow::bail!("short read at {offset}: wanted {}, got {got}", buf.len());
    }
    Ok(())
}

/// Where the device really stops being readable. Some devices (notably shadow
/// copies of exFAT volumes) end a little before the length they report. Found
/// once, by binary search in 4 KiB steps, so that every later read failure is
/// a real error rather than something to paper over.
fn readable_end(device: &str, reported: u64) -> Result<u64> {
    const STEP: u64 = 4096;
    let dev = open_device(device, FILE_FLAG_NO_BUFFERING)?;
    let mut buf = AlignedBuf::new(STEP as usize);
    let mut ok =
        |sector: u64| read_at(&dev, buf.as_mut(), sector * STEP).is_ok_and(|n| n as u64 == STEP);
    let last = reported / STEP; // sectors [0, last) are candidates
    if last == 0 || ok(last - 1) {
        return Ok(reported);
    }
    let (mut lo, mut hi) = (0u64, last - 1); // invariant: lo readable (or 0), hi not
    if !ok(0) {
        anyhow::bail!("{device} cannot be read at all");
    }
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if ok(mid) { lo = mid } else { hi = mid }
    }
    Ok(hi * STEP)
}
