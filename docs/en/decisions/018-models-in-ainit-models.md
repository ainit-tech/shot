---
status: accepted
date: 2026-12-18
topic: product
---

# Models in ainit Models

Decided: the program's models, OpenAI Privacy Filter for masking and ainitShot Blocks for the frozen screen, run in ainit Models, a program of ours that keeps the models of all our programs, each model once for them all. ainitShot asks it for the tasks `find_private/1` and `find_blocks/1` through its client and runs no model itself. What ainitShot 0.2.11 downloaded goes over to ainit Models without being downloaded again, and so do the devices its settings chose. The section "Models" of the settings shows and sets the models through ainit Models, which has no window of its own.

## Question

ainitShot downloaded and ran its two models itself, with ONNX Runtime and the provider of WebGPU, about 1 GB on the disk and up to 2.3 GB of memory with the model of blocks on the card. Taskbar was about to do the same with a model of its own, and the agent with a large language model: each program would download its own copy of ONNX Runtime, hold its own models in memory, and fall when the graphics card took its model down. How do our programs share the models?

## What is known (December 2026)

- ainit Models is a free program of ainit that is installed and removed together with our programs. Its license and its repository are its own, and the repository isn't public. The user approved its design and the move of the installed programs on December 18, 2026, and no program is released until the whole move is tested.
- ainit Models runs each model in a process of its own, accounts the memory and the graphics card's memory of all models together, gives the card to a game in full screen, and keeps the files in one store.
- The user wanted no window or icon of its own for it: each program shows the models in its own section "Models", through the API, with its own way of turning them on and off.
- A model is admitted to a task of ainitShot by the contracts of quality of this repository, `contracts/shot.privacy/1` and `contracts/shot.blocks/1`, judged by `tools/contract.py`.

## Options

| Option | For | Against |
|---|---|---|
| Each program runs its own models | Nothing to install beside the program | A copy of every engine and model in each program; memory counted by none; a fall of the card takes the program down |
| One program of models for all of them, with an API | One copy of each model; memory and the card shared knowingly; a fall stays in its process | Another program to install and to keep up to date |

## Why

One copy of each model and engine, memory accounted for all programs together, and a model that falls on the card falls in its own process, not in ainitShot's.

## How it works

- **The client.** ainitShot keeps a copy of the client of ainit Models in `vendor/ainit-models-client`, under the MIT license; `Cargo.toml` names the commit it was taken at. Only its main process talks to ainit Models, under the name of its installer, `ainitShot`; the process of a recording doesn't. The client starts ainit Models when it isn't running and connects again by itself.
- **The features.** Each feature names its want by its contract: masking `find_private/1` by `shot.privacy/1`, the frozen screen `find_blocks/1` by `shot.blocks/1`. ainit Models chooses the model the contract admits and downloads it. The switches `privacy_filter` and `blocks_model` of the settings file name the wants or take them back.
- **The calls.** The frozen screen gives a window's picture as it is, and ainit Models answers with the blocks it is sure enough of, each with its parent, as that version of the model decides; ainitShot only puts them in order and decides what lights up under the mouse (`src/blocks.rs`). Masking gives the text read, and ainit Models answers with the private pieces in it.
- **Keeping a model loaded.** Each feature has a setting, `keep_privacy_filter_loaded` and `keep_blocks_model_loaded`, on by default: the program holds the model all the time, so that the first window and the first masking don't wait for it to load. Off, the program holds the model while the screen is frozen. The model of blocks is held as urgent and the filter quietly, so that where memory is short the filter gives way first.
- **The handover** of what ainitShot 0.2.11 downloaded into `%LOCALAPPDATA%\ainitShot\models`:
  - each file goes to ainit Models by its id in its catalog, a file begun as begun, before the features name their wants, so that nothing starts downloading meanwhile;
  - ainit Models checks each file by its size and SHA-256 and takes it into its store;
  - a mark left as the graphics card took the program down tells ainit Models that the card failed that model, which then runs on the processor until the card is chosen again;
  - a file it can't take now stays for the next start, and the folder goes once nothing in it is left to give.
- **The devices** that the settings of 0.2.11 chose, `privacy_filter_on_graphics_card` and `blocks_on_graphics_card`, go over once: the graphics card as "Graphics card first", the processor as "Processor only", unless a device has been chosen in ainit Models already. The settings file keeps them until then and leaves them out after.
- **The section "Models"** of the settings shows each feature's model with its name and version, how its files come or why they wait, where it is loaded, and the other programs that use it. "Where to run" is one of two, "Graphics card first" or "Processor only", in the words of ainit Models itself, which are the same in all our programs since December 22, 2026; a line under the choice says that without room, in a game or after a failure the model moves to the processor by itself. A model can also stay on the graphics card in games. Both are settings of the model shared by all our programs, offered where the model has a choice: without a graphics card there is none. The versions up to 0.2.13 also offered the graphics card alone, where a model waited for the card: whoever chose it sees "Graphics card first", hears why the model waits, and a click lets the processor in. Below them, ainit Models itself: its version and updates, where its store lies, with a button that moves it, and which models of all our programs are in memory now, with the memory each takes and the programs that hold it. Without ainit Models the section says so and installs it, checked by its signature.
- **A trial build**, a program run from anywhere but the folder of its installer, runs beside the installed one and talks to a trial ainit Models: to the one `AINIT_MODELS_EXE` names, or to the daily copy that the client finds above the build's folder, `models/tmp/preview/models.exe` next to this repository. The user's files, settings and installed programs stay as they are: there is no handover, nothing is carried over, and ainit Models isn't installed from it.

## Consequences

- ainitShot has no ONNX Runtime, no tokenizer and no downloads of models of its own: the program is smaller and builds faster.
- The features on models need ainit Models: without it masking goes by the rules and the frozen screen lights up whole windows, as before a model was downloaded.
- ainit Models counts what the models take of memory and of the graphics card, and the section "Models" shows it; ainitShot's own process stays small.
