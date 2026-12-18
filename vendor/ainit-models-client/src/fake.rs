//! The fake model program, for the tests of programs (`docs/protocol.md`, section 10). It runs
//! in the test's own process, on a pipe of its own, so tests run side by side. The test leads it
//! step by step: each part, answer and change of the state goes when the test says. It speaks
//! the messages of the real one, through the same pipe and frames: both check one protocol.
//!
//! It answers by itself only what has one answer: `hello`, and `status` with the state the test
//! set. Every other request and every notice comes to the test, in order.
//!
//! ```
//! use ainit_models_client::{Models, Program, fake::Fake, tasks::Choose};
//! use serde_json::json;
//!
//! let fake = Fake::start();
//! let models = Models::connect(Program::new("ainitTaskbar", "Taskbar", "0.1.11"), fake.mode());
//! let call = models.choose(Choose::new("он сказал ", &["приет", "привет"], " ").contract("taskbar.typing/1"));
//! let request = fake.request("call");
//! request.part(json!({"waiting": {"reason": "loading"}}));
//! request.answer(json!({"logp": [-27.5, -24.1], "model": "qwen3-0.6b@79346d3",
//!                       "device": "processor", "waited_ms": 0, "ran_ms": 2100}));
//! assert_eq!(call.wait().unwrap().logp, vec![-27.5, -24.1]);
//! ```

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::io::BufReader;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::client::{Mode, merge};
use crate::frame::{self, Frame};
use crate::installed::{Installation, Watch};
use crate::pipe::{Listener, Pipe};
use crate::win::Event;
use crate::wire::{API, Error, ErrorKind, Message};

/// How long a test waits for what the client should send before it fails.
pub const WAIT: Duration = Duration::from_secs(10);

/// Where a client finds a fake model program: give it as [`Mode::Fake`].
#[derive(Clone)]
pub struct Address {
    pipe: String,
    install: Arc<Install>,
}

impl Address {
    pub(crate) fn pipe(&self) -> &str {
        &self.pipe
    }

    pub(crate) fn installation(&self) -> Option<Installation> {
        let version = lock(&self.install.version).clone()?;
        Some(Installation::new(version, "models.exe of the fake"))
    }

    /// An event of its own for each client: the fake sets them all when it is installed or
    /// uninstalled.
    pub(crate) fn watch(&self) -> Watch {
        match Event::new(false) {
            Ok(event) => {
                let event = Arc::new(event);
                lock(&self.install.watchers).push(Arc::downgrade(&event));
                Watch::Event(event)
            }
            Err(_) => Watch::Nothing,
        }
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Address")
            .field("pipe", &self.pipe)
            .finish()
    }
}

struct Install {
    version: Mutex<Option<String>>,
    watchers: Mutex<Vec<Weak<Event>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a client sent that the fake doesn't answer by itself.
#[derive(Debug)]
pub enum Incoming {
    Request(Request),
    Notice(Notice),
}

/// A request of a client, waiting for the test to answer it.
pub struct Request {
    /// The number of the connection it came on, from 1 in the order they came.
    pub connection: u64,
    pub id: u64,
    pub method: String,
    pub params: Value,
    pub attached: Vec<u8>,
    to: Arc<Connection>,
}

impl Request {
    /// Sends a part of the call before its answer: `{"waiting": {"reason": "loading"}}`,
    /// `{"reading": 0.4}`, `{"thinking": true}`, `{"chunk": {…}}`.
    pub fn part(&self, part: Value) {
        let mut params = match part {
            Value::Object(part) => part,
            _ => Map::new(),
        };
        params.insert("id".into(), self.id.into());
        self.to.send(
            json!({"jsonrpc": "2.0", "method": "call.part", "params": params}),
            Vec::new(),
        );
    }

    /// Answers it.
    pub fn answer(self, result: Value) {
        self.answer_with(result, Vec::new());
    }

    /// Answers it, with bytes after the answer.
    pub fn answer_with(self, result: Value, attached: Vec<u8>) {
        let answer = Message::Answer {
            id: self.id,
            outcome: Ok(result),
        };
        self.to.send(answer.to_value(), attached);
    }

    /// Answers it with an error of a task, of this kind and with what it names.
    pub fn fail(self, kind: ErrorKind, details: Value) {
        let details = match details {
            Value::Object(details) => details,
            _ => Map::new(),
        };
        self.fail_with(Error::task(kind, format!("{kind:?} of the fake"), details));
    }

