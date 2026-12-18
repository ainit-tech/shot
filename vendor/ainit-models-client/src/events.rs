//! How answers reach a program, with an async runtime or without one. A [`Reply`] is one answer:
//! a thread waits for it with [`Reply::wait`], a task awaits it as a `Future`. [`Events`] are
//! many: a task takes them as a `Stream`, a thread through [`Events::blocking`], an `Iterator`
//! that waits. A program with a window and no runtime polls either with a `Waker` of its own
//! that posts a message to its window, and so never blocks its window's thread.
//!
//! `Events` is no `Iterator` itself: `for part in call.parts()` on a runtime's thread would stop
//! the runtime without a word. Waiting is asked for by name.

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use futures_core::Stream;
use serde_json::Value;

use crate::wire::{Error, ErrorKind};

/// What came for a request: its result and the bytes after it, or its error.
pub(crate) type Outcome = Result<(Value, Vec<u8>), Error>;

struct Slot {
    state: Mutex<SlotState>,
    changed: Condvar,
}

struct SlotState {
    outcome: Option<Outcome>,
    kept: bool,
    waker: Option<Waker>,
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The crate's side of a [`Reply`]: it keeps it once, with the outcome. A promise dropped unkept
/// keeps it with `unreached`, so no reply waits without end.
pub(crate) struct Promise {
    slot: Arc<Slot>,
}

impl Promise {
    pub(crate) fn keep(self, outcome: Outcome) {
        self.put(outcome);
    }

