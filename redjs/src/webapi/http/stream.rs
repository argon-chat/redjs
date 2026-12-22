//! A response body between the transport and its reader.
//!
//! The transport writes into a [`Sink`], the reader takes from the [`Shared`] buffer behind it. The
//! buffer holds [`BUFFER`] bytes: while it is full the transport stops reading the connection, so an
//! unread body costs that much however long it is. For a reader that keeps finding it full it grows, up
//! to [`FAST_BUFFER`], as a frame can keep script busy for longer than it takes to fill. Only a reader
//! that asked for the whole body ([`Shared::read_whole`]) lifts the limit.
//!
//! A body nobody can read any more is given up: dropping its [`Handle`] resets the HTTP/2 stream or
//! closes the HTTP/1.1 connection.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::cache::Outcome;
use super::decode::Decoder;
use super::{header, Cancel, ErrorKind, HttpError, Response};
use crate::webapi::body::collect_unread;
use crate::webapi::isolate::Charge;

pub(crate) const BUFFER: usize = 1 << 20;
const FAST_BUFFER: usize = 4 * BUFFER;
/// The most a body read whole may have.
pub(crate) const WHOLE: usize = if cfg!(test) { 64 << 20 } else { 512 << 20 };

pub(crate) fn too_long() -> String {
    format!(
        "a body of more than {} MiB cannot be read whole; read it piece by piece from `body`",
        WHOLE >> 20
    )
}

/// How much a transport decodes before it lets other work run.
#[cfg(feature = "net-h2")]
const TURN: usize = 256 * 1024;

/// Runs once, off the reader's thread, when there is something to take.
pub(crate) type Wake = Box<dyn FnOnce() + Send>;
/// Called once with the final response's head, its body empty, or with why there is none.
pub(crate) type OnHead = Box<dyn FnOnce(Result<Response, HttpError>) + Send>;
/// Called once when the exchange is over, with its status (0 without a response).
pub(crate) type OnEnd = Box<dyn FnOnce(u16) + Send>;

/// Dropped once the request is over or its body given up, whichever is first.
pub(crate) type Slot = Box<dyn std::any::Any + Send>;

/// A second look at a body as it arrives, for developer tools. Called on network threads; it neither
/// takes bytes from the reader nor holds the transport back.
pub trait Watch: Send + Sync {
    /// Decoded bytes, in order.
    fn chunk(&self, bytes: &[u8]);
    /// The body is over: complete, with what the HTTP cache did if it was asked, or with the reason it
    /// is not. Called once.
    fn end(&self, result: Result<Option<Outcome>, &HttpError>);
}

#[derive(Default)]
struct State {
    buf: Vec<u8>,
    /// Added to [`BUFFER`] for a fast reader.
    extra: usize,
    /// The size of the last chunk. The next buffer starts with it, as growing there costs copies.
    taken: usize,
    whole: bool,
    gone: bool,
    end: Option<Result<(), HttpError>>,
    wake: Option<Wake>,
    watch: Option<Arc<dyn Watch>>,
    slot: Option<Slot>,
}

impl State {
    fn limit(&self) -> usize {
        BUFFER + self.extra
    }

    fn is_full(&self) -> bool {
        !self.whole && self.buf.len() >= self.limit()
    }
}

/// What the response bodies of one context hold in memory without script having asked for it. The
/// collector is told, or it would take a dropped response for a few small objects.
pub(crate) struct Ledger {
    /// The context's address, as its name.
    pub(crate) context: usize,
    unreported: AtomicUsize,
}

impl Ledger {
    pub(crate) fn new(context: usize) -> Arc<Self> {
        Arc::new(Self {
            context,
            unreported: AtomicUsize::new(0),
        })
    }

    /// The bytes added since the last call, once they are worth a report.
    pub(crate) fn report(&self) -> Option<usize> {
        const WORTH: usize = 64 * 1024;
        (self.unreported.load(Ordering::Relaxed) >= WORTH)
            .then(|| self.unreported.swap(0, Ordering::Relaxed))
    }

