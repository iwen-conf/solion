//! Decoupled async data pipeline for UI rendering:
//! - [`CoalescingWaker`]: single-edge `eventfd` wakeup coalescer (`1` syscall per frame burst).
//! - [`DataPipe`] (`PipeWriter` / `PipeReader`): wait-free 3-slot triple-buffer with exact
//!   deduplication (`publish_if_changed`) and off-screen page gating (`set_active`).
//! - [`async_request_channel`] / [`AsyncFetcher`]: non-blocking UI request -> background thread or
//!   Tokio/`Future` worker with automatic stale-request superseding.
//! - [`DataHub`]: multi-pipe coordinator drained on the UI thread with zero idle wakeups.

use std::cell::UnsafeCell;
use std::future::Future;
use std::os::fd::RawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread::JoinHandle;

const NEW_FLAG: u8 = 0x04;
const IDX_MASK: u8 = 0x03;

struct WakerInner {
    fd: RawFd,
    pending: AtomicBool,
    wake_writes: AtomicU64,
}

/// Thread-safe single-edge `eventfd` coalescing waker.
/// Multiple concurrent publishes before the UI drains emit at most one `write(event_fd)`.
#[derive(Clone)]
pub struct CoalescingWaker {
    inner: Arc<WakerInner>,
}

impl CoalescingWaker {
    /// Creates a waker bound to a borrowed `eventfd` (or `-1` for pure in-memory tests).
    pub fn from_raw_fd(fd: RawFd) -> Self {
        Self {
            inner: Arc::new(WakerInner {
                fd,
                pending: AtomicBool::new(false),
                wake_writes: AtomicU64::new(0),
            }),
        }
    }

    /// Creates a disconnected waker that only counts wakeups (useful for tests/headless workers).
    pub fn detached() -> Self {
        Self::from_raw_fd(-1)
    }

    /// Signals a wakeup unless one is already pending. Safe from any thread.
    pub fn wake(&self) {
        if self
            .inner
            .pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.inner.wake_writes.fetch_add(1, Ordering::Relaxed);
            if self.inner.fd >= 0 {
                let v: u64 = 1;
                let _ = unsafe { libc::write(self.inner.fd, (&v as *const u64).cast(), 8) };
            }
        }
    }

    /// Clears the pending edge. Call *before* polling pipes so concurrent updates re-arm it.
    pub fn mark_drained(&self) {
        self.inner.pending.store(false, Ordering::Release);
    }

    /// Returns whether a coalesced wakeup is currently pending.
    pub fn is_pending(&self) -> bool {
        self.inner.pending.load(Ordering::Acquire)
    }

    /// Returns total `eventfd` wakeup edges emitted since creation.
    pub fn wake_count(&self) -> u64 {
        self.inner.wake_writes.load(Ordering::Relaxed)
    }
}

struct TripleShared<T> {
    slots: [UnsafeCell<T>; 3],
    middle: AtomicU8,
    version: AtomicU64,
    last_read_ver: AtomicU64,
    active: AtomicBool,
    waker: Option<CoalescingWaker>,
}

// Sound: `write_idx` is owned exclusively by the single `PipeWriter`, `read_idx` exclusively by
// the single `PipeReader`, and `middle` transfers slot ownership atomically with `AcqRel`.
unsafe impl<T: Send> Send for TripleShared<T> {}
unsafe impl<T: Send> Sync for TripleShared<T> {}

/// Single-producer side of a wait-free 3-slot triple-buffer [`data_pipe`].
pub struct PipeWriter<T> {
    shared: Arc<TripleShared<T>>,
    write_idx: usize,
    last_eq: Option<T>,
}

/// Single-consumer wait-free side of a 3-slot triple-buffer [`data_pipe`].
pub struct PipeReader<T> {
    shared: Arc<TripleShared<T>>,
    read_idx: usize,
}

/// Convenience namespace bundling a [`PipeWriter`] and [`PipeReader`] pair.
pub struct DataPipe;

