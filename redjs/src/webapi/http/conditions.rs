//! A slower, narrower or missing network for the whole process, and URLs it must not reach: what a
//! host's developer tools simulate. Covers `fetch`, XMLHttpRequest, EventSource and WebSocket.
//!
//! Off, it costs one relaxed load per request, response chunk and WebSocket turn.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use super::{Cancel, ErrorKind, HttpError};

/// See [`set_conditions`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Conditions {
    /// Every request and connection fails, those under way included, and `navigator.onLine` is false.
    pub offline: bool,
    /// Added to each request before it is sent. A WebSocket message takes half of it each way.
    pub latency: Duration,
    /// Bytes per second for all traffic together; `None` does not limit.
    pub download: Option<u64>,
    pub upload: Option<u64>,
    /// URLs that fail without a connection. `*` stands for any text, and a pattern matches anywhere
    /// in the URL.
    pub blocked: Vec<String>,
}

static ON: AtomicBool = AtomicBool::new(false);
static ACTIVE: RwLock<Option<Arc<Active>>> = RwLock::new(None);
#[cfg(feature = "net-h2")]
static CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Applies from now on; `None` or the default ends it. What earlier conditions hold back goes on.
pub fn set_conditions(conditions: Option<Conditions>) {
    let conditions = conditions.filter(|c| *c != Conditions::default());
    super::super::navigator::set_emulated_offline(conditions.as_ref().is_some_and(|c| c.offline));
    let on = conditions.is_some();
    *ACTIVE.write().unwrap() = conditions.map(|c| {
        Arc::new(Active {
            download: Link::new(c.download),
            upload: Link::new(c.upload),
            conditions: c,
        })
    });
    ON.store(on, Ordering::SeqCst);
    #[cfg(feature = "net-h2")]
    CHANGED.notify_waiters();
}

pub(crate) fn active() -> Option<Arc<Active>> {
    if !ON.load(Ordering::Relaxed) {
        return None;
    }
    ACTIVE.read().unwrap().clone()
}

pub(crate) fn offline() -> bool {
    active().is_some_and(|a| a.conditions.offline)
}

pub(super) fn cut_off() -> HttpError {
    HttpError::new(
        ErrorKind::Network,
        "the network is offline (simulated by the developer tools)",
    )
}

fn matches(pattern: &str, url: &str) -> bool {
    let mut rest = url;
    pattern.split('*').all(|part| match rest.find(part) {
        Some(at) => {
            rest = &rest[at + part.len()..];
            true
        }
        None => false,
    })
}

/// Fails for a blocked URL.
pub(crate) fn admit(url: &str) -> Result<(), HttpError> {
    match active() {
        Some(a) if a.conditions.blocked.iter().any(|p| matches(p, url)) => Err(HttpError::new(
            ErrorKind::Network,
            format!("{url} is blocked by the developer tools"),
        )),
        _ => Ok(()),
    }
}

/// One direction of the simulated line, shared by everything that uses it.
struct Link {
    rate: Option<u64>,
    free: Mutex<Option<Instant>>,
}

impl Link {
    fn new(rate: Option<u64>) -> Self {
        Self {
            rate: rate.map(|r| r.max(1)),
            free: Mutex::new(None),
        }
    }
    /// Takes the line for `bytes`; the answer is when the last of them is through.
    fn book(&self, bytes: usize) -> Instant {
        let now = Instant::now();
        let Some(rate) = self.rate else { return now };
        let mut free = self.free.lock().unwrap();
        let start = free.map_or(now, |at| at.max(now));
        let end = start + Duration::from_secs_f64(bytes as f64 / rate as f64);
        *free = Some(end);
        end
    }
    /// How much to book at a time, so that progress shows and a change of conditions takes hold.
    fn step(&self) -> usize {
        self.rate
            .map_or(usize::MAX, |r| (r / 10).clamp(256, 1 << 20) as usize)
    }
}

pub(crate) struct Active {
    conditions: Conditions,
    download: Link,
    upload: Link,
}

#[derive(Clone, Copy)]
pub(crate) enum Way {
    Down,
    Up,
}