    fn remove(&self, bytes: usize) {
        let _ = self
            .unreported
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                Some(held.saturating_sub(bytes))
            });
    }
}

pub(crate) struct Shared {
    state: Mutex<State>,
    pub(crate) ledger: OnceLock<Arc<Ledger>>,
    /// Names the origin whose connection the body arrives on.
    pub(super) origin: OnceLock<u64>,
    cancel: Arc<Cancel>,
    charge: Option<Arc<Charge>>,
    declared: OnceLock<u64>,
    /// What the HTTP cache did, known once the body is complete.
    pub(crate) outcome: OnceLock<Outcome>,
    room: Condvar,
    #[cfg(feature = "net-h2")]
    changed: tokio::sync::Notify,
}

pub(crate) enum Taken {
    /// `true`: and there is no more.
    Data(Vec<u8>, bool),
    End,
    Failed(HttpError),
    /// Nothing yet; the wake was kept.
    Pending,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Tells the transport to look again.
    fn stir(&self) {
        self.room.notify_all();
        #[cfg(feature = "net-h2")]
        self.changed.notify_one();
    }

    /// Everything buffered, or the whole body after [`Self::read_whole`]. What arrived before a
    /// connection broke is handed out before the error.
    pub(crate) fn take(&self, wake: impl FnOnce() -> Wake) -> Taken {
        let mut s = self.lock();
        let ready = if s.whole {
            matches!(s.end, Some(Ok(())))
        } else {
            !s.buf.is_empty()
        };
        if ready {
            if s.is_full() {
                s.extra = (2 * s.limit()).min(FAST_BUFFER) - BUFFER;
            }
            let bytes = std::mem::take(&mut s.buf);
            s.taken = bytes.len();
            let last = matches!(s.end, Some(Ok(())));
            s.whole = false;
            drop(s);
            self.uncount(bytes.len());
            self.stir();
            return Taken::Data(bytes, last);
        }
        match &s.end {
            Some(Ok(())) => Taken::End,
            Some(Err(e)) => Taken::Failed(e.clone()),
            None => {
                s.wake = Some(wake());
                Taken::Pending
            }
        }
    }

    /// The reader wants every byte at once: the next [`Self::take`] waits for the end.
    pub(crate) fn read_whole(&self) {
        let expected = self.declared.get().copied().unwrap_or(0);
        let mut s = self.lock();
        s.whole = true;
        if expected > WHOLE as u64 {
            drop(s);
            self.finish(Err(HttpError::refused(too_long())));
            self.cancel.abort();
            return;
        }
        if s.end.is_none() && self.charge.is_none() {
            let more = (expected as usize).saturating_sub(s.buf.len());
            let _ = s.buf.try_reserve_exact(more);
        }
        drop(s);
        self.stir();
    }

    /// The size of the last chunk that was taken.
    pub(crate) fn last_taken(&self) -> usize {
        self.lock().taken
    }

    /// Whether the last byte has arrived.
    pub(crate) fn is_complete(&self) -> bool {
        matches!(self.lock().end, Some(Ok(())))
    }

    /// Whether no more will arrive, complete or not.
    pub(crate) fn is_over(&self) -> bool {
        self.lock().end.is_some()
    }

    /// [`Self::is_over`]; if not, `wake` is kept until it is. For [`Self::read_whole`].
    pub(crate) fn when_over(&self, wake: impl FnOnce() -> Wake) -> bool {
        let mut s = self.lock();
        if s.end.is_none() {
            s.wake = Some(wake());
        }
        s.end.is_some()
    }

    /// Fails the body as aborted, what is buffered included, and stops the transport.
    pub(crate) fn abort(&self) {
        let (wake, watch, bytes) = {
            let mut s = self.lock();
            if s.gone || matches!(s.end, Some(Err(_))) {
                return;
            }
            let running = s.end.is_none();
            s.end = Some(Err(HttpError::aborted()));
            let watch = s.watch.take().filter(|_| running);
            (s.wake.take(), watch, std::mem::take(&mut s.buf))
        };
        self.release(bytes);
        self.cancel.abort();
        if let Some(w) = watch {
            w.end(Err(&HttpError::aborted()));
        }
        if let Some(w) = wake {
            w();
        }
    }

