use std::sync::{atomic::Ordering, Arc};

use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStderr, ChildStdout},
    sync::RwLock,
    time::{timeout, Duration},
};
use tracing::{debug, trace};

use crate::state::{
    BrokerPendingMessage, PendingTranscriptDelta, ProviderEventSession, RelayState,
    TranscriptDeltaKind, TurnOutcome,
};

use super::*;

const CODEX_REQUEST_TIMEOUT_SECS: u64 = 30;

impl CodexBridge {
    #[cfg(test)]
    pub(crate) fn set_test_request_timeout_ms(&self, ms: u64) {
        self.test_request_timeout_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    fn request_timeout(&self) -> Duration {
        #[cfg(test)]
        {
            let ms = self
                .test_request_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed);
            if ms > 0 {
                return Duration::from_millis(ms);
            }
        }
        Duration::from_secs(CODEX_REQUEST_TIMEOUT_SECS)
    }

    pub(super) async fn initialize(&self) -> Result<(), String> {
        let initialized = self
            .send_request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "agent-relay",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "capabilities": {
                        "experimentalApi": true
                    }
                }),
            )
            .await?;
        *self.native_initialize.lock().await = Some(initialized);

        self.send_json(json!({ "method": "initialized" })).await
    }

    pub(super) async fn send_request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.send_request_with_timeout(method, params, self.request_timeout())
            .await
    }

    pub(super) async fn send_request_with_timeout(
        &self,
        method: &str,
        params: Value,
        request_timeout: Duration,
    ) -> Result<Value, String> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let request_id_key = request_id.to_string();
        let (sender, receiver) = oneshot::channel();

        self.pending_responses
            .lock()
            .await
            .insert(request_id_key.clone(), sender);

        if let Err(error) = self
            .send_json(json!({
                "id": request_id,
                "method": method,
                "params": params,
            }))
            .await
        {
            self.pending_responses.lock().await.remove(&request_id_key);
            return Err(error);
        }

        match timeout(request_timeout, receiver).await {
            Ok(result) => result.map_err(|_| {
                format!("Codex app-server dropped the response channel for `{method}`")
            })?,
            Err(_) => {
                self.pending_responses.lock().await.remove(&request_id_key);
                return Err(format!("Codex app-server timed out waiting for `{method}`"));
            }
        }
    }

    pub(super) async fn send_json(&self, value: Value) -> Result<(), String> {
        write_json_line(&self.stdin, &value).await
    }
}

/// Shared by requests the bridge sends and replies the stdout reader owes Codex.
async fn write_json_line(stdin: &Mutex<ChildStdin>, value: &Value) -> Result<(), String> {
    let mut stdin = stdin.lock().await;
    let serialized = serde_json::to_string(value)
        .map_err(|error| format!("failed to encode JSON-RPC message: {error}"))?;
    stdin
        .write_all(serialized.as_bytes())
        .await
        .map_err(|error| format!("failed to write to codex app-server stdin: {error}"))?;
    stdin
        .write_all(b"\n")
        .await
        .map_err(|error| format!("failed to finalize codex app-server message: {error}"))?;
    stdin
        .flush()
        .await
        .map_err(|error| format!("failed to flush codex app-server stdin: {error}"))
}

pub(super) fn spawn_stdout_reader(
    stdout: ChildStdout,
    stdin: Arc<Mutex<ChildStdin>>,
    pending_responses: PendingResponses,
    state: Arc<RwLock<RelayState>>,
    provider_key: &'static str,
    native_events: tokio::sync::broadcast::Sender<Value>,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();

        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    handle_stdout_line(&line, &stdin, &pending_responses, &state, provider_key)
                        .await;
                    if let Ok(payload) = serde_json::from_str::<Value>(&line) {
                        if payload.get("method").is_some() {
                            let _ = native_events.send(payload);
                        }
                    }
                }
                Ok(None) => {
                    let mut relay = state.write().await;
                    relay.set_provider_connection(provider_key, false);
                    relay.fail_in_flight_turns_for_provider(provider_key);
                    relay.push_log("error", format!("{provider_key} app-server stdout closed."));
                    relay.notify();
                    break;
                }
                Err(error) => {
                    let mut relay = state.write().await;
                    relay.set_provider_connection(provider_key, false);
                    relay.fail_in_flight_turns_for_provider(provider_key);
                    relay.push_log(
                        "error",
                        format!("Failed to read {provider_key} stdout: {error}"),
                    );
                    relay.notify();
                    break;
                }
            }
        }
    });
}

pub(super) fn spawn_stderr_reader(stderr: ChildStderr, state: Arc<RwLock<RelayState>>) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();

        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let mut relay = state.write().await;
                    relay.push_log("codex", line);
                    relay.notify();
                }
                Ok(None) => break,
                Err(error) => {
                    let mut relay = state.write().await;
                    relay.push_log("error", format!("Failed to read Codex stderr: {error}"));
                    relay.notify();
                    break;
                }
            }
        }
    });
}

async fn handle_stdout_line(
    line: &str,
    stdin: &Mutex<ChildStdin>,
    pending_responses: &PendingResponses,
    state: &Arc<RwLock<RelayState>>,
    provider_key: &'static str,
) {
    let payload: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(_) => {
            let mut relay = state.write().await;
            relay.push_log("codex", line.to_string());
            relay.notify();
            return;
        }
    };

    if payload.get("method").is_some() && payload.get("id").is_some() {
        if let Some(reply) = handle_server_request_for_provider(payload, state, provider_key).await
        {
            if let Err(error) = write_json_line(stdin, &reply).await {
                let mut relay = state.write().await;
                relay.push_log("error", error);
                relay.notify();
            }
        }
        return;
    }

    if payload.get("id").is_some()
        && (payload.get("result").is_some() || payload.get("error").is_some())
    {
        let request_id = normalize_id(payload.get("id").unwrap_or(&Value::Null));
        if let Some(sender) = pending_responses.lock().await.remove(&request_id) {
            let result = if let Some(error) = payload.get("error") {
                let message = value_at(error, &["message"])
                    .and_then(Value::as_str)
                    .unwrap_or("Codex app-server returned an unknown error")
                    .to_string();
                Err(message)
            } else {
                Ok(payload.get("result").cloned().unwrap_or(Value::Null))
            };
            let _ = sender.send(result);
        }
        return;
    }

    if payload.get("method").is_some() {
        handle_notification_for_provider(payload, state, provider_key).await;
        return;
    }

    let mut relay = state.write().await;
    relay.push_log("codex", line.to_string());
    relay.notify();
}