    fn put(&self, outcome: Outcome) {
        let mut state = self.slot.lock();
        if state.kept {
            return;
        }
        state.kept = true;
        state.outcome = Some(outcome);
        let waker = state.waker.take();
        drop(state);
        self.slot.changed.notify_all();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Drop for Promise {
    fn drop(&mut self) {
        self.put(Err(Error::client(
            ErrorKind::Unreached,
            "the client stopped before the answer came",
        )));
    }
}

/// A promise and the reply it keeps; `read` makes the reply's value of what came.
pub(crate) fn promise<V>(read: fn(Value, Vec<u8>) -> Result<V, Error>) -> (Promise, Reply<V>) {
    let slot = Arc::new(Slot {
        state: Mutex::new(SlotState {
            outcome: None,
            kept: false,
            waker: None,
        }),
        changed: Condvar::new(),
    });
    (
        Promise { slot: slot.clone() },
        Reply {
            slot,
            read,
            _keep: None,
        },
    )
}

/// One answer that will come: wait for it with [`Reply::wait`], or await it.
pub struct Reply<V> {
    slot: Arc<Slot>,
    read: fn(Value, Vec<u8>) -> Result<V, Error>,
    /// What keeps the request on its way while the reply waits: the client's link.
    _keep: Option<Arc<dyn Any + Send + Sync>>,
}

impl<V> Reply<V> {
    /// Keeps `keep` while the reply waits: a program that let go of all its other handles
    /// still gets the answers it waits for.
    pub(crate) fn keeping(mut self, keep: Arc<dyn Any + Send + Sync>) -> Reply<V> {
        self._keep = Some(keep);
        self
    }

    /// Waits for the answer, however long it takes: the model program says when a request
    /// can't be answered, and so does this crate when the model program can't be reached.
    pub fn wait(self) -> Result<V, Error> {
        let mut state = self.slot.lock();
        loop {
            if let Some(outcome) = state.outcome.take() {
                return self.read(outcome);
            }
            state = self
                .slot
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Waits for the answer at most this long. The reply comes back if it hasn't come.
    pub fn wait_within(self, time: Duration) -> Result<Result<V, Error>, Reply<V>> {
        let deadline = Instant::now() + time;
        let mut state = self.slot.lock();
        loop {
            if let Some(outcome) = state.outcome.take() {
                drop(state);
                return Ok(self.read(outcome));
            }
            let now = Instant::now();
            if now >= deadline {
                drop(state);
                return Err(self);
            }
            state = self
                .slot
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// The answer if it has come, without waiting.
    pub fn try_take(&mut self) -> Option<Result<V, Error>> {
        let outcome = self.slot.lock().outcome.take()?;
        Some(self.read(outcome))
    }

    fn read(&self, outcome: Outcome) -> Result<V, Error> {
        outcome.and_then(|(value, attached)| (self.read)(value, attached))
    }
}

impl<V> Future for Reply<V> {
    type Output = Result<V, Error>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.slot.lock();
        match state.outcome.take() {
            Some(outcome) => {
                drop(state);
                Poll::Ready(self.read(outcome))
            }
            None => {
                state.waker = Some(context.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl<V> fmt::Debug for Reply<V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Reply")
            .field("came", &self.slot.lock().kept)
            .finish()
    }
}

struct Shared<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
}

struct State<T> {
    queue: VecDeque<T>,
    /// No more will come: the crate's side is gone.
    ended: bool,
    /// Nobody takes them any more: the program's side is gone.
    unheard: bool,
    waker: Option<Waker>,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wake(&self, state: MutexGuard<'_, State<T>>) {
        let mut state = state;
        let waker = state.waker.take();
        drop(state);
        self.changed.notify_all();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// The crate's side of [`Events`]. Dropping it ends them.
pub(crate) struct Feed<T> {
    shared: Arc<Shared<T>>,
}

impl<T> Feed<T> {
    /// Sends one; false if nobody takes them any more.
    pub(crate) fn send(&self, value: T) -> bool {
        let mut state = self.shared.lock();
        if state.unheard {
            return false;
        }
        state.queue.push_back(value);
        self.shared.wake(state);
        true
    }
}

impl<T> Drop for Feed<T> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.ended = true;
        self.shared.wake(state);
    }
}

/// A feed and the events it sends.
pub(crate) fn events<T>() -> (Feed<T>, Events<T>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            queue: VecDeque::new(),
            ended: false,
            unheard: false,
            waker: None,
        }),
        changed: Condvar::new(),
    });
    (
        Feed {
            shared: shared.clone(),
        },
        Events {
            shared,
            on_drop: None,
        },
    )
}

/// Events in the order they came: a `Stream` for a task, [`Events::blocking`] for a thread. They
/// end once no more can come.
pub struct Events<T> {
    shared: Arc<Shared<T>>,
    on_drop: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl<T> Events<T> {
    /// Runs `then` when the program drops these: the crate stops what fed them.
    pub(crate) fn on_drop(mut self, then: impl FnOnce() + Send + Sync + 'static) -> Events<T> {
        self.on_drop = Some(Box::new(then));
        self
    }

    /// The next one if it has come, without waiting.
    pub fn try_next(&mut self) -> Option<T> {
        self.shared.lock().queue.pop_front()
    }

    /// The next one, waiting at most this long; nothing if none came in time or none will come.
    pub fn next_within(&mut self, time: Duration) -> Option<T> {
        let deadline = Instant::now() + time;
        let mut state = self.shared.lock();
        loop {
            if let Some(value) = state.queue.pop_front() {
                return Some(value);
            }
            let now = Instant::now();
            if state.ended || now >= deadline {
                return None;
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Whether they have ended: no more will come, and all that came was taken.
    pub fn is_ended(&self) -> bool {
        let state = self.shared.lock();
        state.ended && state.queue.is_empty()
    }

    /// The events for a thread that may wait: an `Iterator` whose `next` waits for the next one
    /// and gives nothing once no more will come. Never on a runtime's thread.
    pub fn blocking(&mut self) -> Blocking<'_, T> {
        Blocking { events: self }
    }

    /// Waits for the next one; nothing once no more will come.
    fn wait_next(&mut self) -> Option<T> {
        let mut state = self.shared.lock();
        loop {
            if let Some(value) = state.queue.pop_front() {
                return Some(value);
            }
            if state.ended {
                return None;
            }
            state = self
                .shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// [`Events`] taken by a thread that waits for each: see [`Events::blocking`].
pub struct Blocking<'a, T> {
    events: &'a mut Events<T>,
}

impl<T> Iterator for Blocking<'_, T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.events.wait_next()
    }
}

impl<T> Stream for Events<T> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<T>> {
        let mut state = self.shared.lock();
        if let Some(value) = state.queue.pop_front() {
            return Poll::Ready(Some(value));
        }
        if state.ended {
            return Poll::Ready(None);
        }
        state.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

impl<T> Drop for Events<T> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.unheard = true;
        let dropped = std::mem::take(&mut state.queue);
        drop(state);
        drop(dropped);
        if let Some(then) = self.on_drop.take() {
            then();
        }
    }
}

impl<T> fmt::Debug for Events<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.shared.lock();
        formatter
            .debug_struct("Events")
            .field("waiting", &state.queue.len())
            .field("ended", &state.ended)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;
    use std::thread;

    use serde_json::json;

    use super::*;

    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn as_value(value: Value, _: Vec<u8>) -> Result<Value, Error> {
        Ok(value)
    }

    #[test]
    fn a_reply_comes_to_a_thread_that_waits() {
        let (keeper, reply) = promise(as_value);
        let keeper = thread::spawn(move || keeper.keep(Ok((json!(7), Vec::new()))));
        assert_eq!(reply.wait().unwrap(), json!(7));
        keeper.join().unwrap();
    }

    #[test]
    fn a_reply_wakes_the_task_that_polled_it() {
        let (keeper, mut reply) = promise(as_value);
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut reply).poll(&mut context).is_pending());
        keeper.keep(Ok((json!("done"), Vec::new())));
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            Pin::new(&mut reply).poll(&mut context),
            Poll::Ready(Ok(json!("done")))
        );
    }

    #[test]
    fn a_promise_dropped_unkept_says_unreached() {
        let (keeper, reply) = promise(as_value);
        drop(keeper);
        assert_eq!(reply.wait().unwrap_err().kind(), Some(ErrorKind::Unreached));
        let (_keeper, reply) = promise(as_value);
        let reply = reply.wait_within(Duration::from_millis(10)).unwrap_err();
        assert!(format!("{reply:?}").contains("came: false"));
    }

    #[test]
    fn events_come_in_order_and_end_with_their_feed() {
        let (feed, mut events) = events();
        let feeder = thread::spawn(move || {
            for number in 0..100 {
                assert!(feed.send(number));
            }
        });
        let got: Vec<i32> = events.blocking().collect();
        feeder.join().unwrap();
        assert_eq!(got, (0..100).collect::<Vec<_>>());
        assert!(events.is_ended());
    }

    #[test]
    fn events_wake_a_stream_and_tell_the_feed_when_nobody_listens() {
        let (feed, mut events) = events();
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut events).poll_next(&mut context).is_pending());
        feed.send("one");
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            Pin::new(&mut events).poll_next(&mut context),
            Poll::Ready(Some("one"))
        );
        let dropped = Arc::new(AtomicUsize::new(0));
        let events = {
            let dropped = dropped.clone();
            events.on_drop(move || {
                dropped.fetch_add(1, Ordering::SeqCst);
            })
        };
        drop(events);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(!feed.send("two"), "nobody listens");
    }

    #[test]
    fn waiting_within_a_time_gives_nothing_in_time() {
        let (_feed, mut events) = events::<u8>();
        assert_eq!(events.next_within(Duration::from_millis(10)), None);
        assert_eq!(events.try_next(), None);
        assert!(!events.is_ended());
    }
}
