//! What the crate needs of Windows besides the pipe: handles that close themselves, events that
//! one thread sets and another waits for, the SID of this account, named mutexes and launching a
//! process.

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HLOCAL, LocalFree, WAIT_ABANDONED_0, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetTokenInformation, TOKEN_DUPLICATE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessW,
    DETACHED_PROCESS, GetCurrentProcess, GetExitCodeProcess, NORMAL_PRIORITY_CLASS, OpenMutexW,
    OpenProcessToken, PROCESS_INFORMATION, PROCESS_NAME_WIN32, QueryFullProcessImageNameW,
    ReleaseMutex, ResetEvent, STARTUPINFOW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

/// An error of Windows as `io::Error`, with the code of Windows where it has one.
pub(crate) fn os_error(error: windows::core::Error) -> io::Error {
    let code = error.code().0 as u32;
    // HRESULT_FROM_WIN32: the code of Windows in the low half.
    if code & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((code & 0xFFFF) as i32)
    } else {
        io::Error::other(error)
    }
}

/// A handle of Windows, closed when dropped.
#[derive(Debug)]
pub(crate) struct Handle(HANDLE);

// SAFETY: a handle is a number that any thread may use; what it names guards itself.
unsafe impl Send for Handle {}
// SAFETY: as above.
unsafe impl Sync for Handle {}

impl Handle {
    /// Takes a handle a function of Windows gave, or the error it left if it gave none.
    pub(crate) fn own(raw: HANDLE) -> io::Result<Handle> {
        if raw.is_invalid() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Handle(raw))
        }
    }

    /// Takes a handle a function of Windows made, or its error.
    pub(crate) fn made(made: windows::core::Result<HANDLE>) -> io::Result<Handle> {
        made.map_err(os_error).and_then(Handle::own)
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is this one's own and is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// An event of Windows: one thread sets it, another waits for it.
#[derive(Debug)]
pub(crate) struct Event(Handle);

impl Event {
    /// An event that stays set until reset (`manual`), or one that a single wait resets.
    pub(crate) fn new(manual: bool) -> io::Result<Event> {
        // SAFETY: no attributes and no name: a plain event of this process.
        Handle::made(unsafe { CreateEventW(None, manual, false, PCWSTR::null()) }).map(Event)
    }

    /// A named event of this session, which a process this one starts sets: `Local\…`.
    pub(crate) fn named(name: &str) -> io::Result<Event> {
        let name = wide(name);
        // SAFETY: the name ends with its zero and lives through the call.
        Handle::made(unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr())) }).map(Event)
    }

    pub(crate) fn set(&self) {
        // SAFETY: the handle is an event while this lives.
        let _ = unsafe { SetEvent(self.0.raw()) };
    }

    pub(crate) fn reset(&self) {
        // SAFETY: as above.
        let _ = unsafe { ResetEvent(self.0.raw()) };
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0.raw()
    }
}

/// What a wait for several handles ended with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Woke {
    /// The handle of this place in the list was set, or its process ended.
    By(usize),
    /// The mutex of this place was left by a process that ended while it held it: the wait owns
    /// it now.
    Abandoned(usize),
    TimedOut,
}

/// Waits until any of the handles is set, at most `milliseconds` (`u32::MAX`: without end).
pub(crate) fn wait_any(handles: &[HANDLE], milliseconds: u32) -> io::Result<Woke> {
    let count = handles.len() as u32;
    // SAFETY: the handles are open while the caller holds them.
    let woke = unsafe { WaitForMultipleObjects(handles, false, milliseconds) };
    if woke == WAIT_TIMEOUT {
        Ok(Woke::TimedOut)
    } else if woke == WAIT_FAILED {
        Err(io::Error::last_os_error())
    } else if woke.0 >= WAIT_ABANDONED_0.0 && woke.0 < WAIT_ABANDONED_0.0 + count {
        Ok(Woke::Abandoned((woke.0 - WAIT_ABANDONED_0.0) as usize))
    } else if woke.0 < WAIT_OBJECT_0.0 + count {
        Ok(Woke::By((woke.0 - WAIT_OBJECT_0.0) as usize))
    } else {
        Err(io::Error::other(format!("a wait ended with {}", woke.0)))
    }
}

/// The code a process ended with.
pub(crate) fn exit_code(process: &Handle) -> io::Result<u32> {
    let mut code = 0;
    // SAFETY: the handle is a process's while it lives.
    unsafe { GetExitCodeProcess(process.raw(), &mut code) }.map_err(os_error)?;
    Ok(code)
}