#[cfg(test)]
pub(super) async fn handle_server_request(
    payload: Value,
    state: &Arc<RwLock<RelayState>>,
) -> Option<Value> {
    handle_server_request_for_provider(payload, state, "codex").await
}

/// Returns the reply the relay owes Codex itself, when it answers without asking
/// anyone; `None` when the request was parked for the user.
async fn handle_server_request_for_provider(
    payload: Value,
    state: &Arc<RwLock<RelayState>>,
    provider_key: &'static str,
) -> Option<Value> {
    type ParseApproval = fn(String, Value, String, &Value) -> PendingApproval;
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (kind, parse): (ApprovalKind, ParseApproval) = match method {
        "item/commandExecution/requestApproval" => (ApprovalKind::Command, parse_command_approval),
        "item/fileChange/requestApproval" => (ApprovalKind::FileChange, parse_file_change_approval),
        "item/permissions/requestApproval" => {
            (ApprovalKind::Permissions, parse_permissions_approval)
        }
        _ => return None,
    };
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    let raw_request_id = payload.get("id").cloned().unwrap_or(Value::Null);
    let request_id = normalize_id(&raw_request_id);

    let mut relay = state.write().await;
    // The request names a CODEX thread. The card the user answers is a relay
    // record, so it has to carry the session id from the moment it is built.
    let handle = notification_thread_id(&params).unwrap_or_default();
    let thread_id = match relay.session_for_provider_event(provider_key, Some(handle.as_str())) {
        ProviderEventSession::Session(session_id) => session_id,
        // No session to ask in. Declining, not ignoring, is what keeps Codex from
        // waiting forever on a card nobody will see.
        ProviderEventSession::Unnamed => {
            let reason = "it carried no session id".to_string();
            return Some(decline_unaskable(&mut relay, raw_request_id, kind, reason));
        }
        ProviderEventSession::Refused => {
            let reason = format!("session `{handle}` belongs to another provider");
            return Some(decline_unaskable(&mut relay, raw_request_id, kind, reason));
        }
    };

    let pending = parse(request_id, raw_request_id, thread_id, &params);
    let route = thread_route(&relay, Some(&pending.thread_id), provider_key);
    relay.set_thread_status(
        &pending.thread_id,
        "active".to_string(),
        vec!["waitingOnApproval".to_string()],
    );
    if let ThreadRoute::Background(thread_id) = route.clone() {
        relay.bg_set_thread_status(
            &thread_id,
            "active".to_string(),
            vec!["waitingOnApproval".to_string()],
            crate::state::unix_now(),
        );
    }
    relay.add_pending_approval(pending.clone());
    if let Some(cwd) = pending.cwd.as_deref().filter(|cwd| !cwd.is_empty()) {
        relay.observe_thread_cwd(&pending.thread_id, cwd);
    }
    if matches!(route, ThreadRoute::Active) {
        relay.touch_progress(Some("waiting_approval"), None);
    }
    relay.push_log(
        "approval",
        format!("Approval requested for {}.", pending.kind.as_str()),
    );
    relay.notify();
    None
}

/// Logs the refusal and returns the same answer a user's Deny would send
/// (`PendingApproval::decision_payload`).
fn decline_unaskable(
    relay: &mut RelayState,
    raw_request_id: Value,
    kind: ApprovalKind,
    reason: String,
) -> Value {
    relay.push_log(
        "error",
        format!(
            "Declined a Codex {} approval request: {reason}.",
            kind.as_str()
        ),
    );
    relay.notify();
    let result = match kind {
        ApprovalKind::Permissions => json!({ "permissions": {}, "scope": "turn" }),
        _ => json!({ "decision": "decline" }),
    };
    json!({ "id": raw_request_id, "result": result })
}

#[cfg(test)]
pub(super) async fn handle_notification(payload: Value, state: &Arc<RwLock<RelayState>>) {
    handle_notification_for_provider(payload, state, "codex").await;
}

/// The same entry point under a chosen provider key, for the tests that prove the
/// reverse lookup is provider-qualified.
#[cfg(test)]
pub(crate) async fn handle_notification_for_test(
    payload: Value,
    state: &Arc<RwLock<RelayState>>,
    provider_key: &'static str,
) {
    handle_notification_for_provider(payload, state, provider_key).await;
}

