//! Installs the model program where it isn't (`docs/protocol.md`, section 10): from the section
//! Models of a program, when the person asks. It reads the description of the latest release,
//! checks its signature with the model program's key, downloads the installer and checks its
//! signature, size and SHA-256 as it comes, and runs it silently. Taskbar, ainitShot and the agent
//! all need it, so it is here and not in each.
//!
//! The installers of the products bring the model program themselves; this is for the person who
//! removed it and wants it back, or whose installation failed.

use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use minisign_verify::{PublicKey, Signature};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::events::{Events, Feed, events};
use crate::installed::{self, Installation};
use crate::win::{self, Woke};

/// The description of the model program's latest release.
pub const MANIFEST: &str = "https://models.ainit.tech/download/latest.json";
/// Where its releases are: the files of a release must come from here.
pub const DOWNLOADS: &str = "https://models.ainit.tech/download/";
/// The key every release of the model program is signed with: minisign F2FD4ABFF5808304. Its
/// secret half is only in the secrets of the repository's CI.
pub const PUBLIC_KEY: &str = "RWQEg4D1v0r98qqZUUSU1dLcwApKq0I7Ucatl6EqCbTf65zfLCI36yF+";
/// The name of the program in its description, and the kind of file installed from.
const NAME: &str = "models";
const PLATFORM: &str = "windows-x64";
/// How the installer runs: without a window and without asking anything.
const ARGUMENTS: &str = "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART";
/// The release server takes no file bigger; a bigger one is a mistake or worse.
const LARGEST: u64 = 500 << 20;
const LARGEST_TEXT: u64 = 64 << 10;
/// The mutex the installer and the uninstaller of the model program hold while they work.
pub(crate) const SETUP: &str = r"Local\ainit.models.setup";

/// Where releases come from and the key they are signed with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    manifest: String,
    downloads: String,
    key: String,
    /// The port of a test server, in place of the address's own.
    #[cfg(test)]
    port: Option<u16>,
    /// The mutex of the installers, a test's own instead of Windows' one for them.
    #[cfg(test)]
    setup: String,
}

impl Source {
    /// The releases of the model program on models.ainit.tech.
    pub fn official() -> Source {
        Source::test(MANIFEST, DOWNLOADS, PUBLIC_KEY)
    }

    /// A release server of a test machine, with its test key: the program chooses when to use
    /// it, as it does for its own updates. Files must lie under `downloads`.
    pub fn test(
        manifest: impl Into<String>,
        downloads: impl Into<String>,
        key: impl Into<String>,
    ) -> Source {
        Source {
            manifest: manifest.into(),
            downloads: downloads.into(),
            key: key.into(),
            #[cfg(test)]
            port: None,
            #[cfg(test)]
            setup: SETUP.into(),
        }
    }

    fn setup(&self) -> &str {
        #[cfg(test)]
        return &self.setup;
        #[cfg(not(test))]
        SETUP
    }

    fn port(&self) -> Option<u16> {
        #[cfg(test)]
        return self.port;
        #[cfg(not(test))]
        None
    }
}

/// How an installation goes. The last is `Installed` or `Failed`, and then the events end.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Another installer or uninstaller of the model program works: a product's, or the
    /// person's. The installation waits for it and takes what it installed; if it left nothing,
    /// the installation goes on by itself.
    WaitingForInstaller,
    /// Reading the description of the latest release and its signature.
    Describing,
    /// Downloading the installer: bytes done of all.
    Downloading { done: u64, total: u64 },
    /// The installer is checked and runs.
    Installing { version: String },
    /// The model program is installed.
    Installed(Installation),
    /// Nothing was installed, for this reason.
    Failed(Failure),
}

/// Why nothing was installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The server can't be reached: no network, no answer.
    Offline(String),
    /// The server answered with this status.
    Server(u16),
    /// What came isn't what the model program's key signed, or doesn't match its description.
    Forged(String),
    /// The installer can't be written.
    Disk(String),
    /// The installer failed.
    Installer(String),
    /// The program stopped waiting for the installation, before the installer ran.
    Stopped,
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Offline(why) => write!(formatter, "no connection to the releases: {why}"),
            Failure::Server(status) => write!(formatter, "the releases answered {status}"),
            Failure::Forged(why) => write!(formatter, "not a release of the model program: {why}"),
            Failure::Disk(why) => write!(formatter, "the installer can't be written: {why}"),
            Failure::Installer(why) => write!(formatter, "the installer failed: {why}"),
            Failure::Stopped => write!(formatter, "the installation was stopped"),
        }
    }
}

