//! The client against the fake model program, step by step: what the tests of programs will do.

use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::Duration;

use ainit_models_client::fake::{Fake, Incoming};
use ainit_models_client::tasks::{Chat, Choose, FindBlocks, FindPrivate, PrivateKind};
use ainit_models_client::{
    Adopt, Adopted, Call, Device, Error, ErrorKind, Events, Hold, HoldState, Holding, Models, Part,
    Placement, Program, Reason, Settings, Status, Urgency, View, Want,
};
use futures_core::Stream;
use serde_json::{Value, json};

const TIME: Duration = Duration::from_secs(10);

fn taskbar() -> Program {
    Program::new("ainitTaskbar", "Taskbar", "0.1.11")
}

fn ran(model: &str) -> Value {
    json!({"model": model, "device": "processor", "waited_ms": 0, "ran_ms": 1})
}

fn with_ran(mut answer: Value, model: &str) -> Value {
    for (key, value) in ran(model).as_object().unwrap() {
        answer[key] = value.clone();
    }
    answer
}

fn answered<A>(call: Call<A>) -> Result<A, Error> {
    call.wait_within(TIME)
        .unwrap_or_else(|call| panic!("no answer in {TIME:?}: {call:?}"))
}

fn next_state(hold: &mut Holding) -> HoldState {
    hold.states()
        .next_within(TIME)
        .unwrap_or_else(|| panic!("no new state of the hold in {TIME:?}"))
}

fn next_status(status: &mut Events<Status>) -> Status {
    status
        .next_within(TIME)
        .unwrap_or_else(|| panic!("no status in {TIME:?}"))
}

fn typing() -> Choose {
    Choose::new("он сказал ", &["приет", "привет"], " ").contract("taskbar.typing/1")
}

/// Runs a future on this thread: the crate's handles need no runtime of their own.
fn block_on<F: Future>(future: F) -> F::Output {
    struct Unpark(thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        thread::park_timeout(TIME);
    }
}

#[test]
fn hello_names_the_program_and_its_wants() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let delivered = models.wants(&[Want::contract("choose/1", "taskbar.typing/1")]);
    assert_eq!(
        fake.hello(),
        json!({"api": "1.0", "program": "ainitTaskbar", "name": "Taskbar", "version": "0.1.11",
               "wants": [{"task": "choose/1", "contract": "taskbar.typing/1"}]})
    );
    delivered.wait_within(TIME).unwrap().unwrap();
    // Nothing needs the model program any more: the pipe closes, so it can end.
    fake.wait_connections(0);
}

#[test]
fn a_call_gets_its_parts_then_its_answer() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let mut call = models.choose(typing().urgency(Urgency::Quiet).deadline_ms(5000));
    let request = fake.request("call");
    assert_eq!(
        request.params,
        json!({"task": "choose/1", "contract": "taskbar.typing/1", "urgency": "quiet",
               "deadline_ms": 5000, "before": "он сказал ", "variants": ["приет", "привет"],
               "after": " ", "alone": false})
    );
    request.part(json!({"waiting": {"reason": "loading"}}));
    request.part(json!({"waiting": {"reason": "queue", "ahead": 1}}));
    request.answer(with_ran(
        json!({"logp": [-27.5, -24.1]}),
        "qwen3-0.6b@79346d3",
    ));
    let parts: Vec<Part> = call.parts().blocking().collect();
    assert_eq!(parts.len(), 2, "{parts:?}");
    assert!(matches!(&parts[0], Part::Waiting(fact) if fact.reason == Reason::Loading));
    assert!(
        matches!(&parts[1], Part::Waiting(fact) if fact.reason == Reason::Queue && fact.details["ahead"] == 1)
    );
    let chosen = answered(call).unwrap();
    assert_eq!(chosen.logp, vec![-27.5, -24.1]);
    assert_eq!(chosen.ran.model, "qwen3-0.6b@79346d3");
    fake.wait_connections(0);
}

