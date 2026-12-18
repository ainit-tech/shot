//! The shapes of the messages: JSON-RPC 2.0 requests, answers and notices, the kinds of errors,
//! and the words the protocol has for urgency, devices, the facts of waiting and wants
//! (`docs/protocol.md`). They are what goes on the pipe, the same for the client and for the fake
//! model program, so that both check one protocol.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// The version of JSON-RPC every message names.
pub const JSONRPC: &str = "2.0";
/// The version of the protocol this crate speaks.
pub const API: &str = "1.0";

/// The codes of JSON-RPC: a message that isn't a request, a method nobody has, parameters that
/// don't fit, and the errors of tasks, whose kind is in the error's data.
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const TASK_ERROR: i64 = -32000;

/// A message, by what its fields make it.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    /// Asks for an answer: only the client sends these.
    Request {
        id: u64,
        method: String,
        params: Value,
    },
    /// Answers the request of that `id`.
    Answer {
        id: u64,
        outcome: Result<Value, Error>,
    },
    /// Wants no answer: `status` and `call.part` from the model program, `cancel` from the client.
    Notice { method: String, params: Value },
}

impl Message {
    pub fn to_value(&self) -> Value {
        match self {
            Message::Request { id, method, params } => with_params(
                json!({"jsonrpc": JSONRPC, "id": id, "method": method}),
                params,
            ),
            Message::Notice { method, params } => {
                with_params(json!({"jsonrpc": JSONRPC, "method": method}), params)
            }
            Message::Answer {
                id,
                outcome: Ok(result),
            } => json!({"jsonrpc": JSONRPC, "id": id, "result": result}),
            Message::Answer {
                id,
                outcome: Err(error),
            } => json!({"jsonrpc": JSONRPC, "id": id, "error": error}),
        }
    }

    /// The message a value is, or why it is none: the protocol takes no batches and no ids but
    /// numbers.
    pub fn from_value(value: Value) -> Result<Message, String> {
        let Value::Object(mut fields) = value else {
            return Err("a message is an object".into());
        };
        if fields.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC) {
            return Err(format!("a message names jsonrpc \"{JSONRPC}\""));
        }
        let id = match fields.remove("id") {
            None => None,
            Some(id) => Some(id.as_u64().ok_or("an id is a whole number")?),
        };
        let method = match fields.remove("method") {
            None => None,
            Some(Value::String(method)) => Some(method),
            Some(_) => return Err("a method is a name".into()),
        };
        let params = fields.remove("params").unwrap_or(Value::Null);
        let result = fields.remove("result");
        let error = fields.remove("error");
        match (id, method, result, error) {
            (Some(id), Some(method), None, None) => Ok(Message::Request { id, method, params }),
            (None, Some(method), None, None) => Ok(Message::Notice { method, params }),
            (Some(id), None, Some(result), None) => Ok(Message::Answer {
                id,
                outcome: Ok(result),
            }),
            (Some(id), None, None, Some(error)) => {
                let error = serde_json::from_value(error)
                    .map_err(|error| format!("an error that doesn't read: {error}"))?;
                Ok(Message::Answer {
                    id,
                    outcome: Err(error),
                })
            }
            _ => Err(
                "a message is a request, an answer with a result or an error, or a notice".into(),
            ),
        }
    }
}

fn with_params(mut message: Value, params: &Value) -> Value {
    if !params.is_null() {
        message["params"] = params.clone();
    }
    message
}

/// An error of JSON-RPC. The errors of tasks have the code [`TASK_ERROR`] and their kind in `data`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Error {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<ErrorData>,
}

impl Error {
    /// An error of a task, of this kind, with what it says about itself.
    pub fn task(kind: ErrorKind, message: impl Into<String>, details: Map<String, Value>) -> Error {
        Error {
            code: TASK_ERROR,
            message: message.into(),
            data: Some(ErrorData { kind, details }),
        }
    }

    /// The kind of the error: that of its data, or none for an error of JSON-RPC itself.
    pub fn kind(&self) -> Option<ErrorKind> {
        self.data.as_ref().map(|data| data.kind)
    }

    /// `bad_param`: a parameter isn't taken. `param` is a field at the top of the call or of its
    /// `request`; the path inside it and the words of what refused are in `detail`.
    pub fn bad_param(param: &str, detail: impl Into<String>) -> Error {
        let mut details = Map::new();
        details.insert("param".into(), param.into());
        details.insert("detail".into(), detail.into().into());
        Error::task(ErrorKind::BadParam, format!("{param} isn't taken"), details)
    }

    /// An error the client gives itself, where the model program isn't there to say anything:
    /// `unreached`, `not_installed`, `not_started`, `cancelled`.
    pub fn client(kind: ErrorKind, message: impl Into<String>) -> Error {
        Error::task(kind, message, Map::new())
    }