async fn handle_notification_for_provider(
    payload: Value,
    state: &Arc<RwLock<RelayState>>,
    provider_key: &'static str,
) {
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    let mut relay = state.write().await;
    let mut changed = false;
    // Phase 2b seam: from here `notification_thread_id` is a RELAY session id, never
    // the handle Codex addressed. A handle the relay refuses to route drops the whole
    // notification rather than falling through as "unaddressed", which `thread_route`
    // would otherwise read as the active thread.
    let notification_thread_id = match relay
        .session_for_provider_event(provider_key, notification_thread_id(&params).as_deref())
    {
        ProviderEventSession::Session(session_id) => Some(session_id),
        ProviderEventSession::Unnamed => None,
        ProviderEventSession::Refused => return,
    };
    if is_session_notification_method(method) {
        trace!(
            method,
            notification_thread_id = notification_thread_id.as_deref().unwrap_or("-"),
            active_thread_id = relay.active_thread_id.as_deref().unwrap_or("-"),
            active_turn_id = relay.active_turn_id.as_deref().unwrap_or("-"),
            "received codex session notification"
        );
        if let (Some(thread_id), Some(turn_id)) = (
            notification_thread_id.as_deref(),
            string_at(&params, &["turnId"]),
        ) {
            if !matches!(
                thread_route(&relay, Some(thread_id), provider_key),
                ThreadRoute::Drop
            ) {
                relay.bind_pending_codex_user_reservation(thread_id, &turn_id);
            }
        }
    }

    match method {
        "thread/started" => {
            if let Some(mut thread) =
                value_at(&params, &["thread"]).and_then(|value| parse_thread_summary(value).ok())
            {
                // The summary arrives under the provider's own id; `relay.threads` is
                // keyed by session id, so rewrite it before it enters relay state.
                match relay.session_for_provider_event(provider_key, Some(thread.id.as_str())) {
                    ProviderEventSession::Session(session_id) => thread.id = session_id,
                    ProviderEventSession::Unnamed => {}
                    ProviderEventSession::Refused => return,
                }
                relay.upsert_thread(thread);
                changed = true;
            }
        }
        "thread/settings/updated" => {
            observe_notification_cwd(&mut relay, notification_thread_id.as_deref(), &params);
        }
        "thread/status/changed" => {
            // The resolved id, not a second raw read of `threadId`.
            let thread_id = notification_thread_id.clone().unwrap_or_default();
            if thread_id.is_empty() {
                return;
            }
            let (status, active_flags) = parse_status(value_at(&params, &["status"]));
            let route = thread_route(&relay, Some(&thread_id), provider_key);
            relay.set_thread_status(&thread_id, status.clone(), active_flags.clone());
            if let ThreadRoute::Background(bg_thread_id) = route {
                relay.bg_set_thread_status(
                    &bg_thread_id,
                    status,
                    active_flags,
                    crate::state::unix_now(),
                );
            }
            changed = true;
        }
        // Codex reports usage on every model request. This arm did not exist,
        // so the notification fell through the match and the relay's entire
        // token history was discarded as it arrived.
        //
        // Routed like any other thread notification: every team seat is
        // background-started, so a version that only handled the active thread
        // would silently drop exactly the spend a task run is made of.
        "thread/tokenUsage/updated" => {
            let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
            let thread_id = match &route {
                ThreadRoute::Drop => {
                    log_ignored_session_notification(
                        method,
                        notification_thread_id.as_deref(),
                        &relay,
                    );
                    return;
                }
                ThreadRoute::Background(bg_thread_id) => bg_thread_id.clone(),
                ThreadRoute::Active => relay.active_thread_id.clone().unwrap_or_default(),
            };
            if let Some(observation) = relay.codex_usage.observe(&params) {
                // The tracker keys its baselines off the id Codex sent, which is
                // the same id the route resolved except when the active thread
                // is implied. Bill against the resolved one.
                relay.record_token_usage(
                    &thread_id,
                    observation.turn_id,
                    provider_key,
                    observation.usage,
                    // Codex reports no cost. Leaving this `None` is what keeps
                    // an unpriced group from rendering as a confident $0.00.
                    None,
                    observation.context_window,
                    None,
                    // Not knowable here: Codex reports usage per model request
                    // and the turn's outcome later, on `turn/completed`. That
                    // arm stamps failure retroactively via `mark_turn_failed`.
                    false,
                );
            }
            // Deliberately no `changed = true`: usage is not part of the
            // snapshot, so notifying every connected surface for it would wake
            // a snapshot build per model request for a number they cannot see.
        }
        "turn/started" => {
            let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
            if matches!(route, ThreadRoute::Drop) {
                log_ignored_session_notification(method, notification_thread_id.as_deref(), &relay);
                return;
            }
            if let Some(turn_id) = string_at(&params, &["turn", "id"]) {
                // Bind only the reservation for the currently admitted start.
                let bind_thread_id = match &route {
                    ThreadRoute::Background(bg_thread_id) => Some(bg_thread_id.clone()),
                    ThreadRoute::Active => notification_thread_id
                        .clone()
                        .or_else(|| relay.active_thread_id.clone()),
                    ThreadRoute::Drop => None,
                };
                let activate = bind_thread_id
                    .as_deref()
                    .map(|id| relay.bind_pending_codex_user_reservation(id, &turn_id))
                    .unwrap_or(true);
                if activate {
                    if let ThreadRoute::Background(bg_thread_id) = route {
                        relay.bg_set_active_turn(
                            &bg_thread_id,
                            Some(turn_id),
                            crate::state::unix_now(),
                        );
                        changed = true;
                    } else {
                        relay.set_active_turn(Some(turn_id));
                        relay.touch_progress(Some("thinking"), None);
                        changed = true;
                    }
                }
            }
        }
        "turn/completed" => {
            let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
            if matches!(route, ThreadRoute::Drop) {
                log_ignored_session_notification(method, notification_thread_id.as_deref(), &relay);
                return;
            }
            let completed_turn = string_at(&params, &["turn", "id"]);
            // How this turn ended, for the terminal each branch publishes as its last
            // write. Codex reports a failure only here, so this is the first and only
            // place the outcome is known.
            //
            // `completed` is claimed for the literal case only. Codex's own
            // `interrupted`, a status a later version adds, and an ABSENT status all
            // read as `Stopped`: the field is required, so its absence means a peer we
            // cannot hold to the protocol, and completeness is exactly what must not be
            // assumed about one. The two mistakes are not symmetric — a wrong
            // `Completed` hands another agent half a sentence as its whole instruction,
            // while a wrong `Stopped` refuses a delegate and says so on screen.
            let outcome = if value_at(&params, &["turn"])
                .and_then(codex_turn_failure_reason)
                .is_some()
            {
                TurnOutcome::Failed
            } else {
                match value_at(&params, &["turn", "status"]).and_then(Value::as_str) {
                    Some("completed") => TurnOutcome::Completed,
                    _ => TurnOutcome::Stopped,
                }
            };
            if let ThreadRoute::Background(bg_thread_id) = route {
                let now = crate::state::unix_now();
                // Only settle if this completion is for the background thread's
                // CURRENT turn. A delayed completion for an already-superseded turn
                // must not clear a newer turn (see the active branch below).
                let current_turn = relay
                    .runtime_for_thread(&bg_thread_id)
                    .and_then(|runtime| runtime.active_turn_id.clone());
                let observed_current = completed_turn
                    .as_deref()
                    .map(|turn_id| {
                        relay.bind_pending_codex_user_reservation(&bg_thread_id, turn_id)
                    })
                    .unwrap_or(true);
                let superseded = !observed_current
                    || matches!(
                        (completed_turn.as_deref(), current_turn.as_deref()),
                        (Some(completed), Some(active)) if completed != active
                    );
                if !superseded {
                    relay.bg_set_active_turn(&bg_thread_id, None, now);
                    // Settle the background thread to idle on completion, mirroring
                    // the active/Claude paths. Otherwise a background thread whose
                    // status was "active" stays is_working() == true forever if the
                    // follow-up thread/status/changed is missing — a ghost "working"
                    // badge that also blocks reviews on that thread.
                    relay.bg_set_thread_status(&bg_thread_id, "idle".to_string(), Vec::new(), now);
                    // A failed turn notifies AND leaves a durable, remote-visible
                    // failure entry — but only for the CURRENT turn. A superseded
                    // (stale) completion must not push/suppress, or it would
                    // swallow the newer turn's real "completed".
                    if let Some(reason) =
                        value_at(&params, &["turn"]).and_then(codex_turn_failure_reason)
                    {
                        // The usage rows for this turn were written before the
                        // outcome was known — Codex reports spend per request
                        // and failure only here. Stamp them now, so retry waste
                        // is not silently a Claude-only figure.
                        if let Some(turn) = completed_turn.as_deref() {
                            relay.usage_store.mark_turn_failed(turn);
                            relay.mark_turn_spend_failed(&bg_thread_id, turn);
                        }
                        // Operator log keeps the RAW provider message when present
                        // (never rides remote snapshots).
                        if let Some(raw) =
                            value_at(&params, &["turn", "error", "message"]).and_then(Value::as_str)
                        {
                            relay.push_log("error", raw.to_string());
                        }
                        // Truthful classification for team_turn (state/app/team.rs): a
                        // failed terminal must stop reading as Silent. Matched there by
                        // turn id, so only worth recording when we have one.
                        if let Some(turn_id) = completed_turn.clone() {
                            relay.set_last_turn_failure(
                                &bg_thread_id,
                                turn_id,
                                value_at(&params, &["turn"]).and_then(codex_turn_failure_kind),
                                reason.clone(),
                            );
                        }
                        relay.enqueue_error_push(&bg_thread_id, reason.clone());
                        // DURABLE failure entry on the background thread's runtime,
                        // present when the user switches back (and in its
                        // broker-bound snapshot). Mirrors the Claude bg path.
                        relay.bg_upsert_transcript_item(
                            &bg_thread_id,
                            // Relay-synthesized from the turn's error, not a Codex item.
                            crate::state::IdSpace::Relay,
                            codex_turn_error_item_id(completed_turn.as_deref()),
                            crate::protocol::TranscriptEntryKind::Error,
                            Some(reason),
                            "failed".to_string(),
                            completed_turn.clone(),
                            None,
                            now,
                        );
                    }
                }
                if let Some(turn_id) = completed_turn.as_deref() {
                    relay.bg_set_transcript_item_status(
                        &bg_thread_id,
                        // Relay-synthesized: the provider never named it.
                        crate::state::IdSpace::Relay,
                        &format!("turn-diff:{turn_id}"),
                        "completed",
                        now,
                    );
                    relay.finish_codex_start_reservation(&bg_thread_id, turn_id);
                    // LAST, after every row this completion writes: a reader that sees
                    // the terminal reads the transcript once and trusts what is there.
                    // Published even when superseded — that turn still ended.
                    relay.record_turn_terminal(&bg_thread_id, turn_id, outcome);
                }
                changed = true;
            } else {
                // Only settle the thread's active state if this completion is for
                // the currently-active turn. A delayed/stale completion for an old
                // turn (e.g. a stop fallback idled turn A, turn B then started, and
                // A's completion arrives late) must NOT clear the newer turn or idle
                // a working thread — that would also let the server permit an
                // overlapping turn.
                let completed_thread = notification_thread_id
                    .clone()
                    .or_else(|| relay.active_thread_id.clone());
                let observed_current =
                    match (completed_thread.as_deref(), completed_turn.as_deref()) {
                        (Some(thread_id), Some(turn_id)) => {
                            relay.bind_pending_codex_user_reservation(thread_id, turn_id)
                        }
                        _ => true,
                    };
                let superseded = !observed_current
                    || matches!(
                        (completed_turn.as_deref(), relay.active_turn_id.as_deref()),
                        (Some(completed), Some(active)) if completed != active
                    );
                if !superseded {
                    relay.set_active_turn(None);
                    // Match the Claude completion path: a completed turn idles the
                    // active thread. Codex otherwise relies on a follow-up
                    // thread/status/changed to set idle; if that is missing/delayed,
                    // the stale "active" status keeps is_working() true (a ghost
                    // "working" badge / wrongly-frozen composer after the turn ends).
                    if let Some(thread_id) = relay.active_thread_id.clone() {
                        relay.set_thread_status(&thread_id, "idle".to_string(), Vec::new());
                    }
                    relay.clear_progress();
                    // A failed turn notifies AND leaves a durable, remote-visible
                    // failure entry — but only for the CURRENT turn. A superseded
                    // (stale) completion must not push/suppress, or it would
                    // swallow the newer turn's real "completed".
                    if let Some(reason) =
                        value_at(&params, &["turn"]).and_then(codex_turn_failure_reason)
                    {
                        // The usage rows for this turn were written before the
                        // outcome was known — Codex reports spend per request
                        // and failure only here. Stamp them now, so retry waste
                        // is not silently a Claude-only figure.
                        if let Some(turn) = completed_turn.as_deref() {
                            relay.usage_store.mark_turn_failed(turn);
                            if let Some(thread_id) = relay.active_thread_id.clone() {
                                relay.mark_turn_spend_failed(&thread_id, turn);
                            }
                        }
                        // Operator log keeps the RAW provider message when present
                        // (never rides remote snapshots).
                        if let Some(raw) =
                            value_at(&params, &["turn", "error", "message"]).and_then(Value::as_str)
                        {
                            relay.push_log("error", raw.to_string());
                        }
                        if let Some(thread_id) = relay.active_thread_id.clone() {
                            // Truthful classification for team_turn (state/app/team.rs):
                            // a failed terminal must stop reading as Silent. Matched
                            // there by turn id, so only worth recording when we have one.
                            if let Some(turn_id) = completed_turn.clone() {
                                relay.set_last_turn_failure(
                                    &thread_id,
                                    turn_id,
                                    value_at(&params, &["turn"]).and_then(codex_turn_failure_kind),
                                    reason.clone(),
                                );
                            }
                            relay.enqueue_error_push(&thread_id, reason.clone());
                            // DURABLE failure entry: operator logs are stripped
                            // from broker-bound snapshots, so a log line alone
                            // would let a remote/mobile client see the failed turn
                            // settle as a clean success. Mirrors the Claude path.
                            relay.upsert_relay_named_item_for_thread(
                                &thread_id,
                                codex_turn_error_item_id(completed_turn.as_deref()),
                                crate::protocol::TranscriptEntryKind::Error,
                                Some(reason),
                                "failed".to_string(),
                                completed_turn.clone(),
                                None,
                            );
                        }
                    }
                    changed = true;
                }
                if let Some(turn_id) = completed_turn.as_deref() {
                    changed |= relay.set_transcript_item_status(
                        crate::state::IdSpace::Relay,
                        &format!("turn-diff:{turn_id}"),
                        "completed",
                    );
                    if let Some(completed_thread) = completed_thread {
                        relay.finish_codex_start_reservation(&completed_thread, turn_id);
                        // See the background branch: published last, and regardless of
                        // whether this completion was the current turn's.
                        relay.record_turn_terminal(&completed_thread, turn_id, outcome);
                        changed = true;
                    }
                }
            }
        }
        "turn/diff/updated" => {
            let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
            if matches!(route, ThreadRoute::Drop) {
                log_ignored_session_notification(method, notification_thread_id.as_deref(), &relay);
                return;
            }
            if let (Some(turn_id), Some(diff)) = (
                string_at(&params, &["turnId"]),
                string_at(&params, &["diff"]),
            ) {
                let entry = build_turn_diff_entry(turn_id, diff, "running");
                if let Some(item_id) = entry.item_id.clone() {
                    if let ThreadRoute::Background(bg_thread_id) = route {
                        relay.bg_upsert_turn_diff_item(
                            &bg_thread_id,
                            item_id,
                            entry.text,
                            entry.status,
                            entry.turn_id,
                            entry.tool,
                            crate::state::unix_now(),
                        );
                        changed = true;
                    } else {
                        relay.upsert_relay_named_item(
                            item_id,
                            entry.kind,
                            entry.text,
                            entry.status,
                            entry.turn_id,
                            entry.tool,
                        );
                        changed = true;
                    }
                }
            }
        }
        "item/started" => match string_at(&params, &["item", "type"]).as_deref() {
            // Ahead of the generic arm below on purpose: that one would mint a SECOND
            // row under the provider's id, knowing nothing about the send-boundary
            // reservation that already has one. It also labels progress as a tool call.
            Some("userMessage") => {
                let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
                if matches!(route, ThreadRoute::Drop) {
                    log_ignored_session_notification(
                        method,
                        notification_thread_id.as_deref(),
                        &relay,
                    );
                    return;
                }
                changed |= apply_codex_user_message(&mut relay, &params, route);
            }
            Some("agentMessage") => {
                let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
                if matches!(route, ThreadRoute::Drop) {
                    log_ignored_session_notification(
                        method,
                        notification_thread_id.as_deref(),
                        &relay,
                    );
                    return;
                }
                if let (Some(item_id), Some(turn_id)) = (
                    string_at(&params, &["item", "id"]),
                    string_at(&params, &["turnId"]),
                ) {
                    if let ThreadRoute::Background(bg_thread_id) = route {
                        relay.bg_start_agent_message(
                            &bg_thread_id,
                            item_id,
                            turn_id,
                            crate::state::unix_now(),
                        );
                    } else {
                        relay.start_agent_message(item_id, turn_id);
                        relay.touch_progress(Some("streaming"), None);
                    }
                    changed = true;
                }
            }
            Some("commandExecution") => {
                let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
                if matches!(route, ThreadRoute::Drop) {
                    log_ignored_session_notification(
                        method,
                        notification_thread_id.as_deref(),
                        &relay,
                    );
                    return;
                }
                if let (Some(item_id), Some(turn_id), Some(command)) = (
                    string_at(&params, &["item", "id"]),
                    string_at(&params, &["turnId"]),
                    string_at(&params, &["item", "command"]),
                ) {
                    let status = string_at(&params, &["item", "status"])
                        .unwrap_or_else(|| "running".to_string());
                    observe_notification_cwd(
                        &mut relay,
                        notification_thread_id.as_deref(),
                        &params,
                    );
                    if let ThreadRoute::Background(bg_thread_id) = route {
                        relay.bg_start_command_execution(
                            &bg_thread_id,
                            item_id,
                            command,
                            status,
                            turn_id,
                            crate::state::unix_now(),
                        );
                    } else {
                        relay.start_command_execution(item_id, command.clone(), status, turn_id);
                        relay.touch_progress(Some("tool"), Some("Bash"));
                        relay.push_log("command", format!("Command started: {command}"));
                    }
                    changed = true;
                }
            }
            _ => {
                let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
                if matches!(route, ThreadRoute::Drop) {
                    log_ignored_session_notification(
                        method,
                        notification_thread_id.as_deref(),
                        &relay,
                    );
                    return;
                }
                if let ThreadRoute::Background(bg_thread_id) = route {
                    if let Some(entry) = value_at(&params, &["item"]).and_then(|item| {
                        parse_transcript_item(item, string_at(&params, &["turnId"]), "running")
                    }) {
                        if let Some(item_id) = entry.item_id {
                            let cut = entry.content_state
                                != crate::protocol::TranscriptContentState::Full;
                            relay.bg_upsert_transcript_item(
                                &bg_thread_id,
                                crate::state::IdSpace::Provider,
                                item_id.clone(),
                                entry.kind,
                                entry.text,
                                entry.status,
                                entry.turn_id,
                                entry.tool,
                                crate::state::unix_now(),
                            );
                            relay.mark_transcript_row_cut_for_thread(&bg_thread_id, &item_id, cut);
                            changed = true;
                        }
                    }
                } else {
                    let tool_name = string_at(&params, &["item", "name"])
                        .or_else(|| string_at(&params, &["item", "tool"]));
                    relay.touch_progress(Some("tool"), tool_name.as_deref());
                    changed |= upsert_transcript_item_from_value(
                        &mut relay,
                        value_at(&params, &["item"]),
                        string_at(&params, &["turnId"]),
                        "running",
                    );
                }
            }
        },
        "item/agentMessage/delta" => {
            let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
            if matches!(route, ThreadRoute::Drop) {
                log_ignored_session_notification(method, notification_thread_id.as_deref(), &relay);
                return;
            }
            if let (Some(item_id), Some(turn_id), Some(delta)) = (
                string_at(&params, &["itemId"]),
                string_at(&params, &["turnId"]),
                string_at(&params, &["delta"]),
            ) {
                if let ThreadRoute::Background(bg_thread_id) = route {
                    let delta_len = delta.len();
                    relay.bg_append_agent_delta(
                        &bg_thread_id,
                        &item_id,
                        &delta,
                        &turn_id,
                        crate::state::unix_now(),
                    );
                    trace!(
                        method,
                        thread_id = %bg_thread_id,
                        item_id = %item_id,
                        turn_id = %turn_id,
                        delta_len,
                        "updated runtime transcript delta for non-active thread"
                    );
                    changed = true;
                } else {
                    relay.touch_progress(Some("streaming"), None);
                    let delta_len = delta.len();
                    let mutation = relay.append_agent_delta(&item_id, &delta, &turn_id);
                    let thread_id = notification_thread_id
                        .clone()
                        .or_else(|| relay.active_thread_id.clone())
                        .unwrap_or_default();
                    trace!(
                        method,
                        thread_id = %thread_id,
                        item_id = %item_id,
                        turn_id = %turn_id,
                        delta_len,
                        pending_broker_messages = relay.pending_broker_messages.len() + 1,
                        "queued broker transcript delta"
                    );
                    relay.queue_broker_message(BrokerPendingMessage::TranscriptDelta(
                        PendingTranscriptDelta {
                            thread_id,
                            base_revision: mutation.base_revision,
                            revision: mutation.revision,
                            entry_seq: mutation.entry_seq,
                            order_seq: mutation.order_seq,
                            server_time: mutation.server_time,
                            row_id: mutation.row_id.clone(),
                            transcript_generation: String::new(),
                            turn_id: Some(turn_id),
                            delta,
                            kind: TranscriptDeltaKind::AgentText,
                            text_offset: mutation.text_offset,
                        },
                    ));
                    changed = true;
                }
            }
        }
        "item/completed" => match string_at(&params, &["item", "type"]).as_deref() {
            Some("userMessage") => {
                let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
                if matches!(route, ThreadRoute::Drop) {
                    log_ignored_session_notification(
                        method,
                        notification_thread_id.as_deref(),
                        &relay,
                    );
                    return;
                }
                changed |= apply_codex_user_message(&mut relay, &params, route);
            }
            Some("agentMessage") => {
                let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
                if matches!(route, ThreadRoute::Drop) {
                    log_ignored_session_notification(
                        method,
                        notification_thread_id.as_deref(),
                        &relay,
                    );
                    return;
                }
                if let (Some(item_id), Some(turn_id), Some(text)) = (
                    string_at(&params, &["item", "id"]),
                    string_at(&params, &["turnId"]),
                    string_at(&params, &["item", "text"]),
                ) {
                    if let ThreadRoute::Background(bg_thread_id) = route {
                        relay.bg_complete_agent_message(
                            &bg_thread_id,
                            item_id,
                            text,
                            turn_id,
                            crate::state::unix_now(),
                        );
                    } else {
                        relay.complete_agent_message(item_id, text, turn_id);
                        relay.touch_progress(Some("thinking"), None);
                    }
                    changed = true;
                }
            }
            Some("commandExecution") => {
                let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
                if matches!(route, ThreadRoute::Drop) {
                    log_ignored_session_notification(
                        method,
                        notification_thread_id.as_deref(),
                        &relay,
                    );
                    return;
                }
                if let (Some(item_id), Some(turn_id), Some(command)) = (
                    string_at(&params, &["item", "id"]),
                    string_at(&params, &["turnId"]),
                    string_at(&params, &["item", "command"]),
                ) {
                    let output = string_at(&params, &["item", "aggregatedOutput"]);
                    let status = string_at(&params, &["item", "status"])
                        .unwrap_or_else(|| "completed".to_string());
                    observe_notification_cwd(
                        &mut relay,
                        notification_thread_id.as_deref(),
                        &params,
                    );
                    if let ThreadRoute::Background(bg_thread_id) = route {
                        relay.bg_add_command_result(
                            &bg_thread_id,
                            item_id,
                            command,
                            output,
                            status,
                            turn_id,
                            crate::state::unix_now(),
                        );
                    } else {
                        relay.add_command_result(item_id, command, output, status, turn_id);
                        // Defer phase changes — the next event (or the next turn)
                        // will refine. Just keep the heartbeat fresh.
                        relay.touch_progress(None, None);
                    }
                    changed = true;
                }
            }
            _ => {
                let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
                if matches!(route, ThreadRoute::Drop) {
                    log_ignored_session_notification(
                        method,
                        notification_thread_id.as_deref(),
                        &relay,
                    );
                    return;
                }
                if let ThreadRoute::Background(bg_thread_id) = route {
                    if let Some(entry) = value_at(&params, &["item"]).and_then(|item| {
                        parse_transcript_item(item, string_at(&params, &["turnId"]), "completed")
                    }) {
                        if let Some(item_id) = entry.item_id {
                            let cut = entry.content_state
                                != crate::protocol::TranscriptContentState::Full;
                            relay.bg_upsert_transcript_item(
                                &bg_thread_id,
                                crate::state::IdSpace::Provider,
                                item_id.clone(),
                                entry.kind,
                                entry.text,
                                entry.status,
                                entry.turn_id,
                                entry.tool,
                                crate::state::unix_now(),
                            );
                            relay.mark_transcript_row_cut_for_thread(&bg_thread_id, &item_id, cut);
                            mark_codex_peer_tool_result(&mut relay, &bg_thread_id, &params["item"]);
                            changed = true;
                        }
                    }
                } else {
                    relay.touch_progress(None, None);
                    changed |= upsert_transcript_item_from_value(
                        &mut relay,
                        value_at(&params, &["item"]),
                        string_at(&params, &["turnId"]),
                        "completed",
                    );
                }
            }
        },
        "serverRequest/resolved" => {
            if let Some(request_id) = params.get("requestId") {
                relay.remove_pending_approval(&normalize_id(request_id));
                changed = true;
            }
        }
        "error" => {
            if let Some(message) = value_at(&params, &["error", "message"]).and_then(Value::as_str)
            {
                relay.push_log("error", message.to_string());
                changed = true;
            }
        }
        "item/commandExecution/outputDelta" => {
            let route = thread_route(&relay, notification_thread_id.as_deref(), provider_key);
            if matches!(route, ThreadRoute::Drop) {
                log_ignored_session_notification(method, notification_thread_id.as_deref(), &relay);
                return;
            }
            if let Some(delta) = string_at(&params, &["delta"]) {
                if let Some(item_id) =
                    string_at(&params, &["itemId"]).or_else(|| string_at(&params, &["item", "id"]))
                {
                    if let ThreadRoute::Background(bg_thread_id) = route {
                        relay.bg_append_command_delta(
                            &bg_thread_id,
                            &item_id,
                            &delta,
                            crate::state::unix_now(),
                        );
                        changed = true;
                    } else {
                        relay.touch_progress(None, None);
                        let delta_len = delta.len();
                        let mutation = relay.append_command_delta(&item_id, &delta);
                        // The relay may have inserted a separating newline; clients must
                        // receive the text as appended, not the raw provider delta.
                        let wire_delta = mutation.wire_delta(&delta);
                        let thread_id = notification_thread_id
                            .clone()
                            .or_else(|| relay.active_thread_id.clone())
                            .unwrap_or_default();
                        trace!(
                            method,
                            thread_id = %thread_id,
                            item_id = %item_id,
                            delta_len,
                            pending_broker_messages = relay.pending_broker_messages.len() + 1,
                            "queued broker transcript delta"
                        );
                        relay.queue_broker_message(BrokerPendingMessage::TranscriptDelta(
                            PendingTranscriptDelta {
                                thread_id,
                                base_revision: mutation.base_revision,
                                revision: mutation.revision,
                                entry_seq: mutation.entry_seq,
                                order_seq: mutation.order_seq,
                                server_time: mutation.server_time,
                                row_id: mutation.row_id.clone(),
                                transcript_generation: String::new(),
                                turn_id: None,
                                delta: wire_delta,
                                kind: TranscriptDeltaKind::CommandOutput,
                                text_offset: mutation.text_offset,
                            },
                        ));
                        relay.push_log("command", delta);
                        changed = true;
                    }
                }
            }
        }
        "item/fileChange/outputDelta" => {
            if let Some(delta) = string_at(&params, &["delta"]) {
                relay.push_log("file_change", delta);
                changed = true;
            }
        }
        "item/commandExecution/terminalInteraction" => {
            if let Some(stdin) = string_at(&params, &["stdin"]) {
                relay.push_log(
                    "terminal",
                    format!("Command is requesting terminal input: {stdin}"),
                );
                changed = true;
            }
        }
        _ => {}
    }

    if changed {
        relay.notify();
    }
}