    /// The reader is done with the body. `wake`: tell a take that is still waiting.
    fn close(&self, wake: bool) {
        let (running, kept, watch, bytes) = {
            let mut s = self.lock();
            if s.gone {
                return;
            }
            s.gone = true;
            let running = s.end.is_none();
            if running {
                s.end = Some(Err(HttpError::aborted()));
            }
            let watch = s.watch.take().filter(|_| running);
            (running, s.wake.take(), watch, std::mem::take(&mut s.buf))
        };
        self.release(bytes);
        if running {
            self.cancel.abort();
        }
        if let Some(w) = watch {
            w.end(Err(&HttpError::aborted()));
        }
        if let Some(w) = kept.filter(|_| wake) {
            w();
        }
    }

    fn release(&self, bytes: Vec<u8>) {
        self.uncount(bytes.len());
        let slot = self.lock().slot.take();
        drop(slot);
        self.cancel.finished();
        self.stir();
    }

    pub(crate) fn hold(&self, slot: Slot) {
        self.lock().slot = Some(slot);
    }

    /// `bytes` left the buffer.
    fn uncount(&self, bytes: usize) {
        if let Some(c) = &self.charge {
            c.shrink(bytes);
        }
        if let Some(l) = self.ledger.get() {
            l.remove(bytes);
        }
    }

    /// Whether the body holds a connection, of `origin` if given, while nobody waits for its bytes.
    pub(crate) fn is_unread(&self, origin: Option<u64>) -> bool {
        let at = self.origin.get();
        if at.is_none() || origin.is_some_and(|o| at != Some(&o)) {
            return false;
        }
        // Called with the contexts locked, which `take` locks under this one. A body that is being
        // touched is not left unread either.
        let Ok(s) = self.state.try_lock() else {
            return false;
        };
        !s.gone && s.end.is_none() && !s.whole && s.wake.is_none()
    }

    pub(crate) fn request(&self) -> &Arc<Cancel> {
        &self.cancel
    }

    /// Shows `watch` the body from its first byte; nothing may have been taken yet.
    pub(crate) fn watch(&self, watch: Arc<dyn Watch>) {
        let end = {
            let mut s = self.lock();
            if !s.buf.is_empty() {
                watch.chunk(&s.buf);
            }
            if s.end.is_none() {
                s.watch = Some(watch.clone());
            }
            s.end.clone()
        };
        if let Some(end) = end {
            watch.end(end.as_ref().map(|()| self.outcome.get().copied()));
        }
    }

    /// A body that is read piece by piece and names no length may be silent as long as it likes: it
    /// is how servers push events. Any other that stops moving has stalled.
    #[cfg(feature = "net-h2")]
    fn patient(&self) -> bool {
        self.declared.get().is_none() && !self.lock().whole
    }

    /// Takes a prefix of `data` into the buffer. `paid`: bytes already reserved for it.
    fn offer(&self, data: &mut &[u8], paid: usize) -> Offer {
        let wake = {
            let mut s = self.lock();
            if s.gone || s.end.is_some() {
                return Offer::Gone;
            }
            let room = if s.whole {
                usize::MAX
            } else {
                s.limit().saturating_sub(s.buf.len())
            };
            let n = data.len().min(room);
            if n == 0 {
                return Offer::Full;
            }
            if s.whole && s.buf.len() + n > WHOLE {
                return Offer::TooBig(too_long());
            }
            if let Some(c) = &self.charge {
                if n > paid && !c.try_add(n - paid) {
                    return if s.whole || s.buf.is_empty() {
                        Offer::Refused(n)
                    } else {
                        Offer::Full
                    };
                }
            }
            let first = s.buf.capacity() == 0 && s.taken > n;
            if first && !s.whole {
                let size = s.taken.min(s.limit());
                let _ = s.buf.try_reserve_exact(size);
            }
            if s.buf.try_reserve(n).is_err() {
                if let Some(c) = &self.charge {
                    c.shrink(n);
                }
                return Offer::TooBig("the body does not fit in memory".into());
            }
            s.buf.extend_from_slice(&data[..n]);
            if let Some(w) = &s.watch {
                w.chunk(&data[..n]);
            }
            if !s.whole && s.wake.is_none() {
                if let Some(l) = self.ledger.get() {
                    l.unreported.fetch_add(n, Ordering::Relaxed);
                }
            }
            *data = &data[n..];
            if s.whole {
                None
            } else {
                s.wake.take()
            }
        };
        if let Some(w) = wake {
            w();
        }
        Offer::Taken
    }

