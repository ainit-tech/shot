//! How the client's thread reaches the model program: each step is a state of its main wait, so
//! that commands — a cancel, a dropped hold — are handled between them, and each wake is a fact
//! (`docs/protocol.md`, section 1).
//!
//! - The pipe is served: the client checks who serves it and greets it.
//! - The installer works — it owns `Local\ainit.models.setup` —: the client waits for that mutex.
//! - A copy of the model program ends — it owns its mutex but no longer serves the pipe —: the
//!   client waits for its mutex, and then starts a new copy.
//! - Nobody runs: the client starts `models.exe --listening <event>` and waits for its process and
//!   for the event, which the model program sets as soon as its pipe listens.
//! - Every instance of the pipe serves a client: the server makes the next one at once, so the
//!   client looks again shortly.
//! - Windows denies the look at who serves the pipe, as it does with a process that is ending: the
//!   client sends nothing and looks again shortly. These two wait for a time: Windows tells no fact
//!   of them.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HANDLE};

use super::{Core, LAUNCHES, Target, not_started};
use crate::pipe::{Opened, Pipe};
use crate::win::{self, Event, Handle};
use crate::wire::{Error, ErrorKind};

/// Where reaching the model program stands between wakes of the main wait.
pub(super) enum Reaching {
    /// Nothing is under way.
    Idle,
    /// Its installer works: the mutex it owns is waited for.
    Installing(Handle),
    /// A copy that ends owns the program's mutex without serving the pipe: it is waited for.
    Ending(Handle),
    /// The program was started: its process, and the event it sets once its pipe listens.
    Starting { process: Handle, listening: Event },
    /// Every instance of the pipe is taken: looked at again shortly.
    Busy,
    /// Who serves this pipe wasn't seen in so many looks: looked at again shortly.
    Unseen { pipe: Pipe, looks: u32 },
}

/// How long a busy pipe, or one whose server can't be seen, waits before the next look.
const AGAIN_MS: u32 = 50;
/// How many looks at a pipe's server may be denied before it is taken for a stranger: 2 seconds,
/// in which a process that is ending has ended.
const LOOKS: u32 = 40;

/// What a failed look at who serves a pipe tells.
#[derive(Debug, PartialEq)]
enum Look {
    /// Windows denied the look: so it answers about a process that is ending, which is the model
    /// program when a client comes back right as nobody needed it, and about one it guards.
    Denied,
    /// Another account's process, or another file.
    Stranger,
    /// The server ended as this client came.
    Gone,
}

fn look(error: &io::Error) -> Look {
    if error.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32) {
        Look::Denied
    } else if error.kind() == io::ErrorKind::PermissionDenied {
        Look::Stranger
    } else {
        Look::Gone
    }
}

impl Reaching {
    /// The handles the main wait waits for besides its own.
    pub(super) fn handles(&self) -> Vec<HANDLE> {
        match self {
            Reaching::Installing(mutex) | Reaching::Ending(mutex) => vec![mutex.raw()],
            Reaching::Starting { process, listening } => vec![process.raw(), listening.raw()],
            Reaching::Idle | Reaching::Busy | Reaching::Unseen { .. } => Vec::new(),
        }
    }

    /// How long the main wait waits for them, in milliseconds.
    pub(super) fn patience(&self) -> u32 {
        match self {
            Reaching::Busy | Reaching::Unseen { .. } => AGAIN_MS,
            _ => u32::MAX,
        }
    }
}

impl Core {
    /// One step towards the model program, from where it stands now.
    pub(super) fn reach(&mut self) {
        self.may_try = false;
        let target = match self.target() {
            Ok(target) => target,
            Err(error) => return self.unreachable(error),
        };
        match Pipe::open(&target.pipe) {
            Ok(Opened::Pipe(pipe)) => self.meet(pipe, &target, 1),
            Ok(Opened::Absent) => self.absent(&target),
            Ok(Opened::Busy) => self.reaching = Reaching::Busy,
            Err(error) => self.unreachable(not_started(format!(
                "the pipe of the model program doesn't open: {error}"
            ))),
        }
    }