fn notification_thread_id(params: &Value) -> Option<String> {
    string_at(params, &["threadId"])
        .or_else(|| string_at(params, &["turn", "threadId"]))
        .or_else(|| string_at(params, &["item", "threadId"]))
}

fn observe_notification_cwd(relay: &mut RelayState, thread_id: Option<&str>, params: &Value) {
    let Some(thread_id) = thread_id.filter(|id| !id.is_empty()) else {
        return;
    };
    let settings_cwd = string_at(params, &["threadSettings", "cwd"]);
    let cwd = string_at(params, &["item", "cwd"])
        .or_else(|| string_at(params, &["cwd"]))
        .or_else(|| settings_cwd.clone());
    let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty()) else {
        return;
    };
    // Configured session cwd is restated on every settings update (model, sandbox).
    // Restating birth is not "went home" and must not wipe a command-proven worktree.
    if settings_cwd.as_deref() == Some(cwd.as_str()) {
        if relay.thread_cwd(thread_id).as_deref() == Some(cwd.as_str()) {
            return;
        }
    }
    relay.observe_thread_cwd(thread_id, &cwd);
}

fn is_session_notification_method(method: &str) -> bool {
    matches!(
        method,
        "turn/started"
            | "turn/completed"
            | "turn/diff/updated"
            | "item/started"
            | "item/agentMessage/delta"
            | "item/completed"
            | "item/commandExecution/outputDelta"
            | "item/fileChange/outputDelta"
            | "item/commandExecution/terminalInteraction"
    )
}