    /// Answers it with this error.
    pub fn fail_with(self, error: Error) {
        let answer = Message::Answer {
            id: self.id,
            outcome: Err(error),
        };
        self.to.send(answer.to_value(), Vec::new());
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Request")
            .field("connection", &self.connection)
            .field("id", &self.id)
            .field("method", &self.method)
            .field("params", &self.params)
            .field("attached", &self.attached.len())
            .finish()
    }
}

/// A notice of a client: `cancel`.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub connection: u64,
    pub method: String,
    pub params: Value,
}

struct Connection {
    number: u64,
    /// The pipe while the connection lives: a break takes it, so that the name goes even while
    /// a test still holds a request of the connection.
    pipe: Mutex<Option<Arc<Pipe>>>,
    writing: Mutex<()>,
    /// The keys of `status` it hears: nothing if none, `Some(None)` for all.
    subscribed: Mutex<Option<Option<BTreeSet<String>>>>,
}

impl Connection {
    fn send(&self, message: Value, attached: Vec<u8>) {
        let _writing = lock(&self.writing);
        self.write(message, attached);
    }

    /// Writes under a writing lock the caller holds. A client gone is a client gone: the test
    /// sees it in what comes next.
    fn write(&self, message: Value, attached: Vec<u8>) {
        let pipe = lock(&self.pipe).clone();
        if let Some(pipe) = pipe {
            let _ = frame::write(&mut &*pipe, &Frame::with(message, attached));
        }
    }

    /// Breaks the connection: its pipe closes now, whoever holds the connection.
    fn break_off(&self) {
        // Taken out first: the lock isn't held while the pipe closes.
        let pipe = lock(&self.pipe).take();
        if let Some(pipe) = pipe {
            pipe.close();
        }
    }
}

#[derive(Default)]
struct Came {
    incoming: VecDeque<Incoming>,
    hellos: VecDeque<Value>,
    subscriptions: VecDeque<Value>,
}

struct Inner {
    address: Address,
    listener: Mutex<Option<Arc<Listener>>>,
    connections: Mutex<Vec<Arc<Connection>>>,
    numbers: AtomicU64,
    came: Mutex<Came>,
    changed: Condvar,
    hello: Mutex<Result<Value, Error>>,
    state: Mutex<Value>,
}

impl Inner {
    fn notify(&self) {
        // Under the lock the waiters check, so none misses it.
        let _came = lock(&self.came);
        self.changed.notify_all();
    }

