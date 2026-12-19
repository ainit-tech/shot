//! The models the program downloads for what rules can't do: OpenAI Privacy Filter, with which
//! masking finds names, addresses and other private data, and our own model of the blocks of a
//! window, ainitShot Blocks, with which the frozen screen lights up the block under the mouse; ONNX
//! Runtime, which runs them both, and the provider of WebGPU, with which ONNX Runtime runs a model
//! on the graphics card. They live in `%LOCALAPPDATA%\ainitShot\models`. A test build may have a
//! model of blocks of its own next to it, in the folder `blocks`: that one is used instead, and the
//! program's own isn't downloaded.
//!
//! A thread of its own downloads them in the background as the settings want them: what runs the
//! models first, then the model of blocks, the smaller one, then OpenAI Privacy Filter; a file after
//! a file, each checked against its SHA-256 before it takes its place, so a file in place is a whole
//! one. Each model is ready as soon as its own files are, and its download can be paused apart. A
//! download cut short goes on from where it stopped; without a connection it waits a little and
//! tries again. Until a model is downloaded, what needs it does without it. ONNX Runtime needs
//! Microsoft's Visual C++ libraries, which a clean Windows hasn't: without them nothing is
//! downloaded, the settings window says why, and the download begins once they are there. A model is
//! loaded when it is first needed and let go some time after it was last used: loading takes
//! seconds, and a loaded model holds much memory. Each model runs on the graphics card or on the
//! processor, as the settings say; one the card can't run runs on the processor. The model of
//! blocks on the card is made ready soon after the program starts, and stays: there loading it
//! and its first run take ten seconds and more, and each window after them a moment.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{FreeLibrary, HWND};
use windows_sys::Win32::System::LibraryLoader::LoadLibraryExW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows_sys::core::PCWSTR;
use windows_sys::w;

use super::http::{self, Failure, Get};
use super::{app, capture, overlay, preferences};
use crate::blocks::Tree;
use crate::finder::Finder;
use crate::image::Image;
use crate::mask::Found;
use crate::privacy::Filter;
use crate::runtime::Device;
use crate::text::tr;
use crate::update::Hash;

/// The message the downloads send to the program's window as they go.
pub const MESSAGE: u32 = WM_APP + 11;
/// How long a model stays loaded after it was last used; the model of blocks on the graphics card
/// stays.
const KEPT: Duration = Duration::from_secs(10 * 60);
/// How long the downloads wait after the program starts, so as not to slow it, and after a
/// failure before they try again.
const FIRST: Duration = Duration::from_secs(20);
const AGAIN: Duration = Duration::from_secs(2 * 60);
/// How often the program looks whether Windows has got the libraries its models need.
const LOOK: Duration = Duration::from_secs(10);
/// How often the window hears how a download goes.
const REPORT: Duration = Duration::from_millis(250);

/// A file to download: where it goes, where it comes from, its size and SHA-256. A file that
/// comes in a zip archive is fetched alone: `zipped` gives where its local header is in the
/// archive and its size there, deflated.
struct Download {
    folder: &'static str,
    name: &'static str,
    url: &'static str,
    size: u64,
    sha256: &'static str,
    zipped: Option<(u64, u64)>,
}

impl Download {
    fn path(&self) -> PathBuf {
        folder().join(self.folder).join(self.name)
    }

    /// The bytes that come over the network for the file.
    fn transfer(&self) -> u64 {
        self.zipped.map_or(self.size, |(_, packed)| packed)
    }

    fn done(&self) -> bool {
        fs::metadata(self.path()).is_ok_and(|meta| meta.len() == self.size)
    }
}

/// What runs the models, in the order it is downloaded: ONNX Runtime 1.31.0 and the provider of
/// WebGPU 0.5.0 with its compiler of shaders, out of Microsoft's packages on NuGet. ONNX Runtime
/// came from Microsoft's releases on GitHub until they were gone: the file is the same. The
/// provider is 0.5.0, built for ONNX Runtime 1.31: 0.6.0 turns on a preview of DirectX where
/// Windows' Developer Mode is on, and there it took the program down without the preview's files
/// and failed to compile its shaders with them.
const SHARED: [Download; 3] = [
    Download {
        folder: RUNTIME_FOLDER,
        name: "onnxruntime.dll",
        url: "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/1.31.0/microsoft.ml.onnxruntime.1.31.0.nupkg",
        size: 17_253_176,
        sha256: "0c42dc4e278f0968fdf9ebf1b1e54a74c657a9942e70803e453c91993451cf4c",
        zipped: Some((152_948_620, 6_331_918)),
    },
    Download {
        folder: PROVIDER_FOLDER,
        name: "onnxruntime_providers_webgpu.dll",
        url: "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.ep.webgpu/0.5.0/microsoft.ml.onnxruntime.ep.webgpu.0.5.0.nupkg",
        size: 13_426_488,
        sha256: "dbbbbe7e22e8323167ca2f4c3f5bd7c72a2cc2ff66d00afe0c80251dadcf6ff0",
        zipped: Some((8_182_447, 5_784_184)),
    },
    Download {
        folder: PROVIDER_FOLDER,
        name: "dxcompiler.dll",
        url: "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.ep.webgpu/0.5.0/microsoft.ml.onnxruntime.ep.webgpu.0.5.0.nupkg",
        size: 17_986_400,
        sha256: "40fff09e9f79f8b3c8f634b010ef1c22c79aef6bf0e02e702e7efba2532659b1",
        zipped: Some((46_528, 8_135_851)),
    },
];

/// OpenAI Privacy Filter's description and tokens and its weights, quantized to 4 bits, from
/// OpenAI's repository at a fixed commit.
const FILTER: [Download; 3] = [
    Download {
        folder: FILTER_FOLDER,
        name: "model_q4.onnx",
        url: "https://huggingface.co/openai/privacy-filter/resolve/7ffa9a043d54d1be65afb281eddf0ffbe629385b/onnx/model_q4.onnx",
        size: 160_219,
        sha256: "8f7dee8b46d096f052b359375dfba5d983cc4d18c44a783bf548615c472f8dea",
        zipped: None,
    },
    Download {
        folder: FILTER_FOLDER,
        name: "tokenizer.json",
        url: "https://huggingface.co/openai/privacy-filter/resolve/7ffa9a043d54d1be65afb281eddf0ffbe629385b/tokenizer.json",
        size: 27_868_174,
        sha256: "0614fe83cadab421296e664e1f48f4261fa8fef6e03e63bb75c20f38e37d07d3",
        zipped: None,
    },
    Download {
        folder: FILTER_FOLDER,
        name: "model_q4.onnx_data",
        url: "https://huggingface.co/openai/privacy-filter/resolve/7ffa9a043d54d1be65afb281eddf0ffbe629385b/onnx/model_q4.onnx_data",
        size: 917_120_144,
        sha256: "f30998e28c71c5374cc7e8b7de8f0f83e981592c0c2d652d2ad4928454dbb496",
        zipped: None,
    },
];

/// Our model of the blocks of a window, from the program's own site, where a version once put
/// out never changes: its description and its network.
const BLOCKS: [Download; 2] = [
    Download {
        folder: BLOCKS_FOLDER,
        name: "model.json",
        url: "https://shot.ainit.tech/download/models/blocks/0.10-alpha/model.json",
        size: 483,
        sha256: "6899a16520a6ffa03bbd6cc151e467d03bb3684b69ddca88b97b1e9ec8f22733",
        zipped: None,
    },
    Download {
        folder: BLOCKS_FOLDER,
        name: "areas.onnx",
        url: "https://shot.ainit.tech/download/models/blocks/0.10-alpha/areas.onnx",
        size: 78_662_190,
        sha256: "789d74043f544bfa97bdd472d006fa9f085651e388449a50b1c522eb0aba9b98",
        zipped: None,
    },
];

/// The libraries of Microsoft's Visual C++ that ONNX Runtime 1.31 is linked with, each after those it
/// needs itself. The provider of WebGPU needs MSVCP140_ATOMIC_WAIT.dll too: without it the card can't
/// run the models, and the processor does.
const LIBRARIES: [PCWSTR; 4] = [w!("VCRUNTIME140.dll"), w!("VCRUNTIME140_1.dll"), w!("MSVCP140.dll"), w!("MSVCP140_1.dll")];

