//! [`Models`]: a program's link to the model program. The crate's own thread serves the pipe: it
//! reaches the model program and starts it when it isn't running, greets it, names the
//! program's wants and holds again after every new connection, and closes the pipe once nothing
//! needs it, so that the model program can end. Every request returns at once, with a handle.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;
use std::{env, fmt, thread};

use serde_json::{Map, Value, json};

use crate::events::{Events, Feed, Outcome, Promise, Reply, events, promise};
use crate::fake::Address;
use crate::frame::{self, Frame};
use crate::install;
use crate::installed::{self, Installation, Watch};
use crate::pipe::{self, Pipe, Server};
use crate::tasks::{
    Adopt, Adopted, Answer, Chat, Chatted, Choose, Chosen, FindBlocks, FindPrivate, FoundBlocks,
    FoundPrivate, Hold, Part, Request, Settings, Task, read_as,
};
use crate::win::{self, Event, Handle, Woke};
use crate::wire::{API, Device, Error, ErrorKind, Fact, Message, Reason, Want};

/// The program that talks: its `AppId` of the installer, which is also its name in the list of
/// programs (`ainitTaskbar`, `ainitShot`, `ainit-agent`), its name for people, and its version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub id: String,
    pub name: String,
    pub version: String,
}

impl Program {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        version: impl Into<String>,
    ) -> Program {
        Program {
            id: id.into(),
            name: name.into(),
            version: version.into(),
        }
    }
}

/// Which model program to talk to: the program says it, not the profile of its build
/// (`docs/protocol.md`, section 1).
#[derive(Clone, Debug)]
pub enum Mode {
    /// The installed one, found by the installer's record.
    Installed,
    /// The trial one: `AINIT_MODELS_EXE` names its `models.exe`.
    Trial,
    /// The fake one of a test: [`Fake::mode`](crate::fake::Fake::mode).
    Fake(Address),
}

impl Mode {
    fn installation(&self) -> Option<Installation> {
        match self {
            Mode::Installed => installed::recorded(),
            Mode::Trial => installed::trial(&trial_exe()?),
            Mode::Fake(address) => address.installation(),
        }
    }

    fn watch(&self) -> Watch {
        let watch = match self {
            Mode::Installed => Watch::registry(),
            Mode::Trial => match trial_exe().as_deref().and_then(std::path::Path::parent) {
                Some(folder) => Watch::folder(folder),
                None => Ok(Watch::Nothing),
            },
            Mode::Fake(address) => Ok(address.watch()),
        };
        // Without a watch, the client learns of an installation by the next call or hold.
        watch.unwrap_or(Watch::Nothing)
    }
}

fn trial_exe() -> Option<PathBuf> {
    env::var_os("AINIT_MODELS_EXE")
        .filter(|exe| !exe.is_empty())
        .map(PathBuf::from)
}

/// The state of the model program, as a subscription to `status` brings it
/// (`docs/protocol.md`, 5.4).
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// The whole state, of the keys subscribed to: it replaces what was known before. It comes
    /// first, and again after every new connection.
    Snapshot(Value),
    /// What changed, as a merge patch of RFC 7386: [`merge`] applies it.
    Change(Value),
    /// The model program can't be reached now: `not_installed`, `not_started`, or `unreached`
    /// when the pipe broke. The client tries again by itself, and a snapshot comes when it
    /// succeeds.
    Unreached(Error),
}

/// The state of the model program kept whole from a subscription: a snapshot replaces it, a
/// change merges into it. Every program needs the same, so it is here.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    /// The state as last known: empty until the first snapshot.
    pub state: Value,
    /// Why the model program can't be reached now, if it can't: the state is the last known
    /// then, and the next snapshot replaces it.
    pub unreached: Option<Error>,
}

impl View {
    /// Takes in an event of the subscription.
    pub fn apply(&mut self, status: Status) {
        match status {
            Status::Snapshot(state) => {
                self.state = state;
                self.unreached = None;
            }
            Status::Change(patch) => merge(&mut self.state, &patch),
            Status::Unreached(error) => self.unreached = Some(error),
        }
    }
}

/// Applies a merge patch of RFC 7386: a `null` removes its key, an object merges into the
/// object, anything else replaces.
pub fn merge(target: &mut Value, patch: &Value) {
    let Value::Object(patch) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let Value::Object(target) = target else {
        unreachable!("made an object above");
    };
    for (key, value) in patch {
        if value.is_null() {
            target.remove(key);
        } else {
            merge(target.entry(key.clone()).or_insert(Value::Null), value);
        }
    }
}

