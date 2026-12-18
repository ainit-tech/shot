//! What the client's thread sends on the pipe and what comes back: requests and the notices of
//! cancels, the wants as `want` and `unwant`, holds and their states, the subscription to `status`
//! and the answers to all of them.

use std::collections::BTreeSet;
use std::io::Write;

use serde_json::{Value, json};

use super::super::{Ask, HoldState, Status, merge};
use super::{Awaiting, Batch, Core, only_of};
use crate::events::{Outcome, Promise};
use crate::frame::{self, Frame};
use crate::tasks::Part;
use crate::wire::{Error, ErrorKind, Message, Want};

impl Core {
    /// Sends a request on the connection and notes what waits for its answer. A request that
    /// can't be a frame is refused alone, as `bad_param`: the pipe goes on. A pipe that doesn't
    /// take a frame is ended by its reader once all that came on it is read; the request waits for
    /// the next connection, as the model program never had it whole.
    pub(super) fn request(
        &mut self,
        method: &'static str,
        params: Value,
        attached: Vec<u8>,
        awaiting: Awaiting,
    ) {
        let Some(connection) = self.connection.as_mut() else {
            self.not_sent(method, params, attached, awaiting);
            return;
        };
        if connection.unwritable {
            self.not_sent(method, params, attached, awaiting);
            return;
        }
        let id = connection.next_id;
        connection.next_id += 1;
        let message = Message::Request {
            id,
            method: method.into(),
            params,
        }
        .to_value();
        let frame = Frame::with(message, attached);
        let line = match frame::encode(&frame) {
            Ok(line) => line,
            Err(error) => {
                let param = if frame.attached.is_empty() {
                    "request"
                } else {
                    "attached"
                };
                self.refuse(awaiting, Error::bad_param(param, error.to_string()));
                return;
            }
        };
        let mut pipe = &*connection.pipe;
        match pipe
            .write_all(&line)
            .and_then(|()| pipe.write_all(&frame.attached))
        {
            Ok(()) => {
                if let Awaiting::Ask { number, .. } = &awaiting
                    && *number != 0
                {
                    connection.calls.insert(*number, id);
                }
                connection.waiting.insert(id, awaiting);
            }
            Err(_) => {
                connection.unwritable = true;
                let Frame {
                    mut message,
                    attached,
                } = frame;
                let params = message
                    .get_mut("params")
                    .map(Value::take)
                    .unwrap_or_default();
                self.not_sent(method, params, attached, awaiting);
            }
        }
    }

    /// What waited for a request that didn't go. The model program never had it whole: a
    /// request of the program waits for the next connection, first in line, and so do wants.
    /// Holds and the subscription go again with the next hello anyway.
    pub(super) fn not_sent(
        &mut self,
        method: &'static str,
        params: Value,
        attached: Vec<u8>,
        awaiting: Awaiting,
    ) {
        match awaiting {
            Awaiting::Ask {
                number,
                promise,
                parts,
            } => self.asks.push_front(Ask {
                number,
                method,
                params,
                attached,
                promise,
                parts,
            }),
            Awaiting::Wants(batch) => {
                if let Some(batch) = self.batches.remove(&batch) {
                    self.wants_waiting.extend(batch.promises);
                }
            }
            Awaiting::Hello | Awaiting::Status(_) | Awaiting::Hold(_) | Awaiting::Nothing => {}
        }
    }

    /// What waited for a request that can't go at all hears why.
    fn refuse(&mut self, awaiting: Awaiting, error: Error) {
        match awaiting {
            Awaiting::Ask { promise, .. } => promise.keep(Err(error)),
            Awaiting::Hold(number) => {
                if let Some(entry) = self.holds.get(&number) {
                    entry.set(HoldState::Refused(error), None);
                }
            }
            Awaiting::Wants(batch) => self.batch_answered(batch, Err(error)),
            // The client's own requests always fit a frame.
            Awaiting::Hello | Awaiting::Status(_) | Awaiting::Nothing => {}
        }
    }