/// A string for Windows: UTF-16 with a zero at the end.
pub(crate) fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

/// A string Windows gave, up to its zero.
///
/// # Safety
/// `text` points at UTF-16 that ends with a zero.
pub(crate) unsafe fn from_wide(text: *const u16) -> OsString {
    let mut length = 0;
    // SAFETY: the caller promises the zero at the end.
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: these `length` units were read above.
    OsString::from_wide(unsafe { std::slice::from_raw_parts(text, length) })
}

/// The SID of the account this process runs as, as a string: `S-1-5-21-…`. The name of the pipe
/// carries it, so that each account has its own model program.
pub(crate) fn user_sid() -> io::Result<&'static str> {
    static SID: OnceLock<String> = OnceLock::new();
    if let Some(sid) = SID.get() {
        return Ok(sid);
    }
    // SAFETY: the pseudo-handle of this process needs no closing.
    let sid = process_sid(unsafe { GetCurrentProcess() })?;
    Ok(SID.get_or_init(|| sid))
}

/// The SID of the account a process runs as.
pub(crate) fn process_sid(process: HANDLE) -> io::Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: `process` is open for querying, and `token` receives a handle.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.map_err(os_error)?;
    let token = Handle::own(token)?;
    let mut size = 0;
    // SAFETY: asks only for the size: no buffer is written.
    let _ = unsafe { GetTokenInformation(token.raw(), TokenUser, None, 0, &mut size) };
    // In u64, so that the TOKEN_USER at its start is aligned.
    let mut buffer = vec![0_u64; (size as usize).div_ceil(8).max(1)];
    // SAFETY: the buffer has `size` bytes at least.
    unsafe {
        GetTokenInformation(
            token.raw(),
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        )
    }
    .map_err(os_error)?;
    // SAFETY: Windows wrote a TOKEN_USER at the start of the buffer.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut text = PWSTR::null();
    // SAFETY: the SID lives in the buffer; `text` receives a string Windows allocated.
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) }.map_err(os_error)?;
    // SAFETY: Windows gave a string that ends with a zero.
    let sid = unsafe { from_wide(text.0) };
    // SAFETY: the string was allocated by Windows with LocalAlloc.
    unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    sid.into_string()
        .map_err(|_| io::Error::other("a SID that isn't text"))
}

/// The file a process was started from.
pub(crate) fn process_image(process: HANDLE) -> io::Result<PathBuf> {
    let mut buffer = vec![0_u16; 32 * 1024];
    let mut size = buffer.len() as u32;
    // SAFETY: the buffer holds `size` units.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        )
    }
    .map_err(os_error)?;
    Ok(PathBuf::from(OsString::from_wide(&buffer[..size as usize])))
}

/// Whether two paths name the same file: the image of a process and the path the installer
/// recorded may differ in case, in short names and in links.
pub(crate) fn same_file(one: &Path, other: &Path) -> bool {
    match (std::fs::canonicalize(one), std::fs::canonicalize(other)) {
        (Ok(one), Ok(other)) => {
            one.as_os_str().to_string_lossy().to_lowercase()
                == other.as_os_str().to_string_lossy().to_lowercase()
        }
        _ => false,
    }
}

/// A named mutex of this session, if some process holds it open: the model program while it
/// runs, its installer while it works.
pub(crate) fn open_mutex(name: &str) -> Option<Handle> {
    let name = wide(name);
    // SAFETY: opens only for waiting; the name ends with its zero and lives through the call.
    Handle::made(unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) })
        .ok()
}

/// Whether another process owns a mutex now. A mutex nobody owns, or one left by a process that
/// ended, is taken by this look and given back at once.
pub(crate) fn owned_elsewhere(mutex: &Handle) -> bool {
    // SAFETY: the mutex is open while the caller holds it.
    let woke = unsafe { WaitForSingleObject(mutex.raw(), 0) };
    if woke == WAIT_TIMEOUT {
        return true;
    }
    if woke == WAIT_OBJECT_0 || woke == WAIT_ABANDONED_0 {
        release_mutex(mutex);
    }
    false
}

/// Gives back a mutex that a wait took: the wait for a mutex owns it once it ends.
pub(crate) fn release_mutex(mutex: &Handle) {
    // SAFETY: the mutex is open; releasing one this thread doesn't own only fails.
    let _ = unsafe { ReleaseMutex(mutex.raw()) };
}