/// Where a hold is (`docs/protocol.md`, 5.2).
#[derive(Clone, Debug, PartialEq)]
pub enum HoldState {
    /// The client is reaching the model program, or starting it, or waiting for its installer.
    Connecting,
    /// The model program can't be reached: `not_installed`, `not_started`, `api_unsupported`.
    /// The client tries again on the next fact: an installation, a new call, hold or want.
    Unreached(Error),
    /// The model waits, for this fact.
    Waiting(Fact),
    /// The model is loading into memory.
    Loading,
    /// The model is loaded: where, and for `chat` its window and slots.
    Ready {
        device: Device,
        window: Option<u64>,
        slots: Option<u64>,
    },
    /// The model failed, for this fact. The hold leaves this state by itself, on a fact only.
    Failed(Fact),
    /// The model program refused the hold: it isn't made right.
    Refused(Error),
}

impl HoldState {
    /// The state of a hold as `status` shows it.
    fn read(entry: &Value) -> HoldState {
        let fact = || {
            let mut details = entry.as_object().cloned().unwrap_or_default();
            for own in [
                "program", "task", "contract", "model", "urgency", "why", "state", "reason",
                "device",
            ] {
                details.remove(own);
            }
            let reason = entry
                .get("reason")
                .and_then(|reason| serde_json::from_value(reason.clone()).ok())
                .unwrap_or(Reason::Other);
            Fact { reason, details }
        };
        match entry.get("state").and_then(Value::as_str) {
            Some("loading") => HoldState::Loading,
            Some("ready") => HoldState::Ready {
                device: entry
                    .get("device")
                    .and_then(|device| serde_json::from_value(device.clone()).ok())
                    .unwrap_or(Device::Processor),
                window: entry.get("window").and_then(Value::as_u64),
                slots: entry.get("slots").and_then(Value::as_u64),
            },
            Some("failed") => HoldState::Failed(fact()),
            _ => HoldState::Waiting(fact()),
        }
    }
}

/// A program's link to the model program. Cheap to clone: clones share one connection.
#[derive(Clone)]
pub struct Models {
    link: Arc<Link>,
}

impl fmt::Debug for Models {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Models").finish_non_exhaustive()
    }
}

/// What every handle shares: the queue of the client's thread. When the last handle goes, the
/// thread closes the pipe and ends.
struct Link {
    queue: Arc<Queue>,
    mode: Mode,
    numbers: AtomicU64,
}

impl Link {
    fn number(&self) -> u64 {
        self.numbers.fetch_add(1, Ordering::Relaxed)
    }

    fn send(&self, command: Command) {
        self.queue.push(command);
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.queue.push(Command::Stop);
    }
}

/// The commands for the client's thread, and its wake.
struct Queue {
    commands: Mutex<VecDeque<Command>>,
    wake: Event,
}

impl Queue {
    fn push(&self, command: Command) {
        self.commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(command);
        self.wake.set();
    }

    fn take(&self) -> VecDeque<Command> {
        std::mem::take(&mut *self.commands.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn stop_asked(&self) -> bool {
        self.commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|command| matches!(command, Command::Stop))
    }
}

enum Command {
    Ask(Ask),
    Cancel(u64),
    Wants(Vec<Want>, Promise),
    Hold(u64, Hold, Feed<HoldState>, Arc<Mutex<Held>>),
    Release(u64),
    Subscribe(u64, Option<BTreeSet<String>>, Feed<Status>),
    Unsubscribe(u64),
    Installations(Feed<Option<Installation>>),
    /// A message came on the connection of this generation.
    Came(u64, Frame),
    /// The connection of this generation broke.
    Broke(u64, String),
    Stop,
}

/// A request of the program, waiting to go.
struct Ask {
    /// The program's number of a call, for `cancel`; 0 for what isn't a call.
    number: u64,
    method: &'static str,
    params: Value,
    attached: Vec<u8>,
    promise: Promise,
    parts: Option<Feed<Part>>,
}

/// What a hold's handle reads without waiting.
#[derive(Debug)]
struct Held {
    state: HoldState,
    model: Option<String>,
}

impl Models {
    /// Makes the link. Nothing is sent yet: the client reaches the model program when something
    /// needs it, and starts it if it isn't running.
    pub fn connect(program: Program, mode: Mode) -> Models {
        let queue = Arc::new(Queue {
            commands: Mutex::new(VecDeque::new()),
            wake: Event::new(false).expect("an event for the client's thread"),
        });
        let core = Core {
            program,
            mode: mode.clone(),
            queue: queue.clone(),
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
            stopping: false,
        };
        thread::Builder::new()
            .name("ainit-models".into())
            .spawn(move || core.serve())
            .expect("a thread for the client");
        Models {
            link: Arc::new(Link {
                queue,
                mode,
                numbers: AtomicU64::new(1),
            }),
        }
    }

