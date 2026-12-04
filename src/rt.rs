use std::{
    fmt,
    future::Future,
    ops::Deref,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use arty::runtime::{
    Error as RuntimeError, Runtime,
    hook::TaskPanic,
    policy::{BlockingPoolPolicy, MonitorPolicy, WorkersPolicy},
};
use async_io::Timer;
use event_listener::{Event, listener};
use futures_util::future::{Either, select};

/// Build an Arty runtime with Seismograph monitoring explicitly disabled and task panics contained.
pub fn build_runtime(name: &str, workers: usize) -> Result<Runtime, RuntimeError> {
    let cores = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    // Prefer `at_most` when enough cores exist so independent processes do not all pin to CPU 0;
    // fall back to `exactly` when `workers` exceeds host core count to preserve `load.threads`.
    let policy = if workers <= cores {
        WorkersPolicy::at_most(workers)
    } else {
        WorkersPolicy::exactly(workers)
    };
    Runtime::builder()
        .name(name)
        .workers(policy)
        .blocking_pool(BlockingPoolPolicy::shared().max(4))
        .monitor(MonitorPolicy::disabled())
        .on(TaskPanic::ignore())
        .build()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed;

impl fmt::Display for Elapsed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("deadline elapsed")
    }
}

impl std::error::Error for Elapsed {}

pub async fn sleep(duration: Duration) {
    if !duration.is_zero() {
        Timer::after(duration).await;
    }
}

pub async fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline > now {
        Timer::at(deadline).await;
    }
}

pub async fn timeout<F: Future>(duration: Duration, fut: F) -> Result<F::Output, Elapsed> {
    let timer = Timer::after(duration);
    futures_util::pin_mut!(fut, timer);
    match select(fut, timer).await {
        Either::Left((out, _)) => Ok(out),
        Either::Right((_, _)) => Err(Elapsed),
    }
}

pub struct Interval {
    next: Instant,
    period: Duration,
}

impl Interval {
    pub fn new(period: Duration) -> Self {
        Self {
            next: Instant::now(),
            period,
        }
    }

    pub fn at(start: Instant, period: Duration) -> Self {
        Self {
            next: start,
            period,
        }
    }

    pub fn reset_immediately(&mut self) {
        self.next = Instant::now();
    }

    pub async fn tick(&mut self) -> Instant {
        let now = Instant::now();
        if self.next > now {
            Timer::at(self.next).await;
        }
        let fired = Instant::now();
        // Skip missed ticks rather than bursting.
        let mut next = self.next + self.period;
        if next <= fired && !self.period.is_zero() {
            let behind = fired.duration_since(next);
            let skips = (behind.as_nanos() / self.period.as_nanos()) as u32 + 1;
            next += self.period.saturating_mul(skips);
        }
        self.next = next;
        fired
    }
}

struct CancelInner {
    cancelled: AtomicBool,
    event: Event,
}

impl CancelInner {
    fn new(cancelled: bool) -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(cancelled),
            event: Event::new(),
        })
    }

    fn cancel(&self) {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        self.event.notify(usize::MAX);
    }

    async fn wait(&self) {
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                return;
            }
            listener!(self.event => listener);
            if self.cancelled.load(Ordering::SeqCst) {
                return;
            }
            listener.await;
        }
    }
}

#[derive(Clone)]
pub struct CancelToken(Arc<CancelInner>);

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self(CancelInner::new(false))
    }

    pub fn cancel(&self) {
        self.0.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    pub fn drop_guard(self) -> CancelGuard {
        CancelGuard(self)
    }

    pub async fn cancelled(&self) {
        self.0.wait().await;
    }
}

pub struct CancelGuard(CancelToken);

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchClosed;

impl fmt::Display for WatchClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("watch channel closed")
    }
}

impl std::error::Error for WatchClosed {}

struct WatchState<T> {
    value: T,
    version: u64,
    closed: bool,
}

struct WatchInner<T> {
    state: Mutex<WatchState<T>>,
    senders: AtomicUsize,
    event: Event,
}

impl<T> WatchInner<T> {
    fn lock(&self) -> MutexGuard<'_, WatchState<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct WatchRef<'a, T>(MutexGuard<'a, WatchState<T>>);

impl<T> Deref for WatchRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0.value
    }
}

pub struct WatchSender<T>(Arc<WatchInner<T>>);

impl<T> Clone for WatchSender<T> {
    fn clone(&self) -> Self {
        self.0.senders.fetch_add(1, Ordering::Relaxed);
        Self(self.0.clone())
    }
}

impl<T> Drop for WatchSender<T> {
    fn drop(&mut self) {
        if self.0.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.lock().closed = true;
            self.0.event.notify(usize::MAX);
        }
    }
}

pub struct WatchReceiver<T> {
    inner: Arc<WatchInner<T>>,
    seen: u64,
}

impl<T> Clone for WatchReceiver<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            seen: self.seen,
        }
    }
}

pub fn watch_channel<T>(initial: T) -> (WatchSender<T>, WatchReceiver<T>) {
    let inner = Arc::new(WatchInner {
        state: Mutex::new(WatchState {
            value: initial,
            version: 0,
            closed: false,
        }),
        senders: AtomicUsize::new(1),
        event: Event::new(),
    });
    (WatchSender(inner.clone()), WatchReceiver { inner, seen: 0 })
}

impl<T> WatchSender<T> {
    pub fn borrow(&self) -> WatchRef<'_, T> {
        WatchRef(self.0.lock())
    }

    pub fn send_replace(&self, value: T) -> T {
        let prev = {
            let mut state = self.0.lock();
            let prev = std::mem::replace(&mut state.value, value);
            state.version = state.version.wrapping_add(1);
            prev
        };
        self.0.event.notify(usize::MAX);
        prev
    }

    pub fn send_if_modified(&self, modify: impl FnOnce(&mut T) -> bool) -> bool {
        let changed = {
            let mut state = self.0.lock();
            if modify(&mut state.value) {
                state.version = state.version.wrapping_add(1);
                true
            } else {
                false
            }
        };
        if changed {
            self.0.event.notify(usize::MAX);
        }
        changed
    }

    pub fn subscribe(&self) -> WatchReceiver<T> {
        let seen = self.0.lock().version;
        WatchReceiver {
            inner: self.0.clone(),
            seen,
        }
    }
}

impl<T> WatchReceiver<T> {
    pub fn borrow(&self) -> WatchRef<'_, T> {
        WatchRef(self.inner.lock())
    }

    pub fn borrow_and_update(&mut self) -> WatchRef<'_, T> {
        let guard = self.inner.lock();
        self.seen = guard.version;
        WatchRef(guard)
    }

    pub async fn changed(&mut self) -> Result<(), WatchClosed> {
        loop {
            {
                let state = self.inner.lock();
                if state.version != self.seen {
                    self.seen = state.version;
                    return Ok(());
                }
                if state.closed {
                    return Err(WatchClosed);
                }
            }
            listener!(self.inner.event => listener);
            {
                let state = self.inner.lock();
                if state.version != self.seen {
                    self.seen = state.version;
                    return Ok(());
                }
                if state.closed {
                    return Err(WatchClosed);
                }
            }
            listener.await;
        }
    }
}

#[cfg(test)]
mod tests;