/// The places in the list of ONNX Runtime and of the provider of WebGPU and its compiler.
const RUNTIME: usize = 0;
const PROVIDER: usize = 1;
const COMPILER: usize = 2;
/// The folders of ONNX Runtime, of the provider of WebGPU and of each model's own files.
const RUNTIME_FOLDER: &str = "onnxruntime-1.31.0";
const PROVIDER_FOLDER: &str = "webgpu-0.5.0";
const FILTER_FOLDER: &str = "privacy-filter";
const BLOCKS_FOLDER: &str = "blocks-0.10-alpha";
/// Folders of files the program downloaded once and no longer uses: removed as it starts, and so
/// is the folder of any other version of the model of blocks.
const GONE: [&str; 1] = ["webgpu-0.6.0"];

/// The version of OpenAI Privacy Filter, as the settings show it: the commit its files come from.
const FILTER_VERSION: &str = "7ffa9a0";
/// The version of the model of blocks the program downloads, as its `model.json` says it.
const BLOCKS_VERSION: &str = "0.10-alpha";

/// Where the model stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The settings don't want it: it isn't downloaded, and what was is removed.
    Off,
    /// Windows lacks the libraries the models run with: it isn't downloaded, and what was stays.
    Lacking,
    /// To be downloaded, soon or again after a problem.
    Waiting(Option<Problem>),
    Downloading,
    /// Stopped by the user, to go on when the user says.
    Paused,
    Ready,
}

/// What kept a download from finishing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    Offline,
    Server,
    /// A file came otherwise than it should: it is downloaded again.
    Damaged,
    /// The folder couldn't be written, or the disk is full.
    Disk,
}

/// The model's state and how far its download has gone, in bytes over the network.
#[derive(Clone, Copy, Debug)]
pub struct Status {
    pub state: State,
    pub done: u64,
    pub total: u64,
    /// Bytes a second, lately.
    pub speed: f64,
}

/// What the settings and the user want of the downloads: whether each model is wanted and whether
/// its download is paused, in the places of [`Which::place`].
struct Wish {
    wanted: [bool; 2],
    paused: [bool; 2],
    /// Something changed: the thread has to look again.
    changed: bool,
}

/// Whether the settings want each model on the graphics card, how many times that has changed,
/// and where each ran when it was last loaded: nothing until then, and nothing again once the
/// settings have changed.
struct Cards {
    filter: bool,
    blocks: bool,
    filter_turn: u32,
    blocks_turn: u32,
    filter_ran: Option<Device>,
    blocks_ran: Option<Device>,
}

/// Each model's status, in the places of [`Which::place`].
static STATUS: Mutex<[Status; 2]> = Mutex::new([Status { state: State::Off, done: 0, total: 0, speed: 0.0 }; 2]);
static WISH: Mutex<Wish> = Mutex::new(Wish { wanted: [false; 2], paused: [false; 2], changed: false });
static CARDS: Mutex<Cards> =
    Mutex::new(Cards { filter: true, blocks: true, filter_turn: 0, blocks_turn: 0, filter_ran: None, blocks_ran: None });
static WAKE: Condvar = Condvar::new();
/// Stops the download under way: the wish has changed.
static INTERRUPT: AtomicBool = AtomicBool::new(false);
static WINDOW: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

/// The folder of the models: `%LOCALAPPDATA%\ainitShot\models`.
pub fn folder() -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    local.join("ainitShot").join("models")
}

/// Starts the downloads for the program's window, as the settings want OpenAI Privacy Filter and
/// the model of blocks.
pub fn start(window: HWND, filter: bool, blocks: bool) {
    WINDOW.store(window, Ordering::Release);
    lock(&WISH).wanted = wanted(filter, blocks);
    thread::spawn(run);
    // As the downloads, a while after the start, so as not to slow it.
    thread::spawn(|| {
        thread::sleep(FIRST);
        make_ready();
    });
}

/// Wants OpenAI Privacy Filter and the model of blocks or not, as the settings say: each is
/// downloaded, or stopped and removed.
pub fn want(filter: bool, blocks: bool) {
    change(|wish| wish.wanted = wanted(filter, blocks));
}

/// The wish for each model, in the places of [`Which::place`].
fn wanted(filter: bool, blocks: bool) -> [bool; 2] {
    let mut wanted = [false; 2];
    wanted[Which::Filter.place()] = filter;
    wanted[Which::Blocks.place()] = blocks;
    wanted
}

/// Pauses the download of OpenAI Privacy Filter or of the model of blocks, or goes on with it.
pub fn pause(blocks: bool, paused: bool) {
    let which = if blocks { Which::Blocks } else { Which::Filter };
    change(|wish| wish.paused[which.place()] = paused);
}

/// Runs each model on the graphics card or on the processor, as the settings say: a model loaded
/// on the other one is loaded again the next time it is needed.
pub fn prefer(filter: bool, blocks: bool) {
    let mut cards = lock(&CARDS);
    // Chosen again, the card is tried again, even after it took the program down.
    if cards.filter != filter {
        (cards.filter, cards.filter_ran, cards.filter_turn) = (filter, None, cards.filter_turn.wrapping_add(1));
        let _ = fs::remove_file(Which::Filter.mark());
        // Leaving the card, the filter gives its memory there back at once, as it would go anyway.
        if !filter {
            thread::spawn(|| {
                if lock(&FILTER_LOADED).take_if(|loaded| loaded.device == Device::Card).is_some() {
                    free_the_card();
                }
            });
        }
    }
    let blocks_to_card = blocks && !cards.blocks;
    if cards.blocks != blocks {
        (cards.blocks, cards.blocks_ran, cards.blocks_turn) = (blocks, None, cards.blocks_turn.wrapping_add(1));
        let _ = fs::remove_file(Which::Blocks.mark());
    }
    drop(cards);
    tell();
    if blocks_to_card {
        thread::spawn(make_ready);
    }
}

/// The provider of WebGPU, if a model is wanted on the graphics card and the provider is
/// downloaded.
fn card(wanted: bool) -> Option<PathBuf> {
    (wanted && SHARED[PROVIDER].done() && SHARED[COMPILER].done()).then(|| SHARED[PROVIDER].path())
}

/// Whether a model loaded at a turn of the settings, and running where it does, is to be loaded
/// again: the settings have changed since, even back to what they were, or it runs on the
/// processor only because the provider of WebGPU wasn't downloaded yet, and now it is.
fn stale(turn_then: u32, device: Device, turn_now: u32, card_now: bool) -> bool {
    turn_then != turn_now || (card_now && device == Device::Processor && card(true).is_some())
}

fn change(how: impl FnOnce(&mut Wish)) {
    let mut wish = lock(&WISH);
    how(&mut wish);
    wish.changed = true;
    INTERRUPT.store(true, Ordering::Release);
    WAKE.notify_all();
}

/// The status of OpenAI Privacy Filter.
pub fn status() -> Status {
    status_of(Which::Filter)
}

fn status_of(which: Which) -> Status {
    lock(&STATUS)[which.place()]
}

/// How far OpenAI Privacy Filter has come while it is wanted and not downloaded, from 0 to 1.
pub fn coming() -> Option<f32> {
    let status = status();
    let coming = !matches!(status.state, State::Off | State::Lacking | State::Ready);
    coming.then(|| if status.total == 0 { 0.0 } else { status.done as f32 / status.total as f32 })
}

/// The program's window hears how the downloads go: the settings window and the frozen screen
/// show it, and once a model is downloaded, the user is told, once. `came` has the bit of each
/// model that has just come, at its [`Which::place`].
pub fn heard(came: usize) {
    preferences::models(&describe());
    overlay::models_changed();
    if came & (1 << Which::Filter.place()) != 0 {
        let text = tr("OpenAI Privacy Filter is downloaded: masking finds names and addresses too.");
        app::announce(tr("Smart masking is ready"), text);
    }
    if came & (1 << Which::Blocks.place()) != 0 {
        let text = tr("ainitShot Blocks is downloaded: on the frozen screen the block under the mouse lights up, and a click takes it.");
        app::announce(tr("Selection by blocks is ready"), text);
    }
}

