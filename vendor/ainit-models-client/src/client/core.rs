//! The client's thread: it reaches the model program ([`start`]), greets it, holds and
//! subscribes again after every new connection, and closes the pipe once nothing needs it. What
//! goes on the pipe and what comes back is in [`talk`].

mod start;
mod talk;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::{fmt, thread};

use serde_json::{Map, Value, json};

use self::start::{BUSY_MS, Reaching};
use super::{Ask, Command, Held, HoldState, Mode, Program, Queue, Status, trial_exe};
use crate::events::{Feed, Promise};
use crate::frame;
use crate::install;
use crate::installed::{self, Installation, Watch};
use crate::pipe::{self, Pipe, Server};
use crate::tasks::{Hold, Part};
use crate::win::{self, Woke};
use crate::wire::{API, Error, ErrorKind, Want};

/// The client's thread and all it knows.
pub(super) struct Core {
    program: Program,
    mode: Mode,
    queue: Arc<Queue>,
    watch: Watch,
    /// The installation as last seen.
    seen: Option<Installation>,
    installations: Vec<Feed<Option<Installation>>>,
    connection: Option<Connection>,
    generation: u64,
    /// Where reaching the model program stands.
    reaching: Reaching,
    /// Copies started without a pipe since the last hello answered.
    launches: u32,
    /// Connections in a row that broke before hello's answer: a copy ending as this client came
    /// takes one more look, a server that closes each one is said not to start.
    attempts: u32,
    /// Connections in a row that broke without answering anything but hello: the second waits
    /// for a new fact, so a program that falls on what the client sends again isn't started
    /// again and again.
    barren: u32,
    /// The program's wants as it last named them; nothing until it names any.
    wants: Option<Vec<Want>>,
    /// Replies to `wants` that the next hello keeps.
    wants_waiting: Vec<Promise>,
    /// Changes of wants on the way, as `want` and `unwant`.
    batches: HashMap<u64, Batch>,
    next_batch: u64,
    /// Requests waiting for a connection.
    asks: VecDeque<Ask>,
    holds: BTreeMap<u64, HoldEntry>,
    subscriptions: BTreeMap<u64, Subscription>,
    /// Whether to try reaching the model program: false after a try failed, until a new fact.
    may_try: bool,
    stopping: bool,
}

struct Connection {
    pipe: Arc<Pipe>,
    generation: u64,
    greeted: bool,
    /// The model program refused this client's api: only `update` goes now (`docs/protocol.md`,
    /// section 3).
    refused: Option<Error>,
    /// A write failed: nothing more goes, and the connection ends when its reader has read all
    /// that came — answers that came before the break still count.
    unwritable: bool,
    /// Whether anything but hello was answered: a connection that answered nothing more and broke
    /// is barren.
    answered: bool,
    next_id: u64,
    /// The wants the hello named, until its answer.
    hello_wants: Option<Vec<Want>>,
    /// The wants the model program has from this connection; nothing if it has others.
    delivered: Option<Vec<Want>>,
    waiting: HashMap<u64, Awaiting>,
    /// The ids of calls on the pipe, by the program's numbers.
    calls: HashMap<u64, u64>,
    /// The keys of `status` the model program sends: nothing if none, `Some(None)` for all.
    subscribed: Option<Option<BTreeSet<String>>>,
    /// The state as known on this connection.
    view: Value,
}

/// What waits for the answer of a request on the pipe.
enum Awaiting {
    Hello,
    Status(Option<BTreeSet<String>>),
    Hold(u64),
    Wants(u64),
    Ask {
        number: u64,
        promise: Promise,
        parts: Option<Feed<Part>>,
    },
    Nothing,
}

struct Batch {
    remaining: usize,
    promises: Vec<Promise>,
    failed: Option<Error>,
}

struct HoldEntry {
    hold: Hold,
    feed: Feed<HoldState>,
    held: Arc<Mutex<Held>>,
    server: Option<String>,
}

impl HoldEntry {
    fn set(&self, state: HoldState, model: Option<String>) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if model.is_some() {
            held.model = model;
        }
        if held.state != state {
            held.state = state.clone();
            drop(held);
            self.feed.send(state);
        }
    }
}

struct Subscription {
    only: Option<BTreeSet<String>>,
    feed: Feed<Status>,
    /// Whether it has its snapshot of this connection: changes go only after it.
    snapshot: bool,
}

