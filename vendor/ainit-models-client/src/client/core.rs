//! The client's thread: it reaches the model program, starting it when nobody serves its pipe and
//! waiting out its installer, greets it, holds and subscribes again after every new connection,
//! and closes the pipe once nothing needs it. What goes on the pipe and what comes back is in
//! [`talk`].

mod talk;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::{fmt, thread};

use serde_json::{Map, Value, json};

use super::{Ask, Command, Held, HoldState, Mode, Program, Queue, Status, trial_exe};
use crate::events::{Feed, Promise};
use crate::frame;
use crate::install;
use crate::installed::{self, Installation, Watch};
use crate::pipe::{self, Pipe, Server};
use crate::tasks::{Hold, Part};
use crate::win::{self, Handle, Woke};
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
    /// The program's wants as it last named them; nothing until it names any.
    wants: Option<Vec<Want>>,
    /// Replies to `wants` that the next hello keeps.
    wants_waiting: Vec<Promise>,
    /// Changes of wants on the way, as `want` and `unwant`.
    batches: HashMap<u64, Batch>,
    /// Requests waiting for a connection.
    asks: VecDeque<Ask>,
    holds: BTreeMap<u64, HoldEntry>,
    subscriptions: BTreeMap<u64, Subscription>,
    /// Whether to try reaching the model program: false after a try failed, until a new fact.
    may_try: bool,
    /// The installer of the model program, while it works: the client waits for its end.
    setup: Option<Handle>,
    /// The installer's mutex ended a wait without its process ending: look at it once a second.
    setup_polled: bool,
    /// Connections that broke before hello's answer, in a row.
    attempts: u32,
    stopping: bool,
}