impl DataPipe {
    /// Creates a new wait-free 3-slot triple-buffer data pipe.
    pub fn pair<T: Clone + Send + 'static>(
        initial: T,
        waker: Option<CoalescingWaker>,
    ) -> (PipeWriter<T>, PipeReader<T>) {
        data_pipe(initial, waker)
    }
}

/// Creates a wait-free single-producer / single-consumer triple-buffer pipe.
pub fn data_pipe<T: Clone + Send + 'static>(
    initial: T,
    waker: Option<CoalescingWaker>,
) -> (PipeWriter<T>, PipeReader<T>) {
    let shared = Arc::new(TripleShared {
        slots: [
            UnsafeCell::new(initial.clone()),
            UnsafeCell::new(initial.clone()),
            UnsafeCell::new(initial),
        ],
        middle: AtomicU8::new(1),
        version: AtomicU64::new(0),
        last_read_ver: AtomicU64::new(0),
        active: AtomicBool::new(true),
        waker,
    });
    (
        PipeWriter {
            shared: shared.clone(),
            write_idx: 0,
            last_eq: None,
        },
        PipeReader {
            shared,
            read_idx: 2,
        },
    )
}

impl<T: Send + 'static> PipeWriter<T> {
    /// Publishes `value` immediately without blocking the writer or reader.
    pub fn publish(&mut self, value: T) -> u64 {
        self.last_eq = None;
        self.publish_inner(value)
    }

    /// Publishes `value` only when it differs from the last published value (`0` wakeups if equal).
    pub fn publish_if_changed(&mut self, value: T) -> bool
    where
        T: PartialEq + Clone,
    {
        if self.last_eq.as_ref().is_some_and(|prev| prev == &value) {
            return false;
        }
        self.last_eq = Some(value.clone());
        let _ = self.publish_inner(value);
        true
    }

    /// Updates the pipe's active state (`false` suppresses UI wakeups for hidden pages).
    pub fn is_active(&self) -> bool {
        self.shared.active.load(Ordering::Acquire)
    }

    fn publish_inner(&mut self, value: T) -> u64 {
        unsafe { *self.shared.slots[self.write_idx].get() = value };
        let prev = self
            .shared
            .middle
            .swap(self.write_idx as u8 | NEW_FLAG, Ordering::AcqRel);
        self.write_idx = (prev & IDX_MASK) as usize;
        let ver = self.shared.version.fetch_add(1, Ordering::Release) + 1;
        if self.shared.active.load(Ordering::Acquire)
            && let Some(ref w) = self.shared.waker
        {
            w.wake();
        }
        ver
    }
}

impl<T: Send + 'static> PipeReader<T> {
    /// Wait-free, allocation-free check for a newer snapshot.
    pub fn poll(&mut self) -> Option<&T> {
        if (self.shared.middle.load(Ordering::Acquire) & NEW_FLAG) == 0 {
            return None;
        }
        let prev = self
            .shared
            .middle
            .swap(self.read_idx as u8, Ordering::AcqRel);
        if (prev & NEW_FLAG) == 0 {
            return None;
        }
        self.read_idx = (prev & IDX_MASK) as usize;
        let ver = self.shared.version.load(Ordering::Acquire);
        self.shared.last_read_ver.store(ver, Ordering::Release);
        Some(unsafe { &*self.shared.slots[self.read_idx].get() })
    }

    /// Returns the most recently acquired snapshot on the UI thread without swapping.
    pub fn current(&self) -> &T {
        unsafe { &*self.shared.slots[self.read_idx].get() }
    }

    /// Polls for a newer snapshot and clones it if available.
    pub fn take_cloned(&mut self) -> Option<T>
    where
        T: Clone,
    {
        self.poll().cloned()
    }

    /// Enables or suppresses UI wakeups (e.g. when a tab/page enters or leaves screen).
    /// Reactivating a pipe with unseen updates triggers an immediate coalesced wakeup.
    pub fn set_active(&self, active: bool) {
        let was = self.shared.active.swap(active, Ordering::AcqRel);
        if active && !was {
            let ver = self.shared.version.load(Ordering::Acquire);
            let seen = self.shared.last_read_ver.load(Ordering::Acquire);
            if ver > seen
                && let Some(ref w) = self.shared.waker
            {
                w.wake();
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.shared.active.load(Ordering::Acquire)
    }

    pub fn has_update(&self) -> bool {
        (self.shared.middle.load(Ordering::Acquire) & NEW_FLAG) != 0
    }

    pub fn version(&self) -> u64 {
        self.shared.version.load(Ordering::Acquire)
    }
}

/// Latest response published by an [`AsyncFetcher`] or [`AsyncWorkerRx`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AsyncResult<Resp> {
    pub request_id: u64,
    pub payload: Option<Resp>,
}

