//! [`Models`]: a program's link to the model program. The crate's own thread serves the pipe: it
//! reaches the model program and starts it when it isn't running, greets it, names the
//! program's wants and holds again after every new connection, and closes the pipe once nothing
//! needs it, so that the model program can end. Every request returns at once, with a handle.

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;
use std::{env, fmt, thread};

use serde_json::{Map, Value, json};

use crate::events::{Events, Feed, Promise, Reply, events, promise};
#[cfg(feature = "fake")]
use crate::fake::Address;
use crate::frame::Frame;
use crate::install;
use crate::installed::{self, Installation, Watch};
use crate::tasks::{
    Adopt, Adopted, Answer, Chat, Chatted, Choose, Chosen, FindBlocks, FindPrivate, FoundBlocks,
    FoundPrivate, Hold, Part, Request, Settings, Task, read_as,
};
use crate::win::Event;
use crate::wire::{Device, Error, Fact, Reason, Want};

mod core;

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
    /// A trial one: `AINIT_MODELS_EXE` names its `models.exe`; unset, it is the person's daily
    /// copy, found above this program's folder ([`pipe::is_daily`](crate::pipe::is_daily)).
    /// Set to nothing, there is none.
    Trial,
    /// The fake one of a test: [`Fake::mode`](crate::fake::Fake::mode). With the feature `fake`
    /// only, which a program's tests turn on.
    #[cfg(feature = "fake")]
    Fake(Address),
}

impl Mode {
    fn installation(&self) -> Option<Installation> {
        match self {
            Mode::Installed => installed::recorded(),
            Mode::Trial => installed::trial(&trial_exe()?),
            #[cfg(feature = "fake")]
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
            #[cfg(feature = "fake")]
            Mode::Fake(address) => Ok(address.watch()),
        };
        // Without a watch, the client learns of an installation by the next call or hold.
        watch.unwrap_or(Watch::Nothing)
    }
}

fn trial_exe() -> Option<PathBuf> {
    match env::var_os("AINIT_MODELS_EXE") {
        Some(exe) if exe.is_empty() => None,
        Some(exe) => Some(PathBuf::from(exe)),
        None => crate::pipe::daily_above(&env::current_exe().ok()?),
    }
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
                    .unwrap_or(Device::Other),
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
        let core = core::Core::new(program, mode.clone(), queue.clone());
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
        reply.keeping(self.link.clone())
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
            cancelled: AtomicBool::new(false),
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
        // The answer comes even if the program lets go of every other handle meanwhile.
        reply.keeping(self.link.clone())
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
    /// Whether its cancel went: it goes once.
    cancelled: AtomicBool,
}

impl<A> Call<A> {
    /// The parts that come before the answer: they end when it comes.
    pub fn parts(&mut self) -> &mut Events<Part> {
        &mut self.parts
    }

    /// Cancels the call: the model stops after the portion it began, and the answer is the
    /// error `cancelled`.
    pub fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::Relaxed) {
            self.link.send(Command::Cancel(self.number));
        }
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
            self.cancel();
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

#[cfg(test)]
mod tests {
    use super::core::only_of;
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