/// The status for the settings window: how each model's download goes, its version, and where
/// each model ran when it was last loaded. A model of blocks next to the program shows its own
/// version and the bytes of its folder.
pub fn describe() -> Value {
    let mut filter = described_status(Which::Filter);
    filter["version"] = json!(FILTER_VERSION);
    let mut blocks = described_status(Which::Blocks);
    match beside() {
        Some(folder) => {
            let model = described(&folder);
            blocks["version"] = model["version"].clone();
            blocks["beside"] = model["size"].clone();
        }
        None => blocks["version"] = json!(BLOCKS_VERSION),
    }
    let ran = |device: Option<Device>| match device {
        Some(Device::Card) => json!("card"),
        Some(Device::Processor) => json!("processor"),
        Some(Device::CardFailed) => json!("card_failed"),
        None => Value::Null,
    };
    let cards = lock(&CARDS);
    json!({
        "filter": filter,
        "blocks": blocks,
        "ran": { "filter": ran(cards.filter_ran), "blocks": ran(cards.blocks_ran) },
    })
}

/// How a model's download goes, for the settings window.
fn described_status(which: Which) -> Value {
    let status = status_of(which);
    let (state, problem) = match status.state {
        State::Off => ("off", None),
        State::Lacking => ("lacking", None),
        State::Waiting(problem) => ("waiting", problem),
        State::Downloading => ("downloading", None),
        State::Paused => ("paused", None),
        State::Ready => ("ready", None),
    };
    let problem = problem.map(|problem| match problem {
        Problem::Offline => "offline",
        Problem::Server => "server",
        Problem::Damaged => "damaged",
        Problem::Disk => "disk",
    });
    json!({ "state": state, "problem": problem, "done": status.done, "total": status.total, "speed": status.speed })
}