    /// Names all wants of the program at once (`docs/protocol.md`, 5.1): they replace those it
    /// named before, also those the model program kept on its disk. Name them right after
    /// connecting and on every change of the program's settings; an empty list takes them all
    /// back. The reply comes when the model program has them.
    pub fn wants(&self, wants: &[Want]) -> Reply<()> {
        let (promise, reply) = promise(|_, _| Ok(()));
        self.link.send(Command::Wants(wants.to_vec(), promise));
        reply
    }

    /// Holds a model for a task: it stays loaded while the handle lives, and the client holds it
    /// again after every new connection.
    pub fn hold(&self, hold: Hold) -> Holding {
        let number = self.link.number();
        let (feed, states) = events();
        let held = Arc::new(Mutex::new(Held {
            state: HoldState::Connecting,
            model: None,
        }));
        self.link
            .send(Command::Hold(number, hold, feed, held.clone()));
        Holding {
            link: self.link.clone(),
            number,
            held,
            states,
        }
    }

    /// `choose/1`: how likely each variant is in its place.
    pub fn choose(&self, choose: Choose) -> Call<Chosen> {
        self.task(choose)
    }

    /// `find_private/1`: the private pieces of a text.
    pub fn find_private(&self, find: FindPrivate) -> Call<FoundPrivate> {
        self.task(find)
    }

    /// `find_blocks/1`: the blocks of a window's picture.
    pub fn find_blocks(&self, find: FindBlocks) -> Call<FoundBlocks> {
        self.task(find)
    }

    /// `chat/1`: a conversation; its parts come while it runs.
    pub fn chat(&self, chat: Chat) -> Call<Chatted> {
        self.task(chat)
    }

    /// A task by its form and its parameters as they go on the pipe: for a task this client
    /// doesn't know yet.
    pub fn call(&self, task: &str, params: Map<String, Value>, attached: Vec<u8>) -> Call<Answer> {
        let mut params = params;
        params.insert("task".into(), task.into());
        self.send_call(
            Ok(Request {
                params: Value::Object(params),
                attached,
            }),
            |result, attached| Ok(Answer { result, attached }),
        )
    }

    fn task<T: Task>(&self, task: T) -> Call<T::Answer> {
        self.send_call(task.request(), T::read)
    }

    fn send_call<A>(
        &self,
        request: Result<Request, Error>,
        read: fn(Value, Vec<u8>) -> Result<A, Error>,
    ) -> Call<A> {
        let number = self.link.number();
        let (promise, reply) = promise(read);
        let (feed, parts) = events();
        match request {
            Ok(request) => self.link.send(Command::Ask(Ask {
                number,
                method: "call",
                params: request.params,
                attached: request.attached,
                promise,
                parts: Some(feed),
            })),
            Err(error) => promise.keep(Err(error)),
        }
        Call {
            reply: Some(reply),
            parts,
            link: self.link.clone(),
            number,
            settled: false,
        }
    }

    /// Subscribes to the state of the model program: a snapshot, then the changes. `only` names
    /// the keys of the snapshot to hear of, such as `["holds"]`; empty — all of them, as the
    /// section Models needs while it is open. Dropping the events ends the subscription.
    pub fn status(&self, only: &[&str]) -> Events<Status> {
        let number = self.link.number();
        let (feed, events) = events();
        let only = (!only.is_empty()).then(|| only.iter().map(|key| key.to_string()).collect());
        self.link.send(Command::Subscribe(number, only, feed));
        let link = self.link.clone();
        events.on_drop(move || link.send(Command::Unsubscribe(number)))
    }

    /// Changes settings shared by every program.
    pub fn settings(&self, settings: Settings) -> Reply<()> {
        self.ask("settings", settings.into_params(), |_, _| Ok(()))
    }

    /// Gives the program's downloaded files to the model program's store. The reply comes when
    /// all are checked: what became of each, in their order.
    pub fn adopt(&self, files: &[Adopt]) -> Reply<Vec<Adopted>> {
        let files: Vec<Value> = files.iter().map(Adopt::to_value).collect();
        self.ask("adopt", json!({ "files": files }), |result, attached| {
            read_as::<Value>(result, attached).and_then(|result| {
                serde_json::from_value(result.get("files").cloned().unwrap_or_default())
                    .map_err(Error::unreadable)
            })
        })
    }

    /// Asks the model program to look for its update now.
    pub fn check_update(&self) -> Reply<()> {
        self.ask("update", json!({"check": true}), |_, _| Ok(()))
    }

    /// Asks the model program to install its ready update now. The pipe breaks while it installs,
    /// and the client connects again.
    pub fn install_update(&self) -> Reply<()> {
        self.ask("update", json!({"install": true}), |_, _| Ok(()))
    }

