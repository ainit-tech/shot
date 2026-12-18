//! The pipe of the model program (`docs/protocol.md`, section 1): its name, opening it as a
//! client and checking who serves it, making it as the server, and reading and writing one pipe
//! from two threads at once. The model program takes the server's side from here, so that both
//! ends are made by one code.
//!
//! A pipe opened without overlapped I/O serves one operation at a time: a read waiting for the
//! other end would hold back every write. So the pipe is overlapped, and each read and each write
//! waits for its own end, or for this side to close the pipe.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use windows::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::core::PCWSTR;

use crate::win::{self, Event, Handle, Woke, os_error, wide};

/// The name of the pipe: `\\.\pipe\ainit.models.<SID>`, or `\\.\pipe\ainit.models.trial.<SID>`
/// for the trial model program.
pub fn name(trial: bool) -> io::Result<String> {
    let trial = if trial { "trial." } else { "" };
    Ok(format!(
        r"\\.\pipe\ainit.models.{trial}{}",
        win::user_sid()?
    ))
}

/// The mutex of the model program that serves a pipe: `Local\ainit.models` and
/// `Local\ainit.models.trial` for the pipes of their names. A pipe named by `AINIT_MODELS_PIPE`
/// has a mutex of its own name, so that tests run model programs side by side.
pub fn mutex_of(pipe: &str, trial: bool) -> String {
    let named = env_pipe().is_some_and(|named| named == pipe);
    match pipe.rsplit('\\').next() {
        Some(leaf) if named && !leaf.is_empty() => format!(r"Local\{leaf}"),
        _ if trial => r"Local\ainit.models.trial".into(),
        _ => r"Local\ainit.models".into(),
    }
}

/// The pipe `AINIT_MODELS_PIPE` names, if it names one.
pub fn env_pipe() -> Option<String> {
    std::env::var("AINIT_MODELS_PIPE")
        .ok()
        .filter(|pipe| !pipe.is_empty())
}

/// Who a client expects at the other end of the pipe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Server {
    /// A process of this same account started from this file: the model program.
    Exe(PathBuf),
    /// This very process: the fake model program of tests.
    ThisProcess,
}

/// What opening a pipe found.
#[derive(Debug)]
pub enum Opened {
    Pipe(Pipe),
    /// Nobody serves the name, or its server is closing it as it ends.
    Absent,
    /// Every instance serves a client: the server makes the next one soon.
    Busy,
}

impl Opened {
    /// The pipe, if one was opened.
    pub fn pipe(self) -> Option<Pipe> {
        match self {
            Opened::Pipe(pipe) => Some(pipe),
            Opened::Absent | Opened::Busy => None,
        }
    }
}

/// One end of a pipe, which one thread may read while another writes.
#[derive(Debug)]
pub struct Pipe {
    handle: Handle,
    /// Set when this side closes the pipe: the read and the write in progress end, and no new
    /// one waits.
    closed: Event,
    closing: AtomicBool,
    reads: Mutex<Event>,
    writes: Mutex<Event>,
    /// Whether this is the server's end, which can cut the connection while its handle lives.
    server: bool,
}

impl Pipe {
    fn wrap(handle: Handle, server: bool) -> io::Result<Pipe> {
        Ok(Pipe {
            handle,
            closed: Event::new(true)?,
            closing: AtomicBool::new(false),
            reads: Mutex::new(Event::new(true)?),
            writes: Mutex::new(Event::new(true)?),
            server,
        })
    }

