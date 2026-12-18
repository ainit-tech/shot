//! How a program of ainit talks to ainit Models, the program that keeps the models of them all.
//! The protocol is `docs/protocol.md` of this repository; this crate is its client, which
//! ainitShot, Taskbar and the agent take as a copy at a commit, and its fake model program for
//! their tests.
//!
//! ```no_run
//! use ainit_models_client::{Hold, Mode, Models, Program, Urgency, Want, tasks::Choose};
//!
//! let models = Models::connect(Program::new("ainitTaskbar", "Taskbar", "0.1.11"), Mode::Installed);
//! models.wants(&[Want::contract("choose/1", "taskbar.typing/1")]);
//! let hold = models.hold(
//!     Hold::task("choose/1").contract("taskbar.typing/1").urgency(Urgency::Quiet).why("исправление набранного"),
//! );
//! let chosen = models
//!     .choose(Choose::new("он сказал ", &["приет", "привет"], " ").contract("taskbar.typing/1").deadline_ms(5000))
//!     .wait(); // or .await
//! ```
//!
//! Nothing here blocks the caller: the pipe is served by the crate's own thread, a request
//! returns a handle at once, and the handle is waited for or awaited ([`Reply`], [`Call`]).
//! What comes many times — the parts of a call, the states of a hold, the changes of the state —
//! comes as [`Events`], a blocking `Iterator` and a `Stream` at once.

mod client;
mod events;
#[cfg(feature = "fake")]
pub mod fake;
pub mod frame;
mod http;
pub mod install;
mod installed;
pub mod pipe;
pub mod tasks;
mod win;
pub mod wire;

pub use client::{Call, HoldState, Holding, Mode, Models, Program, Status, View, merge};
pub use events::{Blocking, Events, Reply};
pub use installed::Installation;
pub use tasks::{Adopt, Adopted, Hold, Part, Settings};
pub use wire::{Device, Error, ErrorKind, Fact, Placement, Reason, Urgency, Want};