    fn ask<V>(
        &self,
        method: &'static str,
        params: Value,
        read: fn(Value, Vec<u8>) -> Result<V, Error>,
    ) -> Reply<V> {
        let (promise, reply) = promise(read);
        self.link.send(Command::Ask(Ask {
            number: 0,
            method,
            params,
            attached: Vec::new(),
            promise,
            parts: None,
        }));
        reply
    }

    /// Installs the model program from its releases on models.ainit.tech, if it isn't
    /// installed: for the section Models, when the person asks. The steps come as they go; the
    /// last is `Installed` or `Failed`. Clients that wait for the model program hear the fact of
    /// the installation by themselves.
    pub fn install(&self) -> Events<install::Step> {
        install::start(install::Source::official())
    }

    /// The same from another source: the release server of a test machine with its test key.
    pub fn install_from(&self, source: install::Source) -> Events<install::Step> {
        install::start(source)
    }

    /// The installed model program now, as Windows tells it: no connection is made.
    pub fn installation(&self) -> Option<Installation> {
        self.link.mode.installation()
    }

    /// The installed model program now, and then each time it changes: it was installed,
    /// updated or removed. No connection is made, and nothing is asked again and again.
    pub fn installations(&self) -> Events<Option<Installation>> {
        let (feed, events) = events();
        self.link.send(Command::Installations(feed));
        let link = self.link.clone();
        events.on_drop(move || drop(link))
    }
}

/// A call of a task: await it, or [`Call::wait`] for it. Its parts come in [`Call::parts`]
/// before the answer. A call dropped before its answer is cancelled.
pub struct Call<A> {
    reply: Option<Reply<A>>,
    parts: Events<Part>,
    link: Arc<Link>,
    number: u64,
    settled: bool,
}

impl<A> Call<A> {
    /// The parts that come before the answer: they end when it comes.
    pub fn parts(&mut self) -> &mut Events<Part> {
        &mut self.parts
    }

    /// Cancels the call: the model stops after the portion it began, and the answer is the
    /// error `cancelled`.
    pub fn cancel(&self) {
        self.link.send(Command::Cancel(self.number));
    }

    /// Waits for the answer.
    pub fn wait(mut self) -> Result<A, Error> {
        let reply = self.reply.take().expect("a call is waited for once");
        self.settled = true;
        reply.wait()
    }

    /// Waits for the answer at most this long; the call comes back if it hasn't come.
    pub fn wait_within(mut self, time: Duration) -> Result<Result<A, Error>, Call<A>> {
        let reply = self.reply.take().expect("a call is waited for once");
        match reply.wait_within(time) {
            Ok(answer) => {
                self.settled = true;
                Ok(answer)
            }
            Err(reply) => {
                self.reply = Some(reply);
                Err(self)
            }
        }
    }
}

impl<A> Future for Call<A> {
    type Output = Result<A, Error>;

    fn poll(mut self: std::pin::Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let reply = self
            .reply
            .as_mut()
            .expect("a call is not awaited after its answer");
        let poll = std::pin::Pin::new(reply).poll(context);
        if poll.is_ready() {
            self.settled = true;
            self.reply = None;
        }
        poll
    }
}

impl<A> Drop for Call<A> {
    fn drop(&mut self) {
        if !self.settled {
            self.link.send(Command::Cancel(self.number));
        }
    }
}

impl<A> fmt::Debug for Call<A> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Call")
            .field("number", &self.number)
            .field("settled", &self.settled)
            .finish()
    }
}

/// The handle of a hold: the model stays held while it lives, across new connections. Its state
/// comes in [`Holding::states`]; dropping it releases the model.
pub struct Holding {
    link: Arc<Link>,
    number: u64,
    held: Arc<Mutex<Held>>,
    states: Events<HoldState>,
}

impl Holding {
    /// The state now.
    pub fn state(&self) -> HoldState {
        self.lock().state.clone()
    }

    /// The model held, as the model program chose it for a contract or as named.
    pub fn model(&self) -> Option<String> {
        self.lock().model.clone()
    }

    /// Each new state, as it comes.
    pub fn states(&mut self) -> &mut Events<HoldState> {
        &mut self.states
    }

    /// Releases the model: the same as dropping the handle.
    pub fn release(self) {}

    fn lock(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        self.link.send(Command::Release(self.number));
    }
}

impl fmt::Debug for Holding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Holding")
            .field("state", &self.state())
            .finish()
    }
}

/// The client's thread and all it knows.
struct Core {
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
    running: Option<&'static str>,
    /// The mutex its installer and uninstaller hold while they work.
    setup: Option<&'static str>,
}

/// How long the installer's mutex is looked at again when it ended a wait without its process
/// ending, and how often a launched model program's pipe is looked for: Windows has no event for
/// a pipe that appears.
const LOOK_AGAIN_MS: u32 = 20;
const SETUP_LOOK_AGAIN_MS: u32 = 1000;