    fn finish(&self, result: Result<(), HttpError>) {
        let (wake, watch, _slot) = {
            let mut s = self.lock();
            if s.end.is_some() {
                return;
            }
            s.end = Some(result.clone());
            (s.wake.take(), s.watch.take(), s.slot.take())
        };
        if let Some(w) = watch {
            w.end(result.as_ref().map(|()| self.outcome.get().copied()));
        }
        if let Some(w) = wake {
            w();
        }
    }
}

enum Offer {
    Taken,
    Full,
    Gone,
    /// The isolate's budget has no room for this many bytes.
    Refused(usize),
    TooBig(String),
}

/// The reader's hold on a body. The last one dropped gives the body up. May be dropped by the
/// collector, on any thread.
pub(crate) struct Handle(Arc<Shared>);

impl Handle {
    pub(crate) fn cancel(&self) {
        self.0.close(true);
    }
}

impl std::ops::Deref for Handle {
    type Target = Arc<Shared>;
    fn deref(&self) -> &Arc<Shared> {
        &self.0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.close(false);
    }
}

/// The body as received, kept for the HTTP cache.
struct Record {
    bytes: Vec<u8>,
    limit: usize,
    charge: Option<Arc<Charge>>,
}

/// The transport's end. Dropped unfinished, the body fails.
pub(crate) struct Sink {
    shared: Arc<Shared>,
    on_head: Option<OnHead>,
    on_end: Option<OnEnd>,
    head: Option<Response>,
    status: u16,
    decoder: Decoder,
    out: Vec<u8>,
    at: usize,
    paid: usize,
    record: Option<Record>,
}

/// What [`Sink::step`] stopped at.
pub(super) enum Step {
    /// All of the input is in the buffer.
    Idle,
    /// The buffer is full, or the isolate's budget is and the buffer is not empty.
    Full,
    Refused(usize),
    /// Call again.
    #[cfg_attr(not(feature = "net-h2"), allow(dead_code))]
    Turn,
}

