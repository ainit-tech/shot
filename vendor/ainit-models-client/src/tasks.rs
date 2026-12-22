//! The calls of tasks and their answers (`docs/protocol.md`, sections 4 and 5), as Rust types. A
//! program builds a call, gives it to [`Models`](crate::Models), and gets the answer in its type.

use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::wire::{Device, Error, Placement, Urgency, Whose};

/// What every call says besides its task's own fields.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Manner {
    whose: Option<Whose>,
    urgency: Option<Urgency>,
    order: Option<i64>,
    who: Option<String>,
    deadline_ms: Option<u64>,
}

impl Manner {
    fn put(&self, params: &mut Map<String, Value>) {
        match &self.whose {
            Some(Whose::Model(model)) => {
                params.insert("model".into(), model.as_str().into());
            }
            Some(Whose::Contract(contract)) => {
                params.insert("contract".into(), contract.as_str().into());
            }
            None => {}
        }
        if let Some(urgency) = self.urgency {
            params.insert("urgency".into(), json!(urgency));
        }
        if let Some(order) = self.order {
            params.insert("order".into(), order.into());
        }
        if let Some(who) = &self.who {
            params.insert("who".into(), who.as_str().into());
        }
        if let Some(deadline_ms) = self.deadline_ms {
            params.insert("deadline_ms".into(), deadline_ms.into());
        }
    }
}

macro_rules! manner {
    ($call:ident) => {
        impl $call {
            /// Any model the contract of quality admits, as the model program chooses:
            /// `"taskbar.typing/1"`.
            pub fn contract(mut self, contract: impl Into<String>) -> $call {
                self.manner.whose = Some(Whose::Contract(contract.into()));
                self
            }

            /// Only this model, at this version, as a person chose it: `"qwen3-0.6b@79346d3"`.
            pub fn model(mut self, model: impl Into<String>) -> $call {
                self.manner.whose = Some(Whose::Model(model.into()));
                self
            }

            /// How soon the answer is wanted; `now` if not said.
            pub fn urgency(mut self, urgency: Urgency) -> $call {
                self.manner.urgency = Some(urgency);
                self
            }

            /// The order among this program's calls of one urgency, smaller first; 0 if not
            /// said.
            pub fn order(mut self, order: i64) -> $call {
                self.manner.order = Some(order);
                self
            }

            /// Whose call it is inside the program: `"conversation"`, `"typing"`.
            pub fn who(mut self, who: impl Into<String>) -> $call {
                self.manner.who = Some(who.into());
                self
            }

            /// After how long the answer isn't needed: the call then ends with `deadline`.
            pub fn deadline_ms(mut self, deadline_ms: u64) -> $call {
                self.manner.deadline_ms = Some(deadline_ms);
                self
            }
        }
    };
}

/// A call as it goes on the pipe: its parameters and the bytes after them.
#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) params: Value,
    pub(crate) attached: Vec<u8>,
}

/// A task the client knows by its form.
pub(crate) trait Task {
    type Answer;
    const NAME: &'static str;

    /// The call's parameters, or why it can't go.
    fn request(self) -> Result<Request, Error>;

    fn read(result: Value, attached: Vec<u8>) -> Result<Self::Answer, Error>;
}

/// Reads an answer as its type says.
pub(crate) fn read_as<A: DeserializeOwned>(result: Value, _: Vec<u8>) -> Result<A, Error> {
    serde_json::from_value(result).map_err(Error::unreadable)
}

fn with_manner(task: &str, manner: &Manner, mut params: Map<String, Value>) -> Value {
    params.insert("task".into(), task.into());
    manner.put(&mut params);
    Value::Object(params)
}

fn bad_param(param: &str, detail: impl Into<String>) -> Error {
    Error::bad_param(param, detail)
}

/// What every answer says besides its task's fields: which model answered, where, and how long
/// the call waited and ran.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ran {
    pub model: String,
    pub device: Device,
    pub waited_ms: u64,
    pub ran_ms: u64,
}

/// `choose/1`: how likely each variant is in its place (`docs/protocol.md`, 4.1).
#[derive(Clone, Debug, PartialEq)]
pub struct Choose {
    before: String,
    variants: Vec<String>,
    after: String,
    alone: bool,
    manner: Manner,
}