fn not_started(what: impl fmt::Display) -> Error {
    Error::client(ErrorKind::NotStarted, what.to_string())
}

fn unreached(what: impl fmt::Display) -> Error {
    Error::client(ErrorKind::Unreached, what.to_string())
}

fn only_of(value: &Value, only: &Option<BTreeSet<String>>) -> Value {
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
    fn serve(mut self) {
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
        let pipe_named = env::var("AINIT_MODELS_PIPE")
            .ok()
            .filter(|pipe| !pipe.is_empty());
        let pipe_of = |trial: bool| match pipe_named.clone() {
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
                Ok(Target {
                    pipe: pipe_of(false)?,
                    server: Server::Exe(installation.exe.clone()),
                    exe: Some(installation.exe),
                    running: Some(r"Local\ainit.models"),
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
                Ok(Target {
                    pipe: pipe_of(true)?,
                    server: Server::Exe(installation.exe.clone()),
                    exe: Some(installation.exe),
                    running: Some(r"Local\ainit.models.trial"),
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
        let pipe = match Pipe::open(&target.pipe) {
            Ok(Some(pipe)) => pipe,
            Ok(None) => self.start(&target)?,
            Err(error) => {
                return Err(Missing::Error(not_started(format!(
                    "the pipe of the model program doesn't open: {error}"
                ))));
            }
        };
        if let Err(error) = pipe.check_server(&target.server) {
            pipe.close();
            return Err(Missing::Error(not_started(error)));
        }
        Ok(Arc::new(pipe))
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
        let process = win::launch(exe, "").map_err(|error| {
            Missing::Error(not_started(format!(
                "{} doesn't start: {error}",
                exe.display()
            )))
        })?;
        let look = |target: &Target| match Pipe::open(&target.pipe) {
            Ok(pipe) => Ok(pipe),
            Err(error) => Err(Missing::Error(not_started(format!(
                "the pipe of the model program doesn't open: {error}"
            )))),
        };
        loop {
            if let Some(pipe) = look(target)? {
                return Ok(pipe);
            }
            if self.queue.stop_asked() {
                return Err(Missing::Error(unreached("the client stops")));
            }
            match win::wait_any(&[process.raw()], LOOK_AGAIN_MS) {
                Ok(Woke::TimedOut) => {}
                _ => break,
            }
        }
        // It ended. Another copy may have started first: it holds the mutex, and its pipe comes.
        while let Some(_running) = target.running.and_then(win::open_mutex) {
            if let Some(pipe) = look(target)? {
                return Ok(pipe);
            }
            if self.queue.stop_asked() {
                return Err(Missing::Error(unreached("the client stops")));
            }
            thread::sleep(Duration::from_millis(u64::from(LOOK_AGAIN_MS)));
        }
        if let Some(pipe) = look(target)? {
            return Ok(pipe);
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

    /// Sends a request on the connection and notes what waits for its answer. A pipe that
    /// doesn't take it is lost; what waited then fails as `unreached`, and a call goes again on
    /// the next connection, as the model program never saw it.
    fn request(
        &mut self,
        method: &'static str,
        params: Value,
        attached: Vec<u8>,
        awaiting: Awaiting,
    ) {
        let Some(connection) = self.connection.as_mut() else {
            self.not_sent(method, params, attached, awaiting);
            return;
        };
        let id = connection.next_id;
        connection.next_id += 1;
        let message = Message::Request {
            id,
            method: method.into(),
            params,
        }
        .to_value();
        let frame = Frame::with(message, attached);
        match frame::write(&mut &*connection.pipe, &frame) {
            Ok(()) => {
                if let Awaiting::Ask { number, .. } = &awaiting
                    && *number != 0
                {
                    connection.calls.insert(*number, id);
                }
                connection.waiting.insert(id, awaiting);
            }
            Err(error) => {
                self.lost(format!("the pipe doesn't take a message: {error}"));
                let Frame {
                    mut message,
                    attached,
                } = frame;
                let params = message
                    .get_mut("params")
                    .map(Value::take)
                    .unwrap_or_default();
                self.not_sent(method, params, attached, awaiting);
            }
        }
    }

    /// What waited for a request that didn't go. The model program never had it whole: a
    /// request of the program waits for the next connection, first in line, and so do wants.
    /// Holds and the subscription go again with the next hello anyway.
    fn not_sent(
        &mut self,
        method: &'static str,
        params: Value,
        attached: Vec<u8>,
        awaiting: Awaiting,
    ) {
        match awaiting {
            Awaiting::Ask {
                number,
                promise,
                parts,
            } => self.asks.push_front(Ask {
                number,
                method,
                params,
                attached,
                promise,
                parts,
            }),
            Awaiting::Wants(batch) => {
                if let Some(batch) = self.batches.remove(&batch) {
                    self.wants_waiting.extend(batch.promises);
                }
            }
            Awaiting::Hello | Awaiting::Status(_) | Awaiting::Hold(_) | Awaiting::Nothing => {}
        }
    }

    fn notice(&mut self, method: &'static str, params: Value) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        let message = Message::Notice {
            method: method.into(),
            params,
        };
        if let Err(error) = frame::write(&mut &*connection.pipe, &Frame::new(message.to_value())) {
            self.lost(format!("the pipe doesn't take a message: {error}"));
        }
    }

    fn send_ask(&mut self, ask: Ask) {
        if !self.greeted() {
            self.asks.push_back(ask);
            return;
        }
        let Ask {
            number,
            method,
            params,
            attached,
            promise,
            parts,
        } = ask;
        self.request(
            method,
            params,
            attached,
            Awaiting::Ask {
                number,
                promise,
                parts,
            },
        );
    }

    fn cancel(&mut self, number: u64) {
        if let Some(at) = self.asks.iter().position(|ask| ask.number == number) {
            if let Some(ask) = self.asks.remove(at) {
                ask.promise.keep(Err(Error::client(
                    ErrorKind::Cancelled,
                    "cancelled before it went",
                )));
            }
            return;
        }
        let id = self
            .connection
            .as_ref()
            .and_then(|connection| connection.calls.get(&number).copied());
        if let Some(id) = id {
            self.notice("cancel", json!({ "id": id }));
        }
    }

    fn wants_named(&mut self, wants: Vec<Want>, promise: Promise) {
        let mut unique = Vec::new();
        for want in wants {
            if !unique.contains(&want) {
                unique.push(want);
            }
        }
        self.wants = Some(unique);
        if self.greeted() {
            self.send_wants(vec![promise]);
        } else {
            // The next hello names them.
            self.may_try = true;
            self.wants_waiting.push(promise);
        }
    }

    /// Sends what changed in the wants since the model program had them, as `want` and `unwant`.
    fn send_wants(&mut self, promises: Vec<Promise>) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        let after = self.wants.clone().unwrap_or_default();
        // A connection whose hello named no wants doesn't know the ones the model program kept:
        // what's new goes, and the next hello replaces them all.
        let before = connection.delivered.clone().unwrap_or_default();
        connection.delivered = Some(after.clone());
        let gone: Vec<Want> = before
            .iter()
            .filter(|want| !after.contains(want))
            .cloned()
            .collect();
        let new: Vec<Want> = after
            .iter()
            .filter(|want| !before.contains(want))
            .cloned()
            .collect();
        if gone.is_empty() && new.is_empty() {
            for promise in promises {
                promise.keep(Ok((Value::Null, Vec::new())));
            }
            return;
        }
        let batch = self.generation * 1_000_000 + self.batches.len() as u64 + 1;
        self.batches.insert(
            batch,
            Batch {
                remaining: gone.len() + new.len(),
                promises,
                failed: None,
            },
        );
        for want in gone {
            self.request("unwant", json!(want), Vec::new(), Awaiting::Wants(batch));
        }
        for want in new {
            self.request("want", json!(want), Vec::new(), Awaiting::Wants(batch));
        }
    }

    fn batch_answered(&mut self, batch: u64, outcome: Result<(), Error>) {
        let Some(entry) = self.batches.get_mut(&batch) else {
            return;
        };
        entry.remaining = entry.remaining.saturating_sub(1);
        if let Err(error) = outcome {
            entry.failed.get_or_insert(error);
        }
        if entry.remaining == 0 {
            let entry = self.batches.remove(&batch).expect("got above");
            for promise in entry.promises {
                promise.keep(match &entry.failed {
                    None => Ok((Value::Null, Vec::new())),
                    Some(error) => Err(error.clone()),
                });
            }
        }
    }

    fn send_hold(&mut self, number: u64) {
        let Some(entry) = self.holds.get(&number) else {
            return;
        };
        match entry.hold.params() {
            Ok(params) => self.request("hold", params, Vec::new(), Awaiting::Hold(number)),
            Err(error) => entry.set(HoldState::Refused(error), None),
        }
    }

    fn release(&mut self, number: u64) {
        let Some(entry) = self.holds.remove(&number) else {
            return;
        };
        if let Some(server) = entry.server {
            if let Some(connection) = self.connection.as_mut() {
                connection.server_holds.remove(&server);
            }
            self.request(
                "release",
                json!({ "hold": server }),
                Vec::new(),
                Awaiting::Nothing,
            );
        }
        self.subscribe(false);
    }

    /// The keys of `status` the client needs: those of every subscription, and the holds while
    /// it holds anything. Nothing if it needs none, `Some(None)` for all.
    fn wanted_keys(&self) -> Option<Option<BTreeSet<String>>> {
        if self.subscriptions.is_empty() && self.holds.is_empty() {
            return None;
        }
        if self
            .subscriptions
            .values()
            .any(|subscription| subscription.only.is_none())
        {
            return Some(None);
        }
        let mut keys: BTreeSet<String> = self
            .subscriptions
            .values()
            .flat_map(|subscription| subscription.only.iter().flatten().cloned())
            .collect();
        if !self.holds.is_empty() {
            keys.insert("holds".into());
        }
        Some(Some(keys))
    }

    /// Subscribes the connection to what the client needs, if that changed or `again`.
    fn subscribe(&mut self, again: bool) {
        if !self.greeted() {
            return;
        }
        let wanted = self.wanted_keys();
        let subscribed = self
            .connection
            .as_ref()
            .and_then(|connection| connection.subscribed.clone());
        if wanted == subscribed && !(again && wanted.is_some()) {
            return;
        }
        let (params, awaiting) = match &wanted {
            None => (json!({"off": true}), Awaiting::Nothing),
            Some(None) => (Value::Null, Awaiting::Status(None)),
            Some(Some(keys)) => (
                json!({ "only": keys }),
                Awaiting::Status(Some(keys.clone())),
            ),
        };
        if let Some(connection) = self.connection.as_mut() {
            connection.subscribed = wanted;
        }
        self.request("status", params, Vec::new(), awaiting);
    }

    fn came(&mut self, frame: Frame) {
        let message = match Message::from_value(frame.message) {
            Ok(message) => message,
            Err(why) => {
                self.lost(format!(
                    "the model program sent what isn't a message: {why}"
                ));
                return;
            }
        };
        match message {
            Message::Answer { id, outcome } => {
                let Some(awaiting) = self
                    .connection
                    .as_mut()
                    .and_then(|connection| connection.waiting.remove(&id))
                else {
                    return;
                };
                self.answered(awaiting, outcome.map(|result| (result, frame.attached)));
            }
            Message::Notice { method, params } if method == "call.part" => {
                let id = params.get("id").and_then(Value::as_u64);
                let parts = self.connection.as_ref().and_then(|connection| {
                    match connection.waiting.get(&id?) {
                        Some(Awaiting::Ask {
                            parts: Some(parts), ..
                        }) => Some(parts),
                        _ => None,
                    }
                });
                if let Some(parts) = parts {
                    parts.send(Part::read(&params));
                }
            }
            Message::Notice { method, params } if method == "status" => {
                self.status_changed(&params)
            }
            // The model program asks nothing, and its new notices are not this client's.
            Message::Notice { .. } | Message::Request { .. } => {}
        }
    }

    fn answered(&mut self, awaiting: Awaiting, outcome: Outcome) {
        match awaiting {
            Awaiting::Hello => self.hello_answered(outcome.map(|(result, _)| result)),
            Awaiting::Status(covers) => {
                if let Ok((snapshot, _)) = outcome {
                    self.snapshot_came(snapshot, &covers);
                }
            }
            Awaiting::Hold(number) => self.hold_answered(number, outcome.map(|(result, _)| result)),
            Awaiting::Wants(batch) => self.batch_answered(batch, outcome.map(|_| ())),
            Awaiting::Ask {
                number,
                promise,
                parts,
            } => {
                if let Some(connection) = self.connection.as_mut() {
                    connection.calls.remove(&number);
                }
                // The parts end before the answer comes.
                drop(parts);
                promise.keep(outcome);
            }
            Awaiting::Nothing => {}
        }
    }

    fn hello_answered(&mut self, outcome: Result<Value, Error>) {
        if let Err(error) = outcome {
            // The model program refused this client: `api_unsupported`. Nothing goes on the pipe.
            self.close();
            self.unreachable(error);
            return;
        }
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        connection.greeted = true;
        connection.delivered = connection.hello_wants.take();
        self.setup_polled = false;
        let promises = std::mem::take(&mut self.wants_waiting);
        if self.wants.is_some() && connection.delivered != self.wants {
            // Named again while the hello was on its way.
            self.send_wants(promises);
        } else {
            for promise in promises {
                promise.keep(Ok((Value::Null, Vec::new())));
            }
        }
        let numbers: Vec<u64> = self.holds.keys().copied().collect();
        for number in numbers {
            self.send_hold(number);
        }
        self.subscribe(true);
        while self.greeted() {
            let Some(ask) = self.asks.pop_front() else {
                break;
            };
            self.send_ask(ask);
        }
    }

    fn hold_answered(&mut self, number: u64, outcome: Result<Value, Error>) {
        let server = match outcome {
            Ok(result) => match result.get("hold").and_then(Value::as_str) {
                Some(server) => server.to_owned(),
                None => {
                    if let Some(entry) = self.holds.get(&number) {
                        entry.set(
                            HoldState::Refused(Error::unreadable("a hold without its id")),
                            None,
                        );
                    }
                    return;
                }
            },
            Err(error) => {
                if let Some(entry) = self.holds.get(&number) {
                    entry.set(HoldState::Refused(error), None);
                }
                return;
            }
        };
        let Some(entry) = self.holds.get_mut(&number) else {
            // Released while the answer was on its way.
            self.request(
                "release",
                json!({ "hold": server }),
                Vec::new(),
                Awaiting::Nothing,
            );
            return;
        };
        entry.server = Some(server.clone());
        if let Some(connection) = self.connection.as_mut() {
            connection.server_holds.insert(server, number);
        }
        self.refresh_holds();
    }

    fn snapshot_came(&mut self, snapshot: Value, covers: &Option<BTreeSet<String>>) {
        if let Some(connection) = self.connection.as_mut() {
            connection.view = snapshot.clone();
        }
        self.refresh_holds();
        for subscription in self.subscriptions.values_mut() {
            if subscription.snapshot {
                continue;
            }
            let covered = match (covers, &subscription.only) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(covers), Some(only)) => only.is_subset(covers),
            };
            if covered {
                subscription.snapshot = true;
                subscription
                    .feed
                    .send(Status::Snapshot(only_of(&snapshot, &subscription.only)));
            }
        }
    }

    fn status_changed(&mut self, patch: &Value) {
        if let Some(connection) = self.connection.as_mut() {
            merge(&mut connection.view, patch);
        }
        if patch.get("holds").is_some() {
            self.refresh_holds();
        }
        for subscription in self.subscriptions.values() {
            if !subscription.snapshot {
                continue;
            }
            let change = only_of(patch, &subscription.only);
            if change.as_object().is_none_or(|change| !change.is_empty()) {
                subscription.feed.send(Status::Change(change));
            }
        }
    }

    /// Gives every hold its state as `status` shows it.
    fn refresh_holds(&mut self) {
        let Some(connection) = &self.connection else {
            return;
        };
        for entry in self.holds.values() {
            let Some(server) = &entry.server else {
                continue;
            };
            let Some(view) = connection
                .view
                .get("holds")
                .and_then(|holds| holds.get(server))
            else {
                continue;
            };
            let model = view.get("model").and_then(Value::as_str).map(str::to_owned);
            entry.set(HoldState::read(view), model);
        }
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
            entry.set(HoldState::Connecting, None);
        }
        for subscription in self.subscriptions.values_mut() {
            subscription.snapshot = false;
            subscription.feed.send(Status::Unreached(error.clone()));
        }
        if greeted {
            self.may_try = true;
        } else {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merge_patch_removes_merges_and_replaces() {
        let mut state = json!({"holds": {"h1": {"state": "loading"}, "h2": {"state": "ready"}}, "full_screen": false});
        merge(
            &mut state,
            &json!({"holds": {"h1": {"state": "ready", "device": "card"}, "h2": null}, "full_screen": true}),
        );
        assert_eq!(
            state,
            json!({"holds": {"h1": {"state": "ready", "device": "card"}}, "full_screen": true})
        );
        merge(&mut state, &json!(7));
        assert_eq!(state, json!(7));
    }

    #[test]
    fn a_hold_reads_its_state_as_status_shows_it() {
        assert_eq!(
            HoldState::read(
                &json!({"program": "ainitTaskbar", "task": "choose/1", "state": "ready",
                                    "model": "qwen3-0.6b@79346d3", "device": "processor"})
            ),
            HoldState::Ready {
                device: Device::Processor,
                window: None,
                slots: None
            }
        );
        let HoldState::Waiting(fact) = HoldState::read(
            &json!({"program": "ainit-agent", "state": "waiting",
                "reason": "files", "done": 100, "total": 1000, "speed": 10, "why": "основная сессия"}),
        ) else {
            panic!("waits");
        };
        assert_eq!(fact.reason, Reason::Files);
        assert_eq!(
            Value::Object(fact.details),
            json!({"done": 100, "total": 1000, "speed": 10})
        );
        assert!(matches!(
            HoldState::read(&json!({"state": "failed", "reason": "engine", "error": "exit 3"})),
            HoldState::Failed(Fact {
                reason: Reason::Engine,
                ..
            })
        ));
    }

    #[test]
    fn a_subscription_hears_only_its_keys() {
        let only = Some(BTreeSet::from(["holds".to_owned()]));
        assert_eq!(
            only_of(&json!({"holds": {}, "models": {}}), &only),
            json!({"holds": {}})
        );
        assert_eq!(
            only_of(&json!({"models": {}}), &None),
            json!({"models": {}})
        );
    }
}