#[derive(Debug, Clone)]
enum ThreadRoute {
    /// Apply to the currently-active thread (current behavior).
    Active,
    /// Buffer for a background thread; the user is viewing something else.
    Background(String),
    /// No active thread at all — drop.
    Drop,
}

/// Fold a `userMessage` notification into the one row the send already has.
///
/// Shared by `item/started` and `item/completed` so a send can never end up as two
/// rows. Text is optional: a started event may carry none, and an empty string must
/// not overwrite the text the reserved row is already showing.
///
/// Returns whether clients need to be told — the reservation binding this drives can
/// mutate state on its own, and a silent `false` would leave that unpublished.
fn apply_codex_user_message(relay: &mut RelayState, params: &Value, route: ThreadRoute) -> bool {
    let (Some(item_id), Some(turn_id)) = (
        string_at(params, &["item", "id"]),
        string_at(params, &["turnId"]),
    ) else {
        return false;
    };
    let text = parse_user_text(value_at(params, &["item"])).unwrap_or_default();
    if let ThreadRoute::Background(bg_thread_id) = route {
        relay.bg_upsert_user_message(
            &bg_thread_id,
            item_id,
            text,
            turn_id,
            crate::state::unix_now(),
        );
    } else {
        relay.upsert_user_message(item_id, text, turn_id);
        relay.touch_progress(Some("thinking"), None);
    }
    true
}

