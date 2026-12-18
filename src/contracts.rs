//! The contracts of quality of the program's models: the examples in contracts/ by which the
//! program of models admits a model to a task of ainitShot, and the rule a model passes them by.
//! The tests here run a model of the program on a contract's examples, as the program of models
//! will, and keep its answers in the form of that program's answer, for `tools/contract.py` to
//! judge; on the same answers the admission of the program of models comes to the same figures.
//! They need the models downloaded, so they are ignored:
//!
//! `cargo test -p ainitshot contracts -- --ignored --nocapture --test-threads 1`
//!
//! `CONTRACT_DEVICE=card` runs a model on the graphics card, `AINITSHOT_MODELS` names a folder of
//! models other than the program's, `BLOCKS_MODEL` the folder of a version of the model of blocks.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};

use crate::finder::Finder;
use crate::image::Image;
use crate::mask::Kind;
use crate::privacy::Filter;
use crate::runtime::Device;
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

/// The folder of the models: the program's, or the one `AINITSHOT_MODELS` names.
fn models() -> PathBuf {
    std::env::var_os("AINITSHOT_MODELS").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA")).join("ainitShot").join("models")
    })
}

fn runtime(models: &Path) -> PathBuf {
    models.join("onnxruntime-1.31.0").join("onnxruntime.dll")
}

/// The provider of WebGPU, if the test runs on the graphics card.
fn card(models: &Path) -> Option<PathBuf> {
    let wanted = std::env::var("CONTRACT_DEVICE").is_ok_and(|device| device == "card");
    wanted.then(|| models.join("webgpu-0.5.0").join("onnxruntime_providers_webgpu.dll"))
}

/// The device as the answers of the program of models name it. A model the card couldn't run
/// fails the test that wanted the card.
fn device(device: Device) -> &'static str {
    match device {
        Device::Card => "card",
        Device::Processor => "processor",
        Device::CardFailed => panic!("the graphics card couldn't run the model"),
    }
}

/// The kinds of private data as the task `find_private/1` names them.
fn kind(kind: Kind) -> &'static str {
    match kind {
        Kind::Account => "account",
        Kind::Address => "address",
        Kind::Date => "date",
        Kind::Email => "email",
        Kind::Person => "person",
        Kind::Phone => "phone",
        Kind::Url => "url",
        Kind::Secret => "secret",
        Kind::Ip => panic!("the model has no kind of IP addresses: the rules find them"),
    }
}

#[test]
#[ignore]
fn the_model_of_blocks_answers_its_contract() {
    let contract = Contract::read("shot.blocks", 1);
    let models = models();
    let folder = std::env::var_os("BLOCKS_MODEL").map_or_else(|| models.join("blocks-0.10-alpha"), PathBuf::from);
    let description: Value = serde_json::from_slice(&fs::read(folder.join("model.json")).unwrap()).unwrap();
    let model = format!("ainitshot-blocks@{}", description["version"].as_str().unwrap());
    let started = Instant::now();
    let mut finder = Finder::load(&runtime(&models), &folder, card(&models).as_deref()).unwrap();
    let on = device(finder.device());
    println!("{model} loaded on the {on} in {:.2?}", started.elapsed());
    let mut answers = Vec::new();
    for example in &contract.examples {
        let input = &example["input"];
        let picture = Image::from_png(&contract.file(example, input["picture"].as_str().unwrap())).unwrap();
        assert_eq!(json!([picture.width, picture.height]), json!([input["width"], input["height"]]), "{}", example["id"]);
        let started = Instant::now();
        let given = finder.answer(&picture, input["scale"].as_f64().unwrap() as f32).unwrap();
        let ran = started.elapsed().as_millis() as u64;
        let blocks: Vec<Value> = given
            .iter()
            .map(|block| {
                let rect = block.rect;
                json!({"rect": [rect.left, rect.top, rect.width(), rect.height()], "parent": block.parent, "score": block.score, "over": block.over})
            })
            .collect();
        println!("{:>52}: {:>3} blocks in {ran} ms", example["id"].as_str().unwrap(), blocks.len());
        answers.push(json!({"id": example["id"], "blocks": blocks, "model": model, "device": on, "ran_ms": ran}));
    }
    println!("answers kept in {}", contract.keep(&answers, on).display());
}

#[test]
#[ignore]
fn the_privacy_filter_answers_its_contract() {
    let contract = Contract::read("shot.privacy", 1);
    let models = models();
    let started = Instant::now();
    let mut filter = Filter::load(&runtime(&models), &models.join("privacy-filter"), card(&models).as_deref()).unwrap();
    let on = device(filter.device());
    println!("the filter loaded on the {on} in {:.2?}", started.elapsed());
    let mut answers = Vec::new();
    for example in &contract.examples {
        let text = example["input"]["text"].as_str().unwrap();
        let started = Instant::now();
        let found = filter.find(text).unwrap();
        let ran = started.elapsed().as_millis() as u64;
        println!("{} ({ran} ms)", example["id"].as_str().unwrap());
        for piece in &found {
            println!("    {:>8}: {:?}", kind(piece.kind), &text[piece.range.clone()]);
        }
        let found: Vec<Value> =
            found.iter().map(|piece| json!({"start": piece.range.start, "end": piece.range.end, "kind": kind(piece.kind)})).collect();
        answers.push(json!({"id": example["id"], "found": found, "model": "openai-privacy-filter@7ffa9a0", "device": on, "ran_ms": ran}));
    }
    println!("answers kept in {}", contract.keep(&answers, on).display());
}