impl Active {
    fn link(&self, way: Way) -> &Link {
        match way {
            Way::Down => &self.download,
            Way::Up => &self.upload,
        }
    }
    pub(crate) fn step(&self, way: Way) -> usize {
        self.link(way).step()
    }
    pub(crate) fn book(&self, way: Way, bytes: usize) -> Instant {
        self.link(way).book(bytes)
    }
    pub(crate) fn latency(&self) -> Duration {
        self.conditions.latency
    }
    /// Whether these are still the conditions.
    fn current(&self) -> bool {
        active().is_some_and(|a| std::ptr::eq(&*a, self))
    }
    /// Until `due`, or until the conditions change.
    #[cfg(feature = "net-h2")]
    pub(crate) async fn until(self: Arc<Self>, due: Instant) {
        let changed = CHANGED.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if self.current() {
            tokio::select! {
                _ = tokio::time::sleep_until(due.into()) => {}
                _ = changed => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Blocking transports (HTTP without `net-h2`, WebSocket)
// ---------------------------------------------------------------------------

const SLICE: Duration = Duration::from_millis(20);

/// Until `due`, or until the conditions are no longer `a`.
fn sleep_until(a: &Active, due: Instant, cancel: &Cancel) -> Result<(), HttpError> {
    loop {
        cancel.check()?;
        if offline() {
            return Err(cut_off());
        }
        let left = due.saturating_duration_since(Instant::now());
        if left.is_zero() || !a.current() {
            return Ok(());
        }
        std::thread::sleep(left.min(SLICE));
    }
}

/// What comes before a connection: failing offline, else the latency.
pub(crate) fn open_blocking(cancel: &Cancel) -> Result<(), HttpError> {
    match active() {
        Some(a) => sleep_until(&a, Instant::now() + a.latency(), cancel),
        None => Ok(()),
    }
}

/// Holds a blocking transport back for the time `bytes` take.
pub(crate) fn pace_blocking(way: Way, bytes: usize, cancel: &Cancel) -> Result<(), HttpError> {
    match active() {
        Some(a) => sleep_until(&a, a.book(way, bytes), cancel),
        None => Ok(()),
    }
}

/// A response read at the simulated speed.
pub(crate) struct Paced<'a, R>(pub(crate) &'a mut R, pub(crate) &'a Cancel);

impl<R: std::io::Read> std::io::Read for Paced<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let want = active().map_or(buf.len(), |a| a.step(Way::Down).min(buf.len()));
        let n = self.0.read(&mut buf[..want])?;
        pace_blocking(Way::Down, n, self.1).map_err(|e| std::io::Error::other(e.message))?;
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// The pooled transport
// ---------------------------------------------------------------------------

/// Resolves when the network goes offline.
#[cfg(feature = "net-h2")]
pub(crate) async fn cut() -> HttpError {
    loop {
        let changed = CHANGED.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if offline() {
            return cut_off();
        }
        changed.await;
    }
}

#[cfg(feature = "net-h2")]
pub(crate) async fn wait_until(
    a: Arc<Active>,
    due: Instant,
    cancel: &Cancel,
) -> Result<(), HttpError> {
    tokio::select! {
        biased;
        _ = cancel.aborted() => cancel.check(),
        e = cut() => Err(e),
        _ = a.until(due) => Ok(()),
    }
}

/// [`open_blocking`] for the pooled transport.
#[cfg(feature = "net-h2")]
pub(crate) async fn open(cancel: &Cancel) -> Result<(), HttpError> {
    match active() {
        Some(a) if a.conditions.offline => Err(cut_off()),
        Some(a) => {
            let due = Instant::now() + a.latency();
            wait_until(a, due, cancel).await
        }
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_matches_anywhere_and_in_order() {
        let url = "https://api.test/v1/items?page=2";
        for pattern in ["api.test", "*/v1/*", "https://*.test/*page", "*"] {
            assert!(matches(pattern, url), "{pattern}");
        }
        for pattern in ["other.test", "items*v1", "http://"] {
            assert!(!matches(pattern, url), "{pattern}");
        }
    }

    #[test]
    fn a_link_is_shared_and_idle_time_is_not_saved_up() {
        let link = Link::new(Some(1000));
        let start = Instant::now();
        assert!(link.book(100) >= start + Duration::from_millis(100));
        assert!(link.book(100) >= start + Duration::from_millis(200));
        std::thread::sleep(Duration::from_millis(250));
        assert!(link.book(100) >= start + Duration::from_millis(350));
        let open = Link::new(None);
        assert!(open.book(usize::MAX) <= Instant::now());
    }
}