    /// Opens the pipe of this name as a client. Nothing waits here: an absent or busy pipe is
    /// said, and the caller decides what to wait for.
    pub fn open(name: &str) -> io::Result<Opened> {
        let name = wide(name);
        {
            // SAFETY: the name ends with its zero. The server may know who connected, but never
            // act as this account: SECURITY_IDENTIFICATION.
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(name.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    None,
                )
            };
            let error = match Handle::made(opened) {
                Ok(handle) => return Pipe::wrap(handle, false).map(Opened::Pipe),
                Err(error) => error,
            };
            match error.raw_os_error() {
                // Not found, or an instance its server is closing as it ends: nobody serves it.
                Some(code)
                    if code == ERROR_FILE_NOT_FOUND.0 as i32
                        || code == ERROR_PIPE_NOT_CONNECTED.0 as i32
                        || code == ERROR_NO_DATA.0 as i32 =>
                {
                    Ok(Opened::Absent)
                }
                Some(code) if code == ERROR_PIPE_BUSY.0 as i32 => Ok(Opened::Busy),
                _ => Err(error),
            }
        }
    }

    /// Checks that the server of this pipe is the one expected; else this side must close the
    /// pipe and send nothing (`docs/protocol.md`, section 1).
    pub fn check_server(&self, expected: &Server) -> io::Result<()> {
        let mut process_id = 0;
        // SAFETY: the handle is a pipe while this lives.
        unsafe { GetNamedPipeServerProcessId(self.handle.raw(), &mut process_id) }
            .map_err(os_error)?;
        let refused = |what: String| Err(io::Error::new(io::ErrorKind::PermissionDenied, what));
        match expected {
            Server::ThisProcess => {
                // SAFETY: no arguments.
                if process_id == unsafe { GetCurrentProcessId() } {
                    Ok(())
                } else {
                    refused(format!(
                        "the pipe is served by process {process_id}, not this one"
                    ))
                }
            }
            Server::Exe(exe) => {
                // SAFETY: opens the process only to ask its account and its file.
                let process = Handle::made(unsafe {
                    OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)
                })?;
                if win::process_sid(process.raw())? != win::user_sid()? {
                    return refused(format!(
                        "the pipe is served by process {process_id} of another account"
                    ));
                }
                let image = win::process_image(process.raw())?;
                if !win::same_file(&image, exe) {
                    return refused(format!(
                        "the pipe is served by {}, not by {}",
                        image.display(),
                        exe.display()
                    ));
                }
                Ok(())
            }
        }
    }

    /// The process at the client's end, for the server: whose program connected.
    pub fn client_process(&self) -> io::Result<u32> {
        let mut process_id = 0;
        // SAFETY: the handle is the server's end of a pipe while this lives.
        unsafe { GetNamedPipeClientProcessId(self.handle.raw(), &mut process_id) }
            .map_err(os_error)?;
        Ok(process_id)
    }

    /// Reads what has come, at most the buffer; 0 once the other end has closed.
    pub fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let event = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        let wanted = buffer.len().min(u32::MAX as usize);
        let buffer = &mut buffer[..wanted];
        let read = self.complete(&event, |overlapped| {
            // SAFETY: `complete` waits for the read to end before the buffer and `overlapped`
            // go.
            unsafe { ReadFile(self.handle.raw(), Some(buffer), None, Some(overlapped)) }
        });
        match read {
            Ok(read) => Ok(read as usize),
            Err(error) if ended(&error) => Ok(0),
            Err(error) => Err(error),
        }
    }

    /// Writes some of the bytes, and says how many.
    pub fn write(&self, bytes: &[u8]) -> io::Result<usize> {
        let event = self.writes.lock().unwrap_or_else(PoisonError::into_inner);
        let wanted = bytes.len().min(u32::MAX as usize);
        let bytes = &bytes[..wanted];
        let written = self.complete(&event, |overlapped| {
            // SAFETY: as for reading.
            unsafe { WriteFile(self.handle.raw(), Some(bytes), None, Some(overlapped)) }
        });
        match written {
            Ok(written) => Ok(written as usize),
            Err(error) if ended(&error) || error.raw_os_error() == Some(ERROR_NO_DATA.0 as i32) => {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, error))
            }
            Err(error) => Err(error),
        }
    }

    /// Closes the pipe from this side: the read and the write in progress end, in whichever
    /// thread they wait, and no new one starts. The client's end is closed when the last holder
    /// of it lets go; the server's end cuts the connection at once, even while something still
    /// holds it, and what the client hasn't read yet is lost, as when a server falls.
    pub fn close(&self) {
        self.closing.store(true, Ordering::Release);
        self.closed.set();
        // SAFETY: cancels every operation on this handle, in every thread.
        let _ = unsafe { CancelIoEx(self.handle.raw(), None) };
        if self.server {
            // SAFETY: the handle is the server's end of a pipe while this lives.
            let _ = unsafe { DisconnectNamedPipe(self.handle.raw()) };
        }
    }

    /// Starts an overlapped operation and waits for its end, or for the pipe to be closed by this
    /// side, which cancels it.
    fn complete(
        &self,
        event: &Event,
        start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> io::Result<u32> {
        if self.closing.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "this side closed the pipe",
            ));
        }
        event.reset();
        let mut overlapped = OVERLAPPED {
            hEvent: event.raw(),
            ..Default::default()
        };
        if let Err(error) = start(&mut overlapped) {
            let error = os_error(error);
            if error.raw_os_error() != Some(ERROR_IO_PENDING.0 as i32) {
                return Err(error);
            }
            let woke = win::wait_any(&[event.raw(), self.closed.raw()], u32::MAX)?;
            if woke != Woke::By(0) {
                // SAFETY: cancels this operation only; the wait below sees it end.
                let _ = unsafe { CancelIoEx(self.handle.raw(), Some(&overlapped)) };
            }
        }
        let mut done = 0;
        // SAFETY: waits until the operation has ended, so `overlapped` and its buffer are no
        // longer used when this returns.
        unsafe { GetOverlappedResult(self.handle.raw(), &overlapped, &mut done, true) }
            .map_err(os_error)?;
        Ok(done)
    }
}