/// A model in its folder: the version in its `model.json` and the bytes of the folder.
fn described(folder: &Path) -> Value {
    let model: Value = fs::read(folder.join("model.json")).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default();
    let files = fs::read_dir(folder).into_iter().flatten().flatten();
    let size: u64 = files.filter_map(|file| file.metadata().ok()).map(|meta| meta.len()).sum();
    json!({ "version": model["version"], "size": size })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn set_state(which: Which, state: State) {
    let changed = {
        let mut statuses = lock(&STATUS);
        let status = &mut statuses[which.place()];
        let changed = status.state != state;
        status.state = state;
        if state != State::Downloading {
            status.speed = 0.0;
        }
        changed
    };
    if changed {
        tell();
    }
}

/// Tells the program's window that the status has changed.
fn tell() {
    let window = WINDOW.load(Ordering::Acquire);
    if !window.is_null() {
        unsafe { PostMessageW(window, MESSAGE, 0, 0) };
    }
}

/// The thread of the downloads: it does what the wish asks, until the program ends.
fn run() {
    for gone in GONE {
        let _ = fs::remove_dir_all(folder().join(gone));
    }
    remove_other_blocks();
    let mut first = true;
    loop {
        let (wanted, paused) = {
            let mut wish = lock(&WISH);
            wish.changed = false;
            INTERRUPT.store(false, Ordering::Release);
            (wish.wanted, wish.paused)
        };
        remove(wanted);
        count();
        let runs = can_run();
        // The models to download now, in the order they come.
        let mut coming = Vec::new();
        for which in [Which::Blocks, Which::Filter] {
            let place = which.place();
            if !wanted[place] {
                set_state(which, State::Off);
            } else if !runs {
                set_state(which, State::Lacking);
            } else if which.needs().all(Download::done) {
                set_state(which, State::Ready);
            } else if paused[place] {
                set_state(which, State::Paused);
            } else {
                coming.push(which);
            }
        }
        if coming.is_empty() {
            // Whoever installs the libraries need not start the program again.
            let lacking = !runs && wanted.contains(&true);
            wait(lacking.then_some(LOOK));
            continue;
        }
        if first {
            first = false;
            for &which in &coming {
                set_state(which, State::Waiting(None));
            }
            if wait(Some(FIRST)) {
                continue;
            }
        }
        if let Err(Stop::Problem(problem)) = download(&coming) {
            eprintln!("The download of the models stopped: {problem:?}");
            for &which in &coming {
                if !which.needs().all(Download::done) {
                    set_state(which, State::Waiting(Some(problem)));
                }
            }
            wait(Some(AGAIN));
        }
    }
}

/// Downloads what the models coming need: what runs them first, then each model's own files. Each
/// model is ready, and the user is told, as soon as its own files have come; the models after it
/// wait their turn meanwhile.
fn download(coming: &[Which]) -> Result<(), Stop> {
    for &which in coming {
        set_state(which, State::Downloading);
    }
    for file in &SHARED {
        fetch(file, coming)?;
    }
    for (n, &which) in coming.iter().enumerate() {
        for &later in &coming[n + 1..] {
            set_state(later, State::Waiting(None));
        }
        set_state(which, State::Downloading);
        // A model whose own files were there, as when only the provider of WebGPU was added to
        // them, comes quietly.
        let new = !which.own().iter().all(Download::done);
        for file in which.own() {
            fetch(file, &[which])?;
        }
        count();
        set_state(which, State::Ready);
        eprintln!("{} and what runs it are downloaded", which.name());
        let window = WINDOW.load(Ordering::Acquire);
        if new && !window.is_null() {
            unsafe { PostMessageW(window, MESSAGE, 1 << which.place(), 0) };
        }
        // The provider of WebGPU may have come only now, and so may the model of blocks.
        thread::spawn(make_ready);
    }
    Ok(())
}

/// Whether Windows has the libraries ONNX Runtime needs. Each is looked for as Windows looks for
/// them when it loads ONNX Runtime: beside the program, in its own folder and in those of PATH.
fn can_run() -> bool {
    LIBRARIES.iter().all(|&library| unsafe {
        let found = LoadLibraryExW(library, std::ptr::null_mut(), 0);
        !found.is_null() && FreeLibrary(found) != 0
    })
}

/// Waits until the wish changes or, if given, the time passes; whether the wish changed.
fn wait(time: Option<Duration>) -> bool {
    let wish = lock(&WISH);
    let wish = match time {
        Some(time) => WAKE.wait_timeout_while(wish, time, |wish| !wish.changed).unwrap_or_else(PoisonError::into_inner).0,
        None => WAKE.wait_while(wish, |wish| !wish.changed).unwrap_or_else(PoisonError::into_inner),
    };
    wish.changed
}

/// Counts how much of each model's download is done: the files in place, and the parts of a file
/// begun. What runs the models counts for each of them.
fn count() {
    let got = |file: &Download| match file.done() {
        true => file.transfer(),
        false if file.zipped.is_none() => fs::metadata(part(&file.path())).map_or(0, |meta| meta.len().min(file.size)),
        false => 0,
    };
    {
        let mut statuses = lock(&STATUS);
        for which in [Which::Filter, Which::Blocks] {
            let status = &mut statuses[which.place()];
            status.total = which.needs().map(Download::transfer).sum();
            status.done = which.needs().map(got).sum();
        }
    }
    tell();
}

/// Removes the files of what the settings don't want, the model let go first; what runs the
/// models goes once neither is wanted.
fn remove(wanted: [bool; 2]) {
    if !wanted[Which::Filter.place()] {
        let gone = lock(&FILTER_LOADED).take().map(|loaded| loaded.device);
        remove_files(&FILTER);
        if gone == Some(Device::Card) {
            free_the_card();
        }
    }
    if !wanted[Which::Blocks.place()] {
        *lock(&BLOCKS_LOADED) = None;
        remove_files(&BLOCKS);
    }
    if !wanted.contains(&true) {
        remove_files(&SHARED);
    }
    // Only an empty folder goes.
    for folder in [FILTER_FOLDER, BLOCKS_FOLDER, RUNTIME_FOLDER, PROVIDER_FOLDER] {
        let _ = fs::remove_dir(self::folder().join(folder));
    }
}

fn remove_files(files: &[Download]) {
    for file in files {
        let _ = fs::remove_file(file.path());
        let _ = fs::remove_file(part(&file.path()));
    }
}

/// Removes the folders of the versions of the model of blocks other than the one the program
/// downloads now.
fn remove_other_blocks() {
    for entry in fs::read_dir(folder()).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let other = name.to_str().is_some_and(|name| name.starts_with("blocks-") && name != BLOCKS_FOLDER);
        if other && entry.path().is_dir() {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// The file a download goes into until it is checked.
fn part(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    path.with_file_name(name)
}

/// Why a download stopped: the user changed the wish, or a problem.
enum Stop {
    Asked,
    Problem(Problem),
}

fn stop(failure: Failure<Stop>) -> Stop {
    match failure {
        Failure::Offline => Stop::Problem(Problem::Offline),
        Failure::Server => Stop::Problem(Problem::Server),
        Failure::Stopped(stop) => stop,
    }
}

/// How fast the bytes come, and tells the window now and then how far the download has gone.
struct Meter {
    last: Instant,
    bytes: u64,
    /// The models the bytes count for: what runs the models counts for each of them.
    to: Vec<Which>,
}

impl Meter {
    fn new(to: &[Which]) -> Meter {
        Meter { last: Instant::now(), bytes: 0, to: to.to_vec() }
    }

    /// Bytes that came: counted, and checked against the wish.
    fn came(&mut self, bytes: usize) -> Result<(), Stop> {
        if INTERRUPT.load(Ordering::Acquire) {
            return Err(Stop::Asked);
        }
        self.bytes += bytes as u64;
        let elapsed = self.last.elapsed();
        let mut statuses = lock(&STATUS);
        for which in &self.to {
            statuses[which.place()].done += bytes as u64;
        }
        if elapsed >= REPORT {
            let now = self.bytes as f64 / elapsed.as_secs_f64();
            for which in &self.to {
                let status = &mut statuses[which.place()];
                status.speed = if status.speed == 0.0 { now } else { 0.7 * status.speed + 0.3 * now };
            }
            (self.last, self.bytes) = (Instant::now(), 0);
            drop(statuses);
            tell();
        }
        Ok(())
    }
}

/// Downloads a file for the models `to`, unless it is in place, and checks it; it takes its place
/// only when whole.
fn fetch(file: &Download, to: &[Which]) -> Result<(), Stop> {
    if file.done() {
        return Ok(());
    }
    let path = file.path();
    let disk = |_| Stop::Problem(Problem::Disk);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(disk)?;
    }
    let part = part(&path);
    let mut meter = Meter::new(to);
    let mut hash = Hash::default();
    match file.zipped {
        Some((offset, packed)) => {
            // The local header, the name and the extra field before the data: 30 bytes and two
            // fields of at most a few hundred.
            let get = Get { url: file.url, from: offset, to: Some(offset + 30 + 1024 + packed - 1), limit: packed + 2048, deadline: None };
            let mut zipped = Vec::new();
            http::get_into(&get, &mut |bytes| {
                zipped.extend_from_slice(bytes);
                meter.came(bytes.len())
            })
            .map_err(stop)?;
            let plain = unzip(&zipped, packed).ok_or(Stop::Problem(Problem::Damaged))?;
            hash.update(&plain);
            fs::write(&part, &plain).map_err(disk)?;
        }
        None => {
            // What came before goes into the hash first, and the rest is asked for after it.
            let mut have = fs::metadata(&part).map_or(0, |meta| meta.len());
            if have > file.size {
                fs::remove_file(&part).map_err(disk)?;
                have = 0;
            }
            if have > 0 {
                let mut before = fs::File::open(&part).map_err(disk)?;
                let mut buffer = vec![0u8; 1024 * 1024];
                loop {
                    let read = before.read(&mut buffer).map_err(disk)?;
                    if read == 0 {
                        break;
                    }
                    hash.update(&buffer[..read]);
                }
            }
            let mut out = fs::OpenOptions::new().create(true).append(true).open(&part).map_err(disk)?;
            let get = Get { url: file.url, from: have, to: None, limit: file.size - have, deadline: None };
            http::get_into(&get, &mut |bytes| {
                hash.update(bytes);
                out.write_all(bytes).map_err(disk)?;
                meter.came(bytes.len())
            })
            .map_err(stop)?;
        }
    }
    let whole = fs::metadata(&part).is_ok_and(|meta| meta.len() == file.size) && hash.hex() == file.sha256;
    if !whole {
        let _ = fs::remove_file(&part);
        return Err(Stop::Problem(Problem::Damaged));
    }
    fs::rename(&part, &path).map_err(disk)
}

/// The data of a file in a zip archive from its local header on: stored, or deflated.
fn unzip(zipped: &[u8], packed: u64) -> Option<Vec<u8>> {
    let field = |at: usize| Some(u16::from_le_bytes(zipped.get(at..at + 2)?.try_into().ok()?) as usize);
    if zipped.get(..4)? != b"PK\x03\x04" {
        return None;
    }
    let start = 30 + field(26)? + field(28)?;
    let data = zipped.get(start..start + packed as usize)?;
    match field(8)? {
        0 => Some(data.to_vec()),
        8 => miniz_oxide::inflate::decompress_to_vec(data).ok(),
        _ => None,
    }
}

struct Loaded<T> {
    model: T,
    used: Instant,
    /// The turn of the settings it was loaded at, and where it runs.
    turn: u32,
    device: Device,
}

static FILTER_LOADED: Mutex<Option<Loaded<Filter>>> = Mutex::new(None);
static BLOCKS_LOADED: Mutex<Option<Loaded<Finder>>> = Mutex::new(None);
static WATCHED: AtomicBool = AtomicBool::new(false);
/// Whether a model has run on the graphics card in this process.
static ON_CARD: AtomicBool = AtomicBool::new(false);

/// Whether OpenAI Privacy Filter is downloaded, with what runs it.
pub fn filter_ready() -> bool {
    status().state == State::Ready
}

/// For tests, without the thread of the downloads: the model counts as downloaded if its files
/// are in place, as they are once it has been; whether they are.
#[cfg(test)]
pub fn use_downloaded() -> bool {
    let ready = Which::Filter.needs().all(Download::done);
    if ready {
        lock(&STATUS)[Which::Filter.place()].state = State::Ready;
    }
    ready
}

/// What OpenAI Privacy Filter marks in the text, or nothing while it isn't downloaded. It is
/// loaded the first time, which takes a few seconds; it runs for a moment, so it is called away
/// from the window's thread.
pub fn find(text: &str) -> Option<Result<Vec<Found>, String>> {
    if !filter_ready() {
        return None;
    }
    let (runtime, folder) = (SHARED[RUNTIME].path(), folder().join(FILTER_FOLDER));
    Some(placed(&FILTER_LOADED, Which::Filter, |card| Filter::load(&runtime, &folder, card), |model| model.find(text)))
}

/// One of the models: what it needs downloaded, where it runs, and its mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Which {
    Filter,
    Blocks,
}

impl Which {
    /// Its place in the wish and in the statuses.
    fn place(self) -> usize {
        match self {
            Which::Filter => 0,
            Which::Blocks => 1,
        }
    }

    /// The model's own files to download: none for a model of blocks next to the program.
    fn own(self) -> &'static [Download] {
        match self {
            Which::Filter => &FILTER,
            Which::Blocks if beside().is_some() => &[],
            Which::Blocks => &BLOCKS,
        }
    }

    /// All that the model needs downloaded, in the order it comes.
    fn needs(self) -> impl Iterator<Item = &'static Download> {
        SHARED.iter().chain(self.own())
    }

    fn name(self) -> &'static str {
        match self {
            Which::Filter => "OpenAI Privacy Filter",
            Which::Blocks => "The model of blocks",
        }
    }

    /// The mark the model leaves while it is loaded on the graphics card and runs there the first
    /// time. A library of the card that takes the program down there leaves it behind, and the
    /// program finds it at its next start.
    fn mark(self) -> PathBuf {
        folder().join(match self {
            Which::Filter => "privacy-filter.trying-the-card",
            Which::Blocks => "blocks.trying-the-card",
        })
    }

    /// Whether the mark is this process's own: it holds the number of the process that left it.
    fn ours(self) -> bool {
        fs::read_to_string(self.mark()).is_ok_and(|number| number.trim() == std::process::id().to_string())
    }

    /// Whether the card took down the process that left the mark, another one.
    fn crashed(self) -> bool {
        self.mark().exists() && !self.ours()
    }
}

impl Cards {
    /// Whether the settings want the model on the card, and their turn.
    fn wants(&self, which: Which) -> (bool, u32) {
        match which {
            Which::Filter => (self.filter, self.filter_turn),
            Which::Blocks => (self.blocks, self.blocks_turn),
        }
    }

    fn note(&mut self, which: Which, device: Device) {
        match which {
            Which::Filter => self.filter_ran = Some(device),
            Which::Blocks => self.blocks_ran = Some(device),
        }
    }
}

/// A model that knows where it runs.
trait Placed {
    fn device(&self) -> Device;
}

impl Placed for Filter {
    fn device(&self) -> Device {
        Filter::device(self)
    }
}

impl Placed for Finder {
    fn device(&self) -> Device {
        Finder::device(self)
    }
}