fn thread_route(relay: &RelayState, thread_id: Option<&str>, provider_key: &str) -> ThreadRoute {
    match (relay.active_thread_id.as_deref(), thread_id) {
        (None, None) => ThreadRoute::Active,
        (Some(active), None) if thread_belongs_to_provider(relay, active, provider_key) => {
            ThreadRoute::Active
        }
        (_, None) => ThreadRoute::Drop,
        (None, Some(_)) => ThreadRoute::Drop,
        (Some(active), Some(t)) if active == t => ThreadRoute::Active,
        (Some(_), Some(t)) => ThreadRoute::Background(t.to_string()),
    }
}

fn thread_belongs_to_provider(relay: &RelayState, thread_id: &str, provider_key: &str) -> bool {
    if let Some(thread) = relay.threads.iter().find(|thread| thread.id == thread_id) {
        return thread.provider == provider_key
            || thread.source == provider_key
            || thread.model_provider == provider_key;
    }

    relay.provider_name.is_empty() || relay.provider_name == provider_key
}

fn log_ignored_session_notification(method: &str, thread_id: Option<&str>, relay: &RelayState) {
    let transcript_entries = relay.snapshot().transcript.len();
    debug!(
        method,
        notification_thread_id = thread_id.unwrap_or("-"),
        active_thread_id = relay.active_thread_id.as_deref().unwrap_or("-"),
        active_turn_id = relay.active_turn_id.as_deref().unwrap_or("-"),
        transcript_entries,
        "ignored codex notification for non-active thread"
    );
}