struct ReqShared<Req> {
    slot: Mutex<ReqSlotState<Req>>,
    cv: Condvar,
    closed: AtomicBool,
    next_id: AtomicU64,
    latest_id: AtomicU64,
    superseded: AtomicU64,
}

struct ReqSlotState<Req> {
    pending: Option<(u64, Req)>,
    async_waker: Option<Waker>,
}

/// Non-blocking UI-side handle that submits requests and supersedes stale unconsumed ones.
pub struct FetcherClient<Req> {
    shared: Arc<ReqShared<Req>>,
}

impl<Req> Clone for FetcherClient<Req> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<Req> FetcherClient<Req> {
    /// Submits `req` without blocking. Any older unconsumed request is dropped & counted.
    pub fn request(&self, req: Req) -> u64 {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.shared.latest_id.store(id, Ordering::Release);
        let waker = match self.shared.slot.lock() {
            Ok(mut g) => {
                if g.pending.is_some() {
                    self.shared.superseded.fetch_add(1, Ordering::Relaxed);
                }
                g.pending = Some((id, req));
                g.async_waker.take()
            }
            Err(_) => None,
        };
        self.shared.cv.notify_one();
        if let Some(w) = waker {
            w.wake();
        }
        id
    }

    /// Closes the channel and wakes any waiting sync or async worker.
    pub fn close(&self) {
        self.shared.closed.store(true, Ordering::Release);
        let waker = self
            .shared
            .slot
            .lock()
            .ok()
            .and_then(|mut g| g.async_waker.take());
        self.shared.cv.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }

    pub fn latest_request_id(&self) -> u64 {
        self.shared.latest_id.load(Ordering::Acquire)
    }

    pub fn superseded_count(&self) -> u64 {
        self.shared.superseded.load(Ordering::Relaxed)
    }
}

/// Background worker receiver supporting both blocking threads and `async`/`await` (Tokio, etc.).
pub struct AsyncWorkerRx<Req, Resp> {
    shared: Arc<ReqShared<Req>>,
    resp_tx: PipeWriter<AsyncResult<Resp>>,
}

impl<Req, Resp: Clone + Send + 'static> AsyncWorkerRx<Req, Resp> {
    /// Blocks until the next latest request arrives, or returns `None` when closed.
    pub fn recv_blocking(&mut self) -> Option<(u64, Req)> {
        let mut g = self.shared.slot.lock().ok()?;
        loop {
            if let Some(item) = g.pending.take() {
                return Some(item);
            }
            if self.shared.closed.load(Ordering::Acquire) {
                return None;
            }
            g = self.shared.cv.wait(g).ok()?;
        }
    }

    /// Zero-dependency `Future` returning the next latest request for Tokio or any async runtime.
    pub fn next_request(&mut self) -> NextRequestFuture<'_, Req> {
        NextRequestFuture {
            shared: &self.shared,
        }
    }

    /// Publishes `resp` if `request_id` is still the latest request; returns `false` if stale.
    pub fn respond(&mut self, request_id: u64, resp: Resp) -> bool {
        if request_id < self.shared.latest_id.load(Ordering::Acquire) {
            self.shared.superseded.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.resp_tx.publish(AsyncResult {
            request_id,
            payload: Some(resp),
        });
        true
    }
}

/// Future returned by [`AsyncWorkerRx::next_request`].
pub struct NextRequestFuture<'a, Req> {
    shared: &'a ReqShared<Req>,
}