/// Where the model program is and who it must be.
struct Target {
    pipe: String,
    server: Server,
    exe: Option<PathBuf>,
    /// The mutex the model program owns while it runs.
    running: Option<String>,
    /// The mutex its installer and uninstaller own while they work.
    setup: Option<&'static str>,
    /// The environment a started model program gets: the account's own for the installed one,
    /// which serves every program; nothing — this process's — for a trial one.
    environment: Option<Vec<u16>>,
}

/// How many copies the client starts, without a pipe opened, before it says the model program
/// didn't start.
const LAUNCHES: u32 = 3;

fn not_started(what: impl fmt::Display) -> Error {
    Error::client(ErrorKind::NotStarted, what.to_string())
}

fn unreached(what: impl fmt::Display) -> Error {
    Error::client(ErrorKind::Unreached, what.to_string())
}

pub(super) fn only_of(value: &Value, only: &Option<BTreeSet<String>>) -> Value {
    match (value, only) {
        (Value::Object(object), Some(only)) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| only.contains(*key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        _ => value.clone(),
    }
}

impl Core {
    /// The thread's state at the start: nothing connected, nothing asked.
    pub(super) fn new(program: Program, mode: Mode, queue: Arc<Queue>) -> Core {
        Core {
            program,
            mode: mode.clone(),
            queue,
            watch: mode.watch(),
            seen: mode.installation(),
            installations: Vec::new(),
            connection: None,
            generation: 0,
            reaching: Reaching::Idle,
            launches: 0,
            attempts: 0,
            barren: 0,
            wants: None,
            wants_waiting: Vec::new(),
            batches: HashMap::new(),
            next_batch: 1,
            asks: VecDeque::new(),
            holds: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            may_try: true,
            stopping: false,
        }
    }

    pub(super) fn serve(mut self) {
        loop {
            for command in self.queue.take() {
                self.handle(command);
            }
            if self.stopping {
                self.close();
                return;
            }
            self.settle();
            let mut handles = vec![self.queue.wake.raw()];
            let watch_at = self.watch.handle().map(|handle| {
                handles.push(handle);
                handles.len() - 1
            });
            let reaching_from = handles.len();
            handles.extend(self.reaching.handles());
            let timeout = if matches!(self.reaching, Reaching::Busy) {
                BUSY_MS
            } else {
                u32::MAX
            };
            match win::wait_any(&handles, timeout) {
                Ok(Woke::By(at)) if Some(at) == watch_at => self.installation_changed(),
                Ok(Woke::By(at) | Woke::Abandoned(at)) if at >= reaching_from => {
                    self.reaching_woke(at - reaching_from);
                }
                Ok(Woke::TimedOut) => self.busy_passed(),
                Ok(_) => {}
                Err(_) => {
                    // A handle went bad: wait without it rather than wake for it again and again.
                    self.watch = Watch::Nothing;
                    self.reaching = Reaching::Idle;
                    self.may_try = true;
                }
            }
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Ask(ask) => {
                self.may_try = true;
                self.send_ask(ask);
            }
            Command::Cancel(number) => self.cancel(number),
            Command::Wants(wants, promise) => self.wants_named(wants, promise),
            Command::Hold(number, hold, feed, held) => {
                self.may_try = true;
                self.holds.insert(
                    number,
                    HoldEntry {
                        hold,
                        feed,
                        held,
                        server: None,
                    },
                );
                if self.writable() {
                    self.send_hold(number);
                    self.subscribe(false);
                }
            }
            Command::Release(number) => self.release(number),
            Command::Subscribe(number, only, feed) => {
                self.may_try = true;
                self.subscriptions.insert(
                    number,
                    Subscription {
                        only,
                        feed,
                        snapshot: false,
                    },
                );
                // Even with the same keys: the new subscription needs its snapshot.
                self.subscribe(true);
            }
            Command::Unsubscribe(number) => {
                self.subscriptions.remove(&number);
                self.subscribe(false);
            }
            Command::Installations(feed) => {
                if feed.send(self.seen.clone()) {
                    self.installations.push(feed);
                }
            }
            Command::Came(generation, frame) => {
                if self.generation_is(generation) {
                    self.came(frame);
                }
            }
            Command::Broke(generation, why) => {
                if self.generation_is(generation) {
                    self.lost(why);
                }
            }
            Command::Stop => self.stopping = true,
        }
    }

    fn generation_is(&self, generation: u64) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|connection| connection.generation == generation)
    }

    /// Whether requests go on the pipe now: it is greeted, the program's api taken, and writes go.
    fn writable(&self) -> bool {
        self.connection.as_ref().is_some_and(|connection| {
            connection.greeted && connection.refused.is_none() && !connection.unwritable
        })
    }

    /// Whether anything needs the model program.
    fn needed(&self) -> bool {
        !self.asks.is_empty()
            || !self.holds.is_empty()
            || !self.subscriptions.is_empty()
            || !self.wants_waiting.is_empty()
    }

    /// Whether the connection serves nothing any more.
    fn idle(&self) -> bool {
        let Some(connection) = &self.connection else {
            return false;
        };
        let served = connection.greeted && (!self.needed() || connection.refused.is_some());
        served
            && self.batches.is_empty()
            && !connection.unwritable
            && connection
                .waiting
                .values()
                .all(|awaiting| matches!(awaiting, Awaiting::Nothing))
    }

    /// Connects if something needs the model program, and closes the pipe if nothing does.
    fn settle(&mut self) {
        if self.connection.is_none() {
            if self.needed() && self.may_try && matches!(self.reaching, Reaching::Idle) {
                self.reach();
            }
        } else if self.idle() {
            self.close();
        }
    }

    fn target(&self) -> Result<Target, Error> {
        match &self.mode {
            Mode::Installed => {
                let installation = installed::recorded().ok_or_else(|| {
                    Error::client(
                        ErrorKind::NotInstalled,
                        "the model program isn't installed: the installer's record ainit-models_is1 isn't there",
                    )
                })?;
                let pipe = pipe::name().map_err(not_started)?;
                Ok(Target {
                    running: Some(pipe::mutex_of(&pipe)),
                    pipe,
                    server: Server::Exe(installation.exe.clone()),
                    exe: Some(installation.exe),
                    setup: Some(install::SETUP),
                    environment: win::account_environment(),
                })
            }
            Mode::Trial => {
                let installation = trial_exe()
                    .and_then(|exe| installed::trial(&exe))
                    .ok_or_else(|| {
                        Error::client(
                            ErrorKind::NotInstalled,
                            "no trial model program: neither AINIT_MODELS_EXE names one nor is the daily copy there",
                        )
                    })?;
                let pipe = match pipe::env_pipe() {
                    Some(pipe) => pipe,
                    None => pipe::trial_name(&installation.exe).map_err(not_started)?,
                };
                Ok(Target {
                    running: Some(pipe::mutex_of(&pipe)),
                    pipe,
                    server: Server::Exe(installation.exe.clone()),
                    exe: Some(installation.exe),
                    setup: None,
                    environment: None,
                })
            }
            #[cfg(feature = "fake")]
            Mode::Fake(address) => {
                if address.installation().is_none() {
                    return Err(Error::client(
                        ErrorKind::NotInstalled,
                        "the fake model program is uninstalled",
                    ));
                }
                Ok(Target {
                    pipe: address.pipe().to_owned(),
                    server: Server::ThisProcess,
                    exe: None,
                    running: None,
                    setup: None,
                    environment: None,
                })
            }
        }
    }

    fn greet(&mut self, pipe: Arc<Pipe>) {
        // Reached: holds that heard why not wait for the model program's word now.
        for entry in self.holds.values() {
            entry.set(HoldState::Connecting, None);
        }
        self.reaching = Reaching::Idle;
        self.generation += 1;
        let generation = self.generation;
        {
            let pipe = pipe.clone();
            let queue = self.queue.clone();
            thread::Builder::new()
                .name("ainit-models-read".into())
                .spawn(move || read(&pipe, generation, &queue))
                .expect("a thread to read the pipe");
        }
        self.connection = Some(Connection {
            pipe,
            generation,
            greeted: false,
            refused: None,
            unwritable: false,
            answered: false,
            next_id: 1,
            hello_wants: self.wants.clone(),
            delivered: None,
            waiting: HashMap::new(),
            calls: HashMap::new(),
            subscribed: None,
            view: Value::Object(Map::new()),
        });
        let mut hello = json!({
            "api": API,
            "program": self.program.id,
            "name": self.program.name,
            "version": self.program.version,
        });
        if let Some(wants) = &self.wants {
            hello["wants"] = json!(wants);
        }
        self.request("hello", hello, Vec::new(), Awaiting::Hello);
    }

    /// The pipe ended, after all that came on it was read: what waited on it fails as
    /// `unreached`, holds and subscriptions wait for the next connection. It comes at once once
    /// for each break; a second connection in a row that broke without answering anything but
    /// hello waits for a new fact.
    fn lost(&mut self, why: String) {
        let Some(connection) = self.connection.take() else {
            return;
        };
        connection.pipe.close();
        let error = unreached(format!("the pipe to the model program broke: {why}"));
        let greeted = connection.greeted;
        for awaiting in connection.waiting.into_values() {
            match awaiting {
                Awaiting::Ask { promise, .. } => promise.keep(Err(error.clone())),
                // The next hello names the wants: their replies wait for it.
                Awaiting::Wants(batch) => {
                    if let Some(batch) = self.batches.remove(&batch) {
                        self.wants_waiting.extend(batch.promises);
                    }
                }
                Awaiting::Hello | Awaiting::Status(_) | Awaiting::Hold(_) | Awaiting::Nothing => {}
            }
        }
        for entry in self.holds.values_mut() {
            entry.server = None;
        }
        if !greeted {
            self.attempts += 1;
            if self.attempts < LAUNCHES {
                // It was ending as this client came: the next look finds the next copy, and
                // nobody needs to hear of this one.
                self.may_try = true;
            } else {
                self.attempts = 0;
                self.unreachable(not_started(format!(
                    "the model program closed the pipe before it answered hello: {why}"
                )));
            }
            return;
        }
        for entry in self.holds.values() {
            entry.set(HoldState::Connecting, None);
        }
        for subscription in self.subscriptions.values_mut() {
            subscription.snapshot = false;
            subscription.feed.send(Status::Unreached(error.clone()));
        }
        self.barren = if connection.answered {
            0
        } else {
            self.barren + 1
        };
        if self.barren < 2 {
            self.may_try = true;
        } else {
            self.barren = 0;
            self.unreachable(not_started(format!(
                "the model program ends each time right after hello: {why}"
            )));
        }
    }

    /// The model program can't be reached: what waits for it fails, holds and subscriptions hear
    /// why, and the client waits for a new fact to try again.
    fn unreachable(&mut self, error: Error) {
        self.may_try = false;
        self.reaching = Reaching::Idle;
        for ask in self.asks.drain(..) {
            ask.promise.keep(Err(error.clone()));
        }
        for promise in self.wants_waiting.drain(..) {
            promise.keep(Err(error.clone()));
        }
        for entry in self.holds.values() {
            entry.set(HoldState::Unreached(error.clone()), None);
        }
        for subscription in self.subscriptions.values_mut() {
            subscription.snapshot = false;
            subscription.feed.send(Status::Unreached(error.clone()));
        }
    }

    /// Closes the pipe from this side: nothing needs it, or the client stops.
    fn close(&mut self) {
        let Some(connection) = self.connection.take() else {
            return;
        };
        connection.pipe.close();
        let error = unreached("the client closed the pipe");
        for awaiting in connection.waiting.into_values() {
            if let Awaiting::Ask { promise, .. } = awaiting {
                promise.keep(Err(error.clone()));
            }
        }
        for entry in self.holds.values_mut() {
            entry.server = None;
        }
        for subscription in self.subscriptions.values_mut() {
            subscription.snapshot = false;
        }
    }

    fn installation_changed(&mut self) {
        if self.watch.again().is_err() {
            // Windows took the watch back: make it again, or go on without it.
            self.watch = self.mode.watch();
        }
        let now = self.mode.installation();
        if now != self.seen {
            self.seen = now.clone();
            self.installations.retain(|feed| feed.send(now.clone()));
            self.may_try = true;
        }
    }
}

/// Reads the pipe of one connection until it ends, and gives the client's thread each message.
fn read(pipe: &Pipe, generation: u64, queue: &Queue) {
    let mut reader = BufReader::with_capacity(64 << 10, pipe);
    loop {
        match frame::read(&mut reader) {
            Ok(Some(frame)) => queue.push(Command::Came(generation, frame)),
            Ok(None) => {
                queue.push(Command::Broke(
                    generation,
                    "the model program closed it".into(),
                ));
                return;
            }
            Err(error) => {
                queue.push(Command::Broke(generation, error.to_string()));
                return;
            }
        }
    }
}