#[cfg(test)]
mod disconnect_tests {
    use super::*;
    use crate::{protocol::ThreadSummaryView, state::SecurityProfile};
    use std::{collections::HashMap, process::Stdio};
    use tokio::{
        process::Command,
        sync::{watch, Mutex},
        time::{sleep, timeout},
    };

    #[tokio::test]
    async fn stdout_close_settles_codex_in_flight_turns() {
        let (change_tx, _) = watch::channel(0_u64);
        let mut relay = RelayState::new(
            "/tmp/project".to_string(),
            change_tx,
            SecurityProfile::private(),
        );
        let summary = ThreadSummaryView {
            workspace_trusted: false,
            id: "codex-thread".to_string(),
            name: None,
            preview: String::new(),
            cwd: "/tmp/project".to_string(),
            updated_at: 1,
            source: "codex".to_string(),
            status: "active".to_string(),
            model_provider: "openai".to_string(),
            provider: "codex".to_string(),
            forked_from: None,
            renamed: false,
            flagged: false,
            terminal: false,
        };
        let mut unresolved_summary = summary.clone();
        unresolved_summary.id = "codex-starting".to_string();
        unresolved_summary.status = "idle".to_string();
        relay.upsert_thread(summary.clone());
        relay.bg_set_active_turn("codex-thread", Some("turn-1".to_string()), 1);
        relay.ensure_runtime_for_thread("codex-thread").summary = Some(summary);
        relay.upsert_thread(unresolved_summary.clone());
        relay.ensure_runtime_for_thread("codex-starting").summary = Some(unresolved_summary);
        let reservation_id = relay
            .begin_codex_user_turn("codex-starting", "unresolved prompt")
            .expect("reserve unresolved start");
        let state = Arc::new(RwLock::new(relay));

        let mut child = Command::new("sh")
            .args(["-c", "true"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn short-lived stdout");
        let stdin = Arc::new(Mutex::new(child.stdin.take().expect("child stdin")));
        let stdout = child.stdout.take().expect("child stdout");
        let pending_responses = Arc::new(Mutex::new(HashMap::new()));
        spawn_stdout_reader(
            stdout,
            stdin,
            pending_responses,
            state.clone(),
            "codex",
            tokio::sync::broadcast::channel(16).0,
        );
        child.wait().await.expect("child exits");

        timeout(Duration::from_secs(2), async {
            loop {
                let relay = state.read().await;
                let settled = relay
                    .runtime_for_thread("codex-thread")
                    .is_some_and(|runtime| runtime.active_turn_id.is_none())
                    && relay
                        .runtime_for_thread("codex-starting")
                        .is_some_and(|runtime| runtime.codex_start_reservation.is_none());
                if settled {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stdout close should settle the turn");
        let relay = state.read().await;
        let runtime = relay
            .runtime_for_thread("codex-starting")
            .expect("codex runtime");
        let placeholder = runtime
            .transcript
            .iter()
            .find(|entry| entry.row_id == reservation_id)
            .expect("provider exit leaves the unbound placeholder as a tombstone");
        assert!(
            placeholder.withdrawn,
            "the tombstone must be marked before admitting a retry"
        );
    }

    // The handler tests only see the reply the relay DECIDES on. This proves the
    // reader actually writes it back over the pipe; without that Codex waits forever.
    #[tokio::test]
    async fn the_reader_writes_a_relay_owned_decline_back_to_codex() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let out = dir.path().join("reply.json");
        let request = json!({
            "id": 41,
            "method": "item/commandExecution/requestApproval",
            "params": { "command": "ls" }
        })
        .to_string();
        let mut child = Command::new("sh")
            .args([
                "-c",
                r#"printf '%s\n' "$REQ"; IFS= read -r reply; printf '%s' "$reply" > "$OUT""#,
            ])
            .env("REQ", request)
            .env("OUT", &out)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn fake codex");
        let stdin = Arc::new(Mutex::new(child.stdin.take().expect("child stdin")));
        let stdout = child.stdout.take().expect("child stdout");
        let (change_tx, _) = watch::channel(0_u64);
        let state = Arc::new(RwLock::new(RelayState::new(
            "/tmp/project".to_string(),
            change_tx,
            SecurityProfile::private(),
        )));
        spawn_stdout_reader(
            stdout,
            stdin,
            Arc::new(Mutex::new(HashMap::new())),
            state,
            "codex",
            tokio::sync::broadcast::channel(16).0,
        );

        let exited = timeout(Duration::from_secs(5), child.wait()).await;
        if exited.is_err() {
            let _ = child.kill().await;
            panic!("no reply reached the fake Codex; it is still blocked on its request");
        }
        let reply: Value =
            serde_json::from_str(&std::fs::read_to_string(&out).expect("reply file"))
                .expect("reply json");
        assert_eq!(
            reply,
            json!({ "id": 41, "result": { "decision": "decline" } })
        );
    }
}