impl Choose {
    /// The text before the place, the variants for it, and the text after it.
    pub fn new<S: AsRef<str>>(
        before: impl Into<String>,
        variants: &[S],
        after: impl Into<String>,
    ) -> Choose {
        Choose {
            before: before.into(),
            variants: variants
                .iter()
                .map(|variant| variant.as_ref().to_owned())
                .collect(),
            after: after.into(),
            alone: false,
            manner: Manner::default(),
        }
    }

    /// Weighs each variant also alone, without the words before it: `logp_alone`.
    pub fn alone(mut self, alone: bool) -> Choose {
        self.alone = alone;
        self
    }
}

manner!(Choose);

/// The answer of `choose/1`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chosen {
    /// The natural logarithm of the probability of `before + variant + after`, for each variant.
    pub logp: Vec<f64>,
    /// The same for each variant alone, if asked.
    #[serde(default)]
    pub logp_alone: Option<Vec<f64>>,
    #[serde(flatten)]
    pub ran: Ran,
}

impl Task for Choose {
    type Answer = Chosen;
    const NAME: &'static str = "choose/1";

    fn request(self) -> Result<Request, Error> {
        if self.variants.len() > 16 {
            return Err(bad_param("variants", "at most 16 variants"));
        }
        let mut params = Map::new();
        params.insert("before".into(), self.before.into());
        params.insert("variants".into(), json!(self.variants));
        params.insert("after".into(), self.after.into());
        params.insert("alone".into(), self.alone.into());
        Ok(Request {
            params: with_manner(Self::NAME, &self.manner, params),
            attached: Vec::new(),
        })
    }

    fn read(result: Value, attached: Vec<u8>) -> Result<Chosen, Error> {
        read_as(result, attached)
    }
}

/// `find_private/1`: the private pieces of a text (`docs/protocol.md`, 4.2).
#[derive(Clone, Debug, PartialEq)]
pub struct FindPrivate {
    text: String,
    manner: Manner,
}

impl FindPrivate {
    pub fn new(text: impl Into<String>) -> FindPrivate {
        FindPrivate {
            text: text.into(),
            manner: Manner::default(),
        }
    }
}

manner!(FindPrivate);

/// What a private piece is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrivateKind {
    Account,
    Address,
    Date,
    Email,
    Person,
    Phone,
    Url,
    Secret,
    /// A kind this client doesn't know: a newer model program said it.
    #[serde(other)]
    Other,
}

/// A private piece of the text: `start` and `end` in bytes of UTF-8, `end` past its last byte.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Private {
    pub start: usize,
    pub end: usize,
    pub kind: PrivateKind,
}

/// The answer of `find_private/1`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FoundPrivate {
    pub found: Vec<Private>,
    #[serde(flatten)]
    pub ran: Ran,
}

impl Task for FindPrivate {
    type Answer = FoundPrivate;
    const NAME: &'static str = "find_private/1";

    fn request(self) -> Result<Request, Error> {
        let mut params = Map::new();
        params.insert("text".into(), self.text.into());
        Ok(Request {
            params: with_manner(Self::NAME, &self.manner, params),
            attached: Vec::new(),
        })
    }

    fn read(result: Value, attached: Vec<u8>) -> Result<FoundPrivate, Error> {
        read_as(result, attached)
    }
}

/// `find_blocks/1`: the blocks of a window's picture (`docs/protocol.md`, 4.3).
#[derive(Clone, Debug, PartialEq)]
pub struct FindBlocks {
    width: u32,
    height: u32,
    scale: f64,
    pixels: Vec<u8>,
    manner: Manner,
}

impl FindBlocks {
    /// The whole window: BGRA, 4 bytes a point, rows from the top without gaps, as GDI gives it;
    /// `scale` is its monitor's, 1.0 at 100 %.
    pub fn new(width: u32, height: u32, scale: f64, pixels: Vec<u8>) -> FindBlocks {
        FindBlocks {
            width,
            height,
            scale,
            pixels,
            manner: Manner::default(),
        }
    }
}