impl std::error::Error for Failure {}

/// Starts installing on a thread of its own. Dropping the events stops a download; an installer
/// that already runs finishes.
pub(crate) fn start(source: Source) -> Events<Step> {
    let (feed, events) = events();
    let stopped = Arc::new(AtomicBool::new(false));
    {
        let stopped = stopped.clone();
        thread::Builder::new()
            .name("ainit-models-install".into())
            .spawn(move || {
                let outcome = install(
                    &source,
                    &feed,
                    &stopped,
                    &run_installer,
                    &installed::recorded,
                );
                feed.send(match outcome {
                    Ok(installation) => Step::Installed(installation),
                    Err(failure) => Step::Failed(failure),
                });
            })
            .expect("a thread to install");
    }
    events.on_drop(move || stopped.store(true, Ordering::Relaxed))
}

/// A release of the model program, as its signed description gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    url: String,
    name: String,
    pub size: u64,
    sha256: String,
}

impl Release {
    /// Whether it is newer than a version, `X.Y.Z`.
    pub fn newer_than(&self, version: &str) -> bool {
        numbers_of(&self.version) > numbers_of(version)
    }
}

/// The three numbers of a version; nothing if it isn't one.
fn numbers_of(version: &str) -> Option<[u64; 3]> {
    let numbers: Vec<u64> = version
        .split('.')
        .map(|number| number.parse().ok())
        .collect::<Option<_>>()?;
    numbers.try_into().ok()
}

/// The latest release of the model program: its description, checked by its signature. The
/// model program looks at it for its own updates too.
pub fn latest(source: &Source, stopped: &AtomicBool) -> Result<Release, Failure> {
    let key = PublicKey::from_base64(&source.key)
        .map_err(|error| Failure::Forged(format!("the key: {error:?}")))?;
    let manifest = fetch(source, &source.manifest, stopped)?;
    let manifest_signed = fetch(source, &format!("{}.minisig", source.manifest), stopped)?;
    let manifest_signature = Signature::decode(&String::from_utf8_lossy(&manifest_signed))
        .map_err(|error| Failure::Forged(format!("latest.json.minisig: {error:?}")))?;
    key.verify(&manifest, &manifest_signature, false)
        .map_err(|_| {
            Failure::Forged("latest.json isn't signed with the model program's key".into())
        })?;
    let release = offer(&manifest, &source.downloads)?;
    let trusted = format!("{NAME} {}", release.version);
    if manifest_signature.trusted_comment() != trusted {
        return Err(Failure::Forged(format!(
            "latest.json is signed as \"{}\"",
            manifest_signature.trusted_comment()
        )));
    }
    Ok(release)
}