    pub(super) fn notice(&mut self, method: &'static str, params: Value) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        if connection.unwritable {
            return;
        }
        let message = Message::Notice {
            method: method.into(),
            params,
        };
        if frame::write(&mut &*connection.pipe, &Frame::new(message.to_value())).is_err() {
            connection.unwritable = true;
        }
    }

    pub(super) fn send_ask(&mut self, ask: Ask) {
        let refused = self
            .connection
            .as_ref()
            .and_then(|connection| connection.refused.clone());
        if let Some(refusal) = refused {
            // The model program doesn't take this client's api: only its update may go.
            if ask.method != "update" {
                ask.promise.keep(Err(refusal));
                return;
            }
        } else if !self.writable() {
            self.asks.push_back(ask);
            return;
        }
        let Ask {
            number,
            method,
            params,
            attached,
            promise,
            parts,
        } = ask;
        self.request(
            method,
            params,
            attached,
            Awaiting::Ask {
                number,
                promise,
                parts,
            },
        );
    }

    pub(super) fn cancel(&mut self, number: u64) {
        if let Some(at) = self.asks.iter().position(|ask| ask.number == number) {
            if let Some(ask) = self.asks.remove(at) {
                ask.promise.keep(Err(Error::client(
                    ErrorKind::Cancelled,
                    "cancelled before it went",
                )));
            }
            return;
        }
        let id = self
            .connection
            .as_ref()
            .and_then(|connection| connection.calls.get(&number).copied());
        if let Some(id) = id {
            self.notice("cancel", json!({ "id": id }));
        }
    }

    pub(super) fn wants_named(&mut self, wants: Vec<Want>, promise: Promise) {
        let mut unique = Vec::new();
        for want in wants {
            if !unique.contains(&want) {
                unique.push(want);
            }
        }
        self.wants = Some(unique);
        let refused = self
            .connection
            .as_ref()
            .and_then(|connection| connection.refused.clone());
        if let Some(refusal) = refused {
            promise.keep(Err(refusal));
        } else if self.writable() {
            self.send_wants(vec![promise]);
        } else {
            // The next hello names them.
            self.may_try = true;
            self.wants_waiting.push(promise);
        }
    }

    /// Sends what changed in the wants since the model program had them, as `want` and `unwant`.
    pub(super) fn send_wants(&mut self, promises: Vec<Promise>) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        let after = self.wants.clone().unwrap_or_default();
        // A connection whose hello named no wants doesn't know the ones the model program kept:
        // what's new goes, and the next hello replaces them all.
        let before = connection.delivered.clone().unwrap_or_default();
        connection.delivered = Some(after.clone());
        let gone: Vec<Want> = before
            .iter()
            .filter(|want| !after.contains(want))
            .cloned()
            .collect();
        let new: Vec<Want> = after
            .iter()
            .filter(|want| !before.contains(want))
            .cloned()
            .collect();
        if gone.is_empty() && new.is_empty() {
            for promise in promises {
                promise.keep(Ok((Value::Null, Vec::new())));
            }
            return;
        }
        let batch = self.next_batch;
        self.next_batch += 1;
        self.batches.insert(
            batch,
            Batch {
                remaining: gone.len() + new.len(),
                promises,
                failed: None,
            },
        );
        for want in gone {
            self.request("unwant", json!(want), Vec::new(), Awaiting::Wants(batch));
        }
        for want in new {
            self.request("want", json!(want), Vec::new(), Awaiting::Wants(batch));
        }
    }

    pub(super) fn batch_answered(&mut self, batch: u64, outcome: Result<(), Error>) {
        let Some(entry) = self.batches.get_mut(&batch) else {
            return;
        };
        entry.remaining = entry.remaining.saturating_sub(1);
        if let Err(error) = outcome {
            entry.failed.get_or_insert(error);
        }
        if entry.remaining == 0 {
            let entry = self.batches.remove(&batch).expect("got above");
            for promise in entry.promises {
                promise.keep(match &entry.failed {
                    None => Ok((Value::Null, Vec::new())),
                    Some(error) => Err(error.clone()),
                });
            }
        }
    }

    pub(super) fn send_hold(&mut self, number: u64) {
        let Some(entry) = self.holds.get(&number) else {
            return;
        };
        match entry.hold.params() {
            Ok(params) => self.request("hold", params, Vec::new(), Awaiting::Hold(number)),
            Err(error) => entry.set(HoldState::Refused(error), None),
        }
    }

    pub(super) fn release(&mut self, number: u64) {
        let Some(entry) = self.holds.remove(&number) else {
            return;
        };
        if let Some(server) = entry.server {
            self.request(
                "release",
                json!({ "hold": server }),
                Vec::new(),
                Awaiting::Nothing,
            );
        }
        self.subscribe(false);
    }

    /// The keys of `status` the client needs: those of every subscription, and the holds while
    /// it holds anything. Nothing if it needs none, `Some(None)` for all.
    pub(super) fn wanted_keys(&self) -> Option<Option<BTreeSet<String>>> {
        if self.subscriptions.is_empty() && self.holds.is_empty() {
            return None;
        }
        if self
            .subscriptions
            .values()
            .any(|subscription| subscription.only.is_none())
        {
            return Some(None);
        }
        let mut keys: BTreeSet<String> = self
            .subscriptions
            .values()
            .flat_map(|subscription| subscription.only.iter().flatten().cloned())
            .collect();
        if !self.holds.is_empty() {
            keys.insert("holds".into());
        }
        Some(Some(keys))
    }

    /// Subscribes the connection to what the client needs, if that changed or `again`.
    pub(super) fn subscribe(&mut self, again: bool) {
        if !self.writable() {
            return;
        }
        let wanted = self.wanted_keys();
        let subscribed = self
            .connection
            .as_ref()
            .and_then(|connection| connection.subscribed.clone());
        if wanted == subscribed && !(again && wanted.is_some()) {
            return;
        }
        let (params, awaiting) = match &wanted {
            None => (json!({"off": true}), Awaiting::Nothing),
            Some(None) => (Value::Null, Awaiting::Status(None)),
            Some(Some(keys)) => (
                json!({ "only": keys }),
                Awaiting::Status(Some(keys.clone())),
            ),
        };
        if let Some(connection) = self.connection.as_mut() {
            connection.subscribed = wanted;
        }
        self.request("status", params, Vec::new(), awaiting);
    }

    pub(super) fn came(&mut self, frame: Frame) {
        let message = match Message::from_value(frame.message) {
            Ok(message) => message,
            Err(why) => {
                self.lost(format!(
                    "the model program sent what isn't a message: {why}"
                ));
                return;
            }
        };
        match message {
            Message::Answer { id, outcome } => {
                let Some(awaiting) = self
                    .connection
                    .as_mut()
                    .and_then(|connection| connection.waiting.remove(&id))
                else {
                    return;
                };
                if !matches!(awaiting, Awaiting::Hello)
                    && let Some(connection) = self.connection.as_mut()
                {
                    connection.answered = true;
                }
                self.answered(awaiting, outcome.map(|result| (result, frame.attached)));
            }
            Message::Notice { method, params } if method == "call.part" => {
                let id = params.get("id").and_then(Value::as_u64);
                let parts = self.connection.as_ref().and_then(|connection| {
                    match connection.waiting.get(&id?) {
                        Some(Awaiting::Ask {
                            parts: Some(parts), ..
                        }) => Some(parts),
                        _ => None,
                    }
                });
                if let Some(parts) = parts {
                    parts.send(Part::read(&params));
                }
            }
            Message::Notice { method, params } if method == "status" => {
                self.status_changed(&params)
            }
            // The model program asks nothing, and its new notices are not this client's.
            Message::Notice { .. } | Message::Request { .. } => {}
        }
    }

    pub(super) fn answered(&mut self, awaiting: Awaiting, outcome: Outcome) {
        match awaiting {
            Awaiting::Hello => self.hello_answered(outcome.map(|(result, _)| result)),
            Awaiting::Status(covers) => match outcome {
                Ok((snapshot, _)) => self.snapshot_came(snapshot, &covers),
                Err(error) => {
                    // The subscriptions this answer was for hear why no snapshot comes.
                    for subscription in self.subscriptions.values() {
                        if !subscription.snapshot {
                            subscription.feed.send(Status::Unreached(error.clone()));
                        }
                    }
                }
            },
            Awaiting::Hold(number) => self.hold_answered(number, outcome.map(|(result, _)| result)),
            Awaiting::Wants(batch) => self.batch_answered(batch, outcome.map(|_| ())),
            Awaiting::Ask {
                number,
                promise,
                parts,
            } => {
                if let Some(connection) = self.connection.as_mut() {
                    connection.calls.remove(&number);
                }
                // The parts end before the answer comes.
                drop(parts);
                promise.keep(outcome);
            }
            Awaiting::Nothing => {}
        }
    }

    pub(super) fn hello_answered(&mut self, outcome: Result<Value, Error>) {
        let refusal = match outcome {
            Ok(_) => None,
            Err(error) if error.kind() == Some(ErrorKind::ApiUnsupported) => Some(error),
            Err(error) => {
                self.close();
                self.unreachable(error);
                return;
            }
        };
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        connection.greeted = true;
        self.launches = 0;
        self.attempts = 0;
        if let Some(refusal) = refusal {
            // Only `update` goes on this connection (`docs/protocol.md`, section 3): the rest hears
            // why, and the client waits for a new fact.
            connection.refused = Some(refusal.clone());
            for promise in self.wants_waiting.drain(..) {
                promise.keep(Err(refusal.clone()));
            }
            for entry in self.holds.values() {
                entry.set(HoldState::Unreached(refusal.clone()), None);
            }
            for subscription in self.subscriptions.values_mut() {
                subscription.snapshot = false;
                subscription.feed.send(Status::Unreached(refusal.clone()));
            }
            self.may_try = false;
            for ask in std::mem::take(&mut self.asks) {
                self.send_ask(ask);
            }
            return;
        }
        connection.delivered = connection.hello_wants.take();
        let promises = std::mem::take(&mut self.wants_waiting);
        if self.wants.is_some() && connection.delivered != self.wants {
            // Named again while the hello was on its way.
            self.send_wants(promises);
        } else {
            for promise in promises {
                promise.keep(Ok((Value::Null, Vec::new())));
            }
        }
        let numbers: Vec<u64> = self.holds.keys().copied().collect();
        for number in numbers {
            self.send_hold(number);
        }
        self.subscribe(true);
        while self.writable() {
            let Some(ask) = self.asks.pop_front() else {
                break;
            };
            self.send_ask(ask);
        }
    }

    pub(super) fn hold_answered(&mut self, number: u64, outcome: Result<Value, Error>) {
        let server = match outcome {
            Ok(result) => match result.get("hold").and_then(Value::as_str) {
                Some(server) => server.to_owned(),
                None => {
                    if let Some(entry) = self.holds.get(&number) {
                        entry.set(
                            HoldState::Refused(Error::unreadable("a hold without its id")),
                            None,
                        );
                    }
                    return;
                }
            },
            Err(error) => {
                if let Some(entry) = self.holds.get(&number) {
                    entry.set(HoldState::Refused(error), None);
                }
                return;
            }
        };
        let Some(entry) = self.holds.get_mut(&number) else {
            // Released while the answer was on its way.
            self.request(
                "release",
                json!({ "hold": server }),
                Vec::new(),
                Awaiting::Nothing,
            );
            return;
        };
        entry.server = Some(server);
        self.refresh_holds();
    }

    pub(super) fn snapshot_came(&mut self, snapshot: Value, covers: &Option<BTreeSet<String>>) {
        if let Some(connection) = self.connection.as_mut() {
            connection.view = snapshot.clone();
        }
        self.refresh_holds();
        for subscription in self.subscriptions.values_mut() {
            if subscription.snapshot {
                continue;
            }
            let covered = match (covers, &subscription.only) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(covers), Some(only)) => only.is_subset(covers),
            };
            if covered {
                subscription.snapshot = true;
                subscription
                    .feed
                    .send(Status::Snapshot(only_of(&snapshot, &subscription.only)));
            }
        }
    }

    pub(super) fn status_changed(&mut self, patch: &Value) {
        if let Some(connection) = self.connection.as_mut() {
            merge(&mut connection.view, patch);
        }
        if patch.get("holds").is_some() {
            self.refresh_holds();
        }
        for subscription in self.subscriptions.values() {
            if !subscription.snapshot {
                continue;
            }
            let change = only_of(patch, &subscription.only);
            if change.as_object().is_none_or(|change| !change.is_empty()) {
                subscription.feed.send(Status::Change(change));
            }
        }
    }

    /// Gives every hold its state as `status` shows it.
    pub(super) fn refresh_holds(&mut self) {
        let Some(connection) = &self.connection else {
            return;
        };
        for entry in self.holds.values() {
            let Some(server) = &entry.server else {
                continue;
            };
            let Some(view) = connection
                .view
                .get("holds")
                .and_then(|holds| holds.get(server))
            else {
                continue;
            };
            let model = view.get("model").and_then(Value::as_str).map(str::to_owned);
            entry.set(HoldState::read(view), model);
        }
    }
}