#[test]
fn a_conversation_streams_to_a_task_without_a_runtime_of_its_own() {
    let fake = Fake::start();
    let agent = Models::connect(Program::new("ainit-agent", "Агент", "0.0.1"), fake.mode());
    let mut call = agent.chat(
        Chat::new(json!({"messages": [{"role": "user", "content": "привет"}]}))
            .model("qwen3.5-2b@1")
            .think(false)
            .who("conversation"),
    );
    let request = fake.request("call");
    assert_eq!(
        request.params["request"]["messages"][0]["content"],
        "привет"
    );
    assert_eq!(request.params["think"], false);
    request.part(json!({"reading": 0.5}));
    request.part(json!({"thinking": true}));
    request.part(json!({"chunk": {"choices": [{"index": 0, "delta": {"content": "Сейчас"}}]}}));
    request.answer(with_ran(
        json!({"finish": "stop", "usage": {"prompt_tokens": 10, "completion_tokens": 2}, "window": 8192}),
        "qwen3.5-2b@1",
    ));
    let parts = block_on(async {
        let mut parts = Vec::new();
        while let Some(part) = poll_fn(|context| Pin::new(call.parts()).poll_next(context)).await {
            parts.push(part);
        }
        parts
    });
    assert_eq!(parts[0], Part::Reading(0.5));
    assert_eq!(parts[1], Part::Thinking);
    assert!(
        matches!(&parts[2], Part::Chunk(chunk) if chunk["choices"][0]["delta"]["content"] == "Сейчас")
    );
    let chatted = block_on(call).unwrap();
    assert_eq!(chatted.finish, "stop");
    assert_eq!(chatted.window, 8192);
    assert_eq!(chatted.usage["prompt_tokens"], 10);
}

#[test]
fn a_dropped_call_is_cancelled() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let call = models.chat(Chat::new(json!({"messages": []})).model("qwen3.5-2b@1"));
    let request = fake.request("call");
    drop(call);
    let cancel = fake.notice("cancel");
    assert_eq!(cancel.params, json!({"id": request.id}));
    // The model program ends the call as cancelled, and then nothing needs the pipe.
    request.fail(ErrorKind::Cancelled, json!({}));
    fake.wait_connections(0);
}

#[test]
fn a_cancelled_call_ends_with_cancelled() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let call = models.chat(Chat::new(json!({"messages": []})).model("qwen3.5-2b@1"));
    let request = fake.request("call");
    call.cancel();
    assert_eq!(fake.notice("cancel").params["id"], request.id);
    request.fail(ErrorKind::Cancelled, json!({}));
    assert_eq!(
        answered(call).unwrap_err().kind(),
        Some(ErrorKind::Cancelled)
    );
}

#[test]
fn a_broken_pipe_ends_a_call_as_unreached_and_the_next_call_connects_again() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let call = models.choose(typing());
    let _request = fake.request("call");
    fake.break_connections();
    assert_eq!(
        answered(call).unwrap_err().kind(),
        Some(ErrorKind::Unreached)
    );
    let call = models.choose(typing());
    fake.hello();
    fake.hello();
    fake.request("call").answer(with_ran(
        json!({"logp": [-1.0, -2.0]}),
        "qwen3-0.6b@79346d3",
    ));
    assert_eq!(answered(call).unwrap().logp, vec![-1.0, -2.0]);
}

#[test]
fn every_kind_of_error_comes_as_the_model_program_said_it() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let kinds = [
        (
            ErrorKind::BadParam,
            json!({"param": "tools", "detail": "tools[3]"}),
        ),
        (
            ErrorKind::Rejected,
            json!({"message": "the template didn't build"}),
        ),
        (ErrorKind::TooLong, json!({"tokens": 9000, "window": 8192})),
        (ErrorKind::ModelFailed, json!({})),
        (ErrorKind::Busy, json!({"retry_ms": 500})),
        (ErrorKind::Deadline, json!({})),
        (ErrorKind::Cancelled, json!({})),
        (ErrorKind::UnknownTask, json!({})),
        (ErrorKind::UnknownContract, json!({})),
        (ErrorKind::UnknownModel, json!({})),
        (ErrorKind::Unreached, json!({})),
    ];
    for (kind, details) in kinds {
        let call = models.choose(typing());
        fake.request("call").fail(kind, details.clone());
        let error = answered(call).unwrap_err();
        assert_eq!(error.kind(), Some(kind));
        for (key, value) in details.as_object().unwrap() {
            assert_eq!(&error.data.as_ref().unwrap().details[key], value);
        }
    }
}

