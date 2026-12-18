//! What ainitShot 0.2.11 and the versions before it downloaded for their models, about a gigabyte
//! in `%LOCALAPPDATA%\ainitShot\models`, goes to the program of models, which runs the models now
//! (models/docs/transition.md, 5.2): ONNX Runtime, the provider of WebGPU with its compiler of
//! shaders, OpenAI Privacy Filter and the model of blocks. The program of models checks each file
//! by its size and SHA-256 against its catalog and takes it into its store, so that nothing is
//! downloaded again; a file begun is downloaded on from where it stopped, and a mark left as the
//! graphics card took the program down tells it that the card failed that model.
//!
//! The handover goes on at each start while the old folder is there, so that one cut short comes
//! to its end: each file is either where it was or in the store, and giving it again spoils
//! nothing. Once nothing of it is left, the folder goes, and with it what no catalog knows, such as
//! other versions of the model of blocks.

use std::fs;
use std::path::{Path, PathBuf};

/// The models the program ran itself, by their ids in the catalog of the program of models: the
/// marks of the card's failures and the devices of the old settings belong to them.
pub const FILTER: &str = "openai-privacy-filter@7ffa9a0";
pub const BLOCKS: &str = "ainitshot-blocks@0.10-alpha";

/// The files of the old folder, each in its own folder there, with its id in the catalog:
/// `<model or engine>@<version>/<file>`.
pub const FILES: [(&str, &str, &str); 8] = [
    ("onnxruntime-1.31.0", "onnxruntime.dll", "onnxruntime@1.31.0/onnxruntime.dll"),
    ("webgpu-0.5.0", "onnxruntime_providers_webgpu.dll", "webgpu@0.5.0/onnxruntime_providers_webgpu.dll"),
    ("webgpu-0.5.0", "dxcompiler.dll", "webgpu@0.5.0/dxcompiler.dll"),
    ("blocks-0.10-alpha", "model.json", "ainitshot-blocks@0.10-alpha/model.json"),
    ("blocks-0.10-alpha", "areas.onnx", "ainitshot-blocks@0.10-alpha/areas.onnx"),
    ("privacy-filter", "model_q4.onnx", "openai-privacy-filter@7ffa9a0/model_q4.onnx"),
    ("privacy-filter", "tokenizer.json", "openai-privacy-filter@7ffa9a0/tokenizer.json"),
    ("privacy-filter", "model_q4.onnx_data", "openai-privacy-filter@7ffa9a0/model_q4.onnx_data"),
];

/// The marks a model left in the old folder while it was loaded on the graphics card and ran there
/// the first time, by the id of the model. Each holds the number of the process that left it: a
/// mark of a process that is gone means that the card took it down.
pub const MARKS: [(&str, &str); 2] = [("privacy-filter.trying-the-card", FILTER), ("blocks.trying-the-card", BLOCKS)];

/// Something to give: a file, whole or begun, or a mark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Given {
    pub path: PathBuf,
    pub what: What,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    /// A file by its id in the catalog; `part` if its download had begun and not ended.
    File { id: &'static str, part: bool },
    /// A mark of the card's failure, by the id of the model.
    Mark { model: &'static str },
}

/// What the program of models did with a thing given (protocol.md, 5.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Checked and moved into the store.
    Adopted,
    /// The store has it already: the copy here can go.
    Duplicate,
    /// A file begun, taken: the rest is downloaded from where it stopped.
    Partial,
    /// Its size or SHA-256 didn't match: it goes, and is downloaded anew.
    Mismatch,
    /// It wasn't there.
    Missing,
    /// The mark is taken: the model runs on the processor until the user chooses the card again.
    CardFailed,
    /// A process that is alive left the mark: it stays, for the next time.
    Skipped,
    /// It can't be taken now, as while the disk of the store is full or the file is busy: it
    /// stays, for the next time.
    Later,
}

/// The old folder of the models.
pub fn folder() -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    local.join("ainitShot").join("models")
}

/// What there is to give in the folder: the files of the catalog, whole or begun, and the marks;
/// nothing if the folder isn't there. A file begun with nothing in it yet isn't given: it goes
/// with the folder.
pub fn given(folder: &Path) -> Option<Vec<Given>> {
    if !folder.is_dir() {
        return None;
    }
    let mut given = Vec::new();
    for (place, name, id) in FILES {
        let path = folder.join(place).join(name);
        if path.is_file() {
            given.push(Given { path: path.clone(), what: What::File { id, part: false } });
        }
        let part = part(&path);
        if fs::metadata(&part).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
            given.push(Given { path: part, what: What::File { id, part: true } });
        }
    }
    for (name, model) in MARKS {
        let path = folder.join(name);
        if path.is_file() {
            given.push(Given { path, what: What::Mark { model } });
        }
    }
    Some(given)
}

/// Clears the folder after the program of models answered: a copy its store has already goes, and
/// so do a file that didn't match and a mark taken, if they are still here; what it took is gone
/// already. Once nothing to give is left, the folder goes, and with it what no catalog knows.
/// Whether the handover is over.
pub fn after(folder: &Path, answered: &[(Given, Answer)]) -> bool {
    for (given, answer) in answered {
        if matches!(answer, Answer::Duplicate | Answer::Mismatch | Answer::CardFailed) {
            let _ = fs::remove_file(&given.path);
        }
    }
    match given(folder) {
        None => true,
        Some(left) if left.is_empty() => fs::remove_dir_all(folder).is_ok() || !folder.exists(),
        Some(_) => false,
    }
}