/// Does `work` with a model, loaded by `load` where the settings want it, on the graphics card
/// through the provider given or on the processor. A model is loaded again when the settings have
/// changed since, and goes to the card once the provider has come. A model whose loading or first
/// run on the card took the program down, as its mark tells, runs on the processor, and so does one
/// the card couldn't run, or that failed there: it is loaded on the processor and does the work
/// again. A model goes back to the card when the settings choose the card for it again.
fn placed<T: Placed, R>(
    slot: &Mutex<Option<Loaded<T>>>,
    which: Which,
    load: impl Fn(Option<&Path>) -> Result<T, String>,
    mut work: impl FnMut(&mut T) -> Result<R, String>,
) -> Result<R, String> {
    let (on_card, turn) = lock(&CARDS).wants(which);
    let mut loaded = lock(slot);
    if loaded.as_ref().is_some_and(|loaded| stale(loaded.turn, loaded.device, turn, on_card)) {
        *loaded = None;
    }
    if loaded.is_none() {
        let started = Instant::now();
        let mark = which.mark();
        // The mark of a crash stays until the settings choose the card again.
        let crashed = on_card && which.crashed();
        let card = if crashed { None } else { card(on_card) };
        let trying = card.is_some();
        if trying {
            let _ = fs::write(&mark, std::process::id().to_string());
        }
        let model = load(card.as_deref()).inspect_err(|_| {
            if trying {
                let _ = fs::remove_file(&mark);
            }
        })?;
        let device = if crashed { Device::CardFailed } else { model.device() };
        if trying && device != Device::Card {
            let _ = fs::remove_file(&mark);
        }
        if device == Device::Card {
            ON_CARD.store(true, Ordering::Release);
        }
        eprintln!("{} loaded in {:.1} s on {device:?}", which.name(), started.elapsed().as_secs_f32());
        *loaded = Some(Loaded { model, used: started, turn, device });
        ran(|cards| cards.note(which, device));
        watch();
    }
    let Some(placed) = loaded.as_mut() else {
        return Err(format!("{} isn't loaded", which.name()));
    };
    placed.used = Instant::now();
    let done = work(&mut placed.model);
    if placed.device != Device::Card {
        return done;
    }
    // The first run on the card is over, and the program is still here.
    let _ = fs::remove_file(which.mark());
    let Err(problem) = &done else {
        return done;
    };
    eprintln!("{} failed on the graphics card ({problem}): the processor runs it", which.name());
    *placed = Loaded { model: load(None)?, used: Instant::now(), turn, device: Device::CardFailed };
    ran(|cards| cards.note(which, Device::CardFailed));
    work(&mut placed.model)
}

/// The model of blocks next to the program, as in a test build, if it is there.
fn beside() -> Option<PathBuf> {
    let beside = std::env::current_exe().ok()?.parent()?.join("blocks");
    beside.join("model.json").is_file().then_some(beside)
}

/// The folder of the model of the blocks of a window, if the settings want it, Windows can run it and
/// it is there: next to the program, or downloaded whole.
fn blocks_folder() -> Option<PathBuf> {
    if !lock(&WISH).wanted[Which::Blocks.place()] || status_of(Which::Blocks).state == State::Lacking {
        return None;
    }
    beside().or_else(|| BLOCKS.iter().all(Download::done).then(|| folder().join(BLOCKS_FOLDER)))
}

/// Whether the model of the blocks of a window is there, with what runs it.
pub fn blocks_ready() -> bool {
    SHARED[RUNTIME].done() && blocks_folder().is_some()
}

/// The blocks of a window on its picture, on a monitor of that scale, or nothing without the
/// model. It is loaded the first time and runs for a moment, so it is called away from the
/// window's thread; windows wait for one another.
pub fn blocks(picture: &Image, scale: f32) -> Option<Result<Tree, String>> {
    let folder = blocks_folder()?;
    let runtime = SHARED[RUNTIME].path();
    Some(placed(&BLOCKS_LOADED, Which::Blocks, |card| Finder::load(&runtime, &folder, card), |model| model.find(picture, scale)))
}

/// Makes the model of blocks ready on the graphics card ahead of a frozen screen, if the settings
/// want it there and it would run there: loaded, and run once on a blank window as large as the
/// main monitor, which builds the card's shaders for windows of that size, as maximized ones
/// come to for the model. The first window then takes a moment, not ten seconds and more. On the
/// processor the model loads in a moment and isn't loaded ahead.
fn make_ready() {
    let (on_card, turn) = lock(&CARDS).wants(Which::Blocks);
    if !on_card || card(true).is_none() || Which::Blocks.crashed() || !blocks_ready() {
        return;
    }
    if lock(&BLOCKS_LOADED).as_ref().is_some_and(|loaded| !stale(loaded.turn, loaded.device, turn, on_card)) {
        return;
    }
    let (wide, high, scale) = capture::main_monitor().unwrap_or((1280, 800, 1.0));
    let blank = Image { width: wide, height: high, pixels: vec![255; wide as usize * high as usize * 4] };
    let started = Instant::now();
    match blocks(&blank, scale) {
        Some(Ok(_)) => eprintln!("The model of blocks is ready in {:.1} s", started.elapsed().as_secs_f32()),
        Some(Err(problem)) => eprintln!("The model of blocks isn't ready: {problem}"),
        None => {}
    }
}

/// The program ends. A mark this process left on a model being loaded on the graphics card goes:
/// nothing took the program down. Once a model has run on the card, the process ends at once,
/// without letting its libraries go: that of the card has hung the process at its end after a
/// model there had been let go, and a process that doesn't end keeps the program from starting
/// again.
pub fn end() {
    for which in [Which::Filter, Which::Blocks] {
        if which.ours() {
            let _ = fs::remove_file(which.mark());
        }
    }
    if ON_CARD.load(Ordering::Acquire) {
        unsafe { TerminateProcess(GetCurrentProcess(), 0) };
    }
}

/// Notes where a model has come to run, and tells the settings window.
fn ran(how: impl FnOnce(&mut Cards)) {
    how(&mut lock(&CARDS));
    tell();
}

/// Gives the card back the memory of OpenAI Privacy Filter, let go from it. ONNX Runtime keeps the
/// buffers of all the models on the card in one context and gives them back only once none of
/// its models is loaded there: the model of blocks on the card is let go too, and made ready again
/// a moment later. The filter on the card took 1.2 GB more, and kept it while the program ran.
fn free_the_card() {
    let mut blocks = lock(&BLOCKS_LOADED);
    if !blocks.as_ref().is_some_and(|loaded| loaded.device == Device::Card) {
        return;
    }
    *blocks = None;
    drop(blocks);
    eprintln!("The model of blocks let go with OpenAI Privacy Filter, to be made ready again");
    thread::spawn(make_ready);
}

