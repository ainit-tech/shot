//! The contracts of quality of the program's models: the examples in contracts/ by which ainit
//! Models admits a model to a task of ainitShot, and the rule a model passes them by. The tests
//! here call a trial ainit Models with a contract's examples, as the program calls it but quietly,
//! which leaves the computer to the person, and keep its answers for `tools/contract.py` to
//! judge; the admission of ainit Models comes to the same figures on the same answers. They need
//! a trial ainit Models, never the installed one, whose models are the user's, so they are
//! ignored:
//!
//! `AINIT_MODELS_EXE=<models.exe> AINIT_MODELS_DATA=<folder> cargo test -p ainitshot contracts -- --ignored --nocapture --test-threads 1`
//!
//! `AINIT_MODELS_DATA` is the folder of its data, and `MODELS_FROM` that of another trial ainit
//! Models, whose files of the program's models are copied instead of downloading a gigabyte.
//! `CONTRACT_MODEL` names the model to call, such as `ainitshot-blocks@0.10-alpha`, in place of
//! the one ainit Models chooses among those the contract admits, and `CONTRACT_DEVICE`, `card` or
//! `processor`, where it runs.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use ainit_models_client::tasks::{FindBlocks, FindPrivate};
use ainit_models_client::{Adopt, Adopted, Hold, Holding, Mode, Models, Placement, Program, Settings, Urgency, Want};
use serde_json::{Value, json};

use crate::image::Image;
use crate::update::Hash;

/// A contract of contracts/: where it lies, what its contract.toml says, and its examples.
struct Contract {
    name: String,
    version: u32,
    folder: PathBuf,
    said: toml::Table,
    examples: Vec<Value>,
}

impl Contract {
    fn read(name: &str, version: u32) -> Contract {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("contracts").join(name).join(version.to_string());
        let said = toml::from_str(&fs::read_to_string(folder.join("contract.toml")).unwrap()).unwrap();
        let examples = fs::read_to_string(folder.join("examples.jsonl"))
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        Contract { name: name.into(), version, folder, said, examples }
    }

    /// The file of an example, as the admission takes it: from files/, or from the folder outside
    /// git that the contract names from the folder of the repositories, the same as its SHA-256.
    fn file(&self, example: &Value, name: &str) -> Vec<u8> {
        let files = self.said.get("files").and_then(|files| files.as_table());
        let path = match files.filter(|files| files.get("in_git").and_then(|v| v.as_bool()) == Some(false)) {
            Some(files) => {
                let source = files.get("source").and_then(|v| v.as_str()).expect("the contract names the folder of its files");
                Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join(source).join(name)
            }
            None => self.folder.join("files").join(name),
        };
        let id = &example["id"];
        let bytes = fs::read(&path).unwrap_or_else(|error| panic!("example {id}: {}: {error}", path.display()));
        if let Some(sum) = example["sha256"].as_str() {
            let mut hash = Hash::default();
            hash.update(&bytes);
            assert_eq!(hash.hex(), sum, "example {id}: {} isn't the file of the contract", path.display());
        }
        bytes
    }

    /// Keeps the answers in tmp/contracts of the repository, a line for each example.
    fn keep(&self, answers: &[Value], device: &str) -> PathBuf {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp").join("contracts");
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!("{}-{}.{device}.jsonl", self.name, self.version));
        fs::write(&path, answers.iter().map(|answer| format!("{answer}\n")).collect::<String>()).unwrap();
        path
    }
}

/// The trial ainit Models that `AINIT_MODELS_EXE` names.
fn models() -> Models {
    let trial = std::env::var_os("AINIT_MODELS_EXE").is_some_and(|exe| !exe.is_empty());
    assert!(trial, "AINIT_MODELS_EXE names the models.exe of a trial ainit Models");
    let models = Models::connect(Program::new("ainitShot", "ainitShot", env!("CARGO_PKG_VERSION")), Mode::Trial);
    copied(&models);
    models
}

/// The program's models and the engines that run them, as the catalog of ainit Models names them.
const OURS: [&str; 4] = ["onnxruntime", "webgpu", "openai-privacy-filter", "ainitshot-blocks"];

/// The files of the program's models and their engines in the data of a trial ainit Models, by
/// their ids in its catalog, `<model or engine>@<version>/<file>`: it keeps each in
/// `<store or engines>/<model or engine>/<version>`.
pub fn files_in(data: &Path) -> Vec<(String, PathBuf)> {
    let inside = |folder: &Path| -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
        found.sort();
        found
    };
    let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
    let mut files = Vec::new();
    for (place, ours) in ["engines", "store"].iter().flat_map(|place| OURS.map(|ours| (place, ours))) {
        for version in inside(&data.join(place).join(ours)) {
            for file in inside(&version) {
                files.push((format!("{ours}@{}/{}", name(&version), name(&file)), file));
            }
        }
    }
    files
}