/// Whether an error says the other end has closed.
fn ended(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        code == ERROR_BROKEN_PIPE.0 as i32 || code == ERROR_PIPE_NOT_CONNECTED.0 as i32
    })
}

impl io::Read for &Pipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        Pipe::read(self, buffer)
    }
}

impl io::Write for &Pipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Pipe::write(self, bytes)
    }

    /// Nothing waits in this side: a write ends when its bytes are in the pipe. Waiting for the
    /// other end to read them would hold this side until it does.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The server's side of a pipe name: makes its instances and gives each client its own.
#[derive(Debug)]
pub struct Listener {
    name: Vec<u16>,
    security: Security,
    /// The instance the next client gets: there is always one, so the name never goes while the
    /// server lives, and a client never takes a busy moment for a gone server.
    next: Mutex<Option<Arc<Pipe>>>,
    stopped: AtomicBool,
}

impl Listener {
    /// Takes the name for this process, open only to this account and only on this computer.
    /// Fails if the name is already taken: by another server, or by a process that would pose as
    /// one.
    pub fn bind(name: &str) -> io::Result<Listener> {
        let rule = wide(format!("D:P(A;;GA;;;{})", win::user_sid()?));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the rule ends with its zero; Windows allocates the descriptor.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(rule.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(os_error)?;
        let listener = Listener {
            name: wide(name),
            security: Security(descriptor),
            next: Mutex::new(None),
            stopped: AtomicBool::new(false),
        };
        let first = listener.instance(true)?;
        *listener.lock_next() = Some(Arc::new(first));
        Ok(listener)
    }

    fn instance(&self, first: bool) -> io::Result<Pipe> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.security.0.0,
            bInheritHandle: false.into(),
        };
        let first = if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            FILE_FLAGS_AND_ATTRIBUTES(0)
        };
        // SAFETY: the name ends with its zero, the attributes live through the call.
        let raw = unsafe {
            CreateNamedPipeW(
                PCWSTR(self.name.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | first,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                64 << 10,
                64 << 10,
                0,
                Some(&attributes),
            )
        };
        Pipe::wrap(Handle::own(raw)?, true)
    }

    fn lock_next(&self) -> std::sync::MutexGuard<'_, Option<Arc<Pipe>>> {
        self.next.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for the next client and gives its pipe; nothing once the listener is stopped.
    pub fn accept(&self) -> io::Result<Option<Arc<Pipe>>> {
        let Some(pipe) = self.lock_next().clone() else {
            return Ok(None);
        };
        if self.stopped.load(Ordering::Acquire) {
            return Ok(None);
        }
        let connected = {
            let event = pipe.reads.lock().unwrap_or_else(PoisonError::into_inner);
            pipe.complete(&event, |overlapped| {
                // SAFETY: `complete` waits for the connection before `overlapped` goes.
                unsafe { ConnectNamedPipe(pipe.handle.raw(), Some(overlapped)) }
            })
        };
        match connected {
            Ok(_) => {}
            // The client came between making the instance and waiting for it.
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_CONNECTED.0 as i32) => {}
            Err(_) if self.stopped.load(Ordering::Acquire) => return Ok(None),
            Err(error) => return Err(error),
        }
        let following = Arc::new(self.instance(false)?);
        *self.lock_next() = Some(following);
        if self.stopped.load(Ordering::Acquire) {
            // `stop` came while the next instance was made: it closes that one too.
            if let Some(following) = self.lock_next().take() {
                following.close();
            }
            pipe.close();
            return Ok(None);
        }
        Ok(Some(pipe))
    }

    /// Stops listening: `accept` gives nothing from now on, and the name goes once the pipes
    /// already given are closed.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(next) = self.lock_next().take() {
            next.close();
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The rule of who may open the pipe: this account only.
#[derive(Debug)]
struct Security(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is memory nobody changes after it is made.
unsafe impl Send for Security {}
// SAFETY: as above.
unsafe impl Sync for Security {}

impl Drop for Security {
    fn drop(&mut self) {
        // SAFETY: Windows allocated the descriptor with LocalAlloc.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicU64;
    use std::thread;

    use super::*;

    fn unique_name() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        format!(
            r"\\.\pipe\ainit.models.test.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn a_name_carries_the_account() {
        let sid = win::user_sid().unwrap();
        assert!(sid.starts_with("S-1-"), "{sid}");
        assert_eq!(
            name(false).unwrap(),
            format!(r"\\.\pipe\ainit.models.{sid}")
        );
        assert_eq!(
            name(true).unwrap(),
            format!(r"\\.\pipe\ainit.models.trial.{sid}")
        );
    }

    #[test]
    fn nobody_serves_a_name_nobody_took() {
        assert!(matches!(
            Pipe::open(&unique_name()).unwrap(),
            Opened::Absent
        ));
    }

    #[test]
    fn a_name_is_taken_once() {
        let name = unique_name();
        let _first = Listener::bind(&name).unwrap();
        assert!(Listener::bind(&name).is_err());
    }

    #[test]
    fn both_ends_read_while_they_write() {
        let name = unique_name();
        let listener = Listener::bind(&name).unwrap();
        let server = thread::spawn(move || {
            let pipe = listener.accept().unwrap().unwrap();
            // The server writes a lot while it reads: neither side waits for the other.
            let writer = {
                let pipe = pipe.clone();
                thread::spawn(move || (&*pipe).write_all(&vec![1; 1 << 20]).unwrap())
            };
            let mut got = vec![0; 1 << 20];
            (&*pipe).read_exact(&mut got).unwrap();
            writer.join().unwrap();
            assert!(got.iter().all(|byte| *byte == 2));
        });
        let client = Arc::new(Pipe::open(&name).unwrap().pipe().unwrap());
        client.check_server(&Server::ThisProcess).unwrap();
        let writer = {
            let client = client.clone();
            thread::spawn(move || (&*client).write_all(&vec![2; 1 << 20]).unwrap())
        };
        let mut got = vec![0; 1 << 20];
        (&*client).read_exact(&mut got).unwrap();
        assert!(got.iter().all(|byte| *byte == 1));
        writer.join().unwrap();
        server.join().unwrap();
        let mut more = [0; 1];
        assert_eq!(
            client.read(&mut more).unwrap(),
            0,
            "the server's end closed with its thread"
        );
    }

    #[test]
    fn closing_ends_a_read_that_waits() {
        let name = unique_name();
        let listener = Listener::bind(&name).unwrap();
        let client = Arc::new(Pipe::open(&name).unwrap().pipe().unwrap());
        let _server = listener.accept().unwrap().unwrap();
        let reader = {
            let client = client.clone();
            thread::spawn(move || client.read(&mut [0; 16]))
        };
        thread::sleep(std::time::Duration::from_millis(50));
        client.close();
        assert!(reader.join().unwrap().is_err());
        assert!(
            client.read(&mut [0; 16]).is_err(),
            "nothing waits once closed"
        );
    }

    #[test]
    fn a_client_refuses_a_server_that_isnt_the_one_expected() {
        let name = unique_name();
        let listener = Listener::bind(&name).unwrap();
        let client = Pipe::open(&name).unwrap().pipe().unwrap();
        let _server = listener.accept().unwrap().unwrap();
        let elsewhere = std::env::temp_dir().join("models.exe");
        let refused = client.check_server(&Server::Exe(elsewhere)).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        let this_exe = std::env::current_exe().unwrap();
        client.check_server(&Server::Exe(this_exe)).unwrap();
    }

    #[test]
    fn a_stopped_listener_gives_nothing_and_its_name_goes() {
        let name = unique_name();
        let listener = Arc::new(Listener::bind(&name).unwrap());
        let waiting = {
            let listener = listener.clone();
            thread::spawn(move || listener.accept())
        };
        thread::sleep(std::time::Duration::from_millis(50));
        listener.stop();
        assert!(waiting.join().unwrap().unwrap().is_none());
        assert!(matches!(Pipe::open(&name).unwrap(), Opened::Absent));
    }
}
