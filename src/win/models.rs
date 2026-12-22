//! The models of the program run in ainit Models, the program that keeps the models of all our
//! programs, each model once for them all (models/docs/design.md): ainitShot Blocks, with which the
//! frozen screen lights up the block under the mouse, and OpenAI Privacy Filter, with which masking
//! finds names, addresses and other private data. The program talks to it through its client, a
//! copy of the crate ainit-models-client: it names what its features want as the settings have
//! them, holds a model while it is to stay loaded, calls the tasks `find_blocks/1` and
//! `find_private/1`, and hears the state of the models, which the section Models of the settings
//! and the frozen screen show. Until a model is ready, what needs it does without it.
//!
//! What ainitShot 0.2.11 downloaded itself goes to the store of ainit Models first, before the
//! features name their wants, so that nothing is downloaded again ([`handover`]), and the devices
//! its settings chose for the models go over once too (models/docs/transition.md, 5.2 and 5.3).
//! Only the program's main process talks to ainit Models: a recording's process doesn't.

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ainit_models_client::tasks::{Block, FindBlocks, FindPrivate, Private, PrivateKind};
use ainit_models_client::{
    Adopt, Adopted, Call, Device, ErrorKind, Events, Hold, HoldState, Holding, Mode, Models, Part, Placement, Program, Reason,
    Settings as Shared, Urgency, View, Want,
};
use serde_json::{Value, json};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use super::handover::{self, Answer, Given, What};
use super::{app, overlay, preferences, update};
use crate::blocks::{self, Tree};
use crate::geometry::Rect;
use crate::image::Image;
use crate::mask::{Found, Kind};
use crate::settings::Settings;
use crate::text::tr;

/// The message that tells the program's window that the state of the models has changed; its
/// `wparam` says that the devices of the old settings went over.
pub const MESSAGE: u32 = WM_APP + 11;
const CARRIED: usize = 1;

/// The program as ainit Models knows it: its `AppId`, under which its installer writes it into
/// the list of the programs of ainit Models, and its name for people.
const PROGRAM: &str = "ainitShot";
/// How long the handover waits for ainit Models to come before it gives again: it is woken
/// sooner when ainit Models is installed.
const AGAIN: Duration = Duration::from_secs(5 * 60);
/// How long a call is waited for while it waits for what may never come, such as free memory, and
/// how long in all: a slow computer loads OpenAI Privacy Filter in a minute.
const PATIENCE: Duration = Duration::from_secs(5);
const ANSWER: Duration = Duration::from_secs(2 * 60);

/// A feature of the program that runs on a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feature {
    /// Masking with OpenAI Privacy Filter.
    Filter,
    /// The blocks of a window on the frozen screen.
    Blocks,
}

impl Feature {
    const ALL: [Feature; 2] = [Feature::Filter, Feature::Blocks];

    fn place(self) -> usize {
        match self {
            Feature::Filter => 0,
            Feature::Blocks => 1,
        }
    }

    /// The task of ainit Models the feature calls.
    fn task(self) -> &'static str {
        match self {
            Feature::Filter => "find_private/1",
            Feature::Blocks => "find_blocks/1",
        }
    }

    /// The contract of quality a model has to pass for the feature: ainit Models chooses among
    /// the models it admits (contracts/ of this repository).
    fn contract(self) -> &'static str {
        match self {
            Feature::Filter => "shot.privacy/1",
            Feature::Blocks => "shot.blocks/1",
        }
    }

    fn want(self) -> Want {
        Want::contract(self.task(), self.contract())
    }

    /// The model the program ran itself before ainit Models: the devices of its settings belong to
    /// it.
    fn old_model(self) -> &'static str {
        match self {
            Feature::Filter => handover::FILTER,
            Feature::Blocks => handover::BLOCKS,
        }
    }

    /// How urgent the work a hold keeps the model for is. The blocks light up as the mouse
    /// moves; the filter kept loaded all the time waits for a masking that may never come, and
    /// gives way first where memory is short.
    fn urgency(self, kept: bool) -> Urgency {
        match (self, kept) {
            (Feature::Filter, true) => Urgency::Quiet,
            _ => Urgency::Now,
        }
    }

    /// Why the program holds the model, in words for the sections Models of all our programs.
    fn why(self) -> &'static str {
        match self {
            Feature::Filter => tr("masking names and addresses in screenshots"),
            Feature::Blocks => tr("the blocks of windows on the frozen screen"),
        }
    }

    /// The feature's name for the settings page.
    fn name(self) -> &'static str {
        match self {
            Feature::Filter => "filter",
            Feature::Blocks => "blocks",
        }
    }

    fn named(name: &str) -> Option<Feature> {
        Feature::ALL.into_iter().find(|feature| feature.name() == name)
    }
}

/// What the settings and the frozen screen want of the models, in the places of
/// [`Feature::place`].
struct Wish {
    /// The features the settings have.
    wanted: [bool; 2],
    /// The models the settings keep loaded all the time.
    kept: [bool; 2],
    /// Whether the screen is frozen.
    frozen: bool,
    /// Whether the wants and the holds may go: what ainitShot 0.2.11 downloaded has been given
    /// first, and the devices of its settings carried over.
    named: bool,
}

static WISH: Mutex<Wish> = Mutex::new(Wish { wanted: [false; 2], kept: [false; 2], frozen: false, named: false });
static MODELS: OnceLock<Models> = OnceLock::new();
static SCREENS: Screens = Screens(AtomicU64::new(0));
static WINDOW: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// The holds of the models, each with the urgency it was made with.
static HOLDS: Mutex<[Option<(Holding, Urgency)>; 2]> = Mutex::new([None, None]);
/// The state of ainit Models the program hears while a feature on a model is on: what its
/// features want, and the models. With both off it hears nothing, and ainit Models may end.
static WANTS: Hearing = Hearing::new();
/// All the state of ainit Models, while the settings window is open, for its section Models.
static ALL: Hearing = Hearing::new();
/// The state of each feature's files when the window last heard: a model that came by a download
/// is announced, once.
static SEEN: Mutex<[Option<String>; 2]> = Mutex::new([None, None]);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The installed ainit Models for the program its installer put in place. A build run from
/// anywhere else runs beside that program and talks to a trial ainit Models, so that the wants and
/// the models of the installed programs stay theirs: to the one `AINIT_MODELS_EXE` names, where
/// the installed program goes too if it is set, or to the daily copy the client finds above the
/// build's folder.
fn mode() -> Mode {
    if trial_named() || !update::installed() { Mode::Trial } else { Mode::Installed }
}