/// Downloads the installer of a release into `folder`, checked by its signature, its size and
/// its sum: what is there after it is what the key signed. `told` hears how far it came.
pub fn download(
    source: &Source,
    release: &Release,
    folder: &Path,
    stopped: &AtomicBool,
    told: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, Failure> {
    let key = PublicKey::from_base64(&source.key)
        .map_err(|error| Failure::Forged(format!("the key: {error:?}")))?;
    let trusted = format!("{NAME} {}", release.version);
    let signed = fetch(source, &format!("{}.minisig", release.url), stopped)?;
    let signature = signature_of(&signed, &key, &trusted)?;
    let disk = |error: std::io::Error| Failure::Disk(error.to_string());
    fs::create_dir_all(folder).map_err(disk)?;
    let path = folder.join(&release.name);
    let mut file = File::create(&path).map_err(disk)?;
    let mut hash = Sha256::new();
    let mut verifier = key
        .verify_stream(&signature)
        .map_err(|error| Failure::Forged(format!("{error:?}")))?;
    let (mut done, mut last) = (0_u64, 0_u64);
    told(done, release.size);
    crate::http::get(
        &release.url,
        source.port(),
        release.size,
        stopped,
        &mut |piece| {
            file.write_all(piece).map_err(disk)?;
            hash.update(piece);
            verifier.update(piece);
            done += piece.len() as u64;
            if done - last >= 1 << 20 || done == release.size {
                last = done;
                told(done, release.size);
            }
            Ok(())
        },
    )?;
    file.flush().map_err(disk)?;
    drop(file);
    let sha256: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if done != release.size || sha256 != release.sha256 {
        return Err(Failure::Forged(format!(
            "{} came as {done} bytes with SHA-256 {sha256}",
            release.name
        )));
    }
    verifier.finalize().map_err(|_| {
        Failure::Forged(format!(
            "{} isn't signed with the model program's key",
            release.name
        ))
    })?;
    if stopped.load(Ordering::Relaxed) {
        return Err(Failure::Stopped);
    }
    Ok(path)
}

#[derive(Deserialize)]
struct Manifest {
    name: String,
    version: String,
    files: std::collections::HashMap<String, FileOf>,
}

#[derive(Deserialize)]
struct FileOf {
    url: String,
    size: u64,
    sha256: String,
}

/// The release a description offers, if it is a release of the model program whose installer
/// lies where releases are: `<downloads><version>/<file>`.
fn offer(manifest: &[u8], downloads: &str) -> Result<Release, Failure> {
    let manifest: Manifest = serde_json::from_slice(manifest)
        .map_err(|error| Failure::Forged(format!("latest.json: {error}")))?;
    if manifest.name != NAME {
        return Err(Failure::Forged(format!(
            "latest.json describes {}",
            manifest.name
        )));
    }
    let version = &manifest.version;
    let numbers: Vec<&str> = version.split('.').collect();
    if numbers.len() != 3
        || numbers
            .iter()
            .any(|number| number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(Failure::Forged(format!("latest.json: version {version}")));
    }
    let file = manifest
        .files
        .get(PLATFORM)
        .ok_or_else(|| Failure::Forged(format!("latest.json has no file for {PLATFORM}")))?;
    let folder = format!("{downloads}{version}/");
    let name = file.url.strip_prefix(&folder).unwrap_or_default();
    if name.is_empty()
        || name.starts_with('.')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(Failure::Forged(format!(
            "latest.json: {} isn't a file of {folder}",
            file.url
        )));
    }
    if file.size == 0 || file.size > LARGEST {
        return Err(Failure::Forged(format!("latest.json: size {}", file.size)));
    }
    if file.sha256.len() != 64 || !file.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Failure::Forged(format!(
            "latest.json: sha256 {}",
            file.sha256
        )));
    }
    Ok(Release {
        version: version.clone(),
        url: file.url.clone(),
        name: name.to_owned(),
        size: file.size,
        sha256: file.sha256.to_ascii_lowercase(),
    })
}

/// Downloads a small text whole.
fn fetch(source: &Source, url: &str, stopped: &AtomicBool) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    crate::http::get(url, source.port(), LARGEST_TEXT, stopped, &mut |piece| {
        bytes.extend_from_slice(piece);
        Ok(())
    })?;
    Ok(bytes)
}

/// A signature, as minisign writes it, signed by `key` with this trusted comment.
fn signature_of(bytes: &[u8], key: &PublicKey, trusted: &str) -> Result<Signature, Failure> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| Failure::Forged("a signature that isn't text".into()))?;
    let signature = Signature::decode(text)
        .map_err(|error| Failure::Forged(format!("a signature that doesn't read: {error:?}")))?;
    if signature.trusted_comment() != trusted {
        return Err(Failure::Forged(format!(
            "a signature of \"{}\", not of \"{trusted}\"",
            signature.trusted_comment()
        )));
    }
    // Checked here only for the key's id: the bytes are checked by who asked.
    key.verify_stream(&signature)
        .map_err(|error| Failure::Forged(format!("a signature of another key: {error:?}")))?;
    Ok(signature)
}

/// Installs from `source`. `run` runs an installer and gives its code; `recorded` reads what the
/// installer recorded. Both are Windows' in a program, and the test's in tests.
fn install(
    source: &Source,
    steps: &Feed<Step>,
    stopped: &AtomicBool,
    run: &dyn Fn(&Path) -> Result<u32, Failure>,
    recorded: &dyn Fn() -> Option<Installation>,
) -> Result<Installation, Failure> {
    if let Some(installation) = recorded() {
        return Ok(installation);
    }
    if let Some(setup) = win::open_mutex(source.setup()) {
        steps.send(Step::WaitingForInstaller);
        if let Ok(Woke::By(_) | Woke::Abandoned(_)) = win::wait_any(&[setup.raw()], u32::MAX) {
            win::release_mutex(&setup);
        }
        drop(setup);
        // It installed the model program, or it was an uninstaller or failed: then this one goes on.
        if let Some(installation) = recorded() {
            return Ok(installation);
        }
    }
    if stopped.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(Failure::Stopped);
    }
    steps.send(Step::Describing);
    let release = latest(source, stopped)?;
    // A folder of each installation's own: a program may start two at once.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let folder = std::env::temp_dir().join(format!(
        "ainit-models-setup-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let outcome = download(source, &release, &folder, stopped, &mut |done, total| {
        steps.send(Step::Downloading { done, total });
    })
    .and_then(|path| {
        steps.send(Step::Installing {
            version: release.version.clone(),
        });
        run(&path).and_then(|code| {
            if code == 0 {
                Ok(())
            } else {
                Err(Failure::Installer(format!(
                    "{} ended with code {code}",
                    release.name
                )))
            }
        })
    });
    let _ = fs::remove_dir_all(&folder);
    outcome?;
    recorded().ok_or_else(|| {
        Failure::Installer("the installer ended without recording the model program".into())
    })
}

