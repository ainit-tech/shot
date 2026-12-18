//! Whether the model program is installed, where and at what version, and the fact that this
//! changed (`docs/protocol.md`, section 10). The client learns it from Windows without asking
//! again and again: from the installer's record in the registry, or for the trial model program
//! from its file. Any installation wakes it alike: its own `install`, a product's installer, or a
//! person.

use std::io;
use std::path::{Path, PathBuf};
#[cfg(feature = "fake")]
use std::sync::Arc;
use std::time::SystemTime;

use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME,
    REG_NOTIFY_THREAD_AGNOSTIC, REG_OPTION_NON_VOLATILE, RRF_RT_REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegGetValueW, RegNotifyChangeKeyValue,
};
use windows::core::PCWSTR;

use crate::win::{Event, os_error, wide};

/// The installer's record of the model program, in the registry of this account.
pub const RECORD: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\ainit-models_is1";
const UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

/// An installed model program: its version and its `models.exe`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installation {
    /// `DisplayVersion` of the installer's record; `trial` for the trial model program.
    pub version: String,
    pub exe: PathBuf,
    /// The time and size of a trial file, whose version doesn't change when it is built again.
    stamp: Option<(SystemTime, u64)>,
}

impl Installation {
    pub(crate) fn new(version: impl Into<String>, exe: impl Into<PathBuf>) -> Installation {
        Installation {
            version: version.into(),
            exe: exe.into(),
            stamp: None,
        }
    }
}

/// What the installer recorded: nothing if it recorded nothing.
pub(crate) fn recorded() -> Option<Installation> {
    let folder = registry_text(RECORD, "InstallLocation")?;
    let version = registry_text(RECORD, "DisplayVersion").unwrap_or_default();
    Some(Installation::new(
        version,
        PathBuf::from(folder).join("models.exe"),
    ))
}

/// The trial model program, if its file is there.
pub(crate) fn trial(exe: &Path) -> Option<Installation> {
    let metadata = std::fs::metadata(exe)
        .ok()
        .filter(|metadata| metadata.is_file())?;
    Some(Installation {
        version: "trial".into(),
        exe: exe.to_owned(),
        stamp: Some((metadata.modified().ok()?, metadata.len())),
    })
}

/// A text value of a key of this account's registry.
fn registry_text(key: &str, name: &str) -> Option<String> {
    let key = wide(key);
    let name = wide(name);
    let mut size = 0;
    // SAFETY: asks only for the size.
    let asked = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if asked != ERROR_SUCCESS {
        return None;
    }
    let mut text = vec![0_u16; (size as usize).div_ceil(2) + 1];
    let mut size = (text.len() * 2) as u32;
    // SAFETY: the buffer holds `size` bytes.
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if read != ERROR_SUCCESS {
        return None;
    }
    let end = text
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(text.len());
    Some(String::from_utf16_lossy(&text[..end]))
}

/// What wakes the client when the installation may have changed.
pub(crate) enum Watch {
    /// The installers' records of this account: one was made, changed or removed.
    Registry {
        key: Key,
        event: Event,
    },
    /// The folder of the trial file: a file in it was written.
    Folder(Change),
    /// The fake model program's own event.
    #[cfg(feature = "fake")]
    Event(Arc<Event>),
    Nothing,
}

impl Watch {
    /// Watches the records of installers of this account. Makes their key if no installer of
    /// this account has yet: Windows makes it with the first one anyway.
    pub(crate) fn registry() -> io::Result<Watch> {
        let mut key = HKEY::default();
        let name = wide(UNINSTALL);
        // SAFETY: the name ends with its zero; `key` receives the key.
        let made = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(name.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_NOTIFY,
                None,
                &mut key,
                None,
            )
        };
        if made != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(made.0 as i32));
        }
        let watch = Watch::Registry {
            key: Key(key),
            event: Event::new(false)?,
        };
        watch.again()?;
        Ok(watch)
    }

    /// Watches the folder of the trial file.
    pub(crate) fn folder(folder: &Path) -> io::Result<Watch> {
        let folder = wide(folder);
        // SAFETY: the path ends with its zero.
        let made = unsafe {
            FindFirstChangeNotificationW(
                PCWSTR(folder.as_ptr()),
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE,
            )
        };
        let raw = made.map_err(os_error)?;
        if raw.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        Ok(Watch::Folder(Change(raw)))
    }

    /// The handle to wait for.
    pub(crate) fn handle(&self) -> Option<HANDLE> {
        match self {
            Watch::Registry { event, .. } => Some(event.raw()),
            Watch::Folder(change) => Some(change.0),
            #[cfg(feature = "fake")]
            Watch::Event(event) => Some(event.raw()),
            Watch::Nothing => None,
        }
    }

    /// Waits for the next change: after the handle was set, Windows tells of no more until asked
    /// again.
    pub(crate) fn again(&self) -> io::Result<()> {
        match self {
            Watch::Registry { key, event } => {
                // SAFETY: the key is open and the event lives with it; the call returns at once
                // and sets the event on the next change, whatever thread made it.
                let asked = unsafe {
                    RegNotifyChangeKeyValue(
                        key.0,
                        true,
                        REG_NOTIFY_CHANGE_NAME
                            | REG_NOTIFY_CHANGE_LAST_SET
                            | REG_NOTIFY_THREAD_AGNOSTIC,
                        Some(event.raw()),
                        true,
                    )
                };
                if asked != ERROR_SUCCESS {
                    return Err(io::Error::from_raw_os_error(asked.0 as i32));
                }
            }
            Watch::Folder(change) => {
                // SAFETY: the handle is a change notification while this lives.
                unsafe { FindNextChangeNotification(change.0) }.map_err(os_error)?;
            }
            #[cfg(feature = "fake")]
            Watch::Event(_) => {}
            Watch::Nothing => {}
        }
        Ok(())
    }
}

/// A key of the registry, closed when dropped.
pub(crate) struct Key(HKEY);

// SAFETY: a key is a handle any thread may use.
unsafe impl Send for Key {}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key is this one's own.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

/// A notification of changes in a folder, closed when dropped.
pub(crate) struct Change(HANDLE);

// SAFETY: a handle any thread may use.
unsafe impl Send for Change {}

impl Drop for Change {
    fn drop(&mut self) {
        // SAFETY: the handle is this one's own.
        let _ = unsafe { FindCloseChangeNotification(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::{Woke, wait_any};

    #[test]
    fn a_trial_file_is_installed_while_it_is_there_and_changes_when_written() {
        let folder = std::env::temp_dir().join(format!("ainit-models-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let exe = folder.join("models.exe");
        let _ = std::fs::remove_file(&exe);
        assert_eq!(trial(&exe), None);
        let watch = Watch::folder(&folder).unwrap();
        std::fs::write(&exe, b"one").unwrap();
        assert_eq!(
            wait_any(&[watch.handle().unwrap()], 5000).unwrap(),
            Woke::By(0)
        );
        let first = trial(&exe).unwrap();
        assert_eq!(first.version, "trial");
        watch.again().unwrap();
        std::fs::write(&exe, b"a longer one").unwrap();
        assert_eq!(
            wait_any(&[watch.handle().unwrap()], 5000).unwrap(),
            Woke::By(0)
        );
        assert_ne!(trial(&exe).unwrap(), first, "built again");
        drop(watch);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn the_registry_is_watched_without_changing_anything_but_its_key() {
        // Reads only: what the record says on this computer is whatever it is.
        let watch = Watch::registry().unwrap();
        assert!(watch.handle().is_some());
        if let Some(installation) = recorded() {
            assert!(installation.exe.ends_with("models.exe"));
        }
    }
}