/// Whether `AINIT_MODELS_EXE` names the `models.exe` of a trial ainit Models.
fn trial_named() -> bool {
    std::env::var_os("AINIT_MODELS_EXE").is_some_and(|exe| !exe.is_empty())
}

/// Whether the program installs ainit Models where it isn't there: a trial one isn't installed.
fn installs() -> bool {
    matches!(mode(), Mode::Installed)
}

fn program() -> Program {
    Program::new(PROGRAM, "ainitShot", env!("CARGO_PKG_VERSION"))
}

/// Reaches ainit Models for the program's window, as the settings want the features: what
/// ainitShot 0.2.11 downloaded is given first and the devices of its settings carried over, and
/// the wants and the holds go after them, so that no model starts to load where its device isn't.
pub fn start(window: HWND, settings: &Settings) {
    WINDOW.store(window, Ordering::Release);
    wish(settings);
    let installed = update::installed();
    let models = MODELS.get_or_init(|| Models::connect(program(), mode()));
    listen(models);
    let devices = [settings.privacy_filter_on_graphics_card, settings.blocks_on_graphics_card];
    thread::spawn(move || {
        // The old files and settings are the installed program's: a build run beside it leaves them
        // to it.
        if installed {
            hand_over(models, &handover::folder());
            if devices.iter().any(Option::is_some) && carry_over(models, devices) {
                tell(CARRIED);
            }
        }
        lock(&WISH).named = true;
        name(models);
        hold(models);
    });
}

/// The settings have changed: the wants and the holds follow them.
pub fn settings_changed(settings: &Settings) {
    wish(settings);
    if let Some(models) = MODELS.get() {
        listen(models);
        name(models);
        hold(models);
    }
}

/// Hears what the features want while any of them is on.
fn listen(models: &Models) {
    let any = lock(&WISH).wanted.contains(&true);
    WANTS.hear(models, any, &["wants", "models"]);
}

fn wish(settings: &Settings) {
    let mut wish = lock(&WISH);
    wish.wanted = [settings.privacy_filter, settings.blocks_model];
    wish.kept = [settings.keep_privacy_filter_loaded, settings.keep_blocks_model_loaded];
}

/// How many frozen screens are over. What was asked of a model for one is needed no more once it is.
struct Screens(AtomicU64);