#[test]
fn a_picture_goes_whole_and_the_blocks_come_back() {
    let fake = Fake::start();
    let shot = Models::connect(
        Program::new("ainitShot", "ainitShot", "0.2.12"),
        fake.mode(),
    );
    let (width, height) = (3440, 1440);
    let pixels: Vec<u8> = (0..width * height * 4).map(|at| (at % 251) as u8).collect();
    let call = shot
        .find_blocks(FindBlocks::new(width, height, 1.0, pixels.clone()).contract("shot.blocks/1"));
    let request = fake.request("call");
    assert_eq!(request.params["width"], width);
    assert_eq!(request.params["pixels"], "bgra8");
    assert!(request.attached == pixels, "the picture came whole");
    request.answer(with_ran(
        json!({"blocks": [{"rect": [0, 0, 3440, 1440], "parent": null, "score": 0.98, "over": false},
                          {"rect": [10, 20, 300, 40], "parent": 0, "score": 0.7, "over": true}]}),
        "ainitshot-blocks@0.10-alpha",
    ));
    let found = answered(call).unwrap();
    assert_eq!(found.blocks.len(), 2);
    assert_eq!(found.blocks[1].parent, Some(0));
    assert!(found.blocks[1].over);
    let call = shot
        .find_private(FindPrivate::new("Иван Петров, +7 912 000-00-00").contract("shot.privacy/1"));
    fake.request("call").answer(with_ran(
        json!({"found": [{"start": 0, "end": 21, "kind": "person"}, {"start": 23, "end": 39, "kind": "phone"}]}),
        "openai-privacy-filter@7ffa9a0",
    ));
    let private = answered(call).unwrap();
    assert_eq!(private.found[1].kind, PrivateKind::Phone);
}

#[test]
fn a_hold_follows_its_states_and_is_held_again_after_a_new_connection() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let mut hold = models.hold(
        Hold::task("choose/1")
            .contract("taskbar.typing/1")
            .urgency(Urgency::Quiet)
            .why("исправление набранного"),
    );
    assert_eq!(hold.state(), HoldState::Connecting);
    let request = fake.request("hold");
    assert_eq!(
        request.params,
        json!({"task": "choose/1", "contract": "taskbar.typing/1", "urgency": "quiet",
               "why": "исправление набранного"})
    );
    let held = request.params.clone();
    request.answer(json!({"hold": "h1"}));
    assert_eq!(fake.subscription(), json!({"only": ["holds"]}));
    let entry = json!({"program": "ainitTaskbar", "task": "choose/1", "urgency": "quiet",
                       "why": "исправление набранного", "model": "qwen3-0.6b@79346d3"});
    let mut waiting = entry.clone();
    waiting["state"] = json!("waiting");
    waiting["reason"] = json!("files");
    waiting["done"] = json!(100);
    waiting["total"] = json!(1000);
    fake.change(json!({"holds": {"h1": waiting}}));
    match next_state(&mut hold) {
        HoldState::Waiting(fact) => {
            assert_eq!(fact.reason, Reason::Files);
            assert_eq!(fact.details["done"], 100);
        }
        other => panic!("waits for files, not {other:?}"),
    }
    fake.change(
        json!({"holds": {"h1": {"state": "loading", "reason": null, "done": null, "total": null}}}),
    );
    assert_eq!(next_state(&mut hold), HoldState::Loading);
    fake.change(json!({"holds": {"h1": {"state": "ready", "device": "processor"}}}));
    assert_eq!(
        next_state(&mut hold),
        HoldState::Ready {
            device: Device::Processor,
            window: None,
            slots: None
        }
    );
    assert_eq!(hold.model().as_deref(), Some("qwen3-0.6b@79346d3"));

    // The model program fell: the client starts it again and holds again, by itself.
    fake.break_connections();
    assert_eq!(next_state(&mut hold), HoldState::Connecting);
    fake.hello();
    let again = fake.request("hold");
    assert_eq!(again.params, held);
    again.answer(json!({"hold": "h7"}));
    fake.subscription();
    let mut ready = entry;
    ready["state"] = json!("ready");
    ready["device"] = json!("card");
    fake.change(json!({"holds": {"h7": ready}}));
    assert_eq!(
        next_state(&mut hold),
        HoldState::Ready {
            device: Device::Card,
            window: None,
            slots: None
        }
    );
    fake.change(
        json!({"holds": {"h7": {"state": "failed", "reason": "engine", "error": "exit 3"}}}),
    );
    assert!(
        matches!(next_state(&mut hold), HoldState::Failed(fact) if fact.reason == Reason::Engine)
    );

    drop(hold);
    assert_eq!(fake.request("release").params, json!({"hold": "h7"}));
    fake.wait_connections(0);
}