impl<Req> Future for NextRequestFuture<'_, Req> {
    type Output = Option<(u64, Req)>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Ok(mut g) = self.shared.slot.lock() else {
            return Poll::Ready(None);
        };
        if let Some(item) = g.pending.take() {
            return Poll::Ready(Some(item));
        }
        if self.shared.closed.load(Ordering::Acquire) {
            return Poll::Ready(None);
        }
        g.async_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// Creates a decoupled non-blocking UI request -> async worker response channel.
pub fn async_request_channel<Req: Send + 'static, Resp: Clone + Send + 'static>(
    waker: Option<CoalescingWaker>,
) -> (
    FetcherClient<Req>,
    AsyncWorkerRx<Req, Resp>,
    PipeReader<AsyncResult<Resp>>,
) {
    let shared = Arc::new(ReqShared {
        slot: Mutex::new(ReqSlotState {
            pending: None,
            async_waker: None,
        }),
        cv: Condvar::new(),
        closed: AtomicBool::new(false),
        next_id: AtomicU64::new(0),
        latest_id: AtomicU64::new(0),
        superseded: AtomicU64::new(0),
    });
    let (resp_tx, resp_rx) = data_pipe(
        AsyncResult {
            request_id: 0,
            payload: None,
        },
        waker,
    );
    (
        FetcherClient {
            shared: shared.clone(),
        },
        AsyncWorkerRx { shared, resp_tx },
        resp_rx,
    )
}

/// Owns a spawned background fetcher thread and shuts it down cleanly on drop.
pub struct AsyncFetcher<Req> {
    client: FetcherClient<Req>,
    join: Option<JoinHandle<()>>,
}