manner!(FindBlocks);

/// A block of the window, in points of its picture.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Block {
    /// `[x, y, width, height]`.
    pub rect: [i32; 4],
    /// The place of its parent in the same list.
    pub parent: Option<usize>,
    pub score: f32,
    /// Whether it lies over others: a menu, a popup.
    #[serde(default)]
    pub over: bool,
}

/// The answer of `find_blocks/1`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FoundBlocks {
    pub blocks: Vec<Block>,
    #[serde(flatten)]
    pub ran: Ran,
}

impl Task for FindBlocks {
    type Answer = FoundBlocks;
    const NAME: &'static str = "find_blocks/1";

    fn request(self) -> Result<Request, Error> {
        let expected = u64::from(self.width) * u64::from(self.height) * 4;
        if self.pixels.len() as u64 != expected {
            return Err(bad_param(
                "attached",
                format!(
                    "a picture of {}×{} is {expected} bytes, not {}",
                    self.width,
                    self.height,
                    self.pixels.len()
                ),
            ));
        }
        let mut params = Map::new();
        params.insert("width".into(), self.width.into());
        params.insert("height".into(), self.height.into());
        params.insert("scale".into(), self.scale.into());
        params.insert("pixels".into(), "bgra8".into());
        Ok(Request {
            params: with_manner(Self::NAME, &self.manner, params),
            attached: self.pixels,
        })
    }

    fn read(result: Value, attached: Vec<u8>) -> Result<FoundBlocks, Error> {
        read_as(result, attached)
    }
}

/// `chat/1`: a conversation (`docs/protocol.md`, 4.4). Its parts come while it runs.
#[derive(Clone, Debug, PartialEq)]
pub struct Chat {
    request: Value,
    think: Option<bool>,
    manner: Manner,
}

impl Chat {
    /// The body of `/v1/chat/completions` of OpenAI's API: `messages`, `tools`, `temperature` and
    /// the rest, without what belongs to the model program (`model`, `stream` and the like).
    pub fn new(request: Value) -> Chat {
        Chat {
            request,
            think: None,
            manner: Manner::default(),
        }
    }

    /// Whether the model thinks; its default from the catalog if not said.
    pub fn think(mut self, think: bool) -> Chat {
        self.think = Some(think);
        self
    }
}

manner!(Chat);

/// The answer of `chat/1`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chatted {
    /// `finish_reason` as is: `stop`, `length` or `tool_calls`.
    pub finish: String,
    /// `usage` in OpenAI's form as is.
    #[serde(default)]
    pub usage: Value,
    /// The model's window, as its server says.
    pub window: u64,
    #[serde(flatten)]
    pub ran: Ran,
}

impl Task for Chat {
    type Answer = Chatted;
    const NAME: &'static str = "chat/1";

    fn request(self) -> Result<Request, Error> {
        let mut params = Map::new();
        params.insert("request".into(), self.request);
        if let Some(think) = self.think {
            params.insert("think".into(), think.into());
        }
        Ok(Request {
            params: with_manner(Self::NAME, &self.manner, params),
            attached: Vec::new(),
        })
    }

    fn read(result: Value, attached: Vec<u8>) -> Result<Chatted, Error> {
        read_as(result, attached)
    }
}

/// The answer of a task the client takes by its name only: its result and its bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub result: Value,
    pub attached: Vec<u8>,
}

/// A part of a call that came before its answer (`docs/protocol.md`, 4.4 and 5.3).
#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    /// The call waits, for this fact; it comes again each time the fact changes.
    Waiting(crate::wire::Fact),
    /// How much of the question the model has read, from 0 to 1.
    Reading(f64),
    /// The model began to think. Comes once; the thoughts themselves don't come.
    Thinking,
    /// A piece of `chat.completion.chunk` of OpenAI as is.
    Chunk(Value),
    /// A part this client doesn't know: a newer model program sent it.
    Other(Value),
}