/// Copies into a trial ainit Models the files of the program's models and their engines that
/// another one has, whose folder of data `MODELS_FROM` names: there they stay as they are.
pub fn copied(models: &Models) {
    let Some(from) = std::env::var_os("MODELS_FROM").filter(|from| !from.is_empty()) else { return };
    let files = files_in(Path::new(&from));
    assert!(!files.is_empty(), "MODELS_FROM names the data of a trial ainit Models");
    let given: Vec<Adopt> = files.iter().map(|(id, path)| Adopt::file(path, id).keep()).collect();
    let took = models.adopt(&given).wait().unwrap();
    assert!(took.iter().all(|one| matches!(one, Adopted::Adopted | Adopted::Duplicate)), "{took:?}");
}

/// What the test wants of ainit Models: the model `CONTRACT_MODEL` names, on the device of
/// `CONTRACT_DEVICE`, or any the contract admits. It is held while the examples go, so that it
/// isn't loaded anew for each. The wants of both features go each time: a model nobody wants any
/// more is removed from the store.
fn wanted(models: &Models, task: &str, contract: &str) -> (Option<String>, Holding) {
    let model = std::env::var("CONTRACT_MODEL").ok().filter(|model| !model.is_empty());
    let mut wants = vec![Want::contract("find_blocks/1", "shot.blocks/1"), Want::contract("find_private/1", "shot.privacy/1")];
    wants.extend(model.iter().map(|model| Want::model(task, model)));
    models.wants(&wants).wait().unwrap();
    let device = match std::env::var("CONTRACT_DEVICE").as_deref() {
        Ok("card") => Some(Placement::Card),
        Ok("processor") => Some(Placement::Processor),
        _ => None,
    };
    if let (Some(model), Some(device)) = (&model, device) {
        models.settings(Settings::model(model).device(device)).wait().unwrap();
    }
    let hold = match &model {
        Some(model) => Hold::task(task).model(model),
        None => Hold::task(task).contract(contract),
    };
    let held = models.hold(hold.urgency(Urgency::Quiet).why("the examples of a contract"));
    (model, held)
}

#[test]
#[ignore]
fn the_model_of_blocks_answers_its_contract() {
    let contract = Contract::read("shot.blocks", 1);
    let models = models();
    let (model, _held) = wanted(&models, "find_blocks/1", "shot.blocks/1");
    let mut answers = Vec::new();
    for example in &contract.examples {
        let input = &example["input"];
        let picture = Image::from_png(&contract.file(example, input["picture"].as_str().unwrap())).unwrap();
        assert_eq!(json!([picture.width, picture.height]), json!([input["width"], input["height"]]), "{}", example["id"]);
        let find = FindBlocks::new(picture.width, picture.height, input["scale"].as_f64().unwrap(), picture.pixels);
        let find = match &model {
            Some(model) => find.model(model),
            None => find.contract("shot.blocks/1"),
        }
        .urgency(Urgency::Quiet);
        let started = Instant::now();
        let found = models.find_blocks(find).wait().unwrap();
        println!("{:>52}: {:>3} blocks in {} ms ({:.2?} with the pipe)", example["id"].as_str().unwrap(), found.blocks.len(), found.ran.ran_ms, started.elapsed());
        answers.push(json!({"id": example["id"], "blocks": found.blocks, "model": found.ran.model, "device": found.ran.device, "ran_ms": found.ran.ran_ms}));
    }
    let device = answers.first().map_or("processor", |answer| answer["device"].as_str().unwrap_or("processor")).to_string();
    println!("answers kept in {}", contract.keep(&answers, &device).display());
}

#[test]
#[ignore]
fn the_privacy_filter_answers_its_contract() {
    let contract = Contract::read("shot.privacy", 1);
    let models = models();
    let (model, _held) = wanted(&models, "find_private/1", "shot.privacy/1");
    let mut answers = Vec::new();
    for example in &contract.examples {
        let text = example["input"]["text"].as_str().unwrap();
        let find = match &model {
            Some(model) => FindPrivate::new(text).model(model),
            None => FindPrivate::new(text).contract("shot.privacy/1"),
        }
        .urgency(Urgency::Quiet);
        let found = models.find_private(find).wait().unwrap();
        println!("{} ({} ms)", example["id"].as_str().unwrap(), found.ran.ran_ms);
        for piece in &found.found {
            println!("    {:>8}: {:?}", format!("{:?}", piece.kind).to_lowercase(), &text[piece.start..piece.end]);
        }
        answers.push(json!({"id": example["id"], "found": found.found, "model": found.ran.model, "device": found.ran.device, "ran_ms": found.ran.ran_ms}));
    }
    let device = answers.first().map_or("processor", |answer| answer["device"].as_str().unwrap_or("processor")).to_string();
    println!("answers kept in {}", contract.keep(&answers, &device).display());
}