impl<Req: Send + 'static> AsyncFetcher<Req> {
    /// Spawns a dedicated background worker thread fulfilling requests without blocking the UI.
    pub fn spawn<Resp, F>(
        name: &str,
        waker: Option<CoalescingWaker>,
        mut handler: F,
    ) -> Result<(Self, PipeReader<AsyncResult<Resp>>), std::io::Error>
    where
        Resp: Clone + Send + 'static,
        F: FnMut(Req) -> Resp + Send + 'static,
    {
        let (client, mut rx, resp_rx) = async_request_channel::<Req, Resp>(waker);
        let join = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                while let Some((id, req)) = rx.recv_blocking() {
                    let resp = handler(req);
                    let _ = rx.respond(id, resp);
                }
            })?;
        Ok((
            Self {
                client,
                join: Some(join),
            },
            resp_rx,
        ))
    }

    pub fn client(&self) -> FetcherClient<Req> {
        self.client.clone()
    }

    pub fn request(&self, req: Req) -> u64 {
        self.client.request(req)
    }

    pub fn shutdown(&mut self) {
        self.client.close();
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

impl<Req> Drop for AsyncFetcher<Req> {
    fn drop(&mut self) {
        self.client.close();
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

/// UI-thread coordinator that polls all bound [`PipeReader`] instances on each wakeup.
pub struct DataHub {
    waker: CoalescingWaker,
    bindings: Vec<Box<dyn FnMut() -> bool>>,
}

impl DataHub {
    pub fn new(waker: CoalescingWaker) -> Self {
        Self {
            waker,
            bindings: Vec::new(),
        }
    }

    pub fn waker(&self) -> CoalescingWaker {
        self.waker.clone()
    }

    /// Creates a new [`data_pipe`] wired to this hub's coalescing waker.
    pub fn create_pipe<T: Clone + Send + 'static>(
        &self,
        initial: T,
    ) -> (PipeWriter<T>, PipeReader<T>) {
        data_pipe(initial, Some(self.waker.clone()))
    }

    /// Creates a new [`async_request_channel`] wired to this hub's coalescing waker.
    pub fn create_async_channel<Req: Send + 'static, Resp: Clone + Send + 'static>(
        &self,
    ) -> (
        FetcherClient<Req>,
        AsyncWorkerRx<Req, Resp>,
        PipeReader<AsyncResult<Resp>>,
    ) {
        async_request_channel(Some(self.waker.clone()))
    }

    /// Registers a pipe reader whose updates invoke `on_update` on the UI thread during `drain`.
    pub fn bind_pipe<T, F>(&mut self, mut reader: PipeReader<T>, mut on_update: F)
    where
        T: Send + 'static,
        F: FnMut(&T) + 'static,
    {
        self.bindings.push(Box::new(move || {
            if let Some(val) = reader.poll() {
                on_update(val);
                true
            } else {
                false
            }
        }));
    }

    /// Clears the coalesced wakeup edge and drains every bound pipe, returning `true` if any changed.
    pub fn drain_all(&mut self) -> bool {
        self.waker.mark_drained();
        let mut dirty = false;
        for b in &mut self.bindings {
            if b() {
                dirty = true;
            }
        }
        dirty
    }

    pub fn len(&self) -> usize {
        self.bindings.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::task::{RawWaker, RawWakerVTable};
    use std::time::Duration;

    fn noop_waker() -> Waker {
        fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        fn noop(_: *const ()) {}
        const VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
    }

    #[test]
    fn triple_buffer_coalesces_1000_publishes_dedups_and_gates_hidden_pages() {
        let waker = CoalescingWaker::detached();
        let (mut tx, mut rx) = data_pipe(0u32, Some(waker.clone()));
        for i in 1..=1000 {
            tx.publish(i);
        }
        assert_eq!(waker.wake_count(), 1);
        waker.mark_drained();
        assert_eq!(rx.poll().copied(), Some(1000));
        assert_eq!(rx.poll().copied(), None);

        // Dedup equal values: zero wakeups, zero swaps.
        assert!(tx.publish_if_changed(42));
        assert_eq!(waker.wake_count(), 2);
        waker.mark_drained();
        assert_eq!(rx.poll().copied(), Some(42));
        assert!(!tx.publish_if_changed(42));
        assert_eq!(waker.wake_count(), 2);
        assert_eq!(rx.poll(), None);

        // Hidden page gating: zero wakeups while inactive, instant wakeup on reactivation.
        rx.set_active(false);
        assert!(tx.publish_if_changed(99));
        assert_eq!(waker.wake_count(), 2);
        rx.set_active(true);
        assert_eq!(waker.wake_count(), 3);
        waker.mark_drained();
        assert_eq!(rx.poll().copied(), Some(99));
    }

    #[test]
    fn async_fetcher_and_future_channel_supersede_stale_requests() {
        let waker = CoalescingWaker::detached();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let (mut fetcher, mut resp_rx) = AsyncFetcher::spawn(
            "solion-test-fetch",
            Some(waker.clone()),
            move |page: u32| {
                if page == 1 {
                    let _ = gate_rx.recv_timeout(Duration::from_millis(50));
                }
                page * 10
            },
        )
        .expect("spawn");

        let _id1 = fetcher.request(1);
        std::thread::sleep(Duration::from_millis(10));
        let _id2 = fetcher.request(2);
        let id3 = fetcher.request(3);
        let _ = gate_tx.send(());

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut last = None;
        while std::time::Instant::now() < deadline {
            if let Some(res) = resp_rx.poll() {
                last = Some(res.clone());
                if res.request_id == id3 {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            last,
            Some(AsyncResult {
                request_id: id3,
                payload: Some(30),
            })
        );
        fetcher.shutdown();

        // Future-based polling (Tokio/async runtime compatible without Tokio dependency).
        let (client, mut worker, mut out_rx) = async_request_channel::<u32, u32>(None);
        client.request(10);
        let id_new = client.request(20);
        assert_eq!(client.superseded_count(), 1);
        let wk = noop_waker();
        let mut cx = Context::from_waker(&wk);
        {
            let mut fut = worker.next_request();
            assert_eq!(
                Pin::new(&mut fut).poll(&mut cx),
                Poll::Ready(Some((id_new, 20)))
            );
        }
        assert!(!worker.respond(1, 100)); // stale dropped
        assert!(worker.respond(id_new, 200));
        assert_eq!(
            out_rx.poll().cloned(),
            Some(AsyncResult {
                request_id: id_new,
                payload: Some(200),
            })
        );
    }
}