#[test]
fn status_comes_as_a_snapshot_then_changes_and_whole_again_after_a_new_connection() {
    let fake = Fake::start();
    fake.set_state(
        json!({"version": "0.1.0", "full_screen": false, "holds": {},
                          "models": {"qwen3-0.6b@79346d3": {"files": {"state": "ready"}}}}),
    );
    let models = Models::connect(taskbar(), fake.mode());
    let mut status = models.status(&[]);
    let mut view = View::default();
    let snapshot = next_status(&mut status);
    assert_eq!(snapshot, Status::Snapshot(fake.state()));
    view.apply(snapshot);
    fake.change(json!({"full_screen": true, "models": {"qwen3-0.6b@79346d3": {"loaded": {"device": "processor"}}}}));
    let change = next_status(&mut status);
    assert!(matches!(&change, Status::Change(patch) if patch["full_screen"] == true));
    view.apply(change);
    assert_eq!(view.state, fake.state());

    fake.break_connections();
    let broke = next_status(&mut status);
    assert!(
        matches!(&broke, Status::Unreached(error) if error.kind() == Some(ErrorKind::Unreached))
    );
    view.apply(broke);
    assert!(view.unreached.is_some());
    // The client connects again by itself, for the subscription, and it starts whole.
    let again = next_status(&mut status);
    assert_eq!(again, Status::Snapshot(fake.state()));
    view.apply(again);
    assert_eq!(view.state, fake.state());
    assert_eq!(view.unreached, None);
    drop(status);
    fake.wait_connections(0);
}

#[test]
fn a_subscription_hears_only_its_keys() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let mut status = models.status(&["full_screen"]);
    assert_eq!(fake.subscription(), json!({"only": ["full_screen"]}));
    assert_eq!(next_status(&mut status), Status::Snapshot(json!({})));
    fake.change(json!({"version": "0.1.1"}));
    fake.change(json!({"full_screen": true, "version": "0.1.2"}));
    assert_eq!(
        next_status(&mut status),
        Status::Change(json!({"full_screen": true}))
    );
}

#[test]
fn wants_named_again_go_as_want_and_unwant() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    // A subscription keeps the connection.
    let _status = models.status(&["wants"]);
    fake.hello();
    let first = models.wants(&[Want::contract("choose/1", "taskbar.typing/1")]);
    fake.request("want").answer(json!({}));
    first.wait_within(TIME).unwrap().unwrap();
    let second = models.wants(&[
        Want::model("choose/1", "qwen3-0.6b@79346d3"),
        Want::files("silero-vad@6.3"),
    ]);
    let unwant = fake.request("unwant");
    assert_eq!(
        unwant.params,
        json!({"task": "choose/1", "contract": "taskbar.typing/1"})
    );
    unwant.answer(json!({}));
    let want = fake.request("want");
    assert_eq!(
        want.params,
        json!({"task": "choose/1", "model": "qwen3-0.6b@79346d3"})
    );
    want.answer(json!({}));
    let files = fake.request("want");
    assert_eq!(files.params, json!({"files": "silero-vad@6.3"}));
    files.fail(ErrorKind::UnknownModel, json!({}));
    assert_eq!(
        second.wait_within(TIME).unwrap().unwrap_err().kind(),
        Some(ErrorKind::UnknownModel)
    );
}

#[test]
fn the_widget_calls_without_touching_the_panels_wants() {
    let fake = Fake::start();
    let panel = Models::connect(taskbar(), fake.mode());
    let delivered = panel.wants(&[Want::contract("choose/1", "taskbar.typing/1")]);
    assert!(fake.hello().get("wants").is_some());
    delivered.wait_within(TIME).unwrap().unwrap();
    let widget = Models::connect(taskbar(), fake.mode());
    let call = widget.choose(typing());
    assert_eq!(fake.hello().get("wants"), None, "the widget names no wants");
    fake.request("call").answer(with_ran(
        json!({"logp": [-3.0, -1.0]}),
        "qwen3-0.6b@79346d3",
    ));
    answered(call).unwrap();
}

#[test]
fn a_model_program_that_doesnt_run_is_not_started_and_a_new_call_tries_again() {
    let fake = Fake::start();
    fake.stop();
    let models = Models::connect(taskbar(), fake.mode());
    let call = models.choose(typing());
    assert_eq!(
        answered(call).unwrap_err().kind(),
        Some(ErrorKind::NotStarted)
    );
    let mut hold = models.hold(Hold::task("choose/1").contract("taskbar.typing/1"));
    assert!(
        matches!(next_state(&mut hold), HoldState::Unreached(error) if error.kind() == Some(ErrorKind::NotStarted))
    );
    fake.resume();
    let call = models.choose(typing());
    fake.hello();
    fake.request("hold").answer(json!({"hold": "h1"}));
    fake.request("call").answer(with_ran(
        json!({"logp": [-1.0, -1.5]}),
        "qwen3-0.6b@79346d3",
    ));
    answered(call).unwrap();
    assert_eq!(next_state(&mut hold), HoldState::Connecting);
}