    /// An answer that doesn't read as its task says: a model program and a client that disagree
    /// on the protocol. JSON-RPC's internal error, without a kind.
    pub fn unreadable(what: impl std::fmt::Display) -> Error {
        Error {
            code: INTERNAL_ERROR,
            message: format!("an answer that doesn't read: {what}"),
            data: None,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.data {
            Some(data) => write!(formatter, "{:?}: {}", data.kind, self.message),
            None => write!(formatter, "{} ({})", self.message, self.code),
        }
    }
}

impl std::error::Error for Error {}

/// What an error of a task is, and what it names: `param` and `detail` for `bad_param`, `message`
/// for `rejected`, `tokens` and `window` for `too_long`, `retry_ms` for `busy`, `apis` for
/// `api_unsupported`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ErrorData {
    pub kind: ErrorKind,
    #[serde(flatten)]
    pub details: Map<String, Value>,
}

/// The kinds of errors (`docs/protocol.md`, section 8). `unreached`, `not_installed` and
/// `not_started` are also the client's own: it gives them where the model program isn't there to
/// say anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    BadParam,
    Rejected,
    TooLong,
    ModelFailed,
    Busy,
    Deadline,
    Cancelled,
    UnknownTask,
    UnknownContract,
    UnknownModel,
    ApiUnsupported,
    Unreached,
    NotInstalled,
    NotStarted,
    /// The client's own: the pipe is served by a process of another account, or not from the
    /// model program's file. The client sends it nothing.
    Untrusted,
    /// A kind this client doesn't know: a newer model program said it.
    #[serde(other)]
    Other,
}

/// How soon an answer is wanted (`docs/protocol.md`, section 4). A model that only `quiet` and
/// `background` hold and call loads and runs in Windows' background mode.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Urgency {
    /// Somebody is waiting for the answer.
    #[default]
    Now,
    /// Wanted soon, but not at the cost of slowing what the person does.
    Quiet,
    /// When there is time.
    Background,
}

/// Where a model ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Device {
    Card,
    Processor,
    /// A device this client doesn't know: a newer model program said it.
    #[serde(other)]
    Other,
}

/// Where a model is to run, as the person chose in a section Models (`docs/design.md`, 6.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Placement {
    /// The graphics card if the model is admitted there and fits, else the processor.
    #[default]
    Auto,
    Card,
    Processor,
}

/// The facts of waiting (`docs/protocol.md`, section 7): a program makes its words of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Files,
    Paused,
    Offline,
    Server,
    Damaged,
    DiskFull,
    Disk,
    NotWanted,
    Loading,
    NoMemory,
    NoVram,
    FullScreen,
    Queue,
    UpdateNeeded,
    NotAdmitted,
    UnknownModel,
    SettingsUnreadable,
    NoFile,
    Engine,
    CardFailed,
    /// A fact this client doesn't know: a newer model program said it.
    #[serde(other)]
    Other,
}

/// A fact of waiting with what it says: `{"reason": "files", "done": …, "total": …, "speed": …}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fact {
    pub reason: Reason,
    #[serde(flatten)]
    pub details: Map<String, Value>,
}

/// Whose model a task takes: the one a person chose, at its version, or any the product's
/// contract of quality admits.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Whose {
    /// `<model>@<version>`: only that one, never another.
    Model(String),
    /// `<name>/<version>`: any model the contract admits, as the model program chooses.
    Contract(String),
}

/// A want of a program: a task with its model or contract, or only the files of a model. A want
/// is what it says: it has no number, and the same want twice is one.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Want {
    Task {
        task: String,
        #[serde(flatten)]
        whose: Whose,
    },
    Files {
        files: String,
    },
}

impl Want {
    /// A task of a contract's: `Want::contract("choose/1", "taskbar.typing/1")`.
    pub fn contract(task: impl Into<String>, contract: impl Into<String>) -> Want {
        Want::Task {
            task: task.into(),
            whose: Whose::Contract(contract.into()),
        }
    }

    /// A task of a model a person chose: `Want::model("chat/1", "qwen3.5-2b@…")`.
    pub fn model(task: impl Into<String>, model: impl Into<String>) -> Want {
        Want::Task {
            task: task.into(),
            whose: Whose::Model(model.into()),
        }
    }