impl Sink {
    pub(crate) fn new(cancel: Arc<Cancel>, on_head: OnHead, on_end: OnEnd) -> (Self, Handle) {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            ledger: OnceLock::new(),
            origin: OnceLock::new(),
            charge: cancel.charge.as_ref().map(|c| c.child()),
            cancel,
            declared: OnceLock::new(),
            outcome: OnceLock::new(),
            room: Condvar::new(),
            #[cfg(feature = "net-h2")]
            changed: tokio::sync::Notify::new(),
        });
        let sink = Self {
            shared: shared.clone(),
            on_head: Some(on_head),
            on_end: Some(on_end),
            head: None,
            status: 0,
            decoder: Decoder::new(None),
            out: Vec::new(),
            at: 0,
            paid: 0,
            record: None,
        };
        (sink, Handle(shared))
    }

    /// The final response's head. It is handed over with the first [`Self::announce`], so that a
    /// small body that is already here goes with it. `record`: keep up to this many raw bytes.
    pub(super) fn begin(&mut self, head: Response, declared: Option<u64>, record: Option<usize>) {
        self.decoder = Decoder::new(header(&head.headers, "content-encoding"));
        if let Some(n) = declared {
            let _ = self.shared.declared.set(n);
        }
        self.record = record.map(|limit| Record {
            bytes: Vec::new(),
            limit,
            charge: self.shared.charge.as_ref().map(|c| c.child()),
        });
        self.status = head.status;
        self.head = Some(head);
    }

    pub(super) fn announce(&mut self) {
        if let (Some(head), Some(f)) = (self.head.take(), self.on_head.take()) {
            f(Ok(head));
        }
    }

    /// Keeps `raw` for the cache, unless it no longer fits.
    pub(super) fn record(&mut self, raw: &[u8]) {
        let Some(r) = &mut self.record else { return };
        let size = r.bytes.len() + raw.len();
        if size > r.limit || r.charge.as_ref().is_some_and(|c| !c.try_resize(size)) {
            self.record = None;
            return;
        }
        r.bytes.extend_from_slice(raw);
    }

    /// The raw body when all of it was kept. For the cache, once the body is complete.
    pub(super) fn recorded(&mut self) -> Option<Vec<u8>> {
        self.record.take().map(|r| r.bytes)
    }

    /// Moves `input` through the decoder into the buffer until something stops it.
    pub(super) fn step(&mut self, input: &mut &[u8]) -> Result<Step, HttpError> {
        #[cfg(feature = "net-h2")]
        let mut turn = 0;
        loop {
            let direct = self.decoder.is_identity();
            let mut data = if direct { *input } else { &self.out[self.at..] };
            if data.is_empty() {
                if direct {
                    return Ok(Step::Idle);
                }
                self.out.clear();
                self.at = 0;
                let more = self.decoder.step(input, &mut self.out)?;
                if self.out.is_empty() && !more {
                    return Ok(Step::Idle);
                }
                continue;
            }
            let before = data.len();
            let offer = self.shared.offer(&mut data, self.paid);
            let taken = before - data.len();
            if direct {
                *input = &input[taken..];
            } else {
                self.at += taken;
            }
            match offer {
                Offer::Taken => {
                    self.unpay(taken);
                }
                Offer::Full => return Ok(Step::Full),
                Offer::Gone => return Err(HttpError::aborted()),
                Offer::Refused(n) => {
                    // The copy for the cache is the first thing to go.
                    if self.record.take().is_none() {
                        return Ok(Step::Refused(n));
                    }
                }
                Offer::TooBig(why) => return Err(HttpError::refused(why)),
            }
            #[cfg(feature = "net-h2")]
            {
                turn += taken;
                if turn >= TURN && !direct {
                    return Ok(Step::Turn);
                }
            }
        }
    }

    /// Bytes reserved ahead cover the bytes just taken; a rest that was not needed goes back.
    fn unpay(&mut self, taken: usize) {
        let spare = std::mem::take(&mut self.paid).saturating_sub(taken);
        if let Some(c) = self.shared.charge.as_ref().filter(|_| spare > 0) {
            c.shrink(spare);
        }
    }

    /// Makes room for `bytes` in the isolate's budget, collecting its garbage if that helps.
    /// Blocks: not for the network thread.
    fn reserve(charge: &Charge, bytes: usize) -> Result<(), HttpError> {
        charge
            .add(bytes)
            .map_err(|e| HttpError::new(ErrorKind::OverBudget, e.to_string()))
    }

    /// After the last input: an error unless a coded body was whole.
    pub(super) fn complete(&self) -> Result<(), HttpError> {
        self.decoder.finish()
    }

    pub(super) fn body(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    pub(super) fn settle(&self, outcome: Outcome) {
        let _ = self.shared.outcome.set(outcome);
    }

    pub(super) fn finish(mut self, result: Result<(), HttpError>) {
        self.conclude(result);
    }

    fn conclude(&mut self, result: Result<(), HttpError>) {
        let Some(over) = self.on_end.take() else {
            return;
        };
        self.record = None;
        self.shared.cancel.finished();
        match result {
            Err(e) if self.head.is_none() && self.on_head.is_some() => {
                self.shared.finish(Err(e.clone()));
                if let Some(f) = self.on_head.take() {
                    f(Err(e));
                }
            }
            result => {
                self.shared.finish(result);
                self.announce();
            }
        }
        over(self.status);
    }

    /// Blocks until all of `input` is taken.
    #[cfg_attr(feature = "net-h2", allow(dead_code))]
    pub(super) fn write_blocking(&mut self, mut input: &[u8]) -> Result<(), HttpError> {
        self.record(input);
        let mut look = Look::new();
        loop {
            match self.step(&mut input)? {
                Step::Idle => return Ok(()),
                Step::Turn => {}
                Step::Refused(n) => {
                    let charge = self.shared.charge.clone().expect("only a budget refuses");
                    Self::reserve(&charge, n)?;
                    self.paid = n;
                }
                Step::Full => {
                    self.announce();
                    self.shared.cancel.check()?;
                    if super::conditions::offline() {
                        return Err(super::conditions::cut_off());
                    }
                    if look.due() {
                        collect_unread(&self.shared);
                    }
                    let s = self.shared.lock();
                    if s.is_full() && !s.gone && s.end.is_none() {
                        drop(self.shared.room.wait_timeout(s, super::POLL).unwrap());
                    } else if !s.buf.is_empty() && self.shared.charge.is_some() {
                        // The budget is what is full: anything may free it.
                        drop(
                            self.shared
                                .room
                                .wait_timeout(s, Duration::from_millis(20))
                                .unwrap(),
                        );
                    }
                }
            }
        }
    }
}