impl Screens {
    /// The screen froze, or went back. The window under the mouse is asked about before the screen is
    /// shown frozen, so only the end of it parts one screen from the next.
    fn turn(&self, frozen: bool) {
        if !frozen {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn over(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

/// The screen is frozen, or no longer: a model not kept loaded all the time is held meanwhile.
pub fn frozen(frozen: bool) {
    SCREENS.turn(frozen);
    lock(&WISH).frozen = frozen;
    if let Some(models) = MODELS.get() {
        hold(models);
    }
}

/// Names the wants of the features the settings have, once the old files have been given.
fn name(models: &Models) {
    let wish = lock(&WISH);
    if !wish.named {
        return;
    }
    let wants: Vec<Want> = Feature::ALL.iter().filter(|feature| wish.wanted[feature.place()]).map(|feature| feature.want()).collect();
    drop(wish);
    // Nothing waits for the reply: the client names them again after every new connection by
    // itself.
    drop(models.wants(&wants));
}

/// Holds each model its feature has and wants loaded: all the time, or while the screen is
/// frozen; lets the others go.
fn hold(models: &Models) {
    let wish = lock(&WISH);
    let mut holds = lock(&HOLDS);
    for feature in Feature::ALL {
        let place = feature.place();
        let kept = wish.kept[place];
        let wanted = wish.named && wish.wanted[place] && (kept || wish.frozen);
        let urgency = feature.urgency(kept);
        match &holds[place] {
            Some((_, held)) if wanted && *held == urgency => {}
            _ if wanted => {
                let hold = Hold::task(feature.task()).contract(feature.contract()).urgency(urgency).why(feature.why());
                // The new hold before the old one goes, so that the model isn't let go between them.
                let old = holds[place].replace((models.hold(hold), urgency));
                drop(old);
            }
            _ => holds[place] = None,
        }
    }
}

/// A subscription to the state of ainit Models, heard on a thread of its own into its view while
/// its turn lasts: turned off, or on again, it ends the thread, and with it the subscription. The
/// program's window hears of each change.
struct Hearing {
    view: Mutex<View>,
    turn: AtomicU64,
    on: AtomicBool,
}

impl Hearing {
    const fn new() -> Hearing {
        Hearing { view: Mutex::new(View { state: Value::Null, unreached: None }), turn: AtomicU64::new(0), on: AtomicBool::new(false) }
    }

    /// Hears the keys named, all of them if none is, or stops hearing; nothing changes if it does
    /// as asked already.
    fn hear(&'static self, models: &Models, on: bool, only: &'static [&'static str]) {
        if self.on.swap(on, Ordering::AcqRel) == on {
            return;
        }
        let turn = self.turn.fetch_add(1, Ordering::AcqRel) + 1;
        *lock(&self.view) = View::default();
        if !on {
            tell(0);
            return;
        }
        let mut status = models.status(only);
        thread::spawn(move || {
            while self.turn.load(Ordering::Acquire) == turn {
                match status.next_within(Duration::from_secs(1)) {
                    Some(event) if self.turn.load(Ordering::Acquire) == turn => {
                        lock(&self.view).apply(event);
                        tell(0);
                    }
                    None if status.is_ended() => return,
                    _ => {}
                }
            }
        });
    }

    fn view(&self) -> View {
        lock(&self.view).clone()
    }
}

/// Hears all the state of ainit Models while the settings window is open, for its section Models.
pub fn watch(open: bool) {
    if let Some(models) = MODELS.get() {
        ALL.hear(models, open, &[]);
    }
}

/// Tells the program's window that the state has changed.
fn tell(what: usize) {
    let window = WINDOW.load(Ordering::Acquire);
    if !window.is_null() {
        unsafe { PostMessageW(window, MESSAGE, what, 0) };
    }
}

/// The program's window hears the state: the settings window and the frozen screen show it, a
/// model that has just been downloaded is announced, once, and the devices carried over leave the
/// settings file.
pub fn heard(what: usize) {
    if what & CARRIED != 0 {
        app::models_carried();
    }
    preferences::models(&describe());
    overlay::models_changed();
    let view = WANTS.view();
    let mut seen = lock(&SEEN);
    for feature in Feature::ALL {
        let now = model_of(&view.state, feature).and_then(|(_, model)| model["files"]["state"].as_str()).map(String::from);
        let was = std::mem::replace(&mut seen[feature.place()], now.clone());
        if was.as_deref() != Some("downloading") || now.as_deref() != Some("ready") {
            continue;
        }
        match feature {
            Feature::Filter => {
                let text = tr("OpenAI Privacy Filter is downloaded: masking finds names and addresses too.");
                app::announce(tr("Smart masking is ready"), text);
            }
            Feature::Blocks => {
                let text = tr("ainitShot Blocks is downloaded: on the frozen screen the block under the mouse lights up, and a click takes it.");
                app::announce(tr("Selection by blocks is ready"), text);
            }
        }
    }
}

/// The model ainit Models answers a feature's want with, as it chose it for the contract, by its
/// id, and what the state says of it.
fn model_of(state: &Value, feature: Feature) -> Option<(&str, &Value)> {
    let wants = state["wants"].as_object()?;
    let want = wants.values().find(|want| want["program"] == PROGRAM && want["task"] == feature.task() && want["contract"] == feature.contract())?;
    let id = want["model"].as_str()?;
    Some((id, &state["models"][id]))
}

/// Whether a feature's model is downloaded, as a state says: its calls are answered then.
fn ready_in(state: &Value, feature: Feature) -> bool {
    model_of(state, feature).is_some_and(|(_, model)| model["files"]["state"] == "ready")
}

/// Whether the settings have the feature and its model is there to call.
fn ready(feature: Feature) -> bool {
    if !lock(&WISH).wanted[feature.place()] {
        return false;
    }
    let view = WANTS.view();
    view.unreached.is_none() && ready_in(&view.state, feature)
}

/// Whether the model of the blocks of a window is there.
pub fn blocks_ready() -> bool {
    ready(Feature::Blocks)
}

/// How far OpenAI Privacy Filter has come in a state while it isn't downloaded, from 0 to 1.
fn coming_in(state: &Value) -> Option<f32> {
    let (_, model) = model_of(state, Feature::Filter)?;
    let files = &model["files"];
    if files["state"] == "ready" {
        return None;
    }
    let (done, total) = (files["done"].as_f64().unwrap_or(0.0), files["total"].as_f64().unwrap_or(0.0));
    Some(if total > 0.0 { (done / total).clamp(0.0, 1.0) as f32 } else { 0.0 })
}

/// How far OpenAI Privacy Filter has come while masking wants it and it isn't downloaded, from 0
/// to 1: nothing once it is there, or while ainit Models can't be reached.
pub fn coming() -> Option<f32> {
    if !lock(&WISH).wanted[Feature::Filter.place()] {
        return None;
    }
    let view = WANTS.view();
    if view.unreached.is_some() {
        return None;
    }
    coming_in(&view.state)
}

/// The blocks of a window on its picture, on a monitor of that scale, or nothing without the
/// model. ainit Models runs the model for a moment, so it is called away from the window's
/// thread.
pub fn blocks(picture: Image, scale: f32) -> Option<Result<Tree, String>> {
    if !ready(Feature::Blocks) {
        return None;
    }
    Some(find_blocks(MODELS.get()?, picture, scale))
}

fn find_blocks(models: &Models, picture: Image, scale: f32) -> Result<Tree, String> {
    let find = FindBlocks::new(picture.width, picture.height, f64::from(scale), picture.pixels).contract(Feature::Blocks.contract());
    let found = answered(models.find_blocks(find), PATIENCE, &SCREENS)?;
    Ok(Tree::from_given(&given(&found.blocks)))
}

/// The answer of a call, waited for while the frozen screen it was asked on lasts. A call waits for
/// its model to load and for the calls before it; one that waits for anything else for longer than
/// `patience`, as for free memory, is given up, and so is one that takes too long. Given up, it is
/// cancelled.
fn answered<A>(mut call: Call<A>, patience: Duration, screens: &Screens) -> Result<A, String> {
    let (over, started) = (screens.over(), Instant::now());
    let mut stuck = None;
    loop {
        call = match call.wait_within(Duration::from_millis(100)) {
            Ok(answer) => return answer.map_err(|error| error.to_string()),
            Err(call) => call,
        };
        while let Some(part) = call.parts().next_within(Duration::ZERO) {
            let Part::Waiting(fact) = part else { continue };
            stuck = match fact.reason {
                Reason::Loading | Reason::Queue => None,
                _ => Some((stuck.map_or_else(Instant::now, |(since, _)| since), fact)),
            };
        }
        if screens.over() != over {
            return Err("the frozen screen it was for is over".into());
        }
        if let Some((since, fact)) = &stuck
            && since.elapsed() > patience
        {
            return Err(format!("the model isn't loaded: {:?} {}", fact.reason, Value::Object(fact.details.clone())));
        }
        if started.elapsed() > ANSWER {
            return Err("the model didn't answer in time".into());
        }
    }
}

/// Whether the settings want masking to look for names and addresses, with the model.
pub fn masks_names() -> bool {
    lock(&WISH).wanted[Feature::Filter.place()]
}

/// The blocks of an answer as the tree takes them: frames in the window's pixels.
fn given(found: &[Block]) -> Vec<blocks::Given> {
    found
        .iter()
        .map(|block| {
            let [x, y, width, height] = block.rect;
            blocks::Given { rect: Rect::new(x, y, x + width, y + height), parent: block.parent, over: block.over }
        })
        .collect()
}

/// What OpenAI Privacy Filter marks in the text, or nothing while it isn't there. ainit Models
/// runs it for a moment, the first time after loading it for a few seconds, so it is called away
/// from the window's thread.
pub fn find(text: &str) -> Option<Result<Vec<Found>, String>> {
    if !ready(Feature::Filter) {
        return None;
    }
    Some(find_private(MODELS.get()?, text))
}

fn find_private(models: &Models, text: &str) -> Result<Vec<Found>, String> {
    let find = FindPrivate::new(text).contract(Feature::Filter.contract());
    let found = answered(models.find_private(find), PATIENCE, &SCREENS)?;
    Ok(pieces(text, &found.found))
}

/// The pieces of an answer as masking takes them: a kind it knows, and a range of the text.
fn pieces(text: &str, found: &[Private]) -> Vec<Found> {
    found
        .iter()
        .filter_map(|piece| {
            let kind = kind(piece.kind)?;
            let range = piece.start..piece.end;
            let fits = range.start < range.end && text.get(range.clone()).is_some();
            fits.then_some(Found { range, kind })
        })
        .collect()
}

fn kind(kind: PrivateKind) -> Option<Kind> {
    Some(match kind {
        PrivateKind::Account => Kind::Account,
        PrivateKind::Address => Kind::Address,
        PrivateKind::Date => Kind::Date,
        PrivateKind::Email => Kind::Email,
        PrivateKind::Person => Kind::Person,
        PrivateKind::Phone => Kind::Phone,
        PrivateKind::Url => Kind::Url,
        PrivateKind::Secret => Kind::Secret,
        PrivateKind::Other => return None,
    })
}

/// Gives ainit Models what ainitShot 0.2.11 downloaded into a folder, before the features name
/// their wants: until it has, nothing is downloaded for them. While ainit Models can't be reached,
/// the handover waits for it to be installed, or for a while, and gives again; whatever it
/// answered, the wants go after it, and what it couldn't take now is given at the next start.
fn hand_over(models: &Models, folder: &Path) {
    let mut installations = None;
    loop {
        let Some(given) = handover::given(folder) else { return };
        if given.is_empty() {
            handover::after(folder, &[]);
            return;
        }
        let files: Vec<Adopt> = given.iter().map(adopt).collect();
        let error = match models.adopt(&files).wait() {
            Ok(answers) => {
                let answered: Vec<(Given, Answer)> = given.into_iter().zip(answers.into_iter().map(answer)).collect();
                let over = handover::after(folder, &answered);
                eprintln!("The downloaded models are given to ainit Models: {answered:?}; over: {over}");
                return;
            }
            Err(error) => error,
        };
        if !matches!(error.kind(), Some(ErrorKind::NotInstalled | ErrorKind::NotStarted | ErrorKind::Unreached)) {
            eprintln!("The downloaded models weren't given to ainit Models: {error}");
            return;
        }
        eprintln!("The downloaded models wait for ainit Models: {error}");
        let events = installations.get_or_insert_with(|| models.installations());
        wait_for_installation(events);
    }
}

/// Waits until ainit Models is installed, or for a while: the first event is what is installed
/// now, the next ones its changes.
fn wait_for_installation(events: &mut Events<Option<ainit_models_client::Installation>>) {
    let until = Instant::now() + AGAIN;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        match events.next_within(left) {
            Some(Some(_)) => return,
            Some(None) => {}
            None if events.is_ended() => return thread::sleep(left),
            None => return,
        }
    }
}

fn adopt(given: &Given) -> Adopt {
    match given.what {
        What::File { id, part: false } => Adopt::file(&given.path, id),
        What::File { id, part: true } => Adopt::file(&given.path, id).part(),
        What::Mark { model } => Adopt::mark(&given.path, model),
    }
}

fn answer(adopted: Adopted) -> Answer {
    match adopted {
        Adopted::Adopted => Answer::Adopted,
        Adopted::Duplicate => Answer::Duplicate,
        Adopted::Partial => Answer::Partial,
        Adopted::Mismatch => Answer::Mismatch,
        Adopted::Missing => Answer::Missing,
        Adopted::CardFailed => Answer::CardFailed,
        Adopted::Skipped => Answer::Skipped,
        Adopted::Later | Adopted::Other => Answer::Later,
    }
}

/// Carries the devices the settings of ainitShot 0.2.11 chose for the models over to ainit
/// Models, where they are settings of each model shared by all our programs: on the graphics card,
/// if it could, is the card first there, and the processor stays the processor. A device someone has
/// chosen there already stays. Whether they went: the settings file then leaves them out.
fn carry_over(models: &Models, devices: [Option<bool>; 2]) -> bool {
    let mut carried = true;
    for (feature, device) in Feature::ALL.into_iter().zip(devices) {
        let Some(on_card) = device else { continue };
        let device = if on_card { Placement::Auto } else { Placement::Processor };
        match models.settings(Shared::model(feature.old_model()).device(device).set_if_unset()).wait() {
            Ok(()) => eprintln!("The device of {} is carried over: {device:?}", feature.old_model()),
            // A catalog without the model has nothing to keep it for.
            Err(error) if error.kind() == Some(ErrorKind::UnknownModel) => {}
            Err(error) => {
                eprintln!("The device of {} isn't carried over: {error}", feature.old_model());
                carried = false;
            }
        }
    }
    carried
}

/// Changes a setting of a feature's model in ainit Models, shared by all our programs: where it
/// runs, whether it stays on the graphics card in games, whether its download is paused.
pub fn set(feature: &str, change: impl FnOnce(Shared) -> Shared) {
    let (Some(feature), Some(models)) = (Feature::named(feature), MODELS.get()) else { return };
    let id = model_of(&WANTS.view().state, feature).map(|(id, _)| id.to_string());
    let Some(id) = id else { return };
    // The window hears the new value in the state.
    drop(models.settings(change(Shared::model(id))));
}

/// Moves the store of ainit Models to a folder the user chose, as on another disk: all our
/// programs find their models there.
pub fn move_store(folder: std::path::PathBuf) {
    if let Some(models) = MODELS.get() {
        // The window hears how the move goes in the state.
        drop(models.settings(Shared::store(folder)));
    }
}

/// Asks ainit Models, as its updates in the section Models ask, to look for its new version now, or
/// to install the one it has ready: the window hears in the state how it goes, and the client
/// connects again once the new version runs.
pub fn update_program(install: bool) {
    if let Some(models) = MODELS.get() {
        drop(if install { models.install_update() } else { models.check_update() });
    }
}

/// How the installation of ainit Models from the section Models goes, for the page.
static INSTALL: Mutex<Value> = Mutex::new(Value::Null);

/// Installs ainit Models, as the section Models asks where it isn't there: its installer comes
/// from its site, checked by its signature, and runs quietly. The window hears how it goes; once
/// it is installed, the program reaches it by itself, and the handover goes on.
pub fn install() {
    let Some(models) = MODELS.get().filter(|_| installs()) else { return };
    if lock(&INSTALL)["state"].as_str().is_some_and(|state| !["failed", "installed"].contains(&state)) {
        return;
    }
    let mut steps = models.install();
    thread::spawn(move || {
        for step in steps.blocking() {
            *lock(&INSTALL) = step_json(&step);
            tell(0);
        }
    });
}

fn step_json(step: &ainit_models_client::install::Step) -> Value {
    use ainit_models_client::install::Step;
    match step {
        Step::WaitingForInstaller | Step::Describing => json!({ "state": "describing" }),
        Step::Downloading { done, total } => json!({ "state": "downloading", "done": done, "total": total }),
        Step::Installing { .. } => json!({ "state": "installing" }),
        Step::Installed(_) => json!({ "state": "installed" }),
        Step::Failed(why) => {
            eprintln!("ainit Models wasn't installed: {why:?}");
            json!({ "state": "failed" })
        }
    }
}

/// Where a model runs, as the settings page names it: on the graphics card first, or on the processor
/// only. The card and nothing else is no choice of a person's: a small model that waits for the card is
/// a feature that doesn't work.
pub fn placement(name: &str) -> Option<Placement> {
    match name {
        "auto" => Some(Placement::Auto),
        "processor" => Some(Placement::Processor),
        _ => None,
    }
}

/// For tests of what uses a model: wants the features of a trial ainit Models, never of the
/// installed one, whose models are the user's, and waits a minute at most for the model of this
/// one to be there; whether it is. Another trial ainit Models may give the files
/// ([`crate::contracts::copied`]).
#[cfg(test)]
pub fn wait_for(feature: Feature) -> bool {
    if !trial_named() {
        println!("Without a trial ainit Models, which AINIT_MODELS_EXE names, the program goes without its models.");
        return false;
    }
    let models = MODELS.get_or_init(|| Models::connect(program(), Mode::Trial));
    crate::contracts::copied(models);
    {
        // Both: a model nobody wants any more is removed from the store.
        let mut wish = lock(&WISH);
        wish.wanted = [true; 2];
        wish.named = true;
    }
    name(models);
    WANTS.hear(models, true, &["wants", "models"]);
    let until = Instant::now() + Duration::from_secs(60);
    while Instant::now() < until {
        if ready(feature) {
            return true;
        }
        thread::sleep(Duration::from_millis(200));
    }
    false
}

/// The state for the settings window: whether ainit Models is there, and for each feature its
/// model, its files, where it runs and how the program holds it; with the window open, the store,
/// the models in memory and ainit Models itself too.
pub fn describe() -> Value {
    let all = ALL.view();
    let view = if all.state.is_null() { WANTS.view() } else { all };
    let holds = lock(&HOLDS);
    let held = |feature: Feature| holds[feature.place()].as_ref().map(|(holding, _)| holding.state());
    let mut described = describe_in(&view, [held(Feature::Filter), held(Feature::Blocks)]);
    described["install"] = lock(&INSTALL).clone();
    described["installs"] = json!(installs());
    described
}

fn describe_in(view: &View, held: [Option<HoldState>; 2]) -> Value {
    let reach = view.unreached.as_ref().map(|error| match error.kind() {
        Some(ErrorKind::NotInstalled) => "not_installed",
        Some(ErrorKind::NotStarted) => "not_started",
        Some(ErrorKind::ApiUnsupported) => "api_unsupported",
        _ => "unreached",
    });
    let state = &view.state;
    let mut described = json!({
        "reach": reach,
        "known": !state.is_null(),
        "version": state["version"],
        "update": state["update"],
        "store": state["store"],
        "loaded": loaded(state),
        "programs": state["programs"],
    });
    for (feature, hold) in Feature::ALL.into_iter().zip(held) {
        let mut model = match model_of(state, feature) {
            Some((id, model)) => {
                let mut model = model.clone();
                model["id"] = json!(id);
                model["version"] = json!(id.split_once('@').map(|(_, version)| version));
                model
            }
            None => json!({}),
        };
        model["hold"] = hold.map_or(Value::Null, |hold| hold_json(&hold));
        described[feature.name()] = model;
    }
    described
}

/// The models in memory now, whichever programs they are for: each by its name, with the device it
/// is loaded on, the memory it takes there, and the names of the programs that hold it.
fn loaded(state: &Value) -> Vec<Value> {
    let holders = |id: &str| -> Vec<String> {
        let holds = state["holds"].as_object().into_iter().flat_map(|holds| holds.values());
        let mut programs: Vec<String> = holds
            .filter(|hold| hold["model"] == id)
            .filter_map(|hold| hold["program"].as_str())
            .map(|program| state["programs"][program]["name"].as_str().unwrap_or(program).to_string())
            .collect();
        programs.sort();
        programs.dedup();
        programs
    };
    let models = state["models"].as_object().into_iter().flatten();
    models
        .filter(|(_, model)| model["loaded"].is_object())
        .map(|(id, model)| {
            let place = &model["loaded"];
            let memory = if place["device"] == "card" { "vram_mb" } else { "ram_mb" };
            json!({ "name": model["name"], "device": place["device"], "mb": place[memory], "programs": holders(id) })
        })
        .collect()
}

fn hold_json(hold: &HoldState) -> Value {
    let device = |device: &Device| match device {
        Device::Card => "card",
        Device::Processor => "processor",
        // A device a newer ainit Models knows.
        Device::Other => "other",
    };
    match hold {
        HoldState::Connecting => json!({ "state": "connecting" }),
        HoldState::Unreached(error) => json!({ "state": "unreached", "error": error.to_string() }),
        HoldState::Waiting(fact) => json!({ "state": "waiting", "fact": fact }),
        HoldState::Loading => json!({ "state": "loading" }),
        HoldState::Ready { device: on, .. } => json!({ "state": "ready", "device": device(on) }),
        HoldState::Failed(fact) => json!({ "state": "failed", "fact": fact }),
        HoldState::Refused(error) => json!({ "state": "refused", "error": error.to_string() }),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use ainit_models_client::fake::Fake;
    use ainit_models_client::{Error, Status};

    use super::*;

    fn shot(fake: &Fake) -> Models {
        Models::connect(program(), fake.mode())
    }

    fn ran(model: &str) -> Value {
        json!({"model": model, "device": "processor", "waited_ms": 0, "ran_ms": 1})
    }

    /// The state ainit Models gives of what ainitShot wants: the blocks downloaded, the filter
    /// coming.
    fn state() -> Value {
        json!({
            "version": "0.1.0",
            "wants": {
                "ainitShot find_blocks/1 shot.blocks/1": {"program": "ainitShot", "task": "find_blocks/1", "contract": "shot.blocks/1", "model": "ainitshot-blocks@0.10-alpha"},
                "ainitShot find_private/1 shot.privacy/1": {"program": "ainitShot", "task": "find_private/1", "contract": "shot.privacy/1", "model": "openai-privacy-filter@7ffa9a0"},
                "ainitTaskbar choose/1 taskbar.typing/1": {"program": "ainitTaskbar", "task": "choose/1", "contract": "taskbar.typing/1", "model": "qwen3-0.6b@79346d3"}
            },
            "models": {
                "ainitshot-blocks@0.10-alpha": {"name": "ainitShot Blocks", "files": {"state": "ready"}, "device": "auto", "size": 78662673},
                "openai-privacy-filter@7ffa9a0": {"name": "OpenAI Privacy Filter", "files": {"state": "downloading", "done": 250, "total": 1000, "speed": 10}, "device": "processor", "size": 945148537},
                "qwen3-0.6b@79346d3": {"files": {"state": "ready"}}
            }
        })
    }

    /// Each feature finds its model by its own want, and is ready when its files are.
    #[test]
    fn a_feature_has_the_model_its_want_has() {
        let state = state();
        assert_eq!(model_of(&state, Feature::Blocks).map(|(id, _)| id), Some("ainitshot-blocks@0.10-alpha"));
        assert_eq!(model_of(&state, Feature::Filter).map(|(id, _)| id), Some("openai-privacy-filter@7ffa9a0"));
        assert!(ready_in(&state, Feature::Blocks));
        assert!(!ready_in(&state, Feature::Filter));
        assert_eq!(coming_in(&state), Some(0.25));
        assert_eq!(model_of(&json!({}), Feature::Blocks), None);
        assert!(!ready_in(&Value::Null, Feature::Blocks));
    }

    /// The settings page sees each feature's model by its id and version, how the program holds
    /// it, and why ainit Models can't be reached when it can't.
    #[test]
    fn the_settings_window_sees_each_model() {
        let view = View { state: state(), unreached: None };
        let described = describe_in(&view, [Some(HoldState::Loading), None]);
        assert_eq!(described["reach"], Value::Null);
        assert_eq!(described["filter"]["id"], "openai-privacy-filter@7ffa9a0");
        assert_eq!(described["filter"]["version"], "7ffa9a0");
        assert_eq!(described["filter"]["files"]["done"], 250);
        assert_eq!(described["filter"]["hold"], json!({"state": "loading"}));
        assert_eq!(described["blocks"]["name"], "ainitShot Blocks");
        assert_eq!(described["blocks"]["hold"], Value::Null);
        let away = View { state: Value::Null, unreached: Some(Error::client(ErrorKind::NotInstalled, "no ainit Models")) };
        let described = describe_in(&away, [None, None]);
        assert_eq!((described["reach"].as_str(), described["known"].as_bool()), (Some("not_installed"), Some(false)));
        assert_eq!(described["blocks"], json!({"hold": null}));
    }

    /// The models in memory are shown whichever programs they are for, each with the programs that
    /// hold it, once each.
    #[test]
    fn the_settings_window_sees_the_models_in_memory() {
        let mut state = state();
        state["programs"] = json!({"ainitShot": {"name": "ainitShot"}, "ainitTaskbar": {"name": "Taskbar"}});
        state["models"]["ainitshot-blocks@0.10-alpha"]["loaded"] = json!({"device": "card", "ram_mb": 120, "vram_mb": 480});
        state["models"]["qwen3-0.6b@79346d3"]["name"] = json!("Qwen3-0.6B");
        state["models"]["qwen3-0.6b@79346d3"]["loaded"] = json!({"device": "processor", "ram_mb": 860, "vram_mb": 0});
        state["holds"] = json!({
            "h1": {"program": "ainitShot", "model": "ainitshot-blocks@0.10-alpha", "state": "ready"},
            "h2": {"program": "ainitTaskbar", "model": "qwen3-0.6b@79346d3", "state": "ready"},
            "h3": {"program": "ainitTaskbar", "model": "qwen3-0.6b@79346d3", "state": "ready"},
            "h4": {"program": "ainitShot", "task": "find_private/1", "state": "waiting"}
        });
        assert_eq!(
            json!(loaded(&state)),
            json!([
                {"name": "ainitShot Blocks", "device": "card", "mb": 480, "programs": ["ainitShot"]},
                {"name": "Qwen3-0.6B", "device": "processor", "mb": 860, "programs": ["Taskbar"]}
            ])
        );
        assert_eq!(loaded(&Value::Null), Vec::<Value>::new());
    }

    /// The blocks of an answer become the tree's frames, in the window's pixels.
    #[test]
    fn a_block_of_an_answer_is_a_frame_of_the_window() {
        let found = [
            Block { rect: [0, 0, 300, 200], parent: None, score: 0.9, over: false },
            Block { rect: [10, 20, 100, 40], parent: Some(0), score: 0.7, over: true },
        ];
        let given = given(&found);
        assert_eq!(given[1], blocks::Given { rect: Rect::new(10, 20, 110, 60), parent: Some(0), over: true });
    }

    /// Masking takes the pieces it knows that lie in the text.
    #[test]
    fn a_piece_masking_takes_lies_in_the_text() {
        let text = "Иван Петров, +7 912 000-00-00";
        let piece = |start, end, kind| Private { start, end, kind };
        let found = [
            piece(0, 21, PrivateKind::Person),
            piece(23, 39, PrivateKind::Phone),
            piece(23, 30, PrivateKind::Other),
            piece(1, 4, PrivateKind::Person),
            piece(30, 90, PrivateKind::Phone),
        ];
        let pieces = pieces(text, &found);
        assert_eq!(pieces.iter().map(|f| (&text[f.range.clone()], f.kind)).collect::<Vec<_>>(), [("Иван Петров", Kind::Person), ("+7 912 000-00-00", Kind::Phone)]);
    }

    /// The window's picture goes whole, and its blocks come back as a tree.
    #[test]
    fn the_blocks_of_a_window_come_from_ainit_models() {
        let fake = Fake::start();
        let models = shot(&fake);
        let picture = Image { width: 40, height: 30, pixels: (0..40 * 30 * 4).map(|at| at as u8).collect() };
        let pixels = picture.pixels.clone();
        let call = thread::spawn(move || find_blocks(&models, picture, 1.5));
        let request = fake.request("call");
        assert_eq!(request.params["task"], "find_blocks/1");
        assert_eq!(request.params["contract"], "shot.blocks/1");
        assert_eq!(request.params["scale"], 1.5);
        assert!(request.attached == pixels, "the picture went whole");
        let mut answer = ran("ainitshot-blocks@0.10-alpha");
        answer["blocks"] = json!([{"rect": [2, 2, 20, 20], "parent": null, "score": 0.9}, {"rect": [4, 4, 5, 5], "parent": 0, "score": 0.8}]);
        request.answer(answer);
        let tree = call.join().unwrap().unwrap();
        assert_eq!(tree.rects(), [Rect::new(2, 2, 22, 22), Rect::new(4, 4, 9, 9)]);
        let models = shot(&fake);
        let call = thread::spawn(move || find_private(&models, "Иван Петров"));
        let request = fake.request("call");
        assert_eq!((request.params["task"].as_str(), request.params["contract"].as_str()), (Some("find_private/1"), Some("shot.privacy/1")));
        assert_eq!(request.params["text"], "Иван Петров");
        let mut answer = ran("openai-privacy-filter@7ffa9a0");
        answer["found"] = json!([{"start": 0, "end": 21, "kind": "person"}]);
        request.answer(answer);
        assert_eq!(call.join().unwrap().unwrap(), [Found { range: 0..21, kind: Kind::Person }]);
    }

    fn private(models: &Models) -> Call<ainit_models_client::tasks::FoundPrivate> {
        models.find_private(FindPrivate::new("Иван").contract("shot.privacy/1"))
    }

    /// What was asked for a screen as it froze goes on while it is frozen, and is cancelled once the
    /// screen is over.
    #[test]
    fn a_call_ends_with_its_screen() {
        let fake = Fake::start();
        let models = shot(&fake);
        let screens = std::sync::Arc::new(Screens(AtomicU64::new(0)));
        let here = screens.clone();
        let call = thread::spawn(move || answered(private(&models), PATIENCE, &here));
        let _request = fake.request("call");
        screens.turn(true);
        fake.nothing_within(Duration::from_millis(400));
        assert!(!call.is_finished());
        screens.turn(false);
        assert!(call.join().unwrap().is_err());
        fake.notice("cancel");
    }

    /// A call that waits for what may never come, such as free memory, is given up and cancelled; one
    /// whose model loads, or that waits for the calls before it, is waited for.
    #[test]
    fn a_call_isnt_waited_for_without_end() {
        let fake = Fake::start();
        let models = shot(&fake);
        let call = thread::spawn(move || answered(private(&models), Duration::from_millis(300), &Screens(AtomicU64::new(0))));
        let request = fake.request("call");
        request.part(json!({"waiting": {"reason": "no_memory", "need_mb": 860}}));
        let problem = call.join().unwrap().unwrap_err();
        assert!(problem.contains("NoMemory") && problem.contains("860"), "{problem}");
        fake.notice("cancel");
        let models = shot(&fake);
        let call = thread::spawn(move || answered(private(&models), Duration::from_millis(300), &Screens(AtomicU64::new(0))));
        let request = fake.request("call");
        request.part(json!({"waiting": {"reason": "no_memory", "need_mb": 860}}));
        request.part(json!({"waiting": {"reason": "loading"}}));
        thread::sleep(Duration::from_millis(700));
        let mut answer = ran("openai-privacy-filter@7ffa9a0");
        answer["found"] = json!([]);
        request.answer(answer);
        assert_eq!(call.join().unwrap().unwrap().found, []);
    }

    /// A folder of its own for a test, as ainitShot 0.2.11 left it.
    fn old_folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("ainitshot-models-{name}")).join("models");
        let _ = fs::remove_dir_all(folder.parent().unwrap());
        for (place, name) in [("onnxruntime-1.31.0", "onnxruntime.dll"), ("privacy-filter", "model_q4.onnx_data.part")] {
            fs::create_dir_all(folder.join(place)).unwrap();
            fs::write(folder.join(place).join(name), b"bytes").unwrap();
        }
        fs::write(folder.join("blocks.trying-the-card"), b"4242").unwrap();
        folder
    }

    /// The files of ainitShot 0.2.11 go to ainit Models by their ids, the file begun as begun and
    /// the mark by its model; what it has already goes from the folder, and the folder goes when
    /// nothing is left in it.
    #[test]
    fn the_old_files_go_to_ainit_models() {
        let fake = Fake::start();
        let models = shot(&fake);
        let folder = old_folder("given");
        let given = folder.clone();
        let handing = thread::spawn(move || hand_over(&models, &given));
        let request = fake.request("adopt");
        assert_eq!(
            request.params,
            json!({"files": [
                {"path": folder.join(r"onnxruntime-1.31.0\onnxruntime.dll"), "file": "onnxruntime@1.31.0/onnxruntime.dll"},
                {"path": folder.join(r"privacy-filter\model_q4.onnx_data.part"), "file": "openai-privacy-filter@7ffa9a0/model_q4.onnx_data", "part": true},
                {"path": folder.join("blocks.trying-the-card"), "mark": "ainitshot-blocks@0.10-alpha"}
            ]})
        );
        // ainit Models took the part into its store, had ONNX Runtime and took the mark.
        fs::remove_file(folder.join(r"privacy-filter\model_q4.onnx_data.part")).unwrap();
        request.answer(json!({"files": ["duplicate", "partial", "card_failed"]}));
        handing.join().unwrap();
        assert!(!folder.exists());
    }

    /// A file ainit Models can't take now stays for the next time, and so does the folder.
    #[test]
    fn a_file_taken_later_stays() {
        let fake = Fake::start();
        let models = shot(&fake);
        let folder = old_folder("later");
        let given = folder.clone();
        let handing = thread::spawn(move || hand_over(&models, &given));
        let request = fake.request("adopt");
        fs::remove_file(folder.join(r"privacy-filter\model_q4.onnx_data.part")).unwrap();
        request.answer(json!({"files": ["later", "partial", "card_failed"]}));
        handing.join().unwrap();
        assert!(folder.join(r"onnxruntime-1.31.0\onnxruntime.dll").exists());
        assert!(!folder.join("blocks.trying-the-card").exists());
        let _ = fs::remove_dir_all(folder.parent().unwrap());
    }

    /// Without ainit Models nothing is given and nothing goes: the handover waits for it to be
    /// installed, and gives then.
    #[test]
    fn the_handover_waits_for_ainit_models_to_be_installed() {
        let fake = Fake::start();
        fake.uninstall();
        let models = shot(&fake);
        let folder = old_folder("waits");
        let given = folder.clone();
        let handing = thread::spawn(move || hand_over(&models, &given));
        thread::sleep(Duration::from_millis(300));
        assert!(folder.join(r"onnxruntime-1.31.0\onnxruntime.dll").exists());
        fake.install("0.1.0");
        let request = fake.request("adopt");
        fs::remove_file(folder.join(r"onnxruntime-1.31.0\onnxruntime.dll")).unwrap();
        fs::remove_file(folder.join(r"privacy-filter\model_q4.onnx_data.part")).unwrap();
        request.answer(json!({"files": ["adopted", "partial", "card_failed"]}));
        handing.join().unwrap();
        assert!(!folder.exists());
    }

    /// The devices of the old settings go over as ainit Models names them, only where nobody has
    /// chosen one; a model its catalog doesn't know has nothing to carry over to.
    #[test]
    fn the_old_devices_go_over_once() {
        let fake = Fake::start();
        let models = shot(&fake);
        let carrying = thread::spawn(move || carry_over(&models, [Some(true), Some(false)]));
        let request = fake.request("settings");
        assert_eq!(request.params, json!({"model": "openai-privacy-filter@7ffa9a0", "device": "auto", "set_if_unset": true}));
        request.answer(json!({}));
        let request = fake.request("settings");
        assert_eq!(request.params, json!({"model": "ainitshot-blocks@0.10-alpha", "device": "processor", "set_if_unset": true}));
        request.fail(ErrorKind::UnknownModel, json!({}));
        assert!(carrying.join().unwrap());
        let models = shot(&fake);
        let carrying = thread::spawn(move || carry_over(&models, [None, Some(true)]));
        fake.request("settings").fail(ErrorKind::Busy, json!({"retry_ms": 100}));
        assert!(!carrying.join().unwrap(), "carried over at the next start");
    }

    /// The first start after the update from ainitShot 0.2.11, whole, against a trial ainit Models
    /// with no data yet: the old folder goes over by its files, the filter's one begun and then
    /// downloaded on, the blocks' one marked as failed by the card; the devices of the old
    /// settings go after them, then the wants, and both features have their models and answer.
    /// `MODELS_FROM` names the data of another trial ainit Models, from which the old folder is
    /// made: `AINIT_MODELS_EXE=<models.exe> AINIT_MODELS_DATA=<no folder yet> MODELS_FROM=<data>
    /// cargo test -p ainitshot an_update_from -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn an_update_from_0_2_11_brings_its_models_over() {
        let data = PathBuf::from(std::env::var_os("AINIT_MODELS_DATA").expect("AINIT_MODELS_DATA names a folder"));
        assert!(trial_named() && !data.exists(), "a trial ainit Models with no data yet");
        let old = data.with_extension("old").join("models");
        let _ = fs::remove_dir_all(old.parent().unwrap());
        let from = PathBuf::from(std::env::var_os("MODELS_FROM").expect("MODELS_FROM names the data of a trial ainit Models"));
        let files = crate::contracts::files_in(&from);
        for (place, name, id) in handover::FILES {
            let (_, file) = files.iter().find(|(there, _)| there == id).unwrap_or_else(|| panic!("{id} isn't in {}", from.display()));
            fs::create_dir_all(old.join(place)).unwrap();
            fs::copy(file, old.join(place).join(name)).unwrap();
        }
        // The download of the filter broke off a little before its end.
        let whole = old.join(r"privacy-filter\model_q4.onnx_data");
        let begun = old.join(r"privacy-filter\model_q4.onnx_data.part");
        fs::rename(&whole, &begun).unwrap();
        let size = fs::metadata(&begun).unwrap().len();
        fs::File::options().write(true).open(&begun).unwrap().set_len(size - 300_000).unwrap();
        // The card took the program down with the model of blocks: its mark holds the number of a
        // process that is gone.
        let mut gone = std::process::Command::new("cmd").args(["/c", "exit"]).spawn().unwrap();
        let number = gone.id();
        gone.wait().unwrap();
        fs::write(old.join("blocks.trying-the-card"), number.to_string()).unwrap();

        let models = MODELS.get_or_init(|| Models::connect(program(), Mode::Trial));
        lock(&WISH).wanted = [true; 2];
        listen(models);
        let started = Instant::now();
        hand_over(models, &old);
        println!("given in {:.1?}", started.elapsed());
        assert!(!old.exists(), "the old folder went");
        assert!(carry_over(models, [Some(false), Some(true)]));
        lock(&WISH).named = true;
        name(models);
        let until = Instant::now() + Duration::from_secs(300);
        while !Feature::ALL.into_iter().all(ready) {
            assert!(Instant::now() < until, "{:#}", describe());
            thread::sleep(Duration::from_millis(100));
        }
        println!("ready after {:.1?}", started.elapsed());
        let described = describe();
        assert_eq!((described["filter"]["device"].as_str(), described["blocks"]["device"].as_str()), (Some("processor"), Some("auto")));
        assert_eq!(described["blocks"]["card_failed"], true, "{described:#}");
        assert_ne!(described["filter"]["card_failed"], true);

        // Kept loaded all the time, as the settings have them by default.
        lock(&WISH).kept = [true; 2];
        hold(models);
        let on = |feature: Feature| describe()[feature.name()]["hold"]["device"].as_str().map(String::from);
        while Feature::ALL.into_iter().any(|feature| on(feature).is_none()) {
            assert!(Instant::now() < until, "{:#}", describe());
            thread::sleep(Duration::from_millis(100));
        }
        println!("loaded after {:.1?}", started.elapsed());
        assert_eq!((on(Feature::Filter).as_deref(), on(Feature::Blocks).as_deref()), (Some("processor"), Some("processor")));
        let text = "Позвоните Ивану Петрову: +7 912 345-67-89";
        let found = find(text).unwrap().unwrap();
        println!("{:?}", found.iter().map(|found| (&text[found.range.clone()], found.kind)).collect::<Vec<_>>());
        assert!(found.iter().any(|found| found.kind == Kind::Person), "{found:?}");
        let picture = window_with_two_panels();
        let tree = blocks(picture, 1.0).unwrap().unwrap();
        println!("{:?}", tree.rects());
        assert!(!tree.rects().is_empty());
        let _ = fs::remove_dir_all(old.parent().unwrap());
    }

    /// A window drawn plain: a title over a list on the left and a panel on the right.
    fn window_with_two_panels() -> Image {
        let (width, height) = (1000u32, 700u32);
        let colour = |x: u32, y: u32| -> [u8; 4] {
            let row = y > 60 && y % 40 < 26 && x > 30 && x < 270;
            let panel = (330..960).contains(&x) && (90..660).contains(&y);
            match () {
                _ if y < 40 => [90, 60, 40, 255],
                _ if row => [225, 205, 190, 255],
                _ if panel => [255, 255, 255, 255],
                _ => [240, 240, 240, 255],
            }
        };
        let pixels = (0..height).flat_map(|y| (0..width).flat_map(move |x| colour(x, y))).collect();
        Image { width, height, pixels }
    }

    /// The state comes as ainit Models sends it, and a view keeps it whole.
    #[test]
    fn the_program_hears_what_its_features_want() {
        let fake = Fake::start();
        fake.set_state(state());
        let models = shot(&fake);
        let mut status = models.status(&["wants", "models"]);
        let mut view = View::default();
        view.apply(status.next_within(Duration::from_secs(10)).unwrap());
        assert!(ready_in(&view.state, Feature::Blocks));
        fake.change(json!({"models": {"openai-privacy-filter@7ffa9a0": {"files": {"state": "ready", "done": null, "total": null, "speed": null}}}}));
        let change = status.next_within(Duration::from_secs(10)).unwrap();
        assert!(matches!(change, Status::Change(_)));
        view.apply(change);
        assert!(ready_in(&view.state, Feature::Filter));
        assert_eq!(coming_in(&view.state), None);
    }
}