/// The file a download went into until it was checked.
fn part(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own for a test, empty.
    fn fresh(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("ainitshot-handover-{name}")).join("models");
        let _ = fs::remove_dir_all(folder.parent().unwrap());
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn put(folder: &Path, path: &str, bytes: &[u8]) {
        let path = folder.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// The folder of a user whose filter was still coming: every file of the catalog is given by
    /// its id, the one begun as begun, and the marks by their models; what no catalog knows isn't.
    #[test]
    fn each_file_is_given_by_its_id() {
        let folder = fresh("ids");
        for (place, name, _) in FILES.iter().filter(|(_, name, _)| *name != "model_q4.onnx_data") {
            put(&folder, &format!(r"{place}\{name}"), b"whole");
        }
        put(&folder, r"privacy-filter\model_q4.onnx_data.part", b"begun");
        put(&folder, r"privacy-filter\tokenizer.json.part", b"");
        put(&folder, "blocks.trying-the-card", b"4242");
        put(&folder, r"webgpu-0.6.0\onnxruntime_providers_webgpu.dll", b"old");
        put(&folder, r"blocks-0.9\areas.onnx", b"old");
        let given = given(&folder).unwrap();
        let ids: Vec<_> = given.iter().map(|given| given.what).collect();
        let file = |id| What::File { id, part: false };
        assert_eq!(
            ids,
            [
                file("onnxruntime@1.31.0/onnxruntime.dll"),
                file("webgpu@0.5.0/onnxruntime_providers_webgpu.dll"),
                file("webgpu@0.5.0/dxcompiler.dll"),
                file("ainitshot-blocks@0.10-alpha/model.json"),
                file("ainitshot-blocks@0.10-alpha/areas.onnx"),
                file("openai-privacy-filter@7ffa9a0/model_q4.onnx"),
                file("openai-privacy-filter@7ffa9a0/tokenizer.json"),
                What::File { id: "openai-privacy-filter@7ffa9a0/model_q4.onnx_data", part: true },
                What::Mark { model: "ainitshot-blocks@0.10-alpha" },
            ]
        );
        assert_eq!(given[0].path, folder.join(r"onnxruntime-1.31.0\onnxruntime.dll"));
        assert_eq!(given[7].path, folder.join(r"privacy-filter\model_q4.onnx_data.part"));
        assert_eq!(given[8].path, folder.join("blocks.trying-the-card"));
        let _ = fs::remove_dir_all(folder.parent().unwrap());
    }

    /// An id names the model or engine at the version of its folder, and then the file by its own
    /// name.
    #[test]
    fn an_id_names_the_version_of_its_folder_and_the_file() {
        for (place, name, id) in FILES {
            let (owner, file) = id.split_once('/').unwrap();
            assert_eq!(file, name, "{id}");
            let version = owner.split_once('@').unwrap().1;
            // The filter's folder has no version: its files come from a commit of OpenAI's.
            assert!(place.ends_with(&format!("-{version}")) || owner == FILTER, "{id}");
        }
        let of = |model: &str| FILES.iter().filter(|(_, _, id)| id.starts_with(&format!("{model}/"))).count();
        assert_eq!((of(BLOCKS), of(FILTER)), (2, 3));
    }

    #[test]
    fn nothing_is_given_without_the_folder() {
        let folder = std::env::temp_dir().join("ainitshot-handover-none").join("models");
        let _ = fs::remove_dir_all(&folder);
        assert_eq!(given(&folder), None);
        assert!(after(&folder, &[]));
    }

    /// The answers of the program of models as it takes the files: the copies it has already go,
    /// so does a file that didn't match and a mark taken; a mark of a process alive stays, and the
    /// folder with it, until the next time, when it is taken and the folder goes, other versions
    /// and all.
    #[test]
    fn the_folder_goes_once_everything_is_given() {
        let folder = fresh("after");
        put(&folder, r"onnxruntime-1.31.0\onnxruntime.dll", b"whole");
        put(&folder, r"webgpu-0.5.0\dxcompiler.dll", b"whole");
        put(&folder, r"blocks-0.10-alpha\areas.onnx", b"spoilt");
        put(&folder, "blocks.trying-the-card", b"4242");
        put(&folder, "privacy-filter.trying-the-card", b"4343");
        put(&folder, r"blocks-0.9\areas.onnx", b"old");
        let given = given(&folder).unwrap();
        let names: Vec<_> = given.iter().map(|given| given.path.file_name().unwrap().to_str().unwrap()).collect();
        assert_eq!(names, ["onnxruntime.dll", "dxcompiler.dll", "areas.onnx", "privacy-filter.trying-the-card", "blocks.trying-the-card"]);
        // The program of models moved the first file into its store; its store had the second.
        fs::remove_file(&given[0].path).unwrap();
        let answers = [Answer::Adopted, Answer::Duplicate, Answer::Mismatch, Answer::CardFailed, Answer::Skipped];
        let answered: Vec<_> = given.iter().cloned().zip(answers).collect();
        assert!(!after(&folder, &answered));
        let left = super::given(&folder).unwrap();
        assert_eq!(left.iter().map(|given| given.what).collect::<Vec<_>>(), [What::Mark { model: BLOCKS }]);
        assert!(folder.join(r"blocks-0.9\areas.onnx").exists());
        assert!(after(&folder, &[(left[0].clone(), Answer::CardFailed)]));
        assert!(!folder.exists());
        let _ = fs::remove_dir_all(folder.parent().unwrap());
    }

    /// A folder with nothing to give, as after the user turned both models off, just goes.
    #[test]
    fn an_empty_folder_goes() {
        let folder = fresh("empty");
        put(&folder, r"privacy-filter\tokenizer.json.part", b"");
        assert_eq!(given(&folder), Some(Vec::new()));
        assert!(after(&folder, &[]));
        assert!(!folder.exists());
        let _ = fs::remove_dir_all(folder.parent().unwrap());
    }
}
