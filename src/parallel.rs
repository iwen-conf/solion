//! Zero-idle-wakeup `Condvar`-parked row-band thread pool for dual/quad-core SoCs (e.g. T113).
//!
//! Engages worker threads only when a raster or diff-copy region meets [`MIN_PARALLEL_PIXELS`]
//! (`98,304` px, ~16% of `1024x600`). Small HUD updates stay inline with zero thread wakeups.
//! When `SOLION_THREADS=1`, zero background threads are spawned.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

/// Minimum pixel count required before fanning work out across row bands (`98,304` px).
pub const MIN_PARALLEL_PIXELS: usize = 98_304;

type BandTask = *const (dyn Fn(usize, usize) + Sync);

struct SendTask(BandTask);
// SAFETY: `par_for_row_bands` blocks until every worker finishes reading `task` before returning
// from the caller's stack frame, and the closure itself is `Sync` (disjoint `&mut` slices via raw
// base pointers or read-only shared references).
unsafe impl Send for SendTask {}
unsafe impl Sync for SendTask {}

struct PoolState {
    generation: u64,
    remaining: usize,
    total_rows: usize,
    band_rows: usize,
    workers: usize,
    task: Option<SendTask>,
    shutdown: bool,
}

struct PoolInner {
    state: Mutex<PoolState>,
    work_cv: Condvar,
    done_cv: Condvar,
}

struct RasterPool {
    inner: Arc<PoolInner>,
    workers: usize,
    _handles: Vec<JoinHandle<()>>,
}

impl RasterPool {
    fn new(total_threads: usize) -> Self {
        let extra = total_threads.saturating_sub(1);
        let inner = Arc::new(PoolInner {
            state: Mutex::new(PoolState {
                generation: 0,
                remaining: 0,
                total_rows: 0,
                band_rows: 0,
                workers: total_threads,
                task: None,
                shutdown: false,
            }),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
        });
        let mut handles = Vec::with_capacity(extra);
        for id in 1..=extra {
            let shared = inner.clone();
            let spawned = thread::Builder::new()
                .name(format!("solion-raster-{id}"))
                .spawn(move || worker_loop(id, shared));
            if let Ok(h) = spawned {
                handles.push(h);
            }
        }
        let actual_total = handles.len() + 1;
        if let Ok(mut st) = inner.state.lock() {
            st.workers = actual_total;
        }
        Self {
            inner,
            workers: actual_total,
            _handles: handles,
        }
    }

    fn execute(&self, rows: usize, task: &(dyn Fn(usize, usize) + Sync)) {
        if rows <= 1 || self.workers <= 1 {
            task(0, rows);
            return;
        }
        let active_workers = self.workers.min(rows);
        let band_rows = rows.div_ceil(active_workers);
        // SAFETY: `task` outlives this call because we wait on `done_cv` until `remaining == 0`
        // before clearing `st.task` and returning.
        let erased: BandTask = unsafe {
            core::mem::transmute::<*const (dyn Fn(usize, usize) + Sync), BandTask>(task as *const _)
        };
        let generation = {
            let Ok(mut st) = self.inner.state.lock() else {
                task(0, rows);
                return;
            };
            st.total_rows = rows;
            st.band_rows = band_rows;
            st.workers = active_workers;
            st.task = Some(SendTask(erased));
            st.remaining = active_workers.saturating_sub(1);
            st.generation = st.generation.wrapping_add(1);
            let epoch = st.generation;
            self.inner.work_cv.notify_all();
            epoch
        };
        // Worker 0 executes band 0 inline on the calling thread; always wait for workers & clear
        // `st.task` before resuming unwind so `SendTask` never dangles on the caller stack.
        let end0 = band_rows.min(rows);
        let caller_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if end0 > 0 {
                task(0, end0);
            }
        }));
        if let Ok(mut st) = self.inner.state.lock() {
            while st.remaining > 0 && st.generation == generation {
                st = match self.inner.done_cv.wait(st) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
            }
            st.task = None;
        }
        if let Err(payload) = caller_res {
            std::panic::resume_unwind(payload);
        }
    }
}

impl Drop for RasterPool {
    fn drop(&mut self) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.shutdown = true;
            self.inner.work_cv.notify_all();
        }
    }
}