    /// Waits until `done` says yes, at most [`WAIT`].
    fn wait_until<T>(&self, what: &str, mut done: impl FnMut(&mut Came, &Inner) -> Option<T>) -> T {
        let deadline = Instant::now() + WAIT;
        let mut came = lock(&self.came);
        loop {
            if let Some(found) = done(&mut came, self) {
                return found;
            }
            let now = Instant::now();
            assert!(now < deadline, "the fake waited {WAIT:?} for {what}");
            came = self
                .changed
                .wait_timeout(came, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// A fake model program. Dropping it stops it.
pub struct Fake {
    inner: Arc<Inner>,
}

impl Fake {
    /// Starts a fake model program on a pipe of its own, installed and running.
    pub fn start() -> Fake {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let pipe = format!(
            r"\\.\pipe\ainit.models.fake.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let fake = Fake {
            inner: Arc::new(Inner {
                address: Address {
                    pipe,
                    install: Arc::new(Install {
                        version: Mutex::new(Some("0.0.0-fake".into())),
                        watchers: Mutex::new(Vec::new()),
                    }),
                },
                listener: Mutex::new(None),
                connections: Mutex::new(Vec::new()),
                numbers: AtomicU64::new(1),
                came: Mutex::new(Came::default()),
                changed: Condvar::new(),
                hello: Mutex::new(Ok(json!({
                    "api": API, "apis": [API], "version": "0.0.0-fake",
                    "tasks": ["chat/1", "choose/1", "find_blocks/1", "find_private/1"],
                    "contracts": ["shot.blocks/1", "shot.privacy/1", "taskbar.typing/1"],
                }))),
                state: Mutex::new(json!({
                    "version": "0.0.0-fake", "update": {"state": "none"}, "programs": {},
                    "models": {}, "wants": {}, "holds": {},
                })),
            }),
        };
        fake.resume();
        fake
    }

    /// The mode a client connects to it with.
    pub fn mode(&self) -> Mode {
        Mode::Fake(self.inner.address.clone())
    }

    /// The next request or notice of a client, as it came. Fails the test if nothing comes in
    /// [`WAIT`].
    pub fn next(&self) -> Incoming {
        self.inner
            .wait_until("a request or a notice", |came, _| came.incoming.pop_front())
    }

    /// The next request, which must be of this method.
    pub fn request(&self, method: &str) -> Request {
        match self.next() {
            Incoming::Request(request) if request.method == method => request,
            other => panic!("the fake waited for a request {method}, and came {other:?}"),
        }
    }

    /// The next notice, which must be of this method.
    pub fn notice(&self, method: &str) -> Notice {
        match self.next() {
            Incoming::Notice(notice) if notice.method == method => notice,
            other => panic!("the fake waited for a notice {method}, and came {other:?}"),
        }
    }

    /// Checks that no request or notice comes in this time.
    pub fn nothing_within(&self, time: Duration) {
        thread::sleep(time);
        if let Some(came) = lock(&self.inner.came).incoming.pop_front() {
            panic!("the fake waited for nothing, and came {came:?}");
        }
    }

    /// The parameters of the next `hello`, which the fake answered by itself.
    pub fn hello(&self) -> Value {
        self.inner
            .wait_until("a hello", |came, _| came.hellos.pop_front())
    }

    /// The parameters of the next `status`, which the fake answered with its state.
    pub fn subscription(&self) -> Value {
        self.inner
            .wait_until("a subscription", |came, _| came.subscriptions.pop_front())
    }

    /// How the fake answers every `hello` from now on: an error such as `api_unsupported`.
    pub fn answer_hello(&self, answer: Result<Value, Error>) {
        *lock(&self.inner.hello) = answer;
    }

    /// The whole state that `status` answers with, sent to nobody: changes go with
    /// [`Fake::change`].
    pub fn set_state(&self, state: Value) {
        *lock(&self.inner.state) = state;
    }

    /// The state now.
    pub fn state(&self) -> Value {
        lock(&self.inner.state).clone()
    }

    /// Changes the state by a merge patch and sends the change to every subscribed client, as
    /// much of it as each subscribed to.
    pub fn change(&self, patch: Value) {
        // Under the state's lock while it is sent: a subscription answered meanwhile has the
        // change either in its snapshot or in what follows it.
        let mut state = lock(&self.inner.state);
        merge(&mut state, &patch);
        for connection in lock(&self.inner.connections).iter() {
            let subscribed = lock(&connection.subscribed).clone();
            let Some(only) = subscribed else {
                continue;
            };
            let change = match (&patch, &only) {
                (Value::Object(patch), Some(only)) => Value::Object(
                    patch
                        .iter()
                        .filter(|(key, _)| only.contains(*key))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                ),
                _ => patch.clone(),
            };
            if change.as_object().is_none_or(|change| !change.is_empty()) {
                connection.send(
                    json!({"jsonrpc": "2.0", "method": "status", "params": change}),
                    Vec::new(),
                );
            }
        }
        drop(state);
    }

    /// How many clients are connected now.
    pub fn connections(&self) -> usize {
        lock(&self.inner.connections).len()
    }

    /// Waits until this many clients are connected.
    pub fn wait_connections(&self, count: usize) {
        self.inner
            .wait_until(&format!("{count} connections"), |_, inner| {
                (lock(&inner.connections).len() == count).then_some(())
            });
    }

    /// The model program fell: every pipe closes. The pipe's name stays served, as the program
    /// that a client starts again serves it.
    pub fn break_connections(&self) {
        let broken: Vec<u64> = lock(&self.inner.connections)
            .iter()
            .map(|connection| {
                connection.break_off();
                connection.number
            })
            .collect();
        self.inner
            .wait_until("the broken connections to end", |_, inner| {
                let connections = lock(&inner.connections);
                (!connections
                    .iter()
                    .any(|connection| broken.contains(&connection.number)))
                .then_some(())
            });
    }

    /// The model program ended and nobody serves its pipe until [`Fake::resume`]: a client that
    /// tries finds it not started.
    pub fn stop(&self) {
        if let Some(listener) = lock(&self.inner.listener).take() {
            listener.stop();
        }
        self.break_connections();
    }

    /// Serves the pipe again.
    pub fn resume(&self) {
        let mut listener = lock(&self.inner.listener);
        if listener.is_some() {
            return;
        }
        let bound =
            Arc::new(Listener::bind(&self.inner.address.pipe).expect("the fake's pipe is its own"));
        *listener = Some(bound.clone());
        let inner = self.inner.clone();
        thread::Builder::new()
            .name("ainit-models-fake".into())
            .spawn(move || accept(&inner, &bound))
            .expect("a thread for the fake");
    }

    /// The model program is removed: clients find it not installed and hear the fact.
    pub fn uninstall(&self) {
        self.installed(None);
    }

    /// The model program is installed, or updated, at this version: clients hear the fact.
    pub fn install(&self, version: &str) {
        self.installed(Some(version.to_owned()));
    }

    fn installed(&self, version: Option<String>) {
        let install = &self.inner.address.install;
        *lock(&install.version) = version;
        lock(&install.watchers).retain(|watcher| match watcher.upgrade() {
            Some(event) => {
                event.set();
                true
            }
            None => false,
        });
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop();
    }
}

impl fmt::Debug for Fake {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Fake")
            .field("pipe", &self.inner.address.pipe)
            .field("connections", &self.connections())
            .finish()
    }
}

fn accept(inner: &Arc<Inner>, listener: &Listener) {
    while let Ok(Some(pipe)) = listener.accept() {
        let connection = Arc::new(Connection {
            number: inner.numbers.fetch_add(1, Ordering::Relaxed),
            pipe: Mutex::new(Some(pipe)),
            writing: Mutex::new(()),
            subscribed: Mutex::new(None),
        });
        lock(&inner.connections).push(connection.clone());
        inner.notify();
        let inner = inner.clone();
        thread::Builder::new()
            .name("ainit-models-fake-connection".into())
            .spawn(move || serve(&inner, &connection))
            .expect("a thread for a connection of the fake");
    }
}

fn serve(inner: &Inner, connection: &Arc<Connection>) {
    // Taken out first: a lock held in the condition would be held while it reads, and an answer
    // written meanwhile would wait for it for ever.
    let pipe = lock(&connection.pipe).clone();
    if let Some(pipe) = pipe {
        let mut reader = BufReader::new(&*pipe);
        while let Ok(Some(frame)) = frame::read(&mut reader) {
            came(inner, connection, frame);
        }
    }
    // The pipe goes before the connection does: the name is free once it is gone.
    connection.break_off();
    lock(&inner.connections).retain(|other| !Arc::ptr_eq(other, connection));
    inner.notify();
}

fn came(inner: &Inner, connection: &Arc<Connection>, frame: Frame) {
    let Ok(message) = Message::from_value(frame.message) else {
        return;
    };
    match message {
        Message::Request { id, method, params } if method == "hello" => {
            let outcome = lock(&inner.hello).clone();
            connection.send(Message::Answer { id, outcome }.to_value(), Vec::new());
            lock(&inner.came).hellos.push_back(params);
            inner.notify();
        }
        Message::Request { id, method, params } if method == "status" => {
            let off = params.get("off") == Some(&Value::Bool(true));
            let only: Option<BTreeSet<String>> =
                params.get("only").and_then(Value::as_array).map(|keys| {
                    keys.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                });
            // The state's lock is held until the answer is written: a change waits for it, and
            // goes after the snapshot it isn't in.
            let state_lock = lock(&inner.state);
            let state = state_lock.clone();
            let snapshot = match (&state, &only) {
                (_, _) if off => json!({}),
                (Value::Object(state), Some(only)) => Value::Object(
                    state
                        .iter()
                        .filter(|(key, _)| only.contains(*key))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                ),
                _ => state,
            };
            {
                // Subscribed and answered under its writing lock, so no change slips between.
                let _writing = lock(&connection.writing);
                *lock(&connection.subscribed) = (!off).then_some(only);
                let answer = Message::Answer {
                    id,
                    outcome: Ok(snapshot),
                };
                connection.write(answer.to_value(), Vec::new());
            }
            drop(state_lock);
            lock(&inner.came).subscriptions.push_back(params);
            inner.notify();
        }
        Message::Request { id, method, params } => {
            lock(&inner.came)
                .incoming
                .push_back(Incoming::Request(Request {
                    connection: connection.number,
                    id,
                    method,
                    params,
                    attached: frame.attached,
                    to: connection.clone(),
                }));
            inner.notify();
        }
        Message::Notice { method, params } => {
            lock(&inner.came)
                .incoming
                .push_back(Incoming::Notice(Notice {
                    connection: connection.number,
                    method,
                    params,
                }));
            inner.notify();
        }
        // A client answers nothing.
        Message::Answer { .. } => {}
    }
}