#[test]
fn an_installation_wakes_what_waits_for_the_model_program() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let mut installations = models.installations();
    assert_eq!(
        installations.next_within(TIME).unwrap().unwrap().version,
        "0.0.0-fake"
    );
    fake.uninstall();
    assert_eq!(installations.next_within(TIME), Some(None));
    assert_eq!(models.installation(), None);
    let mut hold = models.hold(Hold::task("choose/1").contract("taskbar.typing/1"));
    assert!(
        matches!(next_state(&mut hold), HoldState::Unreached(error) if error.kind() == Some(ErrorKind::NotInstalled))
    );
    let call = models.choose(typing());
    assert_eq!(
        answered(call).unwrap_err().kind(),
        Some(ErrorKind::NotInstalled)
    );
    fake.install("0.1.0");
    assert_eq!(
        installations.next_within(TIME).unwrap().unwrap().version,
        "0.1.0"
    );
    // Nobody called: the installation alone brings the hold to the model program.
    fake.hello();
    fake.request("hold").answer(json!({"hold": "h1"}));
    assert_eq!(next_state(&mut hold), HoldState::Connecting);
}

#[test]
fn a_model_program_that_refuses_this_api_says_so_to_everything_waiting() {
    let fake = Fake::start();
    fake.answer_hello(Err(Error::task(
        ErrorKind::ApiUnsupported,
        "this model program speaks 2.0",
        json!({"apis": ["2.0"]}).as_object().unwrap().clone(),
    )));
    let models = Models::connect(taskbar(), fake.mode());
    let call = models.choose(typing());
    let error = answered(call).unwrap_err();
    assert_eq!(error.kind(), Some(ErrorKind::ApiUnsupported));
    assert_eq!(error.data.unwrap().details["apis"], json!(["2.0"]));
    fake.wait_connections(0);
}

#[test]
fn settings_files_and_updates_go_as_the_protocol_writes_them() {
    let fake = Fake::start();
    let shot = Models::connect(
        Program::new("ainitShot", "ainitShot", "0.2.12"),
        fake.mode(),
    );
    let adopted = shot.adopt(&[
        Adopt::file(
            r"C:\Users\u\AppData\Local\ainitShot\models\privacy-filter\model_q4.onnx_data.part",
            "openai-privacy-filter@7ffa9a0/model_q4.onnx_data",
        )
        .part(),
        Adopt::mark(
            r"C:\Users\u\AppData\Local\ainitShot\models\blocks.trying-the-card",
            "ainitshot-blocks@0.10-alpha",
        ),
    ]);
    let request = fake.request("adopt");
    assert_eq!(request.params["files"][0]["part"], true);
    assert_eq!(
        request.params["files"][1]["mark"],
        "ainitshot-blocks@0.10-alpha"
    );
    request.answer(json!({"files": ["partial", "card_failed"]}));
    assert_eq!(
        adopted.wait_within(TIME).unwrap().unwrap(),
        vec![Adopted::Partial, Adopted::CardFailed]
    );
    let set = shot.settings(
        Settings::model("openai-privacy-filter@7ffa9a0")
            .device(Placement::Auto)
            .set_if_unset(),
    );
    let request = fake.request("settings");
    assert_eq!(
        request.params,
        json!({"model": "openai-privacy-filter@7ffa9a0", "device": "auto", "set_if_unset": true})
    );
    request.answer(json!({}));
    set.wait_within(TIME).unwrap().unwrap();
    let check = shot.check_update();
    let request = fake.request("update");
    assert_eq!(request.params, json!({"check": true}));
    request.answer(json!({}));
    check.wait_within(TIME).unwrap().unwrap();
}

#[test]
fn the_link_lives_while_any_handle_does() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let hold = models.hold(Hold::task("choose/1").contract("taskbar.typing/1"));
    fake.request("hold").answer(json!({"hold": "h1"}));
    drop(models);
    fake.nothing_within(Duration::from_millis(200));
    assert_eq!(fake.connections(), 1, "the hold keeps the connection");
    drop(hold);
    let release = fake.request("release");
    assert_eq!(release.params, json!({"hold": "h1"}));
    fake.wait_connections(0);
}