fn worker_loop(id: usize, inner: Arc<PoolInner>) {
    let mut seen_gen = 0u64;
    loop {
        let (epoch, start, end, task_ptr) = {
            let mut st = match inner.state.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            while !st.shutdown && st.generation == seen_gen {
                st = match inner.work_cv.wait(st) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
            }
            if st.shutdown {
                return;
            }
            let epoch = st.generation;
            let active = st.workers;
            let band = st.band_rows;
            let total = st.total_rows;
            let task = st.task.as_ref().map(|t| t.0);
            seen_gen = epoch;
            if id >= active {
                continue;
            }
            let s = (id * band).min(total);
            let e = ((id + 1) * band).min(total);
            (epoch, s, e, task)
        };
        if let Some(ptr) = task_ptr
            && start < end
        {
            // SAFETY: Caller keeps the closure alive until `done_cv` observes `remaining == 0`.
            // Catch panics so `st.remaining` still decrements instead of deadlocking the caller.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                (*ptr)(start, end)
            }));
        }
        let mut st = match inner.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if st.generation == epoch && st.remaining > 0 {
            st.remaining -= 1;
            if st.remaining == 0 {
                inner.done_cv.notify_one();
            }
        }
    }
}

static CONFIGURED_THREADS: OnceLock<usize> = OnceLock::new();
static POOL: OnceLock<RasterPool> = OnceLock::new();
static PARALLEL_JOBS: AtomicU64 = AtomicU64::new(0);
static INLINE_MUTEX: AtomicBool = AtomicBool::new(false);
static ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

fn resolve_thread_count() -> usize {
    *CONFIGURED_THREADS.get_or_init(|| {
        if let Ok(raw) = std::env::var("SOLION_THREADS")
            && let Ok(n) = raw.trim().parse::<usize>()
            && n > 0
        {
            return n.clamp(1, 8);
        }
        thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 4)
    })
}

/// Returns the configured worker count (including the calling thread; `1` means zero spawned threads).
pub fn worker_count() -> usize {
    let cached = ACTIVE_WORKERS.load(Ordering::Relaxed);
    if cached > 0 {
        return cached;
    }
    let n = resolve_thread_count();
    if n == 1 {
        ACTIVE_WORKERS.store(1, Ordering::Relaxed);
    }
    n
}

/// Returns how many times work was dispatched across the row-band thread pool.
pub fn parallel_job_count() -> u64 {
    PARALLEL_JOBS.load(Ordering::Relaxed)
}

struct InlineGuard;

impl Drop for InlineGuard {
    fn drop(&mut self) {
        INLINE_MUTEX.store(false, Ordering::Release);
    }
}

/// Splits `rows` into disjoint `[start, end)` bands and executes `f(band_idx, start, end)`.
/// Runs inline with zero thread wakeups when `total_pixels < MIN_PARALLEL_PIXELS`, `worker_count() == 1`,
/// or a nested call is already running on the pool.
pub fn par_for_row_bands<F>(rows: usize, total_pixels: usize, f: F)
where
    F: Fn(usize, usize, usize) + Sync,
{
    let workers = resolve_thread_count();
    if rows <= 1
        || workers <= 1
        || total_pixels < MIN_PARALLEL_PIXELS
        || INLINE_MUTEX
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
    {
        f(0, 0, rows);
        return;
    }
    let _guard = InlineGuard;
    let pool = POOL.get_or_init(|| {
        let p = RasterPool::new(workers);
        ACTIVE_WORKERS.store(p.workers, Ordering::Relaxed);
        p
    });
    if pool.workers <= 1 {
        f(0, 0, rows);
        return;
    }
    PARALLEL_JOBS.fetch_add(1, Ordering::Relaxed);
    let band_rows = rows.div_ceil(pool.workers.min(rows));
    pool.execute(rows, &|start, end| {
        let band_idx = start / band_rows.max(1);
        f(band_idx, start, end);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_below_threshold_and_disjoint_bands_above_threshold() {
        let before = parallel_job_count();
        let mut small = vec![0u32; 64];
        let small_ptr = small.as_mut_ptr() as usize;
        par_for_row_bands(8, 64, |_, y0, y1| {
            let p = small_ptr as *mut u32;
            for y in y0..y1 {
                for x in 0..8 {
                    unsafe { p.add(y * 8 + x).write((y * 8 + x) as u32) };
                }
            }
        });
        assert_eq!(parallel_job_count(), before);
        assert_eq!(small[63], 63);

        // Exercise odd row count above MIN_PARALLEL_PIXELS.
        let (w, h) = (512usize, 257usize);
        let mut buf = vec![0u32; w * h];
        let ptr = buf.as_mut_ptr() as usize;
        par_for_row_bands(h, w * h, |_, y0, y1| {
            let p = ptr as *mut u32;
            for y in y0..y1 {
                let row = unsafe { core::slice::from_raw_parts_mut(p.add(y * w), w) };
                for (x, slot) in row.iter_mut().enumerate() {
                    *slot = (y as u32).wrapping_mul(1000).wrapping_add(x as u32);
                }
            }
        });
        if worker_count() > 1 {
            assert!(parallel_job_count() > before);
        }
        for y in [0usize, 1, 128, 255, 256] {
            for x in [0usize, 17, 511] {
                assert_eq!(buf[y * w + x], (y as u32) * 1000 + x as u32);
            }
        }
    }
}