/// Lets a model go once it has lain unused long enough, but for the model of blocks on the card.
fn watch() {
    if WATCHED.swap(true, Ordering::AcqRel) {
        return;
    }
    thread::spawn(|| {
        loop {
            thread::sleep(Duration::from_secs(30));
            let mut filter = lock(&FILTER_LOADED);
            let unused = filter.as_ref().filter(|loaded| loaded.used.elapsed() > KEPT).map(|loaded| loaded.device);
            if unused.is_some() {
                *filter = None;
                eprintln!("OpenAI Privacy Filter let go");
            }
            drop(filter);
            if unused == Some(Device::Card) {
                free_the_card();
            }
            let mut blocks = lock(&BLOCKS_LOADED);
            if blocks.as_ref().is_some_and(|loaded| loaded.device != Device::Card && loaded.used.elapsed() > KEPT) {
                *blocks = None;
                eprintln!("The model of blocks let go");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in a zip archive comes out of its local header, deflated or stored.
    #[test]
    fn a_file_comes_out_of_its_zip_header() {
        let text = b"OpenAI Privacy Filter, OpenAI Privacy Filter, OpenAI Privacy Filter";
        let packed = miniz_oxide::deflate::compress_to_vec(text, 6);
        let header = |method: u16, data: &[u8]| {
            let mut zipped = b"PK\x03\x04".to_vec();
            zipped.extend_from_slice(&[0; 4]);
            zipped.extend_from_slice(&method.to_le_bytes());
            zipped.extend_from_slice(&[0; 16]);
            zipped.extend_from_slice(&5u16.to_le_bytes());
            zipped.extend_from_slice(&2u16.to_le_bytes());
            zipped.extend_from_slice(b"a.dllxx");
            zipped.extend_from_slice(data);
            zipped.extend_from_slice(b"the next file");
            zipped
        };
        assert_eq!(unzip(&header(8, &packed), packed.len() as u64).as_deref(), Some(&text[..]));
        assert_eq!(unzip(&header(0, text), text.len() as u64).as_deref(), Some(&text[..]));
        assert_eq!(unzip(&header(9, text), text.len() as u64), None);
        assert_eq!(unzip(b"PK\x01\x02", 4), None);
    }

    /// Where Windows lacks the libraries the models run with, masking goes by the rules and promises no
    /// more, no block lights up, and the settings window hears why.
    #[test]
    fn a_windows_without_the_libraries_has_no_models() {
        let place = |which: Which| which.place();
        let before = *lock(&STATUS);
        for which in [Which::Filter, Which::Blocks] {
            lock(&STATUS)[place(which)].state = State::Lacking;
        }
        lock(&WISH).wanted = [true; 2];
        assert_eq!(coming(), None);
        assert!(!filter_ready() && find("Иван Петров").is_none());
        assert!(blocks_folder().is_none() && !blocks_ready());
        assert_eq!(described_status(Which::Filter)["state"], "lacking");
        lock(&WISH).wanted = [false; 2];
        *lock(&STATUS) = before;
    }

    #[test]
    fn a_part_is_beside_its_file() {
        assert_eq!(part(Path::new(r"C:\m\model_q4.onnx_data")), PathBuf::from(r"C:\m\model_q4.onnx_data.part"));
    }

    /// Downloads ONNX Runtime and the provider of WebGPU with its compiler out of their packages,
    /// and the tokenizer of the model, into a fresh folder of its own, the tokenizer stopped
    /// halfway and gone on with: all come whole. It goes online and downloads 48 MB, so it runs
    /// only when asked: `cargo test -p ainitshot downloads_go_on -- --ignored`.
    #[test]
    #[ignore]
    fn downloads_go_on_where_they_stopped() {
        let root = std::env::temp_dir().join("ainitshot-models-test");
        let _ = fs::remove_dir_all(&root);
        // The test downloads into a folder of its own, never into the program's.
        unsafe { std::env::set_var("LOCALAPPDATA", &root) };
        assert!(folder().starts_with(&root));
        let filter = || lock(&STATUS)[Which::Filter.place()].done;
        for file in &SHARED {
            assert!(fetch(file, &[Which::Filter]).is_ok(), "{}", file.name);
            assert!(file.done(), "{}", file.name);
        }
        let tokenizer = FILTER.iter().find(|file| file.name == "tokenizer.json").unwrap();
        let started = filter();
        let stopper = thread::spawn(move || {
            while filter() < started + 10_000_000 {
                thread::sleep(Duration::from_millis(5));
            }
            INTERRUPT.store(true, Ordering::Release);
        });
        assert!(matches!(fetch(tokenizer, &[Which::Filter]), Err(Stop::Asked)));
        stopper.join().unwrap();
        let begun = fs::metadata(part(&tokenizer.path())).unwrap().len();
        assert!(begun >= 10_000_000 && begun < tokenizer.size, "{begun}");
        INTERRUPT.store(false, Ordering::Release);
        assert!(fetch(tokenizer, &[Which::Filter]).is_ok());
        assert!(tokenizer.done());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_model_is_described_from_its_folder() {
        let folder = std::env::temp_dir().join("ainitshot-model-description");
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let description = r#"{ "contract": 4, "version": "0.2", "name": "ainitShot Blocks" }"#;
        fs::write(folder.join("model.json"), description).unwrap();
        fs::write(folder.join("areas-frames.onnx"), [0; 1000]).unwrap();
        let size = 1000 + description.len();
        assert_eq!(described(&folder), json!({ "version": "0.2", "size": size }));
        fs::write(folder.join("model.json"), "not a description").unwrap();
        assert_eq!(described(&folder)["version"], Value::Null);
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_version_shown_is_the_commit_of_the_files() {
        assert!(FILTER.iter().all(|file| file.folder == FILTER_FOLDER && file.url.contains(FILTER_VERSION)));
    }

    /// The model of blocks comes from the program's own site, from the folder of its version, into
    /// a folder named after it; its description comes first.
    #[test]
    fn the_model_of_blocks_comes_from_the_site_at_its_version() {
        let site = format!("https://shot.ainit.tech/download/models/blocks/{BLOCKS_VERSION}/");
        assert!(BLOCKS.iter().all(|file| file.url == format!("{site}{}", file.name)), "{site}");
        assert!(BLOCKS.iter().all(|file| file.folder == BLOCKS_FOLDER && file.zipped.is_none()));
        assert_eq!(BLOCKS_FOLDER, format!("blocks-{BLOCKS_VERSION}"));
        assert_eq!(BLOCKS.map(|file| file.name), ["model.json", "areas.onnx"]);
    }

    /// Downloads the model of blocks from the program's site into a folder of its own, never into
    /// the program's: its files come whole, and its description has its version. It goes online
    /// for 79 MB, so it runs only when asked: `cargo test -p ainitshot model_of_blocks_downloads --
    /// --ignored`.
    #[test]
    #[ignore]
    fn the_model_of_blocks_downloads_from_the_site() {
        let root = std::env::temp_dir().join("ainitshot-models-blocks");
        let _ = fs::remove_dir_all(&root);
        unsafe { std::env::set_var("LOCALAPPDATA", &root) };
        assert!(folder().starts_with(&root));
        for file in &BLOCKS {
            assert!(fetch(file, &[Which::Blocks]).is_ok(), "{}", file.url);
            assert!(file.done(), "{}", file.name);
        }
        let model = described(&folder().join(BLOCKS_FOLDER));
        assert_eq!(model["version"], BLOCKS_VERSION);
        let _ = fs::remove_dir_all(&root);
    }

    /// Runs the model of blocks as the program does, with ONNX Runtime and the provider of WebGPU
    /// downloaded into a folder of their own and the model beside the test, as it lies beside a
    /// test build: on the graphics card, leaving no mark once it has run; on the processor when the
    /// settings say so, finding the same blocks; on the processor while a mark of another process
    /// is left, as a crash on the card leaves it, at the next start and the one after; and on the
    /// card again when the settings choose it again. It ends its process as the program ends. It
    /// goes online for 20 MB and needs a graphics card, so it runs only when asked:
    /// `BLOCKS_MODEL=<folder> WINDOW=<picture.png> cargo test -p ainitshot models_run_where --
    /// --ignored --nocapture`.
    #[test]
    #[ignore]
    fn models_run_where_the_settings_and_the_card_let_them() {
        use crate::geometry::Rect;
        let (window, beside, root) = beside_the_test();
        let run = || {
            let started = Instant::now();
            let tree = blocks(&window, 1.0).expect("the model is beside the test").unwrap();
            (tree.rects(), started.elapsed())
        };
        let ran = || lock(&CARDS).blocks_ran;
        prefer(true, true);
        let (on_card, first) = run();
        let (_, then) = run();
        assert_eq!(ran(), Some(Device::Card));
        assert!(!Which::Blocks.mark().exists());
        println!("{} blocks on the card: {first:.2?} the first time, then {then:.2?}", on_card.len());
        prefer(true, false);
        let (on_processor, time) = run();
        assert_eq!(ran(), Some(Device::Processor));
        println!("{} blocks on the processor: {time:.2?}", on_processor.len());
        let near = |a: &Rect, b: &Rect| (a.left - b.left).abs() <= 1 && (a.top - b.top).abs() <= 1 && (a.right - b.right).abs() <= 1 && (a.bottom - b.bottom).abs() <= 1;
        let alike = on_card.iter().filter(|a| on_processor.iter().any(|b| near(a, b))).count();
        println!("{alike} of {} blocks of the card are the processor's", on_card.len());
        assert!(alike * 100 >= on_processor.len().max(on_card.len()) * 98);
        // A mark left behind, as by a program the card took down, a new start and another.
        prefer(true, true);
        fs::write(Which::Blocks.mark(), b"").unwrap();
        for _ in 0..2 {
            *lock(&BLOCKS_LOADED) = None;
            run();
            assert_eq!(ran(), Some(Device::CardFailed));
            assert!(Which::Blocks.mark().exists());
        }
        // The card chosen again.
        prefer(true, false);
        prefer(true, true);
        assert!(!Which::Blocks.mark().exists());
        run();
        assert_eq!(ran(), Some(Device::Card));
        let _ = fs::remove_dir_all(&beside);
        let _ = fs::remove_dir_all(&root);
        end();
    }

    /// Lets the model of blocks on the graphics card go, as the settings moving it do, loads it
    /// there again, lets it go again and ends as the program ends: the process has to end all the
    /// same, where one that ended as processes do has hung in the libraries of the card. Asked for
    /// as the test above, with `the_program_ends_after`, a few times: the command has to come back.
    #[test]
    #[ignore]
    fn the_program_ends_after_a_model_on_the_card_was_let_go() {
        let (window, _, _) = beside_the_test();
        prefer(true, true);
        for _ in 0..2 {
            assert!(blocks(&window, 1.0).expect("the model is beside the test").is_ok());
            assert_eq!(lock(&CARDS).blocks_ran, Some(Device::Card));
            *lock(&BLOCKS_LOADED) = None;
        }
        end();
        unreachable!("the process ends once a model has run on the card");
    }

    /// How long the model of blocks takes on the graphics card: made ready, as after the program's
    /// start, then for windows of other sizes, one after another, as a frozen screen asks for them:
    /// the picture of `WINDOW` cut to each size. The first window takes a moment. Asked for as the
    /// test above, with `window_after_window`, in a release build.
    #[test]
    #[ignore]
    fn window_after_window_on_the_card() {
        use crate::geometry::Rect;
        let (window, beside, root) = beside_the_test();
        prefer(true, true);
        let started = Instant::now();
        make_ready();
        println!("made ready in {:.2?}", started.elapsed());
        assert_eq!(lock(&CARDS).blocks_ran, Some(Device::Card));
        let sizes = [(3440, 1400), (3440, 1400), (1720, 1400), (2560, 1368), (1200, 800), (900, 640), (1000, 700), (3000, 1300)];
        for (n, (wide, high)) in sizes.into_iter().enumerate() {
            let picture = window.crop(Rect::new(0, 0, wide.min(window.width as i32), high.min(window.height as i32)));
            let started = Instant::now();
            let tree = blocks(&picture, 1.0).expect("the model is beside the test").unwrap();
            let time = started.elapsed();
            println!("{wide}x{high}: {} blocks in {time:.2?}", tree.rects().len());
            assert!(n > 0 || time < Duration::from_secs(3), "the first window took {time:.2?}");
        }
        let _ = fs::remove_dir_all(&beside);
        let _ = fs::remove_dir_all(&root);
        end();
    }

    /// The memory of this process as the taskbar and Task Manager count it: private bytes, the
    /// working set and its peak, and the memory of the graphics card it holds, dedicated and shared,
    /// in MB.
    fn memory_now() -> String {
        let pid = std::process::id();
        let script = format!(
            "$p = Get-Process -Id {pid}; \
             $g = (Get-Counter -Counter '\\GPU Process Memory(pid_{pid}_*)\\Dedicated Usage','\\GPU Process Memory(pid_{pid}_*)\\Shared Usage' -ErrorAction SilentlyContinue).CounterSamples; \
             $d = ($g | Where-Object Path -like '*dedicated usage' | Measure-Object CookedValue -Sum).Sum; \
             $s = ($g | Where-Object Path -like '*shared usage' | Measure-Object CookedValue -Sum).Sum; \
             '{{0:N0}} private, {{1:N0}} working set (peak {{2:N0}}), card {{3:N0}} dedicated, {{4:N0}} shared' -f \
             ($p.PrivateMemorySize64/1MB), ($p.WorkingSet64/1MB), ($p.PeakWorkingSet64/1MB), ($d/1MB), ($s/1MB)"
        );
        let out = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// What the models hold, in memory and on the graphics card, step by step as the program uses
    /// them: the model of blocks made ready as after the program's start, then windows of many
    /// sizes, as frozen screens bring them, then OpenAI Privacy Filter on the card, and each let
    /// go. `ORT_WEBGPU_BUFFERS` changes how the card keeps the buffers of runs. The downloads go
    /// into `MODELS_MEMORY_ROOT`, kept between runs, never into the program's folder. It needs a
    /// graphics card and goes online for a gigabyte the first time, so it runs only when asked:
    /// `BLOCKS_MODEL=<folder> MODELS_MEMORY_ROOT=<folder> cargo test -p ainitshot memory_of_the_models
    /// -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn memory_of_the_models_on_the_card() {
        let model = PathBuf::from(std::env::var_os("BLOCKS_MODEL").expect("BLOCKS_MODEL names a version's folder"));
        let root = PathBuf::from(std::env::var_os("MODELS_MEMORY_ROOT").expect("MODELS_MEMORY_ROOT names a folder"));
        unsafe { std::env::set_var("LOCALAPPDATA", &root) };
        assert!(folder().starts_with(&root));
        for file in SHARED.iter().chain(&FILTER) {
            assert!(fetch(file, &[Which::Filter]).is_ok(), "{}", file.name);
        }
        let beside = std::env::current_exe().unwrap().parent().unwrap().join("blocks");
        let _ = fs::remove_dir_all(&beside);
        fs::create_dir_all(&beside).unwrap();
        for name in ["model.json", "areas.onnx"] {
            fs::copy(model.join(name), beside.join(name)).unwrap();
        }
        lock(&WISH).wanted = wanted(true, true);
        lock(&STATUS)[Which::Filter.place()].state = State::Ready;
        prefer(true, true);
        let mode = std::env::var("ORT_WEBGPU_BUFFERS").unwrap_or_else(|_| "the default".into());
        println!("buffers of runs kept: {mode}");
        println!("start: {}", memory_now());
        let started = Instant::now();
        make_ready();
        println!("blocks made ready in {:.2?}: {}", started.elapsed(), memory_now());
        assert_eq!(lock(&CARDS).blocks_ran, Some(Device::Card));
        // A picture with something in it, of each size.
        let picture = |wide: u32, high: u32| Image {
            width: wide,
            height: high,
            pixels: (0..wide * high).flat_map(|i| {
                let (x, y) = (i % wide, i / wide);
                let shade = if (x / 97 + y / 61) % 3 == 0 { 40 } else { 230 };
                [shade, shade, shade, 255]
            }).collect(),
        };
        let sizes = [(3440, 1400), (1720, 1400), (2560, 1368), (1200, 800), (900, 640), (1000, 700), (3000, 1300), (1920, 1080), (800, 1200), (1400, 3440)];
        for (wide, high) in sizes {
            let window = picture(wide, high);
            let started = Instant::now();
            let tree = blocks(&window, 1.0).expect("the model is beside the test").unwrap();
            println!("{wide}x{high}: {} blocks in {:.2?}: {}", tree.rects().len(), started.elapsed(), memory_now());
        }
        let text = "Alice Johnson lives at 42 Baker Street, London. Write to alice.johnson@example.com or call +44 20 7946 0958 before 12 March 2027.";
        let started = Instant::now();
        let found = find(text).expect("OpenAI Privacy Filter is downloaded").unwrap();
        println!("privacy filter loaded and ran in {:.2?}, {} found: {}", started.elapsed(), found.len(), memory_now());
        assert_eq!(lock(&CARDS).filter_ran, Some(Device::Card));
        for _ in 0..3 {
            find(text);
        }
        println!("privacy filter ran 3 times more: {}", memory_now());
        // As after ten minutes without masking.
        let gone = lock(&FILTER_LOADED).take().map(|loaded| loaded.device);
        if gone == Some(Device::Card) {
            free_the_card();
        }
        thread::sleep(Duration::from_secs(2));
        println!("privacy filter let go: {}", memory_now());
        let started = Instant::now();
        while lock(&BLOCKS_LOADED).is_none() && started.elapsed() < Duration::from_secs(90) {
            thread::sleep(Duration::from_millis(200));
        }
        thread::sleep(Duration::from_secs(5));
        println!("blocks made ready again in {:.2?}: {}", started.elapsed(), memory_now());
        let started = Instant::now();
        blocks(&picture(1920, 1080), 1.0);
        println!("the next window, in {:.2?}: {}", started.elapsed(), memory_now());
        *lock(&BLOCKS_LOADED) = None;
        thread::sleep(Duration::from_secs(2));
        println!("blocks let go: {}", memory_now());
        let _ = fs::remove_dir_all(&beside);
        end();
    }

    /// What the frozen screen lights up at points of a screenshot with the model of blocks of
    /// `BLOCKS_MODEL`, as a test build runs it: the window under each point, the first of
    /// `SCREENSHOT_BLOCKS_WINDOWS` ("left,top,right,bottom", one after another) that holds it or
    /// else the whole screenshot as the desktop, goes to the model as the frozen screen crops it,
    /// and the block lit, or the window, is printed in the screenshot's coordinates and drawn into
    /// `SCREENSHOT_PREVIEW` as the frozen screen draws it. `SCREENSHOT_BLOCKS_WALK` ("x,y x,y")
    /// walks the mouse along a line, a pixel at a time, and prints each change of what is lit.
    /// It needs a graphics card and goes online for 20 MB, so it runs only when asked:
    /// `BLOCKS_MODEL=<folder> SCREENSHOT_BLOCKS_FILE=<file.png> SCREENSHOT_BLOCKS_WINDOWS=".."
    /// SCREENSHOT_BLOCKS_POINTS="x,y x,y" SCREENSHOT_PREVIEW=<folder> cargo test -p ainitshot
    /// blocks_under_the_mouse -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn blocks_under_the_mouse_in_pictures() {
        use super::super::gdi::Buffer;
        use crate::draw;
        use crate::geometry::{Point, Rect};
        let numbers = |text: &str| -> Vec<i32> { text.split(',').map(|n| n.trim().parse().unwrap()).collect() };
        let shot = Image::from_png(&fs::read(std::env::var_os("SCREENSHOT_BLOCKS_FILE").expect("a screenshot")).unwrap()).unwrap();
        let windows: Vec<Rect> = std::env::var("SCREENSHOT_BLOCKS_WINDOWS")
            .unwrap_or_default()
            .split_whitespace()
            .map(|rect| {
                let n = numbers(rect);
                Rect::new(n[0], n[1], n[2], n[3])
            })
            .collect();
        let point = |text: &str| {
            let n = numbers(text);
            Point::new(n[0], n[1])
        };
        let points: Vec<Point> = std::env::var("SCREENSHOT_BLOCKS_POINTS").expect("points").split_whitespace().map(point).collect();
        let folder = PathBuf::from(std::env::var("SCREENSHOT_PREVIEW").expect("SCREENSHOT_PREVIEW names a folder"));
        let (beside, root) = the_model_beside_the_test();
        prefer(true, true);
        let whole = shot.bounds();
        let mut trees = Vec::new();
        let mut lit_at = |p: Point| -> (Rect, Rect, bool) {
            let window = windows.iter().copied().find(|w| w.contains(p)).unwrap_or(whole);
            if !trees.iter().any(|(w, _)| *w == window) {
                let started = Instant::now();
                let tree = blocks(&shot.crop(window), 1.0).expect("the model is beside the test").unwrap();
                println!("window {window:?}: {} blocks in {:.2?}", tree.rects().len(), started.elapsed());
                trees.push((window, tree));
            }
            let tree = &trees.iter().find(|(w, _)| *w == window).unwrap().1;
            let block = tree.lit(Point::new(p.x - window.left, p.y - window.top), 1.0).map(|b| b.offset(window.left, window.top));
            (block.unwrap_or(window), window, block.is_some())
        };
        for (n, &p) in points.iter().enumerate() {
            let (lit, window, block) = lit_at(p);
            let what = if block { "block" } else { "the window" };
            println!("point {} ({}, {}): {what} {lit:?}, in the window {window:?}", n + 1, p.x, p.y);
            let mut buffer = Buffer::new(shot.width, shot.height).unwrap();
            let mut frame = buffer.frame();
            draw::background(&mut frame, &shot, Some(lit), whole);
            draw::window_frame(&mut frame, lit, 1.0);
            for d in -8..=8 {
                for (x, y) in [(p.x + d, p.y), (p.x, p.y + d)] {
                    if whole.contains(Point::new(x, y)) {
                        let i = ((y as u32 * frame.width + x as u32) * 4) as usize;
                        frame.pixels[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
                    }
                }
            }
            let picture = Image { width: frame.width, height: frame.height, pixels: frame.pixels.to_vec() };
            fs::write(folder.join(format!("blocks-point-{}.png", n + 1)), picture.to_png().unwrap()).unwrap();
        }
        if let Ok(walk) = std::env::var("SCREENSHOT_BLOCKS_WALK") {
            let ends: Vec<Point> = walk.split_whitespace().map(point).collect();
            let (from, to) = (ends[0], ends[1]);
            let steps = (to.x - from.x).abs().max((to.y - from.y).abs()).max(1);
            let mut last = None;
            for s in 0..=steps {
                let p = Point::new(from.x + (to.x - from.x) * s / steps, from.y + (to.y - from.y) * s / steps);
                let (lit, _, block) = lit_at(p);
                if last != Some(lit) {
                    println!("walk from ({}, {}): {} {lit:?}", p.x, p.y, if block { "block" } else { "the window" });
                    last = Some(lit);
                }
            }
        }
        let _ = fs::remove_dir_all(&beside);
        let _ = fs::remove_dir_all(&root);
        end();
    }

    /// For the tests on the card: ONNX Runtime and the provider of WebGPU downloaded into a folder
    /// of their own, never into the program's, and the model of `BLOCKS_MODEL` beside the test, as
    /// beside a test build; the picture of `WINDOW`, the folder beside and that of the downloads.
    fn beside_the_test() -> (Image, PathBuf, PathBuf) {
        let window = Image::from_png(&fs::read(std::env::var_os("WINDOW").expect("WINDOW names a picture")).unwrap()).unwrap();
        let (beside, root) = the_model_beside_the_test();
        (window, beside, root)
    }

    /// ONNX Runtime and the provider of WebGPU downloaded into a folder of their own, never into the
    /// program's, and the model of `BLOCKS_MODEL` beside the test, as beside a test build: the
    /// folder beside and that of the downloads.
    fn the_model_beside_the_test() -> (PathBuf, PathBuf) {
        let model = PathBuf::from(std::env::var_os("BLOCKS_MODEL").expect("BLOCKS_MODEL names a version's folder"));
        let root = std::env::temp_dir().join("ainitshot-models-card");
        let _ = fs::remove_dir_all(&root);
        unsafe { std::env::set_var("LOCALAPPDATA", &root) };
        assert!(folder().starts_with(&root));
        for file in &SHARED {
            assert!(fetch(file, &[Which::Blocks]).is_ok(), "{}", file.name);
        }
        lock(&WISH).wanted = wanted(false, true);
        let beside = std::env::current_exe().unwrap().parent().unwrap().join("blocks");
        let _ = fs::remove_dir_all(&beside);
        fs::create_dir_all(&beside).unwrap();
        for name in ["model.json", "areas.onnx"] {
            fs::copy(model.join(name), beside.join(name)).unwrap();
        }
        (beside, root)
    }

    /// A model runs where the settings want it; it is loaded again when they change, even back to
    /// what they were, and on the card once the provider of WebGPU has come, but not again after
    /// the card couldn't run it.
    #[test]
    fn a_model_is_loaded_again_only_when_its_place_changes() {
        assert!(stale(3, Device::Card, 4, false));
        assert!(stale(3, Device::CardFailed, 5, true));
        assert!(!stale(3, Device::Card, 3, true));
        assert!(!stale(3, Device::Processor, 3, false));
        assert!(!stale(3, Device::CardFailed, 3, true));
    }

    #[test]
    fn the_downloads_are_about_a_gigabyte_and_blocks_a_tenth_of_it() {
        let total: u64 = SHARED.iter().chain(&FILTER).chain(&BLOCKS).map(Download::transfer).sum();
        assert!(total > 900_000_000 && total < 1_100_000_000, "{total}");
        let blocks: u64 = SHARED.iter().chain(&BLOCKS).map(Download::transfer).sum();
        assert!(blocks > 90_000_000 && blocks < 110_000_000, "{blocks}");
    }

    /// Each model is told apart in the wish, and the model of blocks isn't there while the settings
    /// don't want it.
    #[test]
    fn each_model_has_its_own_wish() {
        assert!(wanted(true, false)[Which::Filter.place()]);
        assert!(!wanted(true, false)[Which::Blocks.place()]);
        assert_eq!(wanted(false, true), [false, true]);
        let before = lock(&WISH).wanted;
        lock(&WISH).wanted = wanted(true, false);
        assert_eq!(blocks_folder(), None);
        lock(&WISH).wanted = before;
    }
}