#[test]
fn many_calls_at_once_each_get_their_own_answer() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let calls: Vec<_> = (0..20)
        .map(|number| {
            models.choose(
                Choose::new(format!("{number} "), &["a", "b"], "").contract("taskbar.typing/1"),
            )
        })
        .collect();
    let mut requests = Vec::new();
    for _ in 0..20 {
        match fake.next() {
            Incoming::Request(request) => requests.push(request),
            other => panic!("a call, not {other:?}"),
        }
    }
    // Answered in the reverse order: each answer finds its call by its id.
    for request in requests.into_iter().rev() {
        let number: f64 = request.params["before"]
            .as_str()
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        request.answer(with_ran(
            json!({"logp": [-number, 0.0]}),
            "qwen3-0.6b@79346d3",
        ));
    }
    for (number, call) in calls.into_iter().enumerate() {
        assert_eq!(answered(call).unwrap().logp[0], -(number as f64));
    }
}

#[test]
fn every_handle_goes_to_another_thread() {
    fn sendable<T: Send + Sync>() {}
    sendable::<Models>();
    sendable::<Holding>();
    sendable::<Call<ainit_models_client::tasks::Chatted>>();
    sendable::<Events<Status>>();
    sendable::<ainit_models_client::Reply<Vec<Adopted>>>();
    sendable::<Fake>();
}

#[test]
fn a_request_too_long_for_a_frame_is_refused_alone() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let mut hold = models.hold(Hold::task("choose/1").contract("taskbar.typing/1"));
    fake.request("hold").answer(json!({"hold": "h1"}));
    let long = "слово ".repeat(3 << 20);
    let call = models.choose(Choose::new(long, &["a", "b"], "").contract("taskbar.typing/1"));
    let error = answered(call).unwrap_err();
    assert_eq!(error.kind(), Some(ErrorKind::BadParam));
    assert_eq!(error.data.unwrap().details["param"], "request");
    // The pipe goes on: nothing broke, and the next call goes on it.
    assert_eq!(fake.connections(), 1);
    assert!(hold.states().try_next().is_none(), "the hold heard nothing");
    let call = models.choose(typing());
    fake.request("call").answer(with_ran(
        json!({"logp": [-1.0, -2.0]}),
        "qwen3-0.6b@79346d3",
    ));
    answered(call).unwrap();
}

#[test]
fn a_refused_api_still_lets_the_update_go() {
    let fake = Fake::start();
    fake.answer_hello(Err(Error::task(
        ErrorKind::ApiUnsupported,
        "this model program speaks 2.0",
        json!({"apis": ["2.0"]}).as_object().unwrap().clone(),
    )));
    let models = Models::connect(taskbar(), fake.mode());
    let mut hold = models.hold(Hold::task("choose/1").contract("taskbar.typing/1"));
    assert!(
        matches!(next_state(&mut hold), HoldState::Unreached(error) if error.kind() == Some(ErrorKind::ApiUnsupported))
    );
    let update = models.install_update();
    let request = fake.request("update");
    assert_eq!(request.params, json!({"install": true}));
    request.answer(json!({}));
    update.wait_within(TIME).unwrap().unwrap();
}

#[test]
fn a_fake_stopped_and_resumed_while_a_test_holds_a_request_serves_again() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let call = models.choose(typing());
    let held = fake.request("call");
    fake.stop();
    assert_eq!(
        answered(call).unwrap_err().kind(),
        Some(ErrorKind::Unreached)
    );
    fake.resume();
    // The request of the broken connection answers nowhere.
    held.answer(json!({"logp": [0.0, 0.0]}));
    let call = models.choose(typing());
    fake.request("call").answer(with_ran(
        json!({"logp": [-1.0, -2.0]}),
        "qwen3-0.6b@79346d3",
    ));
    answered(call).unwrap();
}

#[test]
fn a_cancel_goes_once() {
    let fake = Fake::start();
    let models = Models::connect(taskbar(), fake.mode());
    let call = models.chat(Chat::new(json!({"messages": []})).model("qwen3.5-2b@1"));
    let request = fake.request("call");
    call.cancel();
    call.cancel();
    assert_eq!(fake.notice("cancel").params["id"], request.id);
    drop(call);
    fake.nothing_within(Duration::from_millis(200));
}
