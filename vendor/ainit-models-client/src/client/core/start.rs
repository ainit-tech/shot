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
//!   client looks again shortly. Only this waits for a time: Windows tells no fact of it.

use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Foundation::HANDLE;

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
}

/// How long a busy pipe waits before it is looked at again.
pub(super) const BUSY_MS: u32 = 50;

impl Reaching {
    /// The handles the main wait waits for besides its own.
    pub(super) fn handles(&self) -> Vec<HANDLE> {
        match self {
            Reaching::Installing(mutex) | Reaching::Ending(mutex) => vec![mutex.raw()],
            Reaching::Starting { process, listening } => vec![process.raw(), listening.raw()],
            Reaching::Idle | Reaching::Busy => Vec::new(),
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
            Ok(Opened::Pipe(pipe)) => match pipe.check_server(&target.server) {
                Ok(()) => self.greet(pipe.into()),
                // Another account's process, or another file: the client sends it nothing.
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    pipe.close();
                    self.unreachable(Error::client(ErrorKind::Untrusted, error.to_string()));
                }
                // The server ended as this client came: it is gone, as if absent.
                Err(_) => {
                    pipe.close();
                    self.absent(&target);
                }
            },
            Ok(Opened::Absent) => self.absent(&target),
            Ok(Opened::Busy) => self.reaching = Reaching::Busy,
            Err(error) => self.unreachable(not_started(format!(
                "the pipe of the model program doesn't open: {error}"
            ))),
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
            Reaching::Starting { .. } | Reaching::Idle | Reaching::Busy => {}
        }
        self.may_try = true;
    }

    /// A busy pipe's time passed: look again.
    pub(super) fn busy_passed(&mut self) {
        if matches!(self.reaching, Reaching::Busy) {
            self.reaching = Reaching::Idle;
            self.may_try = true;
        }
    }
}