    /// Only the files of a model, for a program that runs it itself.
    pub fn files(model: impl Into<String>) -> Want {
        Want::Files {
            files: model.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_what_their_fields_make_them() {
        let request = Message::Request {
            id: 1,
            method: "hello".into(),
            params: json!({"api": API}),
        };
        let notice = Message::Notice {
            method: "cancel".into(),
            params: json!({"id": 13}),
        };
        let answer = Message::Answer {
            id: 3,
            outcome: Ok(json!({"logp": [-24.1]})),
        };
        let failed = Message::Answer {
            id: 4,
            outcome: Err(Error::task(
                ErrorKind::TooLong,
                "longer than the window",
                json!({"tokens": 9000, "window": 8192})
                    .as_object()
                    .unwrap()
                    .clone(),
            )),
        };
        for message in [request, notice, answer, failed] {
            assert_eq!(Message::from_value(message.to_value()), Ok(message));
        }
        assert_eq!(
            Message::to_value(&Message::Request {
                id: 2,
                method: "status".into(),
                params: Value::Null
            }),
            json!({"jsonrpc": "2.0", "id": 2, "method": "status"}),
            "a request without parameters names none"
        );
    }

    #[test]
    fn what_isnt_a_message_says_why() {
        for value in [
            json!([]),
            json!({"id": 1, "method": "hello"}),
            json!({"jsonrpc": "1.0", "id": 1, "method": "hello"}),
            json!({"jsonrpc": "2.0", "id": "one", "method": "hello"}),
            json!({"jsonrpc": "2.0", "id": 1, "result": {}, "error": {"code": 1, "message": ""}}),
            json!({"jsonrpc": "2.0", "id": 1}),
            json!({"jsonrpc": "2.0", "result": {}}),
        ] {
            assert!(Message::from_value(value.clone()).is_err(), "{value}");
        }
    }

    #[test]
    fn the_kinds_of_errors_have_the_names_of_the_protocol() {
        let names = [
            (ErrorKind::BadParam, "bad_param"),
            (ErrorKind::Rejected, "rejected"),
            (ErrorKind::TooLong, "too_long"),
            (ErrorKind::ModelFailed, "model_failed"),
            (ErrorKind::Busy, "busy"),
            (ErrorKind::Deadline, "deadline"),
            (ErrorKind::Cancelled, "cancelled"),
            (ErrorKind::UnknownTask, "unknown_task"),
            (ErrorKind::UnknownContract, "unknown_contract"),
            (ErrorKind::UnknownModel, "unknown_model"),
            (ErrorKind::ApiUnsupported, "api_unsupported"),
            (ErrorKind::Unreached, "unreached"),
            (ErrorKind::NotInstalled, "not_installed"),
            (ErrorKind::NotStarted, "not_started"),
            (ErrorKind::Untrusted, "untrusted"),
        ];
        for (kind, name) in names {
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(name));
            assert_eq!(
                serde_json::from_value::<ErrorKind>(json!(name)).unwrap(),
                kind
            );
        }
        assert_eq!(
            serde_json::from_value::<ErrorKind>(json!("something_new")).unwrap(),
            ErrorKind::Other
        );
    }

    #[test]
    fn an_error_keeps_what_it_names() {
        let error: Error = serde_json::from_value(json!({
            "code": -32000, "message": "not taken",
            "data": {"kind": "bad_param", "param": "tools", "detail": "tools[3].function.parameters"}
        }))
        .unwrap();
        assert_eq!(error.kind(), Some(ErrorKind::BadParam));
        let details = &error.data.as_ref().unwrap().details;
        assert_eq!(details["param"], json!("tools"));
        assert_eq!(details["detail"], json!("tools[3].function.parameters"));
        let plain: Error =
            serde_json::from_value(json!({"code": -32601, "message": "no such method"})).unwrap();
        assert_eq!(plain.kind(), None);
    }

    #[test]
    fn the_facts_of_waiting_have_the_names_of_the_protocol() {
        for (reason, name) in [
            (Reason::DiskFull, "disk_full"),
            (Reason::NotWanted, "not_wanted"),
            (Reason::NoVram, "no_vram"),
            (Reason::FullScreen, "full_screen"),
            (Reason::SettingsUnreadable, "settings_unreadable"),
            (Reason::CardFailed, "card_failed"),
        ] {
            assert_eq!(serde_json::to_value(reason).unwrap(), json!(name));
        }
        assert_eq!(
            serde_json::from_value::<Reason>(json!("a_new_fact")).unwrap(),
            Reason::Other
        );
        assert_eq!(
            serde_json::to_value(Urgency::default()).unwrap(),
            json!("now")
        );
        assert_eq!(
            serde_json::to_value(Placement::default()).unwrap(),
            json!("auto")
        );
        assert!(
            Urgency::Now < Urgency::Quiet && Urgency::Quiet < Urgency::Background,
            "the most urgent sorts first"
        );
        assert_eq!(
            serde_json::from_value::<Device>(json!("npu")).unwrap(),
            Device::Other,
            "a device a newer model program names doesn't spoil the answer"
        );
    }

    #[test]
    fn wants_read_as_the_protocol_writes_them() {
        let wants = [
            (
                Want::contract("choose/1", "taskbar.typing/1"),
                json!({"task": "choose/1", "contract": "taskbar.typing/1"}),
            ),
            (
                Want::model("chat/1", "qwen3.5-2b@1"),
                json!({"task": "chat/1", "model": "qwen3.5-2b@1"}),
            ),
            (
                Want::files("silero-vad@6.3"),
                json!({"files": "silero-vad@6.3"}),
            ),
        ];
        for (want, value) in wants {
            assert_eq!(serde_json::to_value(&want).unwrap(), value);
            assert_eq!(serde_json::from_value::<Want>(value).unwrap(), want);
        }
    }
}