impl Part {
    pub(crate) fn read(params: &Value) -> Part {
        if let Some(waiting) = params.get("waiting")
            && let Ok(fact) = serde_json::from_value(waiting.clone())
        {
            return Part::Waiting(fact);
        }
        if let Some(reading) = params.get("reading").and_then(Value::as_f64) {
            return Part::Reading(reading);
        }
        if params.get("thinking") == Some(&Value::Bool(true)) {
            return Part::Thinking;
        }
        if let Some(chunk) = params.get("chunk") {
            return Part::Chunk(chunk.clone());
        }
        Part::Other(params.clone())
    }
}

/// A hold of a model: while it lives, the model stays loaded for the task (`docs/protocol.md`,
/// 5.2). Give it to [`Models::hold`](crate::Models::hold).
#[derive(Clone, Debug, PartialEq)]
pub struct Hold {
    task: String,
    whose: Option<Whose>,
    urgency: Urgency,
    why: String,
}

impl Hold {
    /// A hold for this task; then say whose model with `contract` or `model`.
    pub fn task(task: impl Into<String>) -> Hold {
        Hold {
            task: task.into(),
            whose: None,
            urgency: Urgency::Now,
            why: String::new(),
        }
    }

    /// Any model the contract admits, as the model program chooses.
    pub fn contract(mut self, contract: impl Into<String>) -> Hold {
        self.whose = Some(Whose::Contract(contract.into()));
        self
    }

    /// Only this model, at this version.
    pub fn model(mut self, model: impl Into<String>) -> Hold {
        self.whose = Some(Whose::Model(model.into()));
        self
    }

    /// How urgent the work it holds for is; `now` if not said.
    pub fn urgency(mut self, urgency: Urgency) -> Hold {
        self.urgency = urgency;
        self
    }

    /// Why the program holds it, in words for the section Models of every program.
    pub fn why(mut self, why: impl Into<String>) -> Hold {
        self.why = why.into();
        self
    }

    pub(crate) fn params(&self) -> Result<Value, Error> {
        let mut params = Map::new();
        params.insert("task".into(), self.task.as_str().into());
        match &self.whose {
            Some(Whose::Model(model)) => params.insert("model".into(), model.as_str().into()),
            Some(Whose::Contract(contract)) => {
                params.insert("contract".into(), contract.as_str().into())
            }
            None => {
                return Err(bad_param("contract", "a hold names a contract or a model"));
            }
        };
        params.insert("urgency".into(), json!(self.urgency));
        params.insert("why".into(), self.why.as_str().into());
        Ok(Value::Object(params))
    }
}

/// A change of the model program's settings, shared by every program (`docs/protocol.md`, 5.5).
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    params: Map<String, Value>,
}

impl Settings {
    /// A change of one model's settings: then say which.
    pub fn model(model: impl Into<String>) -> Settings {
        let mut params = Map::new();
        params.insert("model".into(), model.into().into());
        Settings { params }
    }

    /// Moves the store of models to a folder of its own in this one, which a person chose. How it
    /// goes is in the state: `store.moving`, and `store.failed` if it didn't.
    pub fn store(folder: impl Into<PathBuf>) -> Settings {
        let mut params = Map::new();
        params.insert(
            "store".into(),
            folder.into().to_string_lossy().into_owned().into(),
        );
        Settings { params }
    }

    /// Shows the model program's icon in the notification area, or hides it.
    pub fn tray(shown: bool) -> Settings {
        let mut params = Map::new();
        params.insert("tray".into(), shown.into());
        Settings { params }
    }

    /// The language of the model program's own icon and window: its two letters, or `windows` for
    /// that of Windows.
    pub fn language(chosen: impl Into<String>) -> Settings {
        let mut params = Map::new();
        params.insert("language".into(), chosen.into().into());
        Settings { params }
    }

    /// Where the model runs.
    pub fn device(mut self, device: Placement) -> Settings {
        self.params.insert("device".into(), json!(device));
        self
    }

    /// Sets the device only if nobody chose one yet: how old settings move over.
    pub fn set_if_unset(mut self) -> Settings {
        self.params.insert("set_if_unset".into(), true.into());
        self
    }

    /// Whether the model stays on the graphics card while a game is in full screen.
    pub fn hold_in_games(mut self, hold: bool) -> Settings {
        self.params.insert("hold_in_games".into(), hold.into());
        self
    }