struct Connection {
    pipe: Arc<Pipe>,
    generation: u64,
    greeted: bool,
    next_id: u64,
    /// The wants the hello named, until its answer.
    hello_wants: Option<Vec<Want>>,
    /// The wants the model program has from this connection; nothing if it has others.
    delivered: Option<Vec<Want>>,
    waiting: HashMap<u64, Awaiting>,
    /// The ids of calls on the pipe, by the program's numbers.
    calls: HashMap<u64, u64>,
    /// The holds by the model program's ids.
    server_holds: HashMap<String, u64>,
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

/// Why the model program isn't reached now.
enum Missing {
    /// Its installer works: wait for its end.
    Installing(Handle),
    Error(Error),
}

/// Where the model program is and who it must be.
struct Target {
    pipe: String,
    server: Server,
    exe: Option<PathBuf>,
    /// The mutex the model program holds while it runs.
    running: Option<String>,
    /// The mutex its installer and uninstaller hold while they work.
    setup: Option<&'static str>,
}

/// How long the installer's mutex is looked at again when it ended a wait without its process
/// ending, and how often a launched model program's pipe is looked for: Windows has no event for
/// a pipe that appears.
const LOOK_AGAIN_MS: u32 = 20;
/// How many times the client starts the model program, or connects to it, before it says it
/// didn't start: a copy that was ending as this one came takes one more.
const LAUNCHES: u32 = 3;
const SETUP_LOOK_AGAIN_MS: u32 = 1000;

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
            wants: None,
            wants_waiting: Vec::new(),
            batches: HashMap::new(),
            asks: VecDeque::new(),
            holds: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            may_try: true,
            setup: None,
            setup_polled: false,
            attempts: 0,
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
            let setup_at = match (&self.setup, self.setup_polled) {
                (Some(setup), false) => {
                    handles.push(setup.raw());
                    Some(handles.len() - 1)
                }
                _ => None,
            };
            let timeout = if self.setup.is_some() && self.setup_polled {
                SETUP_LOOK_AGAIN_MS
            } else {
                u32::MAX
            };
            match win::wait_any(&handles, timeout) {
                Ok(Woke::By(at)) if Some(at) == watch_at => self.installation_changed(),
                Ok(Woke::By(at)) if Some(at) == setup_at => self.setup_ended(false),
                Ok(Woke::Abandoned(at)) if Some(at) == setup_at => self.setup_ended(true),
                Ok(Woke::TimedOut) => self.setup_looked_at(),
                Ok(_) => {}
                Err(_) => thread::sleep(Duration::from_millis(100)),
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
                if self.greeted() {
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

    fn greeted(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|connection| connection.greeted)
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
        connection.greeted
            && !self.needed()
            && self.batches.is_empty()
            && connection
                .waiting
                .values()
                .all(|awaiting| matches!(awaiting, Awaiting::Nothing))
    }

    /// Connects if something needs the model program, and closes the pipe if nothing does.
    fn settle(&mut self) {
        if self.connection.is_none() {
            if self.needed() && self.may_try && self.setup.is_none() {
                self.connect();
            }
        } else if self.idle() {
            self.close();
        }
    }

    fn connect(&mut self) {
        self.may_try = false;
        match self.reach() {
            Ok(pipe) => self.greet(pipe),
            Err(Missing::Installing(setup)) => {
                self.setup = Some(setup);
                self.setup_polled = false;
            }
            Err(Missing::Error(error)) => self.unreachable(error),
        }
    }

    fn target(&self) -> Result<Target, Error> {
        let pipe_of = |trial: bool| match pipe::env_pipe() {
            Some(pipe) => Ok(pipe),
            None => pipe::name(trial).map_err(not_started),
        };
        match &self.mode {
            Mode::Installed => {
                let installation = installed::recorded().ok_or_else(|| {
                    Error::client(
                        ErrorKind::NotInstalled,
                        "the model program isn't installed: the installer's record ainit-models_is1 isn't there",
                    )
                })?;
                let pipe = pipe_of(false)?;
                Ok(Target {
                    running: Some(pipe::mutex_of(&pipe, false)),
                    pipe,
                    server: Server::Exe(installation.exe.clone()),
                    exe: Some(installation.exe),
                    setup: Some(install::SETUP),
                })
            }
            Mode::Trial => {
                let installation = trial_exe()
                    .and_then(|exe| installed::trial(&exe))
                    .ok_or_else(|| {
                        Error::client(
                            ErrorKind::NotInstalled,
                            "no trial model program: AINIT_MODELS_EXE names no models.exe",
                        )
                    })?;
                let pipe = pipe_of(true)?;
                Ok(Target {
                    running: Some(pipe::mutex_of(&pipe, true)),
                    pipe,
                    server: Server::Exe(installation.exe.clone()),
                    exe: Some(installation.exe),
                    setup: None,
                })
            }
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
                })
            }
        }
    }

    /// Opens the pipe, starting the model program if nobody serves it, and checks its server.
    fn reach(&mut self) -> Result<Arc<Pipe>, Missing> {
        let target = self.target().map_err(Missing::Error)?;
        for _ in 0..LAUNCHES {
            let pipe = match Pipe::open(&target.pipe) {
                Ok(Some(pipe)) => pipe,
                Ok(None) => self.start(&target)?,
                Err(error) => {
                    return Err(Missing::Error(not_started(format!(
                        "the pipe of the model program doesn't open: {error}"
                    ))));
                }
            };
            match pipe.check_server(&target.server) {
                Ok(()) => return Ok(Arc::new(pipe)),
                // Another account's process, or another file: the client sends it nothing.
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    pipe.close();
                    return Err(Missing::Error(not_started(error)));
                }
                // The server ended as this client came: the next try finds the next copy.
                Err(_) => pipe.close(),
            }
        }
        Err(Missing::Error(not_started(
            "the model program ended each time this client came",
        )))
    }

    /// Starts the model program and waits for its pipe, as long as its process lives.
    fn start(&mut self, target: &Target) -> Result<Pipe, Missing> {
        if let Some(setup) = target.setup.and_then(win::open_mutex) {
            // Its installer works: a model program started now would hold the files it replaces.
            return Err(Missing::Installing(setup));
        }
        let Some(exe) = &target.exe else {
            return Err(Missing::Error(not_started("the model program doesn't run")));
        };
        let look = |target: &Target| match Pipe::open(&target.pipe) {
            Ok(pipe) => Ok(pipe),
            Err(error) => Err(Missing::Error(not_started(format!(
                "the pipe of the model program doesn't open: {error}"
            )))),
        };
        let stopped = || Missing::Error(unreached("the client stops"));
        for _ in 0..LAUNCHES {
            let process = win::launch(exe, "").map_err(|error| {
                Missing::Error(not_started(format!(
                    "{} doesn't start: {error}",
                    exe.display()
                )))
            })?;
            loop {
                if let Some(pipe) = look(target)? {
                    return Ok(pipe);
                }
                if self.queue.stop_asked() {
                    return Err(stopped());
                }
                match win::wait_any(&[process.raw()], LOOK_AGAIN_MS) {
                    Ok(Woke::TimedOut) => {}
                    _ => break,
                }
            }
            // It ended: another copy holds the mutex. One that starts opens its pipe; one that
            // ends lets the mutex go, and then this one starts again.
            while let Some(_running) = target.running.as_deref().and_then(win::open_mutex) {
                if let Some(pipe) = look(target)? {
                    return Ok(pipe);
                }
                if self.queue.stop_asked() {
                    return Err(stopped());
                }
                thread::sleep(Duration::from_millis(u64::from(LOOK_AGAIN_MS)));
            }
            if let Some(pipe) = look(target)? {
                return Ok(pipe);
            }
        }
        Err(Missing::Error(not_started(format!(
            "{} ended without opening its pipe",
            exe.display()
        ))))
    }

    fn greet(&mut self, pipe: Arc<Pipe>) {
        // Reached: holds that heard why not wait for the model program's word now.
        for entry in self.holds.values() {
            entry.set(HoldState::Connecting, None);
        }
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
            next_id: 1,
            hello_wants: self.wants.clone(),
            delivered: None,
            waiting: HashMap::new(),
            calls: HashMap::new(),
            server_holds: HashMap::new(),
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
    /// The pipe broke: what waited on it fails as `unreached`, holds and subscriptions wait for
    /// the next connection, which comes at once if this one was good.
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
        if greeted {
            // A connection that worked broke: holds and subscriptions hear it.
            for entry in self.holds.values() {
                entry.set(HoldState::Connecting, None);
            }
            for subscription in self.subscriptions.values_mut() {
                subscription.snapshot = false;
                subscription.feed.send(Status::Unreached(error.clone()));
            }
            self.attempts = 0;
            self.may_try = true;
        } else if self.attempts + 1 < LAUNCHES {
            // It was ending as this client came: the next try finds the next copy, and nobody
            // needs to hear of this one.
            self.attempts += 1;
            self.may_try = true;
        } else {
            self.attempts = 0;
            self.unreachable(not_started(format!(
                "the model program closed the pipe before it answered hello: {why}"
            )));
        }
    }

    /// The model program can't be reached: what waits for it fails, holds and subscriptions hear
    /// why, and the client waits for a new fact to try again.
    fn unreachable(&mut self, error: Error) {
        self.may_try = false;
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
        let _ = self.watch.again();
        let now = self.mode.installation();
        if now != self.seen {
            self.seen = now.clone();
            self.installations.retain(|feed| feed.send(now.clone()));
            self.may_try = true;
        }
    }

    /// The installer's mutex ended a wait: it was left by its process, or released.
    fn setup_ended(&mut self, abandoned: bool) {
        if let Some(setup) = self.setup.take() {
            // The wait took the mutex: give it back.
            win::release_mutex(&setup);
            if !abandoned {
                // Its owner released it but may live on: look at it again without waiting on it.
                self.setup = Some(setup);
                self.setup_polled = true;
                return;
            }
        }
        self.may_try = true;
    }

    /// A look at the installer's mutex, once a second, while it can't be waited for.
    fn setup_looked_at(&mut self) {
        if self.setup.is_some() && win::open_mutex(install::SETUP).is_none() {
            self.setup = None;
            self.setup_polled = false;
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