/// The environment of this account as Windows gives it to a program started anew: none of the
/// variables this process was given. Nothing if Windows doesn't give it.
pub(crate) fn account_environment() -> Option<Vec<u16>> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo-handle of this process; `token` receives a handle.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut token,
        )
    }
    .ok()?;
    let token = Handle::own(token).ok()?;
    let mut block: *mut c_void = std::ptr::null_mut();
    // SAFETY: the token is open; Windows allocates the block.
    unsafe { CreateEnvironmentBlock(&mut block, Some(token.raw()), false) }.ok()?;
    // `name=value` strings, each ending with a zero, and one more zero at the end.
    let start = block.cast::<u16>();
    let mut units = Vec::new();
    loop {
        // SAFETY: the block ends with two zeros in a row, and nothing is read past them.
        let unit = unsafe { *start.add(units.len()) };
        units.push(unit);
        if unit == 0 && units.len() >= 2 && units[units.len() - 2] == 0 {
            break;
        }
    }
    // SAFETY: Windows allocated the block above.
    let _ = unsafe { DestroyEnvironmentBlock(block) };
    Some(units)
}

/// Starts a program with these arguments, without a window, in its own folder, at the usual
/// priority whatever this one's is, and outside the job of this process where Windows allows it:
/// the model program serves every program and outlives the one that started it, and so does an
/// installer. With `environment`, it gets that instead of this process's.
pub(crate) fn launch(
    exe: &Path,
    arguments: &str,
    environment: Option<&[u16]>,
) -> io::Result<Handle> {
    let application = wide(exe);
    let mut line = OsString::from("\"");
    line.push(exe.as_os_str());
    line.push("\"");
    if !arguments.is_empty() {
        line.push(" ");
        line.push(arguments);
    }
    let folder = exe.parent().map(wide);
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    for break_away in [true, false] {
        let mut flags = DETACHED_PROCESS | NORMAL_PRIORITY_CLASS;
        if break_away {
            flags |= CREATE_BREAKAWAY_FROM_JOB;
        }
        if environment.is_some() {
            flags |= CREATE_UNICODE_ENVIRONMENT;
        }
        // Windows may write into the line: a fresh copy for each try.
        let mut line = wide(&line);
        let mut started = PROCESS_INFORMATION::default();
        // SAFETY: the strings end with zeros and live through the call.
        let done = unsafe {
            CreateProcessW(
                PCWSTR(application.as_ptr()),
                Some(PWSTR(line.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                environment.map(|block| block.as_ptr().cast::<c_void>()),
                folder
                    .as_ref()
                    .map_or(PCWSTR::null(), |folder| PCWSTR(folder.as_ptr())),
                &startup,
                &mut started,
            )
        };
        match done {
            Ok(()) => {
                drop(Handle::own(started.hThread));
                return Handle::own(started.hProcess);
            }
            Err(error) => {
                let error = os_error(error);
                // A job that doesn't let its processes break away refuses the flag: then the
                // model program lives in it, and the next program starts it again when the job
                // is gone.
                if !break_away || error.raw_os_error() != Some(ERROR_ACCESS_DENIED.0 as i32) {
                    return Err(error);
                }
            }
        }
    }
    unreachable!("the second try returns either way")
}

/// A named mutex this thread owns, of a test: until the thread lets it go or ends.
#[cfg(test)]
pub(crate) fn own_mutex(name: &str) -> Option<Handle> {
    let name = wide(name);
    // SAFETY: a named mutex, the name ends with its zero and lives through the call.
    Handle::made(unsafe {
        windows::Win32::System::Threading::CreateMutexW(None, true, PCWSTR(name.as_ptr()))
    })
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mutex_owned_by_another_thread_is_owned_elsewhere_and_a_free_one_isnt() {
        let name = format!(r"Local\ainit.models.test.mutex.{}", std::process::id());
        let owned_name = name.clone();
        let (owned, release) = std::sync::mpsc::channel();
        let (released, done) = std::sync::mpsc::channel::<()>();
        let owner = std::thread::spawn(move || {
            let mutex = own_mutex(&owned_name).unwrap();
            owned.send(()).unwrap();
            done.recv().unwrap();
            release_mutex(&mutex);
        });
        release.recv().unwrap();
        let mutex = open_mutex(&name).unwrap();
        assert!(owned_elsewhere(&mutex));
        released.send(()).unwrap();
        owner.join().unwrap();
        assert!(
            !owned_elsewhere(&mutex),
            "free: taken by the look and given back"
        );
        assert!(!owned_elsewhere(&mutex), "and free again");
    }
}