    /// Whether its download is paused.
    pub fn paused(mut self, paused: bool) -> Settings {
        self.params.insert("paused".into(), paused.into());
        self
    }

    pub(crate) fn into_params(self) -> Value {
        Value::Object(self.params)
    }
}

/// A file a program gives to the model program's store (`docs/protocol.md`, 5.6).
#[derive(Clone, Debug, PartialEq)]
pub struct Adopt {
    path: PathBuf,
    file: Option<String>,
    mark: Option<String>,
    part: bool,
    keep: bool,
}

impl Adopt {
    /// A file of the catalog: `file` is its id, `<model or engine>@<version>/<file>`.
    pub fn file(path: impl Into<PathBuf>, file: impl Into<String>) -> Adopt {
        Adopt {
            path: path.into(),
            file: Some(file.into()),
            mark: None,
            part: false,
            keep: false,
        }
    }

    /// A mark that the graphics card failed this model: `model` is its id.
    pub fn mark(path: impl Into<PathBuf>, model: impl Into<String>) -> Adopt {
        Adopt {
            path: path.into(),
            file: None,
            mark: Some(model.into()),
            part: false,
            keep: false,
        }
    }

    /// The file isn't downloaded to its end: the model program downloads the rest.
    pub fn part(mut self) -> Adopt {
        self.part = true;
        self
    }

    /// Copies the file and leaves the original, which another program needs.
    pub fn keep(mut self) -> Adopt {
        self.keep = true;
        self
    }

    pub(crate) fn to_value(&self) -> Value {
        let mut value = Map::new();
        value.insert(
            "path".into(),
            self.path.to_string_lossy().into_owned().into(),
        );
        if let Some(file) = &self.file {
            value.insert("file".into(), file.as_str().into());
        }
        if let Some(mark) = &self.mark {
            value.insert("mark".into(), mark.as_str().into());
        }
        if self.part {
            value.insert("part".into(), true.into());
        }
        if self.keep {
            value.insert("keep".into(), true.into());
        }
        Value::Object(value)
    }
}