    /// Looks who serves an open pipe, and greets it if it is the model program: the client sends
    /// nothing to anybody else. `looks` counts the looks at this pipe, with this one.
    fn meet(&mut self, pipe: Pipe, target: &Target, looks: u32) {
        let Err(error) = pipe.check_server(&target.server) else {
            return self.greet(pipe.into());
        };
        match look(&error) {
            Look::Denied if looks < LOOKS => {
                // The pipe stays open: a model program that lives would end without anybody.
                self.reaching = Reaching::Unseen { pipe, looks };
            }
            Look::Denied | Look::Stranger => {
                pipe.close();
                self.unreachable(Error::client(ErrorKind::Untrusted, error.to_string()));
            }
            Look::Gone => {
                pipe.close();
                self.absent(target);
            }
        }
    }

    /// Nobody serves the pipe: the installer works, a copy ends, or nobody runs.
    fn absent(&mut self, target: &Target) {
        if let Some(setup) = target.setup.and_then(win::open_mutex)
            && win::owned_elsewhere(&setup)
        {
            // A model program started now would hold the files the installer replaces.
            self.reaching = Reaching::Installing(setup);
            return;
        }
        if let Some(running) = target.running.as_deref().and_then(win::open_mutex)
            && win::owned_elsewhere(&running)
        {
            self.reaching = Reaching::Ending(running);
            return;
        }
        let Some(exe) = &target.exe else {
            return self.unreachable(not_started("the model program doesn't run"));
        };
        if self.launches >= LAUNCHES {
            self.launches = 0;
            return self.unreachable(not_started(format!(
                "{} ended {LAUNCHES} times without opening its pipe",
                exe.display()
            )));
        }
        self.launches += 1;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let name = format!(
            r"Local\ainit.models.listening.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let listening = match Event::named(&name) {
            Ok(listening) => listening,
            Err(error) => {
                return self.unreachable(not_started(format!("no event to wait on: {error}")));
            }
        };
        match win::launch(
            exe,
            &format!("--listening {name}"),
            target.environment.as_deref(),
        ) {
            Ok(process) => self.reaching = Reaching::Starting { process, listening },
            Err(error) => self.unreachable(not_started(format!(
                "{} doesn't start: {error}",
                exe.display()
            ))),
        }
    }

    /// The handle at `at` of [`Reaching::handles`] woke the main wait: whatever it was — the
    /// installer or the copy gone, the program listening or ended —, the next step is a new look.
    pub(super) fn reaching_woke(&mut self, at: usize) {
        match std::mem::replace(&mut self.reaching, Reaching::Idle) {
            Reaching::Installing(mutex) | Reaching::Ending(mutex) => {
                // The wait took the mutex: give it back.
                win::release_mutex(&mutex);
            }
            Reaching::Starting { process, .. } if at == 0 => {
                // It ended without its pipe: another copy runs or ends, or it failed. The next
                // look tells which; the count of launches keeps a failing one from coming back
                // without end.
                let _ = win::exit_code(&process);
            }
            Reaching::Starting { .. }
            | Reaching::Idle
            | Reaching::Busy
            | Reaching::Unseen { .. } => {}
        }
        self.may_try = true;
    }

    /// The time of a busy pipe, or of one whose server couldn't be seen, passed: look again.
    pub(super) fn time_passed(&mut self) {
        match std::mem::replace(&mut self.reaching, Reaching::Idle) {
            Reaching::Busy => self.may_try = true,
            Reaching::Unseen { pipe, looks } => match self.target() {
                Ok(target) => self.meet(pipe, &target, looks + 1),
                Err(error) => self.unreachable(error),
            },
            other => self.reaching = other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_look_windows_denied_is_no_proof_of_a_stranger() {
        let denied = io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.0 as i32);
        assert_eq!(look(&denied), Look::Denied);
        let other = io::Error::new(io::ErrorKind::PermissionDenied, "served by another file");
        assert_eq!(look(&other), Look::Stranger);
        // ERROR_INVALID_PARAMETER: no such process any more.
        assert_eq!(look(&io::Error::from_raw_os_error(87)), Look::Gone);
    }
}