/// When a transport looks again at a body nobody reads: ever less often.
pub(super) struct Look {
    at: Instant,
    pause: Duration,
}

impl Look {
    pub(super) fn new() -> Self {
        let pause = Duration::from_millis(250);
        Self {
            at: Instant::now() + pause,
            pause,
        }
    }

    pub(super) fn due(&mut self) -> bool {
        let now = Instant::now();
        let due = now >= self.at;
        if due {
            self.pause = (2 * self.pause).min(Duration::from_secs(60));
            self.at = now + self.pause;
        }
        due
    }

    #[cfg(feature = "net-h2")]
    pub(super) fn at(&self) -> tokio::time::Instant {
        self.at.into()
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.conclude(Err(HttpError::network("the network thread went away")));
    }
}

#[cfg(feature = "net-h2")]
impl Sink {
    pub(super) async fn reserve_async(&mut self, bytes: usize) -> Result<(), HttpError> {
        let charge = self.shared.charge.clone().expect("only a budget refuses");
        tokio::task::spawn_blocking(move || Self::reserve(&charge, bytes))
            .await
            .map_err(|e| HttpError::network(e.to_string()))??;
        self.paid = bytes;
        Ok(())
    }
}

#[cfg(feature = "net-h2")]
impl Shared {
    /// Resolves when the reader took something, wants everything or went away.
    pub(super) async fn changed(&self) {
        self.changed.notified().await;
    }

    /// Resolves once nothing has moved since `last` for `budget`, for a body that must keep moving.
    pub(super) async fn stalled(&self, mut last: Instant, budget: Duration) {
        loop {
            let at = last + budget;
            let now = Instant::now();
            if now < at {
                tokio::time::sleep_until(at.into()).await;
            } else if self.patient() {
                tokio::select! {
                    _ = self.changed.notified() => last = Instant::now(),
                    _ = tokio::time::sleep(budget) => collect_unread(self),
                }
            } else {
                return;
            }
        }
    }
}

/// The bodies of one [`AbortSignal`](crate::webapi::abort), aborted together. A signal can outlive
/// any number of requests, so ended ones are dropped as new ones come.
#[derive(Default)]
pub(crate) struct Group {
    live: Vec<std::sync::Weak<Shared>>,
    sweep: usize,
    fired: bool,
}

impl Group {
    pub(crate) fn add(&mut self, body: &Arc<Shared>) {
        if self.fired {
            return body.abort();
        }
        if self.live.len() >= self.sweep.max(8) {
            self.live.retain(|b| b.strong_count() > 0);
            self.sweep = self.live.len() * 2;
        }
        self.live.push(Arc::downgrade(body));
    }