/// Runs an installer silently and waits for its end.
fn run_installer(path: &Path) -> Result<u32, Failure> {
    let process = win::launch(path, ARGUMENTS, None).map_err(|error| {
        Failure::Installer(format!("{} doesn't start: {error}", path.display()))
    })?;
    win::wait_any(&[process.raw()], u32::MAX)
        .map_err(|error| Failure::Installer(error.to_string()))?;
    win::exit_code(&process).map_err(|error| Failure::Installer(error.to_string()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::Mutex;

    use super::*;

    const KEY: &str = include_str!("../tests/install/key.pub");
    const MANIFEST: &[u8] = include_bytes!("../tests/install/latest.json");
    const MANIFEST_SIGNED: &[u8] = include_bytes!("../tests/install/latest.json.minisig");
    const INSTALLER_SIGNED: &[u8] = include_bytes!("../tests/install/setup.exe.minisig");
    const INSTALLER_URL: &str = "/download/0.1.0/models-0.1.0-windows-x64-setup.exe";

    fn installer() -> Vec<u8> {
        b"the installer of the model program, for tests\n".repeat(1024)
    }

    /// A release server on this computer: each path its status and body.
    fn serve(files: HashMap<String, (u16, Vec<u8>)>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap() <= 2 {
                        break;
                    }
                }
                let path = first.split(' ').nth(1).unwrap_or_default();
                let (status, body) = files
                    .get(path)
                    .cloned()
                    .unwrap_or((404, b"no such file".to_vec()));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        port
    }

    fn release_files() -> HashMap<String, (u16, Vec<u8>)> {
        HashMap::from([
            ("/download/latest.json".into(), (200, MANIFEST.to_vec())),
            (
                "/download/latest.json.minisig".into(),
                (200, MANIFEST_SIGNED.to_vec()),
            ),
            (INSTALLER_URL.into(), (200, installer())),
            (
                format!("{INSTALLER_URL}.minisig"),
                (200, INSTALLER_SIGNED.to_vec()),
            ),
        ])
    }

    fn source(port: u16, key: &str) -> Source {
        Source {
            port: Some(port),
            ..Source::test(
                "http://127.0.0.1/download/latest.json",
                "http://127.0.0.1/download/",
                key.trim(),
            )
        }
    }

    struct Ran {
        steps: Vec<Step>,
        outcome: Result<Installation, Failure>,
        installers: Vec<Vec<u8>>,
    }

    fn installs(source: &Source) -> Ran {
        let (feed, mut steps) = events();
        let installers = Mutex::new(Vec::new());
        let done = Mutex::new(false);
        let outcome = install(
            source,
            &feed,
            &AtomicBool::new(false),
            &|path| {
                installers.lock().unwrap().push(fs::read(path).unwrap());
                *done.lock().unwrap() = true;
                Ok(0)
            },
            &|| {
                done.lock()
                    .unwrap()
                    .then(|| Installation::new("0.1.0", r"C:\ainit Models\models.exe"))
            },
        );
        drop(feed);
        Ran {
            steps: steps.blocking().collect(),
            outcome,
            installers: installers.into_inner().unwrap(),
        }
    }

    #[test]
    fn a_release_signed_with_the_key_is_downloaded_checked_and_run() {
        let ran = installs(&source(serve(release_files()), KEY));
        assert_eq!(ran.outcome.unwrap().version, "0.1.0");
        assert_eq!(
            ran.installers,
            vec![installer()],
            "the installer ran once, whole"
        );
        assert_eq!(ran.steps.first(), Some(&Step::Describing));
        assert!(ran.steps.contains(&Step::Downloading {
            done: installer().len() as u64,
            total: installer().len() as u64
        }));
        assert_eq!(
            ran.steps.last(),
            Some(&Step::Installing {
                version: "0.1.0".into()
            })
        );
    }

    #[test]
    fn an_installation_waits_for_an_uninstaller_and_goes_on_after_it() {
        let mut source = source(serve(release_files()), KEY);
        source.setup = format!(r"Local\ainit.models.setup.test.{}", std::process::id());
        let name = source.setup.clone();
        let (taken, held) = std::sync::mpsc::channel();
        // Another program's uninstaller owns the mutex, then ends without installing anything.
        let uninstaller = std::thread::spawn(move || {
            let mutex = win::own_mutex(&name).unwrap();
            taken.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(mutex);
        });
        held.recv().unwrap();
        let ran = installs(&source);
        uninstaller.join().unwrap();
        assert_eq!(ran.outcome.unwrap().version, "0.1.0");
        assert_eq!(
            ran.steps[..2],
            [Step::WaitingForInstaller, Step::Describing]
        );
    }

    #[test]
    fn an_installer_not_as_signed_is_never_run() {
        let mut files = release_files();
        let mut forged = installer();
        forged[100] ^= 1;
        files.insert(INSTALLER_URL.into(), (200, forged));
        let ran = installs(&source(serve(files), KEY));
        assert!(
            matches!(ran.outcome, Err(Failure::Forged(_))),
            "{:?}",
            ran.outcome
        );
        assert!(ran.installers.is_empty());
    }

    #[test]
    fn a_description_signed_with_another_key_is_refused() {
        // The key of minisign-verify's own tests: a key, but not the model program's.
        let other = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        let ran = installs(&source(serve(release_files()), other));
        assert!(
            matches!(ran.outcome, Err(Failure::Forged(_))),
            "{:?}",
            ran.outcome
        );
        assert!(ran.installers.is_empty());
    }

    #[test]
    fn a_server_that_answers_an_error_or_nothing_is_said() {
        let ran = installs(&source(serve(HashMap::new()), KEY));
        assert_eq!(ran.outcome, Err(Failure::Server(404)));
        let nobody = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = nobody.local_addr().unwrap().port();
        drop(nobody);
        let ran = installs(&source(port, KEY));
        assert!(
            matches!(ran.outcome, Err(Failure::Offline(_))),
            "{:?}",
            ran.outcome
        );
    }

    #[test]
    fn an_installed_model_program_is_not_installed_again() {
        let (feed, _steps) = events();
        let installation = Installation::new("0.1.0", r"C:\ainit Models\models.exe");
        let outcome = install(
            &source(1, KEY),
            &feed,
            &AtomicBool::new(false),
            &|_| panic!("nothing runs"),
            &|| Some(installation.clone()),
        );
        assert_eq!(outcome, Ok(installation));
    }

    #[test]
    fn a_description_offers_only_the_model_programs_installer_where_releases_are() {
        let downloads = "https://models.ainit.tech/download/";
        let description = |name: &str, url: &str, size: u64, sha256: &str| {
            serde_json::to_vec(&serde_json::json!({
                "name": name, "version": "0.1.0",
                "files": {"windows-x64": {"url": url, "size": size, "sha256": sha256}}
            }))
            .unwrap()
        };
        let sha = "ab".repeat(32);
        let good = "https://models.ainit.tech/download/0.1.0/models-0.1.0-windows-x64-setup.exe";
        let release = offer(&description("models", good, 10, &sha), downloads).unwrap();
        assert_eq!(release.name, "models-0.1.0-windows-x64-setup.exe");
        for (name, url, size, sha256) in [
            ("notes", good, 10, sha.as_str()),
            (
                "models",
                "https://elsewhere.example/download/0.1.0/models.exe",
                10,
                sha.as_str(),
            ),
            (
                "models",
                "https://models.ainit.tech/download/0.2.0/models.exe",
                10,
                sha.as_str(),
            ),
            (
                "models",
                "https://models.ainit.tech/download/0.1.0/../evil.exe",
                10,
                sha.as_str(),
            ),
            ("models", good, 0, sha.as_str()),
            ("models", good, LARGEST + 1, sha.as_str()),
            ("models", good, 10, "not a sum"),
        ] {
            assert!(
                offer(&description(name, url, size, sha256), downloads).is_err(),
                "{name} {url} {size} {sha256}"
            );
        }
    }
}