/// What became of a given file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Adopted {
    /// Checked and moved to the store.
    Adopted,
    /// The store has it already: the program's copy can go.
    Duplicate,
    /// Taken unfinished: the rest is downloaded from where it stopped.
    Partial,
    /// Its size or SHA-256 didn't match: deleted, downloaded anew.
    Mismatch,
    /// No such file.
    Missing,
    /// The mark is taken: the model runs on the processor until a person chooses.
    CardFailed,
    /// A living process left the mark.
    Skipped,
    /// Not taken now: the store's disk is full, the file is busy, the store is moving. The file
    /// stays with the program, which gives it again next time.
    Later,
    /// A result this client doesn't know.
    #[serde(other)]
    Other,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::ErrorKind;

    #[test]
    fn a_call_names_its_task_and_its_manner() {
        let request = Choose::new("он сказал ", &["приет", "привет"], " ")
            .contract("taskbar.typing/1")
            .urgency(Urgency::Quiet)
            .deadline_ms(5000)
            .request()
            .unwrap();
        assert_eq!(
            request.params,
            json!({"task": "choose/1", "contract": "taskbar.typing/1", "urgency": "quiet",
                   "deadline_ms": 5000, "before": "он сказал ", "variants": ["приет", "привет"],
                   "after": " ", "alone": false})
        );
        let chat = Chat::new(json!({"messages": []}))
            .model("qwen3.5-2b@1")
            .think(false)
            .order(0)
            .who("conversation")
            .request()
            .unwrap();
        assert_eq!(
            chat.params,
            json!({"task": "chat/1", "model": "qwen3.5-2b@1", "order": 0, "who": "conversation",
                   "request": {"messages": []}, "think": false})
        );
    }

    #[test]
    fn a_picture_goes_as_bytes_of_its_size() {
        let request = FindBlocks::new(2, 1, 1.25, vec![0; 8])
            .contract("shot.blocks/1")
            .request()
            .unwrap();
        assert_eq!(request.attached.len(), 8);
        assert_eq!(request.params["pixels"], json!("bgra8"));
        assert_eq!(request.params["scale"], json!(1.25));
        let wrong = FindBlocks::new(2, 2, 1.0, vec![0; 8])
            .request()
            .unwrap_err();
        assert_eq!(wrong.kind(), Some(ErrorKind::BadParam));
    }

    #[test]
    fn answers_read_with_what_every_answer_says() {
        let chosen = Choose::read(
            json!({"logp": [-27.5, -24.1], "model": "qwen3-0.6b@79346d3", "device": "processor",
                   "waited_ms": 0, "ran_ms": 2100}),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(chosen.logp, vec![-27.5, -24.1]);
        assert_eq!(chosen.logp_alone, None);
        assert_eq!(chosen.ran.device, Device::Processor);
        let found = FindBlocks::read(
            json!({"blocks": [{"rect": [0, 0, 3440, 1440], "parent": null, "score": 0.98, "over": false}],
                   "model": "ainitshot-blocks@0.10-alpha", "device": "card", "waited_ms": 0, "ran_ms": 900}),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(found.blocks[0].rect, [0, 0, 3440, 1440]);
        let private = FindPrivate::read(
            json!({"found": [{"start": 0, "end": 21, "kind": "person"}, {"start": 23, "end": 39, "kind": "iban"}],
                   "model": "openai-privacy-filter@7ffa9a0", "device": "processor", "waited_ms": 0, "ran_ms": 410}),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(private.found[1].kind, PrivateKind::Other);
        let unreadable = Choose::read(json!({"logp": "many"}), Vec::new()).unwrap_err();
        assert_eq!(unreadable.kind(), None);
    }

    #[test]
    fn parts_read_as_the_protocol_names_them() {
        assert_eq!(
            Part::read(&json!({"id": 13, "reading": 0.4})),
            Part::Reading(0.4)
        );
        assert_eq!(
            Part::read(&json!({"id": 13, "thinking": true})),
            Part::Thinking
        );
        assert!(matches!(
            Part::read(&json!({"id": 13, "waiting": {"reason": "queue", "ahead": 2}})),
            Part::Waiting(fact) if fact.reason == crate::wire::Reason::Queue && fact.details["ahead"] == json!(2)
        ));
        assert!(matches!(
            Part::read(&json!({"id": 13, "chunk": {"choices": []}})),
            Part::Chunk(_)
        ));
        assert!(matches!(
            Part::read(&json!({"id": 13, "news": 1})),
            Part::Other(_)
        ));
    }

    #[test]
    fn a_hold_names_whose_model() {
        assert_eq!(
            Hold::task("choose/1")
                .contract("taskbar.typing/1")
                .urgency(Urgency::Quiet)
                .why("исправление набранного")
                .params()
                .unwrap(),
            json!({"task": "choose/1", "contract": "taskbar.typing/1", "urgency": "quiet",
                   "why": "исправление набранного"})
        );
        assert_eq!(
            Hold::task("chat/1").params().unwrap_err().kind(),
            Some(ErrorKind::BadParam)
        );
    }

    #[test]
    fn settings_and_files_read_as_the_protocol_writes_them() {
        assert_eq!(
            Settings::model("openai-privacy-filter@7ffa9a0")
                .device(Placement::Processor)
                .set_if_unset()
                .into_params(),
            json!({"model": "openai-privacy-filter@7ffa9a0", "device": "processor", "set_if_unset": true})
        );
        assert_eq!(
            Adopt::file(
                r"C:\a\model_q4.onnx_data.part",
                "openai-privacy-filter@7ffa9a0/model_q4.onnx_data"
            )
            .part()
            .to_value(),
            json!({"path": r"C:\a\model_q4.onnx_data.part",
                   "file": "openai-privacy-filter@7ffa9a0/model_q4.onnx_data", "part": true})
        );
        assert_eq!(
            serde_json::from_value::<Vec<Adopted>>(json!([
                "adopted",
                "card_failed",
                "later",
                "new"
            ]))
            .unwrap(),
            vec![
                Adopted::Adopted,
                Adopted::CardFailed,
                Adopted::Later,
                Adopted::Other
            ]
        );
    }
}