    /// How many hold a connection, of `origin` if given, that nobody reads from.
    pub(crate) fn unread(&self, origin: Option<u64>) -> usize {
        let live = self.live.iter().filter_map(std::sync::Weak::upgrade);
        live.filter(|b| b.is_unread(origin)).count()
    }

    pub(crate) fn abort(&mut self) {
        self.fired = true;
        for body in std::mem::take(&mut self.live) {
            if let Some(body) = body.upgrade() {
                body.abort();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pipe() -> (Sink, Handle) {
        let (mut sink, handle) = Sink::new(Cancel::new(), Box::new(|_| {}), Box::new(|_| {}));
        sink.begin(Response::head_only(200), None, Some(3 * BUFFER));
        (sink, handle)
    }

    fn nothing() -> Wake {
        Box::new(|| {})
    }

    #[test]
    fn an_unread_body_stops_at_the_buffer_and_goes_on_when_it_is_taken() {
        let (mut sink, body) = pipe();
        let data = vec![7u8; 11 * BUFFER + 10];
        let mut input = &data[..];
        assert!(matches!(sink.step(&mut input).unwrap(), Step::Full));
        assert_eq!(input.len(), 10 * BUFFER + 10);
        for expected in [BUFFER, 2 * BUFFER, 4 * BUFFER, 4 * BUFFER, 10] {
            let Taken::Data(d, _) = body.take(nothing) else {
                panic!()
            };
            assert_eq!(d.len(), expected);
            sink.step(&mut input).unwrap();
        }
        sink.finish(Ok(()));
        assert!(matches!(body.take(nothing), Taken::End));
    }

    #[test]
    fn the_whole_body_waits_for_its_end_and_wakes_once() {
        let (mut sink, body) = pipe();
        let woken = Arc::new(AtomicUsize::new(0));
        let count = woken.clone();
        body.read_whole();
        assert!(matches!(
            body.take(|| Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            })),
            Taken::Pending
        ));
        let data = vec![1u8; 3 * BUFFER];
        assert!(matches!(sink.step(&mut &data[..]).unwrap(), Step::Idle));
        assert_eq!(woken.load(Ordering::SeqCst), 0);
        sink.finish(Ok(()));
        assert_eq!(woken.load(Ordering::SeqCst), 1);
        assert!(matches!(body.take(nothing), Taken::Data(d, true) if d.len() == 3 * BUFFER));
    }

    #[test]
    fn received_bytes_come_before_a_break_but_not_after_an_abort() {
        for abort in [false, true] {
            let (mut sink, body) = pipe();
            sink.step(&mut &b"part"[..]).unwrap();
            if abort {
                body.abort();
                assert!(body.request().is_aborted());
            }
            sink.finish(Err(HttpError::network("broken")));
            if !abort {
                assert!(matches!(body.take(nothing), Taken::Data(d, false) if d == b"part"));
            }
            let Taken::Failed(e) = body.take(nothing) else {
                panic!()
            };
            assert_eq!(e.kind == ErrorKind::Aborted, abort);
        }
    }

    #[test]
    fn a_dropped_reader_stops_the_transport_unless_the_body_was_complete() {
        let (mut sink, body) = pipe();
        let shared = Arc::clone(&body);
        drop(body);
        assert!(shared.request().is_aborted());
        assert!(sink.step(&mut &b"x"[..]).is_err());

        let (sink, body) = pipe();
        let shared = Arc::clone(&body);
        sink.finish(Ok(()));
        drop(body);
        assert!(!shared.request().is_aborted());
    }

    #[test]
    fn a_signals_group_forgets_ended_bodies() {
        let mut group = Group::default();
        for _ in 0..1000 {
            let (_sink, body) = pipe();
            group.add(&body);
        }
        assert!(group.live.len() <= 16, "{}", group.live.len());
        let (_sink, body) = pipe();
        group.add(&body);
        group.abort();
        assert!(body.request().is_aborted());
        let (_sink, late) = pipe();
        group.add(&late);
        assert!(late.request().is_aborted());
    }
}
