mod protocol;

use std::{
    collections::HashMap,
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{oneshot, Mutex, RwLock},
    time::{timeout, Duration},
};

use crate::{
    codex_local::LocalThreadDeleteSummary,
    protocol::{
        ApprovalDecision, ApprovalDecisionInput, ModelOptionView, ThreadSummaryView, ToolCallView,
        TranscriptEntryKind, TranscriptEntryView,
    },
    provider::{
        user_message_transcript_text, ProviderBridge, ProviderForkCapability, ProviderForkRequest,
        ProviderImage, StartThreadRequest, StartThreadResult, ThreadSyncData,
        ThreadTranscriptPageData,
    },
    state::{
        BrokerPendingMessage, PendingApproval, PendingTranscriptDelta, ProviderEventSession,
        RelayState, TranscriptDeltaKind, TurnFailureKind, TurnOutcome,
    },
};

use self::protocol::{
    bool_at, claude_permission_mode, compact_json, native_terminal_permissions,
    new_user_message_uuid, normalize_id, parse_claude_approval, parse_thread_array,
    parse_thread_summary, string_at, unix_now, value_at,
};

type PendingResponses = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, String>>>>>;

const CLAUDE_REQUEST_TIMEOUT_SECS: u64 = 30;

/// The relay provider key for this bridge — the same string
/// `ClaudeCodeBridge::provider_name` returns and `DEFAULT_PROVIDERS` registers.
/// Ledger rows are grouped by it, so it must not drift from either.
const CLAUDE_PROVIDER_KEY: &str = "claude_code";

/// Configuration captured when a Claude session is created without an initial
/// prompt. The SDK only assigns a `session_id` after it sees the first user
/// message, so we cannot call the worker yet — we hand back a synthetic
/// `claude-pending-…` bridge handle and use this config on the first turn to
/// create the real session behind it.
#[derive(Clone)]
struct PendingClaudeConfig {
    cwd: String,
    model: String,
    /// Effort the thread was opened with; the first turn's own effort wins over
    /// it, since a settings change between open and first turn is legitimate.
    effort: String,
    permission_mode: String,
    /// Carried across deferred start (no initial prompt until first turn).
    system_prompt: Option<String>,
    /// Same: Orchestrator opens with no prompt but needs tools on first send.
    orchestrator_tools: Option<String>,
}

/// Attach a reasoning effort to a worker command, when there is one to attach.
///
/// Empty is not a level — it means "no opinion, let the SDK decide" — so the key
/// is omitted rather than sent blank, which the worker would have to special-case.
fn insert_effort(cmd: &mut Value, effort: &str) {
    let effort = effort.trim();
    if effort.is_empty() {
        return;
    }
    if let Some(object) = cmd.as_object_mut() {
        object.insert("effort".to_string(), Value::String(effort.to_string()));
    }
}

/// Bridges the relay to Claude Code via a Node.js worker process that wraps the
/// official `@anthropic-ai/claude-agent-sdk`. The worker speaks a normalized
/// NDJSON protocol so the relay core never sees raw SDK shapes.
pub struct ClaudeCodeBridge {
    _child: Arc<Mutex<Child>>,
    stdin: Arc<Mutex<ChildStdin>>,
    pending_responses: PendingResponses,
    next_request_id: AtomicU64,
    state: Arc<RwLock<RelayState>>,
    /// Threads created without an initial prompt. In-memory only — never
    /// persisted to disk because no Anthropic session exists yet. The pending
    /// key is a bridge handle; relay-owned state uses its stable session id.
    pending_threads: Arc<Mutex<HashMap<String, PendingClaudeConfig>>>,
    /// Prevent a provider list from discovering and identity-adopting the SDK id
    /// between deferred `start` creating it and `session_started` binding it to
    /// the stable relay session. Ordinary sends/starts do not need this gate.
    deferred_start_list_gate: Arc<RwLock<()>>,
    /// In-memory cache of the SDK model catalog. `list_models` is a live worker
    /// round-trip (`supportedModels()`) that is cold/slow right after startup,
    /// which is exactly when the client pulls it after a handshake. We prewarm
    /// this at boot (see `spawn_model_catalog_prewarm`) so the client gets the
    /// full list instantly instead of racing the cold worker. Process-lifetime
    /// only — never persisted, so it is re-warmed on every restart (no stale
    /// catalog surviving across versions).
    cached_models: Arc<RwLock<Option<Vec<ModelOptionView>>>>,
    /// Kept so the Orchestrator's MCP bridge resolves beside the worker that is
    /// actually running, not beside the one the default path would guess.
    worker_path: String,
    native_events: tokio::sync::broadcast::Sender<Value>,
    native_output: Arc<Mutex<HashMap<String, tokio::sync::watch::Sender<u64>>>>,
    native_sessions: Mutex<std::collections::HashSet<String>>,
}

/// Which sealwire tool surface a thread gets, resolved FRESH every turn.
///
/// Never remembered by the bridge: re-deriving it each turn is what makes it
/// survive a relay restart and a deferred session's materialization without a second
/// copy to keep in sync.
#[derive(Debug, PartialEq, Eq)]
enum SessionTools {
    /// The pinned Orchestrator. Its own tools, its persona, and no built-ins.
    Orchestrator {
        device_id: String,
        system_prompt: Option<String>,
    },
    /// A team seat: read-only tools, built-ins untouched.
    Seat { run_id: String },
    /// An ordinary session: it can answer whoever asked it and, when unrestricted,
    /// bring in another agent. Built-ins stay: stripping them would leave a coding
    /// session unable to code.
    Peer { unrestricted: bool },
    /// Everything else: no sealwire tools at all.
    None,
}

/// Pure so the precedence is testable without a relay. The Orchestrator wins
/// over a seat, and both win over the ordinary case — a thread that is the pin
/// must not also be handed the peer tools, or it would get two ways to do
/// overlapping things.
fn resolve_session_tools(
    orchestrator: Option<(String, Option<String>)>,
    seat_run_id: Option<String>,
    standalone: bool,
    unrestricted: bool,
) -> SessionTools {
    if let Some((device_id, system_prompt)) = orchestrator {
        return SessionTools::Orchestrator {
            device_id,
            system_prompt,
        };
    }
    if let Some(run_id) = seat_run_id {
        return SessionTools::Seat { run_id };
    }
    // `standalone` also covers a reviewer and a Code Flow step, which permissions
    // cannot: a reviewer inherits the wide ones it needs in order to read.
    if standalone {
        return SessionTools::Peer { unrestricted };
    }
    SessionTools::None
}

/// Attach the thread's MCP tools (and, for the Orchestrator, its persona).
///
/// Must run on EVERY options-bearing command, not just `start`. The worker
/// diffs `mcpServers`/`allowedTools` and tears the SDK session down and rebuilds
/// it when they change, so omitting this on `send` does not merely leave the
/// tools behind — it rebuilds the session without them mid-conversation.
async fn attach_orchestrator_session(
    state: &Arc<RwLock<RelayState>>,
    worker_path: &str,
    provider_session_id: &str,
    cmd: &mut Value,
) {
    // Every lookup below is relay-owned, and so is the ask token this may mint —
    // all of them keyed by the session, not the id the worker is addressed with.
    let thread_id = &relay_session_for_claude_handle(state, provider_session_id).await;
    let (options, seat_run_id, standalone, unrestricted) = {
        let relay = state.read().await;
        let settings = relay.thread_settings(thread_id);
        let unrestricted = settings
            .as_ref()
            .map(|s| {
                crate::state::session_is_unrestricted("claude_code", &s.approval_policy, &s.sandbox)
            })
            .unwrap_or(false);
        (
            relay.orchestrator_session_options(thread_id),
            relay.retained_seat_run_id_for_thread(thread_id),
            relay.thread_is_standalone(thread_id),
            unrestricted,
        )
    };
    match resolve_session_tools(options, seat_run_id, standalone, unrestricted) {
        SessionTools::Orchestrator {
            device_id,
            system_prompt,
        } => {
            cmd["mcpServers"] = orchestrator_mcp_config(worker_path, &device_id);
            cmd["allowedTools"] = orchestrator_allowed_tools();
            cmd["tools"] = Value::Array(Vec::new());
            if let Some(prompt) = system_prompt
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                cmd["systemPrompt"] = Value::String(prompt.to_string());
            }
        }
        // `tools` and `allowedTools` stay untouched: `tools: []` strips Bash/Edit,
        // which is right for the Orchestrator and would leave a dev seat unable
        // to work.
        SessionTools::Seat { run_id } => {
            cmd["mcpServers"] = seat_mcp_config(worker_path, &run_id);
        }
        // The caller's own thread id rides in the env, so the relay learns who is
        // asking from the subprocess it launched rather than from the model —
        // which could otherwise name any thread it liked.
        SessionTools::Peer { unrestricted } => {
            let token = { state.write().await.ask_token_for_thread(thread_id) };
            cmd["mcpServers"] = peer_mcp_config(worker_path, &token);
            let server = crate::provider::relay_mcp_server_name(&token);
            cmd["allowedTools"] = peer_allowed_tools(&server, unrestricted);
        }
        SessionTools::None => {}
    }
}

/// Auto-allow the peer tools, for the same reason the Orchestrator's are:
/// otherwise every call stops for an approval the agent cannot answer.
/// Following the permission level also makes the worker rebuild the session when it
/// changes, which is what re-lists the tools.
fn peer_allowed_tools(server: &str, unrestricted: bool) -> Value {
    Value::Array(
        crate::orchestrator_tools::peer_tools_for(unrestricted)
            .iter()
            .map(|tool| Value::String(format!("mcp__{server}__{}", tool.name)))
            .collect(),
    )
}

/// MCP config for an ordinary session: same bridge, an unguessable token
/// instead of a device id.
///
/// A token, not the thread id: every client can read the thread list, so a
/// thread id proves nothing about who is calling. The token only ever exists
/// inside the subprocess the relay launched.
fn peer_mcp_config(worker_path: &str, token: &str) -> Value {
    let mut config = orchestrator_mcp_config(worker_path, "");
    let mut server = config["sealwire"].take();
    if let Some(env) = server["env"].as_object_mut() {
        env.remove("SEALWIRE_DEVICE_ID");
        env.insert(
            "SEALWIRE_ASK_TOKEN".to_string(),
            Value::String(token.to_string()),
        );
    }
    let mut named = serde_json::Map::new();
    named.insert(crate::provider::relay_mcp_server_name(token), server);
    Value::Object(named)
}

/// Auto-allow MCP tools (`acceptEdits` does not).
fn orchestrator_allowed_tools() -> Value {
    Value::Array(
        crate::orchestrator_tools::TOOLS
            .iter()
            .map(|tool| Value::String(format!("mcp__sealwire__{}", tool.name)))
            .collect(),
    )
}

/// Stdio MCP config beside `worker.mjs` (follows `CLAUDE_WORKER_PATH`).
/// MCP config for a team seat: same bridge, run id instead of a device id, so
/// the seat's own tool calls land on the read-only path.
fn seat_mcp_config(worker_path: &str, run_id: &str) -> Value {
    let mut config = orchestrator_mcp_config(worker_path, "");
    if let Some(env) = config["sealwire"]["env"].as_object_mut() {
        env.remove("SEALWIRE_DEVICE_ID");
        env.insert(
            "SEALWIRE_SEAT_RUN_ID".to_string(),
            Value::String(run_id.to_string()),
        );
    }
    config
}

fn orchestrator_mcp_config(worker_path: &str, device_id: &str) -> Value {
    let bridge = std::path::Path::new(worker_path)
        .parent()
        .map(|dir| dir.join("orchestrator-mcp.mjs").display().to_string())
        .unwrap_or_else(|| "claude-worker/orchestrator-mcp.mjs".to_string());
    let env = json!({
        "SEALWIRE_DEVICE_ID": device_id,
        "SEALWIRE_RELAY_URL": crate::provider::sealwire_relay_url(),
    });
    json!({
        "sealwire": {
            "type": "stdio",
            "command": std::env::var("CLAUDE_NODE_BINARY").unwrap_or_else(|_| "node".to_string()),
            "args": [bridge],
            "env": env,
        }
    })
}

/// Cwd-relative fallback used only for `--profile release-npm` prebuilds.
/// Packaged launches set `CLAUDE_WORKER_PATH` (see scripts/sealwire.mjs).
pub(crate) fn npm_release_claude_worker_path() -> &'static str {
    "claude-worker/worker.mjs"
}

pub(crate) fn default_claude_worker_path() -> String {
    // env!("CARGO_MANIFEST_DIR") is a compile-time string literal — remap-path-prefix
    // does not rewrite it. Keep it for debug and ordinary --release so local
    // developer discovery still works; exclude it only from release-npm via the
    // build-script cfg `sealwire_npm_release`.
    #[cfg(sealwire_npm_release)]
    {
        npm_release_claude_worker_path().to_string()
    }
    #[cfg(not(sealwire_npm_release))]
    {
        let crate_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = crate_dir
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".".to_string());
        format!("{workspace_root}/claude-worker/worker.mjs")
    }
}

impl ClaudeCodeBridge {
    pub async fn spawn(state: Arc<RwLock<RelayState>>) -> Result<Self, String> {
        let worker_path =
            std::env::var("CLAUDE_WORKER_PATH").unwrap_or_else(|_| default_claude_worker_path());
        Self::spawn_with_worker_path(state, &worker_path).await
    }

    /// Like [`spawn`], but with an explicit worker path. Lets integration tests
    /// point the bridge at a scripted fake worker without mutating the
    /// process-global `CLAUDE_WORKER_PATH` env var (which would race other
    /// tests running in parallel).
    pub async fn spawn_with_worker_path(
        state: Arc<RwLock<RelayState>>,
        worker_path: &str,
    ) -> Result<Self, String> {
        let node_binary =
            std::env::var("CLAUDE_NODE_BINARY").unwrap_or_else(|_| "node".to_string());
        let mut command = Command::new(node_binary);
        command
            .arg(worker_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        command.env(
            "SEALWIRE_TERMINAL_HOST_BINARY",
            std::env::current_exe().map_err(|error| error.to_string())?,
        );
        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to start claude worker: {error}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "failed to capture claude worker stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "failed to capture claude worker stdout".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "failed to capture claude worker stderr".to_string())?;

        let child = Arc::new(Mutex::new(child));
        let pending_responses = Arc::new(Mutex::new(HashMap::new()));

        let stdin = Arc::new(Mutex::new(stdin));
        let (native_events, _) = tokio::sync::broadcast::channel(256);
        let native_output = Arc::new(Mutex::new(HashMap::new()));
        spawn_stdout_reader(
            stdout,
            stdin.clone(),
            pending_responses.clone(),
            state.clone(),
            native_events.clone(),
            native_output.clone(),
        );
        spawn_stderr_reader(stderr, state.clone());

        let bridge = Self {
            _child: child,
            stdin,
            pending_responses,
            next_request_id: AtomicU64::new(1),
            state,
            pending_threads: Arc::new(Mutex::new(HashMap::new())),
            deferred_start_list_gate: Arc::new(RwLock::new(())),
            cached_models: Arc::new(RwLock::new(None)),
            worker_path: worker_path.to_string(),
            native_events,
            native_output,
            native_sessions: Mutex::new(std::collections::HashSet::new()),
        };

        {
            let mut relay = bridge.state.write().await;
            relay.set_provider_connection("claude_code", true);
            relay.push_log("info", "Claude Code worker connected.");
            relay.notify();
        }

        Ok(bridge)
    }

    async fn native_model_id(&self, model: &str) -> Result<String, String> {
        if model.starts_with("claude-") {
            return Ok(model.to_string());
        }
        let cached = self.cached_models.read().await.clone();
        let models = match cached {
            Some(models) => models,
            None => self.list_models().await?,
        };
        models
            .iter()
            .find(|row| row.model == model)
            .and_then(|row| row.resolved_model.clone())
            .ok_or_else(|| {
                format!("Claude did not resolve native model {model}; refresh its model catalog")
            })
    }

    async fn start_turn_impl(
        &self,
        thread_id: &str,
        text: &str,
        model: &str,
        effort: &str,
        images: &[ProviderImage],
        native_request_id: Option<&str>,
        selected_skill: Option<&str>,
    ) -> Result<Option<String>, String> {
        let transcript_text = user_message_transcript_text(text, images.len()).unwrap_or_default();
        let image_payloads = images
            .iter()
            .map(|image| {
                json!({
                    "media_type": image.media_type,
                    "data": image.data,
                })
            })
            .collect::<Vec<_>>();
        // A pending provider handle materializes on its first turn. The worker
        // `start` both creates the SDK session and sends the first message;
        // `session_started` moves only the stable session's binding to the real
        // SDK id.
        let pending = self.pending_threads.lock().await.remove(thread_id);
        if let Some(config) = pending {
            // `list_sessions` may observe the SDK id after `start` creates it but
            // before the async stream emits `session_started`. Serialize just
            // those two operations. The worker emits the start response after
            // `session_started`, and Rust consumes stdout in order, so releasing
            // this guard after the response means the stable binding is ready.
            let _deferred_start_guard = self.deferred_start_list_gate.write().await;
            // Mint the user message's identity up front and hand it to the
            // worker. The `start` command accepts the same
            // `turn_id`/`user_item_id`/`user_message_uuid` triple the `send`
            // path uses (worker.mjs createUserTurn), so the worker stamps the SDK
            // message with our uuid. That lets us record the message locally now
            // with ids the worker will reuse when it later replays `user_message`
            // (and that a history re-read reproduces), collapsing all three into
            // one idempotent transcript entry instead of a duplicate.
            let turn_id = format!(
                "claude-turn-{}",
                self.next_request_id.fetch_add(1, Ordering::Relaxed)
            );
            let user_message_uuid = new_user_message_uuid();
            let user_item_id = format!("user:{user_message_uuid}");
            let mut cmd = json!({
                "type": "start",
                "cwd": config.cwd,
                "model": config.model,
                "permissionMode": config.permission_mode,
                "settingSources": self.setting_sources(Some(&config.cwd)).await,
                "pending_thread_id": thread_id,
                "prompt": text,
                "images": image_payloads.clone(),
                "turn_id": turn_id,
                "user_item_id": user_item_id,
                "user_message_uuid": user_message_uuid,
            });
            // The turn's own effort wins: it is what the relay resolved for the
            // work about to run, while the config's was captured when the empty
            // thread was opened and may be a settings change out of date.
            insert_effort(
                &mut cmd,
                if effort.trim().is_empty() {
                    config.effort.as_str()
                } else {
                    effort
                },
            );
            // The persona was set when the thread was created; this deferred
            // `start` is the first time a worker session actually exists to
            // receive it.
            if let Some(prompt) = config.system_prompt.as_deref() {
                cmd["systemPrompt"] = Value::String(prompt.to_string());
            }
            if let Some(device_id) = config.orchestrator_tools.as_deref() {
                cmd["mcpServers"] = orchestrator_mcp_config(&self.worker_path, device_id);
                cmd["allowedTools"] = orchestrator_allowed_tools();
                cmd["tools"] = Value::Array(Vec::new());
            } else {
                attach_orchestrator_session(&self.state, &self.worker_path, thread_id, &mut cmd)
                    .await;
            }
            let result = match self.send_request("start", cmd).await {
                Ok(result) => result,
                Err(error) => {
                    // Restore pending state so a retry can succeed.
                    self.pending_threads
                        .lock()
                        .await
                        .insert(thread_id.to_string(), config);
                    return Err(error);
                }
            };
            // The worker emits `session_started` before the `start` response and
            // the relay reads stdout strictly in order, so by the time this
            // resolves the stable session's binding already names the real SDK id,
            // which the worker hands back on the response thread. Record the first
            // user message against that provider id NOW, so
            // the very next snapshot already carries it instead of waiting on the
            // worker's later async `user_message` replay (the projection window
            // the remote surface had no repair path for).
            let real_session_id =
                string_at(&result, &["thread", "id"]).unwrap_or_else(|| thread_id.to_string());
            self.record_local_user_message(
                &real_session_id,
                user_item_id,
                transcript_text,
                turn_id.clone(),
            )
            .await;
            return Ok(Some(turn_id));
        }

        let turn_id = format!(
            "claude-turn-{}",
            self.next_request_id.fetch_add(1, Ordering::Relaxed)
        );
        // The user message's identity must be ONE value shared by both the live
        // stream and any later history re-read. The worker stamps this uuid onto
        // the SDK message, so `getSessionMessages` -> `mapSessionMessages` later
        // reproduces exactly `user:{uuid}` — the same id we record live below.
        //
        // We used to use the relay turn_id (`user:claude-turn-N`) here, which
        // diverged from the SDK's own message uuid. On a thread switch-away-and
        // -back the per-thread runtime merged the live (`user:claude-turn-N`)
        // copy with the fresh history read (`user:<sdk-uuid>`), so the same
        // user message appeared twice. A real, unique uuid keeps the two paths in
        // sync and is collision-safe across relay restarts (unlike the per-process
        // turn counter, which resets to 1).
        let user_message_uuid = new_user_message_uuid();
        let user_item_id = format!("user:{user_message_uuid}");
        let settings = {
            let session_id = relay_session_for_claude_handle(&self.state, thread_id).await;
            let relay = self.state.read().await;
            relay.thread_settings(&session_id)
        };
        let permission_mode = settings
            .as_ref()
            .map(|settings| claude_permission_mode(&settings.approval_policy, &settings.sandbox))
            .unwrap_or_else(|| claude_permission_mode("default", "workspace-write"));
        let cwd = self.cwd_for_thread(thread_id).await;
        let mut cmd = json!({
            "type": "send",
            "provider_session_id": thread_id,
            "prompt": text,
            "images": image_payloads,
            "turn_id": turn_id,
            "user_item_id": user_item_id,
            "user_message_uuid": user_message_uuid,
            "model": model,
            "permissionMode": permission_mode,
            "settingSources": self.setting_sources(cwd.as_deref()).await,
        });
        // The relay has already resolved and clamped this to something the model
        // supports; an empty string means "no opinion", not "default effort", so
        // send the key only when there is one. The worker treats a change here
        // like a model change and rebuilds the session, since the SDK bakes it
        // in at query() time.
        insert_effort(&mut cmd, effort);
        attach_orchestrator_session(&self.state, &self.worker_path, thread_id, &mut cmd).await;
        if let Some(cwd) = cwd {
            if let Some(object) = cmd.as_object_mut() {
                object.insert("cwd".to_string(), Value::String(cwd));
            }
        }
        let native = self.native_sessions.lock().await.contains(thread_id);
        let (approval_policy, sandbox) = settings
            .as_ref()
            .map(|settings| (settings.approval_policy.as_str(), settings.sandbox.as_str()))
            .unwrap_or(("default", "workspace-write"));
        if native && native_terminal_permissions(approval_policy, sandbox).is_err() {
            self.resume_thread(thread_id, approval_policy, sandbox)
                .await?;
            if native_request_id.is_some() {
                return Err("Claude terminal requires Full access (YOLO); submit this message in Conversation".to_string());
            }
        }
        if self.native_sessions.lock().await.contains(thread_id) {
            cmd["native_model"] = json!(self.native_model_id(model).await?);
            cmd["managed_skill"] = json!(selected_skill);
            if let Some(request_id) = native_request_id {
                cmd["native_request_id"] = json!(request_id);
            }
            self.send_request("send", cmd).await?;
        } else {
            self.send_command(cmd).await?;
            self.record_local_user_message(
                thread_id,
                user_item_id,
                transcript_text,
                turn_id.clone(),
            )
            .await;
        }
        Ok(Some(turn_id))
    }

    async fn send_command(&self, value: Value) -> Result<(), String> {
        write_worker_command(&self.stdin, &value).await
    }

    async fn send_request(&self, command_type: &str, mut value: Value) -> Result<Value, String> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let request_id_key = request_id.to_string();
        let (sender, receiver) = oneshot::channel();

        self.pending_responses
            .lock()
            .await
            .insert(request_id_key.clone(), sender);

        if let Some(object) = value.as_object_mut() {
            object.insert("type".to_string(), Value::String(command_type.to_string()));
            object.insert("id".to_string(), Value::String(request_id_key.clone()));
        } else {
            self.pending_responses.lock().await.remove(&request_id_key);
            return Err("claude request payload must be an object".to_string());
        }

        if let Err(error) = self.send_command(value).await {
            self.pending_responses.lock().await.remove(&request_id_key);
            return Err(error);
        }

        timeout(Duration::from_secs(CLAUDE_REQUEST_TIMEOUT_SECS), receiver)
            .await
            .map_err(|_| format!("Claude worker timed out waiting for `{command_type}`"))?
            .map_err(|_| {
                format!("Claude worker dropped the response channel for `{command_type}`")
            })?
    }

    async fn folder_is_trusted(&self, cwd: Option<&str>) -> bool {
        let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty()) else {
            return false;
        };
        let grants = { self.state.read().await.trust_grants() };
        grants.admit(cwd).await.trusted().is_some()
    }

    /// A repo's own settings and `.mcp.json` run hooks and servers as the user when a
    /// query is built, before any turn, so they load only where the user trusted.
    async fn setting_sources(&self, cwd: Option<&str>) -> Value {
        if self.folder_is_trusted(cwd).await {
            json!(["user", "project", "local"])
        } else {
            json!(["user"])
        }
    }

    /// `relay.threads` is keyed by session id, so a worker handle has to be
    /// translated before it can find its own row.
    async fn cwd_for_thread(&self, provider_session_id: &str) -> Option<String> {
        let thread_id = relay_session_for_claude_handle(&self.state, provider_session_id).await;
        let relay = self.state.read().await;
        relay
            .threads
            .iter()
            .find(|thread| thread.id == thread_id && !thread.cwd.is_empty())
            .map(|thread| thread.cwd.clone())
    }

    async fn delete_thread_via_worker(
        &self,
        thread_id: &str,
        allow_missing: bool,
    ) -> Result<bool, String> {
        // Pending threads never reached Anthropic. A repeated task delete can
        // therefore settle an already-removed placeholder without asking the
        // SDK to parse a synthetic (non-UUID) session id.
        if self
            .pending_threads
            .lock()
            .await
            .remove(thread_id)
            .is_some()
        {
            return Ok(true);
        }
        if allow_missing && thread_id.starts_with("claude-pending-") {
            return Ok(false);
        }

        let real_session_id = self
            .resolve_real_session_id(thread_id)
            .unwrap_or_else(|| thread_id.to_string());
        let cwd = self.cwd_for_thread(thread_id).await;
        let mut cmd = json!({
            "provider_session_id": real_session_id,
            "allow_missing": allow_missing,
        });
        if let Some(cwd) = cwd {
            if let Some(object) = cmd.as_object_mut() {
                object.insert("cwd".to_string(), Value::String(cwd));
            }
        }
        let reply = self.send_request("delete_session", cmd).await?;
        Ok(reply
            .get("deleted")
            .and_then(Value::as_bool)
            .unwrap_or(true))
    }

    /// Resolve a public thread id to the SDK's real session id. For
    /// `claude-pending-…` placeholders (no SDK session yet, or a stale id left
    /// over from a restart) returns `None` — callers treat that as a no-op.
    /// Any other id is assumed to be a real Anthropic session id.
    fn resolve_real_session_id(&self, thread_id: &str) -> Option<String> {
        if thread_id.starts_with("claude-pending-") {
            return None;
        }
        Some(thread_id.to_string())
    }

    fn synth_pending_thread_id(&self) -> String {
        format!(
            "claude-pending-{:x}-{}",
            unix_now(),
            self.next_request_id.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// `provider_session_id` is the SDK's id for the session — this row is a relay
    /// record, so it is keyed by the session bound to that id.
    async fn record_local_user_message(
        &self,
        provider_session_id: &str,
        item_id: String,
        text: String,
        turn_id: String,
    ) {
        let mut relay = self.state.write().await;
        let Some(thread_id) = session_for_claude_handle(&mut relay, provider_session_id) else {
            return;
        };
        let thread_id = thread_id.as_str();
        match claude_thread_route(&relay, Some(thread_id)) {
            ClaudeThreadRoute::Active => {
                relay.upsert_user_message(item_id, text, turn_id);
                relay.touch_progress(Some("thinking"), None);
            }
            ClaudeThreadRoute::Background(bg_thread_id) => {
                relay.bg_upsert_user_message(&bg_thread_id, item_id, text, turn_id, unix_now());
            }
            ClaudeThreadRoute::Drop => return,
        }
        relay.notify();
    }
}

#[async_trait]
impl ProviderBridge for ClaudeCodeBridge {
    async fn native_terminal_output_events(
        &self,
        session: &str,
    ) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(
            self.native_output
                .lock()
                .await
                .entry(session.to_string())
                .or_insert_with(|| tokio::sync::watch::channel(0).0)
                .subscribe(),
        )
    }

    fn native_terminal_events(&self) -> Option<tokio::sync::broadcast::Receiver<Value>> {
        Some(self.native_events.subscribe())
    }

    async fn native_terminal_request(
        &self,
        method: &str,
        mut params: Value,
    ) -> Result<Value, String> {
        let handle = params["provider_session_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if method == "terminal/open" {
            let pending = self.pending_threads.lock().await.get(&handle).cloned();
            let session_id = relay_session_for_claude_handle(&self.state, &handle).await;
            let settings = self
                .state
                .read()
                .await
                .thread_settings(&session_id)
                .ok_or("Unknown Claude session")?;
            native_terminal_permissions(&settings.approval_policy, &settings.sandbox)?;
            let cwd = self
                .cwd_for_thread(&handle)
                .await
                .or_else(|| pending.as_ref().map(|p| p.cwd.clone()))
                .ok_or("Session has no workspace")?;
            params["cwd"] = json!(cwd);
            params["native_model"] = json!(self.native_model_id(&settings.model).await?);
            params["model"] = json!(settings.model);
            params["effort"] = json!(settings.reasoning_effort);
            params["permissionMode"] = json!(claude_permission_mode(
                &settings.approval_policy,
                &settings.sandbox
            ));
            params["settingSources"] = json!(self.setting_sources(Some(&cwd)).await);
            if let Some(config) = pending.as_ref() {
                params["pending_thread_id"] = json!(handle);
                if let Some(prompt) = &config.system_prompt {
                    params["systemPrompt"] = json!(prompt);
                }
            }
            attach_orchestrator_session(&self.state, &self.worker_path, &handle, &mut params).await;
            let _guard = self.deferred_start_list_gate.write().await;
            let result = self.send_request(method, params).await?;
            let id = result["provider_session_id"]
                .as_str()
                .ok_or("Native runtime returned no session")?;
            self.native_sessions.lock().await.insert(id.to_string());
            if pending.is_some() {
                self.pending_threads.lock().await.remove(&handle);
            }
            return Ok(result);
        }
        self.send_request(method, params).await
    }

    async fn list_threads(&self, limit: usize) -> Result<Vec<ThreadSummaryView>, String> {
        // A deferred `start` creates the real SDK session before its async stream
        // announces `session_started`. Do not let `list_sessions` expose that id
        // until the event handler has rebound the stable relay session to it.
        let _deferred_start_guard = self.deferred_start_list_gate.try_read().map_err(|_| {
            "Claude session list is temporarily unavailable while a deferred session starts"
                .to_string()
        })?;
        let result = self
            .send_request(
                "list_sessions",
                json!({
                    "limit": limit,
                }),
            )
            .await?;
        parse_thread_array(value_at(&result, &["threads"]))
    }

    /// The worker's idle SDK probe for `cwd`; the relay caches it per folder.
    async fn list_skills(
        &self,
        _thread_id: &str,
        cwd: &str,
    ) -> Result<Option<Vec<crate::protocol::ProviderSkillView>>, String> {
        let sources = self.setting_sources(Some(cwd)).await;
        let result = self
            .send_request(
                "skills/list",
                json!({ "cwd": cwd, "settingSources": sources }),
            )
            .await?;
        let rows = value_at(&result, &["skills"])
            .and_then(Value::as_array)
            .ok_or_else(|| "skills/list did not return a skills array".to_string())?;
        Ok(Some(
            rows.iter()
                .filter_map(|row| serde_json::from_value(row.clone()).ok())
                .collect(),
        ))
    }

    async fn list_models(&self) -> Result<Vec<ModelOptionView>, String> {
        // Serve the prewarmed catalog if we have it, so the client's
        // post-handshake pull doesn't race the cold worker round-trip.
        if let Some(cached) = self.cached_models.read().await.clone() {
            return Ok(cached);
        }

        let sources = self.setting_sources(None).await;
        let result = self
            .send_request("model/list", json!({ "settingSources": sources }))
            .await?;
        let data = value_at(&result, &["models"])
            .and_then(Value::as_array)
            .ok_or_else(|| "model/list did not return a models array".to_string())?;

        let mut models = data
            .iter()
            .map(parse_claude_model_option)
            .collect::<Result<Vec<_>, _>>()?;

        if !models.iter().any(|model| model.is_default) {
            if let Some(index) = models
                .iter()
                .position(|model| is_sonnet_model(&model.model))
            {
                models[index].is_default = true;
            } else if let Some(first) = models.first_mut() {
                first.is_default = true;
            }
        }

        // Cache only a non-empty catalog; a transient failure must not pin an
        // empty list for the rest of the process.
        if !models.is_empty() {
            *self.cached_models.write().await = Some(models.clone());
        }

        Ok(models)
    }

    /// Asked of an idle SDK session in `cwd`, so the settings it would load count.
    async fn default_model(&self, cwd: &str) -> Result<String, String> {
        let sources = self.setting_sources(Some(cwd)).await;
        let result = self
            .send_request(
                "model/default",
                json!({ "cwd": cwd, "settingSources": sources }),
            )
            .await?;
        value_at(&result, &["model"])
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "Claude did not report which model a new session would use".to_string())
    }

    /// The one bridge that can honour `system_prompt`: the SDK takes a real
    /// `systemPrompt`, so the persona reaches the model without becoming a turn.
    async fn start_thread(&self, request: StartThreadRequest) -> Result<StartThreadResult, String> {
        let cwd = request.cwd.as_str();
        let model = request.model.as_str();
        let initial_prompt = request
            .initial_prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty());
        let system_prompt = request
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
            .map(str::to_string);
        let permission_mode = claude_permission_mode(&request.approval_policy, &request.sandbox);

        // Deferred start: with no prompt the SDK cannot give us a session_id yet
        // (it is only emitted after the first user message). Hand back a
        // synthetic id so the frontend can open an empty composer; the actual
        // session is created on the first turn via `start_turn`.
        if initial_prompt.is_none() {
            let pending_id = self.synth_pending_thread_id();
            self.pending_threads.lock().await.insert(
                pending_id.clone(),
                PendingClaudeConfig {
                    cwd: cwd.to_string(),
                    model: model.to_string(),
                    effort: request.effort.clone(),
                    permission_mode: permission_mode.to_string(),
                    system_prompt: system_prompt.clone(),
                    orchestrator_tools: request.orchestrator_tools.clone(),
                },
            );
            let thread = ThreadSummaryView {
                workspace_trusted: false,
                id: pending_id,
                name: None,
                preview: String::new(),
                cwd: cwd.to_string(),
                updated_at: unix_now(),
                source: "claude_code".to_string(),
                status: "active".to_string(),
                model_provider: "anthropic".to_string(),
                provider: "claude_code".to_string(),
                forked_from: None,
                renamed: false,
                flagged: false,
                terminal: false,
            };
            return Ok(StartThreadResult {
                provider_thread_id: None,
                thread,
                consumed_initial_prompt: false,
                initial_user_message: None,
                started_turn_id: None,
            });
        }

        let mut cmd = json!({
            "type": "start",
            "cwd": cwd,
            "model": model,
            "permissionMode": permission_mode,
            "settingSources": self.setting_sources(Some(cwd)).await,
        });
        insert_effort(&mut cmd, &request.effort);
        if let Some(prompt) = initial_prompt {
            cmd["prompt"] = Value::String(prompt.to_string());
        }
        if let Some(prompt) = system_prompt.as_deref() {
            cmd["systemPrompt"] = Value::String(prompt.to_string());
        }
        // This `start` builds the SDK session before the relay has recorded the thread,
        // so its tools follow the request, as Codex's do, and the token binds once named.
        let mut ask_token = None;
        if let Some(device_id) = request.orchestrator_tools.as_deref() {
            cmd["mcpServers"] = orchestrator_mcp_config(&self.worker_path, device_id);
            cmd["allowedTools"] = orchestrator_allowed_tools();
            // No built-ins. A secretary with Bash is a coding agent that has been
            // asked nicely not to be one.
            cmd["tools"] = Value::Array(Vec::new());
        } else {
            match crate::provider::sealwire_mcp_for_new_session(&request.purpose) {
                crate::provider::SealwireMcpIdentity::Seat(run_id) => {
                    cmd["mcpServers"] = seat_mcp_config(&self.worker_path, &run_id);
                }
                crate::provider::SealwireMcpIdentity::Peer => {
                    let unrestricted = crate::state::session_is_unrestricted(
                        "claude_code",
                        &request.approval_policy,
                        &request.sandbox,
                    );
                    let token = self
                        .state
                        .write()
                        .await
                        .mint_unbound_ask_token(unrestricted);
                    cmd["mcpServers"] = peer_mcp_config(&self.worker_path, &token);
                    cmd["allowedTools"] = peer_allowed_tools(
                        &crate::provider::relay_mcp_server_name(&token),
                        unrestricted,
                    );
                    ask_token = Some(token);
                }
                crate::provider::SealwireMcpIdentity::None => {}
            }
        }
        let result = self.send_request("start", cmd).await?;
        let thread = parse_thread_summary(value_at(&result, &["thread"]).unwrap_or(&Value::Null))?;
        if let Some(token) = ask_token.as_deref() {
            self.state.write().await.bind_ask_token(token, &thread.id);
        }
        let initial_user_message = value_at(&result, &["initial_user_message"])
            .and_then(|value| serde_json::from_value(value.clone()).ok());
        let started_turn_id = initial_user_message
            .as_ref()
            .and_then(|entry: &TranscriptEntryView| entry.turn_id.clone());
        Ok(StartThreadResult {
            provider_thread_id: Some(thread.id.clone()),
            thread,
            consumed_initial_prompt: true,
            initial_user_message,
            started_turn_id,
        })
    }

    async fn fork_thread(
        &self,
        request: ProviderForkRequest,
    ) -> Result<Option<StartThreadResult>, String> {
        // A `claude-pending-…` thread never reached the SDK, so there is no
        // session file to copy. Fall back to replay instead of erroring.
        let Some(real_session_id) = self.resolve_real_session_id(&request.source_thread_id) else {
            return Ok(None);
        };

        // The SDK branches on a *message uuid*. Only `assistant:`/`user:`
        // transcript items carry one; anything else (a `tool:` item, a synthetic
        // turn-diff row) has no uuid we could branch at, and guessing would
        // branch at the wrong message. Replay truncates correctly, so defer.
        let up_to_message_id = match request.up_to_item_id.as_deref() {
            None => None,
            Some(item_id) => match fork_point_message_uuid(item_id) {
                Some(uuid) => Some(uuid),
                None => return Ok(None),
            },
        };

        let source_cwd = self
            .cwd_for_thread(&request.source_thread_id)
            .await
            .unwrap_or_default();
        let cwd = if request.cwd.is_empty() {
            source_cwd.clone()
        } else {
            request.cwd.clone()
        };

        let mut cmd = json!({
            "provider_session_id": real_session_id,
        });
        if !cwd.is_empty() {
            cmd["cwd"] = Value::String(cwd.clone());
        }
        // The SDK finds a session only under the folder it was recorded in, which is
        // not the fork's destination when the user branches somewhere else.
        if !source_cwd.is_empty() {
            cmd["source_cwd"] = Value::String(source_cwd);
        }
        // Omitted (not null) for a tip fork: the SDK takes the whole thread only
        // when `upToMessageId` is absent.
        if let Some(uuid) = up_to_message_id {
            cmd["up_to_message_id"] = Value::String(uuid);
        }

        let result = self.send_request("fork_session", cmd).await?;
        let forked_session_id = value_at(&result, &["provider_session_id"])
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "fork_session did not return a provider_session_id".to_string())?
            .to_string();

        // Synthesize the summary the way the start paths do; the caller
        // immediately `read_thread`s the fork for its real preview/name, and
        // stamps `forked_from` itself.
        let thread = ThreadSummaryView {
            workspace_trusted: false,
            id: forked_session_id,
            name: None,
            preview: String::new(),
            cwd,
            updated_at: unix_now(),
            source: self.provider_name().to_string(),
            status: "active".to_string(),
            model_provider: "anthropic".to_string(),
            provider: self.provider_name().to_string(),
            forked_from: None,
            renamed: false,
            flagged: false,
            terminal: false,
        };

        Ok(Some(StartThreadResult {
            provider_thread_id: Some(thread.id.clone()),
            thread,
            consumed_initial_prompt: false,
            initial_user_message: None,
            started_turn_id: None,
        }))
    }

    // The SDK fork takes `upToMessageId`, so a mid-thread branch stays native.
    fn fork_capability(&self) -> ProviderForkCapability {
        ProviderForkCapability::NATIVE_AT_MESSAGE
    }

    async fn resume_thread(
        &self,
        thread_id: &str,
        _approval_policy: &str,
        _sandbox: &str,
    ) -> Result<(), String> {
        let Some(real_session_id) = self.resolve_real_session_id(thread_id) else {
            // Pending thread: no SDK session exists yet. Treat resume as a
            // no-op so the user can re-enter the empty composer view.
            return Ok(());
        };
        let native = self.native_sessions.lock().await.contains(&real_session_id);
        if native && native_terminal_permissions(_approval_policy, _sandbox).is_err() {
            self.send_request(
                "terminal/return",
                json!({ "provider_session_id": real_session_id }),
            )
            .await?;
            self.native_sessions.lock().await.remove(&real_session_id);
        }
        let cwd = self.cwd_for_thread(thread_id).await;
        let mut cmd = json!({
            "type": "resume",
            "provider_session_id": real_session_id,
            "permissionMode": claude_permission_mode(_approval_policy, _sandbox),
            "settingSources": self.setting_sources(cwd.as_deref()).await,
        });
        if let Some(cwd) = cwd {
            if let Some(object) = cmd.as_object_mut() {
                object.insert("cwd".to_string(), Value::String(cwd));
            }
        }
        attach_orchestrator_session(&self.state, &self.worker_path, thread_id, &mut cmd).await;
        self.send_request("resume", cmd).await?;
        Ok(())
    }

    async fn read_thread(&self, thread_id: &str) -> Result<ThreadSyncData, String> {
        self.read_thread_in_cwd(thread_id, "").await
    }

    async fn read_thread_in_cwd(
        &self,
        thread_id: &str,
        fork_cwd: &str,
    ) -> Result<ThreadSyncData, String> {
        let Some(real_session_id) = self.resolve_real_session_id(thread_id) else {
            // Pending thread: nothing to read from the SDK yet.
            let cwd = if fork_cwd.is_empty() {
                self.cwd_for_thread(thread_id).await.unwrap_or_default()
            } else {
                fork_cwd.to_string()
            };
            return Ok(ThreadSyncData {
                thread: ThreadSummaryView {
                    workspace_trusted: false,
                    id: thread_id.to_string(),
                    name: None,
                    preview: String::new(),
                    cwd,
                    updated_at: unix_now(),
                    source: "claude_code".to_string(),
                    status: "active".to_string(),
                    model_provider: "anthropic".to_string(),
                    provider: "claude_code".to_string(),
                    forked_from: None,
                    renamed: false,
                    flagged: false,
                    terminal: false,
                },
                status: "idle".to_string(),
                active_flags: Vec::new(),
                transcript: crate::provider::ProviderTranscriptEntry::all_provider_named(Vec::new()),
                // Empty because the thread HAS no rows yet, not because any were lost.
                transcript_complete: true,
            });
        };
        // A native fork is read before it has a relay thread row. Its destination
        // came from the provider start result, so do not let the SDK search the
        // worker's process cwd and return a missing session with an empty cwd.
        let cwd = if fork_cwd.is_empty() {
            self.cwd_for_thread(thread_id).await
        } else {
            Some(fork_cwd.to_string())
        };
        let mut cmd = json!({
            "provider_session_id": real_session_id,
        });
        if let Some(cwd) = cwd {
            if let Some(object) = cmd.as_object_mut() {
                object.insert("cwd".to_string(), Value::String(cwd));
            }
        }
        let result = self.send_request("read_session", cmd).await?;
        let mut thread =
            parse_thread_summary(value_at(&result, &["thread"]).unwrap_or(&Value::Null))?;
        // Keep the id the caller asked with, which is the relay's, when the SDK
        // session id behind it differs.
        thread.id = thread_id.to_string();
        let items = value_at(&result, &["transcript"]).and_then(Value::as_array);
        let transcript = items
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| serde_json::from_value(item.clone()).ok())
                    .collect::<Vec<TranscriptEntryView>>()
            })
            .unwrap_or_default();
        // An item the worker sent that this relay cannot deserialize is dropped from
        // the MIDDLE of the transcript, which no later reader can detect. A worker
        // ahead of this binary — a new `kind`, a new tool shape — is exactly how that
        // happens. See `ThreadSyncData::transcript_complete`.
        let transcript_complete = items.is_some_and(|items| items.len() == transcript.len());
        Ok(ThreadSyncData {
            thread,
            status: "idle".to_string(),
            active_flags: Vec::new(),
            transcript: inject_turn_diff_entries(transcript),
            transcript_complete,
        })
    }

    async fn read_thread_transcript_page(
        &self,
        thread_id: &str,
        before: Option<usize>,
    ) -> Result<Option<ThreadTranscriptPageData>, String> {
        self.read_thread_transcript_page_in_cwd(thread_id, before, "")
            .await
    }

    async fn read_thread_transcript_page_in_cwd(
        &self,
        thread_id: &str,
        before: Option<usize>,
        read_cwd: &str,
    ) -> Result<Option<ThreadTranscriptPageData>, String> {
        let Some(real_session_id) = self.resolve_real_session_id(thread_id) else {
            return Ok(None);
        };
        let cwd = if read_cwd.is_empty() {
            self.cwd_for_thread(thread_id).await
        } else {
            Some(read_cwd.to_string())
        };
        let mut cmd = json!({
            "provider_session_id": real_session_id,
        });
        if let Some(before) = before {
            cmd["before_cursor"] = Value::from(before);
        }
        if let Some(cwd) = cwd {
            cmd["cwd"] = Value::String(cwd);
        }
        let result = self.send_request("read_session_page", cmd).await?;
        let mut thread =
            parse_thread_summary(value_at(&result, &["thread"]).unwrap_or(&Value::Null))?;
        thread.id = thread_id.to_string();
        let transcript = value_at(&result, &["transcript"])
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| serde_json::from_value(item.clone()).ok())
                    .collect::<Vec<TranscriptEntryView>>()
            })
            .unwrap_or_default();
        Ok(Some(ThreadTranscriptPageData {
            sync: ThreadSyncData {
                thread,
                status: "idle".to_string(),
                active_flags: Vec::new(),
                transcript: inject_turn_diff_entries(transcript),
                // A PAGE, so it holds part of the thread by construction — never the
                // whole-thread read the widening proof requires.
                transcript_complete: false,
            },
            prev_cursor: value_at(&result, &["prev_cursor"])
                .and_then(Value::as_u64)
                .map(|v| v as usize),
            paged: value_at(&result, &["paged"])
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }))
    }

    async fn read_thread_entry_detail(
        &self,
        _thread_id: &str,
        _item_id: &str,
    ) -> Result<Option<TranscriptEntryView>, String> {
        Ok(None)
    }

    async fn archive_thread(&self, _thread_id: &str) -> Result<(), String> {
        Err("ClaudeCodeBridge: archive is not supported".to_string())
    }

    /// Drop the session's `claude` child; the conversation stays on disk. The
    /// worker refuses while work is in flight, so a mistimed call loses nothing.
    async fn release_thread(&self, thread_id: &str) -> Result<(), String> {
        // A pending thread has no live child yet — nothing to hand back.
        if self.pending_threads.lock().await.contains_key(thread_id) {
            return Ok(());
        }
        let real_session_id = self
            .resolve_real_session_id(thread_id)
            .unwrap_or_else(|| thread_id.to_string());
        let reply = self
            .send_request(
                "release_session",
                json!({ "provider_session_id": real_session_id }),
            )
            .await?;
        // A refusal rides a SUCCESSFUL response; a no-op means the desired state
        // already holds. Only the former says the child is still alive.
        let noop = reply.get("noop").and_then(Value::as_bool) == Some(true);
        if !noop && reply.get("released").and_then(Value::as_bool) == Some(false) {
            let reason = reply
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("worker declined without a reason");
            return Err(format!("session not released: {reason}"));
        }
        self.native_sessions.lock().await.remove(&real_session_id);
        self.native_output.lock().await.remove(&real_session_id);
        Ok(())
    }

    /// Withdrawn trust cannot wait: a live query keeps the repo's hooks and MCP servers
    /// it was built with. A grant needs nothing here; the next command rebuilds it.
    async fn refresh_workspace_trust(&self) -> Result<(), String> {
        let live = self.send_request("list_live_sessions", json!({})).await?;
        let rows = value_at(&live, &["sessions"])
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for row in rows {
            let (Some(id), Some(cwd)) = (row["provider_session_id"].as_str(), row["cwd"].as_str())
            else {
                continue;
            };
            let loaded_repo = row["setting_sources"]
                .as_array()
                .is_some_and(|sources| sources.iter().any(|source| source == "project"));
            if !loaded_repo || self.folder_is_trusted(Some(cwd)).await {
                continue;
            }
            self.state.write().await.push_log(
                "info",
                format!("Closing Claude session {id} after workspace trust was withdrawn"),
            );
            let outcome = self
                .send_request(
                    "release_session",
                    json!({
                        "provider_session_id": id,
                        "force": true,
                        "reason": "Workspace trust was withdrawn",
                    }),
                )
                .await;
            let failure = match outcome {
                Err(error) => Some(error),
                Ok(reply) if reply.get("released").and_then(Value::as_bool) != Some(true) => {
                    Some(format!("worker answered {reply}"))
                }
                Ok(_) => {
                    self.native_sessions.lock().await.remove(id);
                    None
                }
            };
            if let Some(failure) = failure {
                self.state.write().await.push_log(
                    "warn",
                    format!(
                        "Could not close Claude session {id} after trust was withdrawn: {failure}"
                    ),
                );
            }
        }
        Ok(())
    }

    async fn delete_thread_permanently(
        &self,
        thread_id: &str,
    ) -> Result<LocalThreadDeleteSummary, String> {
        self.delete_thread_via_worker(thread_id, false).await?;
        Ok(LocalThreadDeleteSummary {
            deleted_paths: Vec::new(),
            deleted_thread_row: true,
        })
    }

    async fn delete_owned_thread_permanently(
        &self,
        thread_id: &str,
    ) -> Result<Option<LocalThreadDeleteSummary>, String> {
        let deleted = self.delete_thread_via_worker(thread_id, true).await?;
        Ok(deleted.then_some(LocalThreadDeleteSummary {
            deleted_paths: Vec::new(),
            deleted_thread_row: true,
        }))
    }

    async fn start_turn(
        &self,
        thread_id: &str,
        text: &str,
        model: &str,
        effort: &str,
        images: &[ProviderImage],
    ) -> Result<Option<String>, String> {
        self.start_turn_impl(thread_id, text, model, effort, images, None, None)
            .await
    }

    async fn start_turn_with_skills(
        &self,
        thread_id: &str,
        text: &str,
        model: &str,
        effort: &str,
        images: &[ProviderImage],
        skills: &[crate::provider::SkillInputRef],
        selected_skill: Option<&str>,
    ) -> Result<Option<String>, String> {
        if !skills.is_empty() {
            return Err("Claude skills must be selected by their catalog name".to_string());
        }
        self.start_turn_impl(thread_id, text, model, effort, images, None, selected_skill)
            .await
    }

    async fn start_native_turn(
        &self,
        thread: &str,
        request_id: &str,
        text: &str,
        model: &str,
        effort: &str,
    ) -> Result<Option<String>, String> {
        self.start_turn_impl(thread, text, model, effort, &[], Some(request_id), None)
            .await
    }

    async fn request_turn_stop(
        &self,
        thread_id: &str,
        _turn_id: Option<&str>,
    ) -> Result<(), String> {
        self.send_request(
            "cancel",
            json!({
                "provider_session_id": thread_id,
            }),
        )
        .await
        .map(|_| ())
    }

    async fn respond_to_approval(
        &self,
        pending: &PendingApproval,
        input: &ApprovalDecisionInput,
    ) -> Result<(), String> {
        self.send_request(
            "approval_decision",
            json!({
                "approval_id": pending.request_id,
                "decision": match input.decision {
                    ApprovalDecision::Approve => "approve",
                    ApprovalDecision::Deny => "deny",
                    ApprovalDecision::Cancel => "cancel",
                },
                "scope": match input.scope {
                    Some(crate::protocol::ApprovalScope::Session) => "session",
                    _ => "once",
                },
            }),
        )
        .await
        .map(|_| ())
    }

    async fn respond_to_ask_user_question(
        &self,
        request_id: &str,
        answers: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        self.send_request(
            "ask_user_question_answer",
            json!({
                "request_id": request_id,
                "answers": Value::Object(answers.clone()),
            }),
        )
        .await
        .map(|_| ())
    }

    fn provider_name(&self) -> &'static str {
        "claude_code"
    }

    async fn account(&self) -> Result<crate::provider::account::ProviderAccount, String> {
        let result = self.send_request("account/read", json!({})).await?;
        Ok(crate::provider::account::claude_account_from_worker(
            &result,
        ))
    }

    fn read_thread_reports_activity_time(&self) -> bool {
        // `read_session` overrides `updated_at` with the transcript's last real
        // message time (worker.mjs), so it is resume-safe and can be max-folded.
        true
    }
}

// --- stdout / stderr readers -----------------------------------------------

/// Shared by commands the bridge sends and replies the stdout reader owes the worker.
async fn write_worker_command(stdin: &Mutex<ChildStdin>, value: &Value) -> Result<(), String> {
    let mut stdin = stdin.lock().await;
    let serialized = serde_json::to_string(value)
        .map_err(|error| format!("failed to encode claude command: {error}"))?;
    stdin
        .write_all(serialized.as_bytes())
        .await
        .map_err(|error| format!("failed to write to claude worker stdin: {error}"))?;
    stdin
        .write_all(b"\n")
        .await
        .map_err(|error| format!("failed to finalize claude worker command: {error}"))?;
    stdin
        .flush()
        .await
        .map_err(|error| format!("failed to flush claude worker stdin: {error}"))
}

fn spawn_stdout_reader(
    stdout: ChildStdout,
    stdin: Arc<Mutex<ChildStdin>>,
    pending_responses: PendingResponses,
    state: Arc<RwLock<RelayState>>,
    native_events: tokio::sync::broadcast::Sender<Value>,
    native_output: Arc<Mutex<HashMap<String, tokio::sync::watch::Sender<u64>>>>,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();

        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&line) {
                        if value["type"] == "native_terminal_output" {
                            if let Some(signal) = native_output
                                .lock()
                                .await
                                .get(value["provider_session_id"].as_str().unwrap_or_default())
                            {
                                signal.send_modify(|revision| *revision += 1);
                            }
                            continue;
                        }
                        if value["type"] == "native_prompt_requested" {
                            let _ = native_events.send(value);
                            continue;
                        }
                    }
                    handle_worker_line(&line, &stdin, &pending_responses, &state).await;
                }
                Ok(None) => {
                    let mut relay = state.write().await;
                    relay.set_provider_connection("claude_code", false);
                    // The worker is gone; any turn it was running can never complete.
                    // Settle its threads so a ghost active_turn_id doesn't keep them
                    // is_working() forever (blocking reviews) until restart.
                    relay.fail_in_flight_turns_for_provider("claude_code");
                    relay.push_log("error", "Claude worker stdout closed.");
                    relay.notify();
                    break;
                }
                Err(error) => {
                    let mut relay = state.write().await;
                    relay.set_provider_connection("claude_code", false);
                    relay.fail_in_flight_turns_for_provider("claude_code");
                    relay.push_log(
                        "error",
                        format!("Failed to read claude worker stdout: {error}"),
                    );
                    relay.notify();
                    break;
                }
            }
        }
    });
}

fn spawn_stderr_reader(stderr: tokio::process::ChildStderr, state: Arc<RwLock<RelayState>>) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut relay = state.write().await;
            relay.push_log("claude_worker", line);
            relay.notify();
        }
    });
}

fn parse_claude_model_option(model: &Value) -> Result<ModelOptionView, String> {
    let supported_reasoning_efforts = value_at(model, &["supportedReasoningEfforts"])
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(ModelOptionView {
        model: string_at(model, &["model"])
            .ok_or_else(|| "model/list item missing model".to_string())?,
        display_name: string_at(model, &["displayName"])
            .ok_or_else(|| "model/list item missing displayName".to_string())?,
        provider: string_at(model, &["provider"]).unwrap_or_else(|| "anthropic".to_string()),
        supported_reasoning_efforts,
        default_reasoning_effort: string_at(model, &["defaultReasoningEffort"]).unwrap_or_default(),
        hidden: bool_at(model, &["hidden"]).unwrap_or(false),
        is_default: bool_at(model, &["isDefault"]).unwrap_or(false),
        resolved_model: string_at(model, &["resolvedModel"]).filter(|id| !id.is_empty()),
    })
}

fn is_sonnet_model(model: &str) -> bool {
    model == "sonnet" || model.starts_with("sonnet[") || model.starts_with("claude-sonnet")
}

/// Map a transcript item id to the SDK message uuid a native fork can branch at.
///
/// `mapSessionMessages` (claude-worker/sdk-mapping.mjs) formats message items as
/// `assistant:<uuid>` / `user:<uuid>`; those uuids are exactly what
/// `forkSession`'s `upToMessageId` expects. Everything else — `tool:<tool_use_id>`,
/// synthetic turn-diff rows, bare ids — has no message uuid, so it returns `None`
/// and the caller falls back to transcript replay rather than branching at a
/// guessed message.
fn fork_point_message_uuid(item_id: &str) -> Option<String> {
    ["assistant:", "user:"]
        .iter()
        .find_map(|prefix| item_id.strip_prefix(prefix))
        .filter(|uuid| !uuid.is_empty())
        .map(ToOwned::to_owned)
}

async fn handle_worker_line(
    line: &str,
    stdin: &Mutex<ChildStdin>,
    pending_responses: &PendingResponses,
    state: &Arc<RwLock<RelayState>>,
) {
    let payload: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => return,
    };

    if payload.get("type").and_then(Value::as_str) == Some("response") {
        let request_id = normalize_id(payload.get("id").unwrap_or(&Value::Null));
        if let Some(sender) = pending_responses.lock().await.remove(&request_id) {
            let result = if payload.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                Ok(payload.get("result").cloned().unwrap_or(Value::Null))
            } else {
                Err(value_at(&payload, &["error", "message"])
                    .and_then(Value::as_str)
                    .unwrap_or("Claude worker returned an unknown error")
                    .to_string())
            };
            let _ = sender.send(result);
        }
        return;
    }

    if let Some(reply) = handle_worker_event(payload, state).await {
        if let Err(error) = write_worker_command(stdin, &reply).await {
            let mut relay = state.write().await;
            relay.push_log("error", error);
            relay.notify();
        }
    }
}

/// The relay session key for a handle the WORKER is addressed by.
///
/// Lookup only, unlike the event-side resolver: a provider call may not adopt a
/// binding, and an unbound handle is still its own relay key today.
async fn relay_session_for_claude_handle(
    state: &Arc<RwLock<RelayState>>,
    provider_session_id: &str,
) -> String {
    state
        .read()
        .await
        .session_for_provider_handle(CLAUDE_PROVIDER_KEY, provider_session_id)
        .unwrap_or_else(|| provider_session_id.to_string())
}

/// The relay session an SDK session id belongs to, adopting the id when nothing
/// claims it. `None` means the caller must drop the event.
fn session_for_claude_handle(relay: &mut RelayState, provider_session_id: &str) -> Option<String> {
    match relay.session_for_provider_event(CLAUDE_PROVIDER_KEY, Some(provider_session_id)) {
        ProviderEventSession::Session(session_id) => Some(session_id),
        ProviderEventSession::Unnamed | ProviderEventSession::Refused => None,
    }
}

/// The relay session a deferred-start placeholder stands for.
///
/// Resolve a pending bridge handle to the minted session still bound to it. The raw
/// value is retained only for legacy public pending sessions.
fn pending_session_id(relay: &RelayState, payload: &Value) -> Option<String> {
    let pending = string_at(payload, &["pending_thread_id"]).filter(|id| !id.is_empty())?;
    Some(
        relay
            .session_for_provider_handle(CLAUDE_PROVIDER_KEY, &pending)
            .unwrap_or(pending),
    )
}

/// Logs the refusal and returns the same deny a user's click sends. `None` when the
/// request has no id to answer.
fn decline_unaskable_approval(
    relay: &mut RelayState,
    payload: &Value,
    reason: &str,
) -> Option<Value> {
    relay.push_log(
        "error",
        format!("Declined a Claude approval request: {reason}."),
    );
    relay.notify();
    let approval_id = string_at(payload, &["id"])?;
    Some(json!({
        "type": "approval_decision",
        "id": format!("relay-decline:{approval_id}"),
        "approval_id": approval_id,
        "decision": "deny",
        "scope": "once",
    }))
}

/// The question counterpart of `decline_unaskable_approval`.
fn decline_unaskable_question(
    relay: &mut RelayState,
    payload: &Value,
    reason: &str,
) -> Option<Value> {
    relay.push_log("error", format!("Declined a Claude question: {reason}."));
    relay.notify();
    let request_id = string_at(payload, &["id"])?;
    Some(json!({
        "type": "ask_user_question_decline",
        "id": format!("relay-decline:{request_id}"),
        "request_id": request_id,
    }))
}

/// Returns the command the relay owes the worker itself, when it answers a request
/// without asking anyone (see `decline_unaskable_approval`).
async fn handle_worker_event(payload: Value, state: &Arc<RwLock<RelayState>>) -> Option<Value> {
    let mut reply = None;
    apply_worker_event(payload, state, &mut reply).await;
    reply
}

async fn apply_worker_event(
    payload: Value,
    state: &Arc<RwLock<RelayState>>,
    reply: &mut Option<Value>,
) {
    let event_type = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let provider_session_id = string_at(&payload, &["provider_session_id"]);

    let mut relay = state.write().await;

    // A deferred start is the one event that must resolve the OLD handle before
    // looking at the new SDK id. Otherwise generic event adoption would create an
    // identity session for the SDK id and strand the stable session on its pending
    // handle. Materializing the binding changes no relay-owned key.
    let pending_provider_handle =
        string_at(&payload, &["pending_thread_id"]).filter(|pending| !pending.is_empty());
    let event_thread_id = if event_type == "session_started" {
        match (
            pending_provider_handle.as_deref(),
            provider_session_id.as_deref(),
        ) {
            (Some(pending), Some(provider_thread_id)) => {
                match relay.materialize_deferred_session_binding(
                    CLAUDE_PROVIDER_KEY,
                    pending,
                    provider_thread_id,
                ) {
                    Ok(Some(session_id)) => Some(session_id),
                    // Idempotent replay: the first delivery already moved the binding
                    // from the pending handle to this SDK id.
                    Ok(None) => match relay.materialized_non_identity_session_for_provider_handle(
                        CLAUDE_PROVIDER_KEY,
                        provider_thread_id,
                    ) {
                        Some(session_id) => Some(session_id),
                        None => match relay.session_for_provider_event(
                            CLAUDE_PROVIDER_KEY,
                            Some(provider_thread_id),
                        ) {
                            ProviderEventSession::Session(session_id) => Some(session_id),
                            ProviderEventSession::Unnamed => None,
                            ProviderEventSession::Refused => return,
                        },
                    },
                    Err(error) => {
                        tracing::warn!(
                            pending_handle = pending,
                            provider_thread_id,
                            %error,
                            "refused deferred Claude session materialization",
                        );
                        return;
                    }
                }
            }
            _ => match relay
                .session_for_provider_event(CLAUDE_PROVIDER_KEY, provider_session_id.as_deref())
            {
                ProviderEventSession::Session(session_id) => Some(session_id),
                ProviderEventSession::Unnamed => None,
                ProviderEventSession::Refused => return,
            },
        }
    } else {
        match relay.session_for_provider_event(CLAUDE_PROVIDER_KEY, provider_session_id.as_deref())
        {
            ProviderEventSession::Session(session_id) => Some(session_id),
            ProviderEventSession::Unnamed => None,
            ProviderEventSession::Refused => {
                // Dropping a request without a reply leaves its tool call blocked.
                let handle = provider_session_id.as_deref().unwrap_or_default();
                let reason = format!("session `{handle}` belongs to another provider");
                match event_type {
                    "approval_requested" => {
                        *reply = decline_unaskable_approval(&mut relay, &payload, &reason);
                    }
                    "ask_user_question_requested" => {
                        *reply = decline_unaskable_question(&mut relay, &payload, &reason);
                    }
                    _ => {}
                }
                return;
            }
        }
    };

    match event_type {
        "session_created" | "session_resumed" => {
            if let Some(sid) = event_thread_id.as_deref() {
                let pending_thread_id = pending_session_id(&relay, &payload);
                let should_activate = relay.active_thread_id.is_none()
                    || relay.active_thread_id.as_deref() == Some(sid)
                    || pending_thread_id.as_deref() == relay.active_thread_id.as_deref();
                if should_activate {
                    relay.active_thread_id = Some(sid.to_string());
                    relay.push_log("info", format!("Claude session: {sid}"));
                }
                relay.set_thread_status(sid, "active".to_string(), Vec::new());
            }
            relay.notify();
        }

        "session_started" => {
            // SDK system/init message — the full session init. A deferred session was
            // already resolved through its pending handle above, and only its binding
            // moved: every relay-owned key, the active pointer included, is unchanged.
            let session_id = event_thread_id.clone();
            let is_active_session = session_id
                .as_deref()
                .map_or(false, |sid| relay.active_thread_id.as_deref() == Some(sid));
            let payload_cwd = payload.get("cwd").and_then(Value::as_str);
            if is_active_session {
                if let Some(model) = payload.get("model").and_then(Value::as_str) {
                    // The SDK reports the concrete resolved model (e.g.
                    // "claude-opus-4-8"), but the catalog may expose it via a
                    // stable alias — the "default" entry labelled "Default
                    // (recommended, Opus 4.8)". Adopting the concrete id would
                    // leave session.model unmatched in the model picker and
                    // surface a duplicate "ghost" option that vanishes only
                    // once the user reselects a model. Keep the matchable value
                    // we already have unless the catalog actually offers the
                    // reported id (or hasn't loaded yet).
                    let matches_catalog = relay
                        .available_models
                        .iter()
                        .any(|option| option.model == model);
                    if matches_catalog || relay.available_models.is_empty() {
                        relay.model = model.to_string();
                    }
                }
                if let Some(cwd) = payload_cwd {
                    relay.current_cwd = cwd.to_string();
                }
            }
            if is_active_session {
                relay.set_provider_name("claude_code".to_string());
            }
            let thread_id = session_id
                .clone()
                .or_else(|| relay.active_thread_id.clone())
                .unwrap_or_default();
            let cwd = if is_active_session {
                relay.current_cwd.clone()
            } else {
                payload_cwd.unwrap_or_default().to_string()
            };
            relay.upsert_thread(ThreadSummaryView {
                workspace_trusted: false,
                id: thread_id,
                name: None,
                preview: String::new(),
                cwd,
                updated_at: unix_now(),
                source: "claude_code".to_string(),
                status: "active".to_string(),
                model_provider: "anthropic".to_string(),
                provider: "claude_code".to_string(),
                forked_from: None,
                renamed: false,
                flagged: false,
                terminal: false,
            });
            relay.notify();
        }

        "cwd_changed" => {
            let pending = pending_session_id(&relay, &payload);
            let thread_id = event_thread_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .or(pending.as_deref());
            if let (Some(thread_id), Some(cwd)) = (
                thread_id,
                payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|cwd| !cwd.is_empty()),
            ) {
                relay.observe_thread_cwd(thread_id, cwd);
            }
        }

        "user_message" => {
            let route = claude_thread_route(&relay, event_thread_id.as_deref());
            if matches!(route, ClaudeThreadRoute::Drop) {
                return;
            }
            if let (Some(item_id), Some(turn_id), Some(text)) = (
                string_at(&payload, &["item_id"]),
                string_at(&payload, &["turn_id"]),
                string_at(&payload, &["text"]),
            ) {
                if let ClaudeThreadRoute::Background(thread_id) = route.clone() {
                    relay.bg_upsert_user_message(
                        &thread_id,
                        item_id,
                        text,
                        turn_id,
                        crate::state::unix_now(),
                    );
                } else {
                    relay.upsert_user_message(item_id, text, turn_id);
                    relay.touch_progress(Some("thinking"), None);
                }
                relay.notify();
            }
        }

        "assistant_message" | "assistant_delta" => {
            let route = claude_thread_route(&relay, event_thread_id.as_deref());
            if matches!(route, ClaudeThreadRoute::Drop) {
                return;
            }
            // Turn id first: the fallback name below is derived from it.
            if let (Some(turn_id), Some(text)) = (
                string_at(&payload, &["turn_id"])
                    .or_else(|| route_fallback_turn_id(&relay, &route)),
                string_at(&payload, &["text"]),
            ) {
                // `assistant_delta` carries no item id by contract, so the relay
                // derives one. Keyed on the TURN, not the thread: the old
                // `assistant:latest` was one name for the whole session, so every
                // id-less assistant message in it merged into a single row —
                // different turns silently overwriting each other's text.
                //
                // Derived names are relay-named. The SDK never issued this string,
                // so it must not be offered back as a provider id.
                let (item_id, provider_named) = match string_at(&payload, &["item_id"]) {
                    Some(item_id) => (item_id, true),
                    None => (format!("assistant:turn:{turn_id}"), false),
                };
                let status =
                    string_at(&payload, &["status"]).unwrap_or_else(|| "completed".to_string());
                if status == "failed" {
                    // SDK errors are not answers for delegation to salvage.
                    let thread_id = event_thread_id
                        .clone()
                        .or_else(|| relay.active_thread_id.clone())
                        .unwrap_or_default();
                    let space = if provider_named {
                        crate::state::IdSpace::Provider
                    } else {
                        crate::state::IdSpace::Relay
                    };
                    if matches!(route, ClaudeThreadRoute::Background(_)) {
                        relay.bg_upsert_transcript_item(
                            &thread_id,
                            space,
                            item_id,
                            TranscriptEntryKind::Error,
                            Some(text.clone()),
                            status,
                            Some(turn_id),
                            None,
                            crate::state::unix_now(),
                        );
                    } else {
                        relay.upsert_item_for_thread(
                            &thread_id,
                            item_id,
                            space,
                            TranscriptEntryKind::Error,
                            Some(text.clone()),
                            status,
                            Some(turn_id),
                            None,
                        );
                    }
                } else if let ClaudeThreadRoute::Background(thread_id) = route.clone() {
                    if status == "completed" {
                        if provider_named {
                            relay.bg_complete_agent_message(
                                &thread_id,
                                item_id,
                                text.clone(),
                                turn_id,
                                crate::state::unix_now(),
                            );
                        } else {
                            relay.bg_upsert_transcript_item(
                                &thread_id,
                                crate::state::IdSpace::Relay,
                                item_id,
                                TranscriptEntryKind::AgentText,
                                Some(text.clone()),
                                "completed".to_string(),
                                Some(turn_id),
                                None,
                                crate::state::unix_now(),
                            );
                        }
                    } else if provider_named {
                        relay.bg_append_agent_delta(
                            &thread_id,
                            &item_id,
                            &text,
                            &turn_id,
                            crate::state::unix_now(),
                        );
                    } else {
                        relay.bg_append_relay_named_agent_delta(
                            &thread_id,
                            &item_id,
                            &text,
                            &turn_id,
                            crate::state::unix_now(),
                        );
                    }
                } else {
                    if status == "completed" {
                        if provider_named {
                            relay.complete_agent_message(item_id, text.clone(), turn_id);
                        } else {
                            relay.upsert_relay_named_item(
                                item_id,
                                TranscriptEntryKind::AgentText,
                                Some(text.clone()),
                                "completed".to_string(),
                                Some(turn_id),
                                None,
                            );
                        }
                        relay.touch_progress(Some("thinking"), None);
                    } else {
                        relay.touch_progress(Some("streaming"), None);
                        let thread_id_for_delta =
                            relay.active_thread_id.clone().unwrap_or_default();
                        let mutation = if provider_named {
                            relay.append_agent_delta(&item_id, &text, &turn_id)
                        } else {
                            relay.append_relay_named_agent_delta_for_thread(
                                &thread_id_for_delta,
                                &item_id,
                                &text,
                                &turn_id,
                            )
                        };
                        relay.queue_broker_message(BrokerPendingMessage::TranscriptDelta(
                            PendingTranscriptDelta {
                                thread_id: thread_id_for_delta,
                                base_revision: mutation.base_revision,
                                revision: mutation.revision,
                                entry_seq: mutation.entry_seq,
                                order_seq: mutation.order_seq,
                                server_time: mutation.server_time,
                                row_id: mutation.row_id.clone(),
                                // Stamped by `queue_broker_message`.
                                transcript_generation: String::new(),
                                turn_id: Some(turn_id),
                                delta: text.clone(),
                                kind: TranscriptDeltaKind::AgentText,
                                text_offset: mutation.text_offset,
                            },
                        ));
                    }
                }
                relay.push_log("agent", text);
                relay.notify();
            }
        }

        "tool_call_requested" => {
            let route = claude_thread_route(&relay, event_thread_id.as_deref());
            if matches!(route, ClaudeThreadRoute::Drop) {
                return;
            }
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if let Some(item_id) = string_at(&payload, &["item_id"])
                .or_else(|| string_at(&payload, &["id"]).map(|id| format!("tool:{id}")))
            {
                let turn_id = string_at(&payload, &["turn_id"])
                    .or_else(|| route_fallback_turn_id(&relay, &route))
                    .unwrap_or_else(|| item_id.clone());
                let tool = payload
                    .get("tool")
                    .cloned()
                    .and_then(|value| serde_json::from_value::<ToolCallView>(value).ok())
                    .unwrap_or_else(|| ToolCallView {
                        item_type: "toolCall".to_string(),
                        name: name.to_string(),
                        title: name.to_string(),
                        kind: None,
                        detail: None,
                        query: None,
                        path: None,
                        url: None,
                        command: None,
                        input_preview: payload.get("args").map(compact_json),
                        result_preview: None,
                        diff: None,
                        file_changes: Vec::new(),
                        apply_state: None,
                        file_changes_omitted: false,
                        can_apply: None,
                    });
                let status =
                    string_at(&payload, &["status"]).unwrap_or_else(|| "running".to_string());
                if let ClaudeThreadRoute::Background(thread_id) = route.clone() {
                    relay.bg_upsert_transcript_item(
                        &thread_id,
                        crate::state::IdSpace::Provider,
                        item_id,
                        TranscriptEntryKind::ToolCall,
                        None,
                        status,
                        Some(turn_id),
                        Some(tool),
                        crate::state::unix_now(),
                    );
                } else {
                    relay.upsert_transcript_item(
                        item_id,
                        TranscriptEntryKind::ToolCall,
                        None,
                        status,
                        Some(turn_id),
                        Some(tool),
                    );
                }
            }
            if matches!(route, ClaudeThreadRoute::Active) {
                relay.touch_progress(Some("tool"), Some(name));
                relay.push_log("tool", format!("Tool call: {name}"));
            }
            relay.notify();
        }

        "peer_tool_call_result" => {
            if let (Some(thread_id), Some(tool_id), Some(name), Some(result)) = (
                event_thread_id.as_deref(),
                string_at(&payload, &["id"]),
                string_at(&payload, &["tool"]),
                payload.get("result"),
            ) {
                relay.mark_peer_tool_result(thread_id, &format!("tool:{tool_id}"), &name, result);
                relay.notify();
            }
        }

        "tool_call_result" => {
            let route = claude_thread_route(&relay, event_thread_id.as_deref());
            if matches!(route, ClaudeThreadRoute::Drop) {
                return;
            }
            if let Some(item_id) = string_at(&payload, &["id"]).map(|id| format!("tool:{id}")) {
                let mut tool = payload
                    .get("tool")
                    .cloned()
                    .and_then(|value| serde_json::from_value::<ToolCallView>(value).ok())
                    .unwrap_or_else(|| ToolCallView {
                        item_type: String::new(),
                        name: String::new(),
                        title: String::new(),
                        kind: None,
                        detail: None,
                        query: None,
                        path: None,
                        url: None,
                        command: None,
                        input_preview: None,
                        result_preview: None,
                        diff: None,
                        file_changes: Vec::new(),
                        apply_state: None,
                        file_changes_omitted: false,
                        can_apply: None,
                    });
                if tool.result_preview.is_none() {
                    tool.result_preview = string_at(&payload, &["content"]);
                }
                let turn_id = string_at(&payload, &["turn_id"])
                    .or_else(|| route_fallback_turn_id(&relay, &route));
                let is_file_change = tool.item_type == "fileChange";
                // The worker reports a failed tool with `is_error: true`. Settling every
                // result as "completed" made a failed Edit indistinguishable from a
                // successful one — both to the reader and to anything reasoning about
                // whether a write actually landed. Matches codex.rs's "failed".
                let status = if payload
                    .get("is_error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    "failed"
                } else {
                    "completed"
                };
                if let ClaudeThreadRoute::Background(thread_id) = route.clone() {
                    relay.bg_upsert_transcript_item(
                        &thread_id,
                        crate::state::IdSpace::Provider,
                        item_id,
                        TranscriptEntryKind::ToolCall,
                        None,
                        status.to_string(),
                        turn_id.clone(),
                        Some(tool),
                        crate::state::unix_now(),
                    );
                    // The summary has to be built where the edit landed; the active branch
                    // below has done this since it existed.
                    if is_file_change {
                        if let Some(turn_id) = turn_id {
                            ensure_claude_bg_turn_diff_entry(
                                &mut relay, &thread_id, &turn_id, "running",
                            );
                        }
                    }
                } else {
                    relay.upsert_transcript_item(
                        item_id,
                        TranscriptEntryKind::ToolCall,
                        None,
                        status.to_string(),
                        turn_id.clone(),
                        Some(tool),
                    );
                    if is_file_change {
                        if let Some(turn_id) = turn_id {
                            ensure_claude_turn_diff_entry(&mut relay, &turn_id, "running");
                        }
                    }
                }
            }
            // Bump last_progress_at but defer phase changes to the next
            // worker event (or progress_tick) — multiple tools may still
            // be in flight and only the worker knows.
            if matches!(route, ClaudeThreadRoute::Active) {
                relay.touch_progress(None, None);
                relay.push_log("tool", "Tool result received");
            }
            relay.notify();
        }

        "approval_requested" => {
            // The worker always stamps the session; without one there is no session
            // to ask in, and guessing the active one could show it in the wrong place.
            let Some(session_id) = event_thread_id.clone() else {
                *reply =
                    decline_unaskable_approval(&mut relay, &payload, "it carried no session id");
                return;
            };
            if let Some(pending) = parse_claude_approval(&payload, &relay, session_id) {
                let route = claude_thread_route(&relay, Some(&pending.thread_id));
                relay.set_thread_status(
                    &pending.thread_id,
                    "active".to_string(),
                    vec!["waitingOnApproval".to_string()],
                );
                if let ClaudeThreadRoute::Background(thread_id) = route {
                    relay.bg_set_thread_status(
                        &thread_id,
                        "active".to_string(),
                        vec!["waitingOnApproval".to_string()],
                        crate::state::unix_now(),
                    );
                }
                relay.add_pending_approval(pending.clone());
                if matches!(
                    claude_thread_route(&relay, Some(&pending.thread_id)),
                    ClaudeThreadRoute::Active
                ) {
                    relay.touch_progress(Some("waiting_approval"), None);
                }
            }
            let action = string_at(&payload, &["action"]).unwrap_or_else(|| "unknown".to_string());
            relay.push_log(
                "approval",
                format!("Claude requests approval for: {action}"),
            );
            relay.notify();
        }

        "ask_user_question_requested" => {
            let Some(request_id) = string_at(&payload, &["id"]) else {
                relay.push_log("error", "ask_user_question_requested missing id");
                return;
            };
            // As for approvals: no session means no one to ask, never the active one.
            let Some(thread_id) = event_thread_id.clone() else {
                *reply =
                    decline_unaskable_question(&mut relay, &payload, "it carried no session id");
                return;
            };
            let tool_use_id = string_at(&payload, &["tool_use_id"]).unwrap_or_default();
            let questions = crate::state::parse_ask_user_questions(payload.get("questions"));
            let pending = crate::state::PendingAskUserQuestion {
                request_id: request_id.clone(),
                // Stamped on insert, where the relay knows the arrival order.
                arrival_seq: 0,
                tool_use_id,
                thread_id: thread_id.clone(),
                requested_at: crate::state::unix_now(),
                questions,
            };
            let route = claude_thread_route(&relay, Some(&thread_id));
            relay.set_thread_status(
                &thread_id,
                "active".to_string(),
                vec!["waitingOnAskUser".to_string()],
            );
            if let ClaudeThreadRoute::Background(bg_thread_id) = route {
                relay.bg_set_thread_status(
                    &bg_thread_id,
                    "active".to_string(),
                    vec!["waitingOnAskUser".to_string()],
                    crate::state::unix_now(),
                );
            }
            relay.add_pending_ask_user_question(pending);
            if matches!(
                claude_thread_route(&relay, Some(&thread_id)),
                ClaudeThreadRoute::Active
            ) {
                relay.touch_progress(Some("waiting_user"), None);
            }
            relay.push_log(
                "ask_user",
                format!("Claude asked a question ({request_id})."),
            );
            relay.notify();
        }

        // A turn the SDK started on its own. Every other turn is armed by our own
        // send path (`sessions.rs` seeds `active_turn_id` from `start_turn`), but
        // when a background subagent finishes, the SDK injects a
        // `<task-notification>` and continues the conversation with no send from
        // us to seed anything. The worker announces exactly those turns here (see
        // `armSpontaneousTurn` in worker.mjs) and stamps their terminal `done`
        // with the same id, so `completion_matches_turn` settles them normally.
        //
        // Before this arm the event stream could only ever CLEAR liveness — a
        // subagent-continued turn streamed a full transcript while every liveness
        // surface (sidebar badge, stop button, working indicator) showed idle
        // until the user typed again.
        "turn_started" => {
            let Some(turn_id) = string_at(&payload, &["turn_id"]) else {
                relay.push_log("error", "Claude turn_started event is missing a turn_id");
                return;
            };
            match claude_thread_route(&relay, event_thread_id.as_deref()) {
                ClaudeThreadRoute::Active => {
                    let thread_id = relay.active_thread_id.clone().unwrap_or_default();
                    relay.set_active_turn(Some(turn_id));
                    relay.set_thread_status(&thread_id, "active".to_string(), Vec::new());
                    // Seed a phase immediately: the composer's working indicator is
                    // phase-driven, and the worker's progress ticks only start
                    // arriving after its silence window.
                    relay.touch_progress(Some("thinking"), None);
                }
                // Both `bg_` calls drop the event for a locally-deleted thread, so
                // a late continuation can't resurrect a ghost working runtime (SR3).
                ClaudeThreadRoute::Background(thread_id) => {
                    let now = crate::state::unix_now();
                    relay.bg_set_active_turn(&thread_id, Some(turn_id), now);
                    relay.bg_set_thread_status(&thread_id, "active".to_string(), Vec::new(), now);
                }
                ClaudeThreadRoute::Drop => return,
            }
            relay.push_log("info", "Claude started a follow-up turn on its own.");
            relay.notify();
        }

        "progress_tick" => {
            let phase = string_at(&payload, &["phase"]);
            let tool = string_at(&payload, &["tool"]);
            match claude_thread_route(&relay, event_thread_id.as_deref()) {
                ClaudeThreadRoute::Active => {
                    relay.touch_progress(phase.as_deref(), tool.as_deref());
                }
                ClaudeThreadRoute::Background(thread_id) => {
                    relay.touch_thread_progress(&thread_id, phase.as_deref(), tool.as_deref());
                }
                ClaudeThreadRoute::Drop => return,
            }
            relay.notify();
        }

        "done" | "session_stopped" => {
            let stopped_explicitly = event_type == "session_stopped";
            let event_turn_id = string_at(&payload, &["turn_id"]);

            // The worker has always forwarded `usage` here; this arm read
            // `turn_id` and dropped the rest on the floor. Bill it before the
            // routing match below, which returns early on several paths — a
            // turn that failed still spent its tokens, and a stale completion
            // still describes real work the provider performed.
            record_claude_turn_usage(&mut relay, &payload, event_thread_id.as_deref());

            // How this turn ended, for the terminal each route arm publishes as its
            // last write. A failure reason outranks the stop flag: a turn stopped
            // because it broke is more usefully read as broken.
            let outcome = if claude_failed_turn_reason(&payload).is_some() {
                TurnOutcome::Failed
            } else if stopped_explicitly {
                TurnOutcome::Stopped
            } else {
                TurnOutcome::Completed
            };

            match claude_thread_route(&relay, event_thread_id.as_deref()) {
                ClaudeThreadRoute::Active => {
                    let tid = relay.active_thread_id.clone().unwrap_or_default();
                    if !completion_matches_turn(
                        relay.active_turn_id.as_deref(),
                        event_turn_id.as_deref(),
                    ) {
                        relay.push_log(
                            "warn",
                            format!(
                                "Ignored stale Claude completion for turn {} on thread {tid}.",
                                event_turn_id.as_deref().unwrap_or("<missing>")
                            ),
                        );
                        // Deliberately publishes NO terminal, though a waiter on the
                        // named turn then has nothing to go on but its own budget. The
                        // worker can stamp a terminal with a turn that has not run yet
                        // (`armSpontaneousTurn` in worker.mjs), and the relay cannot tell
                        // that apart from a genuinely superseded turn: the only record of
                        // "this turn ran" is the relay's own optimistic seed, which is
                        // set on exactly the same race. A slow refusal beats settling a
                        // turn before it starts — which is the original bug, from the
                        // other side.
                        relay.notify();
                        return;
                    }
                    let completed_turn_id = relay.active_turn_id.clone();
                    let terminal_turn_id =
                        completed_turn_id.clone().or_else(|| event_turn_id.clone());
                    relay.set_active_turn(None);
                    relay.set_thread_status(&tid, "idle".to_string(), Vec::new());
                    relay.clear_progress();
                    relay.push_log(
                        "info",
                        if stopped_explicitly {
                            "Claude session stopped."
                        } else {
                            "Claude turn completed."
                        },
                    );
                    if let Some(turn_id) = completed_turn_id.as_deref() {
                        // REBUILD rather than just restatus: the summary was captured
                        // while the turn ran, so it may still carry an edit that was in
                        // flight then and never landed. Falls back to a plain status
                        // change when nothing completed (no entry to rebuild).
                        if !ensure_claude_turn_diff_entry(&mut relay, turn_id, "completed") {
                            relay.set_transcript_item_status(
                                // Relay-synthesized: the provider never named it.
                                crate::state::IdSpace::Relay,
                                &format!("turn-diff:{turn_id}"),
                                "completed",
                            );
                        }
                    }
                    // A failed terminal must leave a DURABLE, visible failure in
                    // the transcript: operator-only logs are stripped from
                    // broker-bound snapshots, so a log line alone would let a
                    // remote/mobile client see the failed turn settle as a clean
                    // success. The reason is the worker's sanitized, subtype-only
                    // string (no provider content).
                    if let Some(reason) = claude_failed_turn_reason(&payload) {
                        let turn_id = completed_turn_id.or_else(|| event_turn_id.clone());
                        // Truthful classification for team_turn (state/app/team.rs): a
                        // failed terminal must stop reading as Silent. Matched there by
                        // turn id, so only worth recording when we have one.
                        if let Some(turn_id) = turn_id.clone() {
                            relay.set_last_turn_failure(
                                &tid,
                                turn_id,
                                claude_failed_turn_kind(&payload),
                                reason.clone(),
                            );
                        }
                        relay.enqueue_error_push(&tid, reason.clone());
                        if !claude_turn_shows_provider_error(&relay, &tid, turn_id.as_deref()) {
                            // Relay-synthesized from the terminal, not an SDK item.
                            relay.upsert_relay_named_item_for_thread(
                                &tid,
                                claude_turn_error_item_id(turn_id.as_deref()),
                                TranscriptEntryKind::Error,
                                Some(reason),
                                "failed".to_string(),
                                turn_id,
                                None,
                            );
                        }
                    }
                    // LAST, after every row this terminal writes: a reader that sees
                    // the terminal reads the transcript once and trusts what is there.
                    if let Some(turn_id) = terminal_turn_id.as_deref() {
                        relay.record_turn_terminal(&tid, turn_id, outcome);
                    }
                }
                ClaudeThreadRoute::Background(thread_id) => {
                    let completed_turn_id = relay
                        .runtime_for_thread(&thread_id)
                        .and_then(|runtime| runtime.active_turn_id.clone());
                    if !completion_matches_turn(
                        completed_turn_id.as_deref(),
                        event_turn_id.as_deref(),
                    ) {
                        relay.push_log(
                            "warn",
                            format!(
                                "Ignored stale Claude completion for turn {} on thread {thread_id}.",
                                event_turn_id.as_deref().unwrap_or("<missing>")
                            ),
                        );
                        // See the active arm on why nothing is published here.
                        relay.notify();
                        return;
                    }
                    let terminal_turn_id =
                        completed_turn_id.clone().or_else(|| event_turn_id.clone());
                    let now = crate::state::unix_now();
                    relay.bg_set_active_turn(&thread_id, None, now);
                    relay.bg_set_thread_status(&thread_id, "idle".to_string(), Vec::new(), now);
                    relay.set_thread_status(&thread_id, "idle".to_string(), Vec::new());
                    // REBUILD rather than restatus, for the reason the active arm gives
                    // below: the running summary may still list an edit that never landed.
                    if let Some(turn_id) = completed_turn_id.as_deref() {
                        if !ensure_claude_bg_turn_diff_entry(
                            &mut relay,
                            &thread_id,
                            turn_id,
                            "completed",
                        ) {
                            relay.bg_set_transcript_item_status(
                                &thread_id,
                                crate::state::IdSpace::Relay,
                                &format!("turn-diff:{turn_id}"),
                                "completed",
                                now,
                            );
                        }
                    }
                    // Same failure-visibility guarantee for BACKGROUND turns: the
                    // entry lands on that thread's runtime so it is present when
                    // the user later switches back to it (and in its broker-bound
                    // snapshot). See the active-route note above.
                    if let Some(reason) = claude_failed_turn_reason(&payload) {
                        let turn_id = completed_turn_id.or_else(|| event_turn_id.clone());
                        // See the active-route note above: truthful classification for
                        // team_turn, matched there by turn id.
                        if let Some(turn_id) = turn_id.clone() {
                            relay.set_last_turn_failure(
                                &thread_id,
                                turn_id,
                                claude_failed_turn_kind(&payload),
                                reason.clone(),
                            );
                        }
                        relay.enqueue_error_push(&thread_id, reason.clone());
                        if !claude_turn_shows_provider_error(&relay, &thread_id, turn_id.as_deref())
                        {
                            relay.bg_upsert_transcript_item(
                                &thread_id,
                                // Relay-synthesized from the terminal, not an SDK item.
                                crate::state::IdSpace::Relay,
                                claude_turn_error_item_id(turn_id.as_deref()),
                                TranscriptEntryKind::Error,
                                Some(reason),
                                "failed".to_string(),
                                turn_id,
                                None,
                                now,
                            );
                        }
                    }
                    // See the active arm: published last, once the rows are all in.
                    if let Some(turn_id) = terminal_turn_id.as_deref() {
                        relay.record_turn_terminal(&thread_id, turn_id, outcome);
                    }
                }
                ClaudeThreadRoute::Drop => {
                    // A terminal event that routes to Drop clears NOTHING: the
                    // thread that owns the turn keeps active_turn_id, so the UI
                    // stays "streaming". This is otherwise silent — emit it as a
                    // DEBUG-level diagnostic (off by default; enable with
                    // `RUST_LOG=relay_server=debug`). It is NOT written to the
                    // operator log buffer, so it never clutters the log panel nor
                    // rides a snapshot. State is unchanged here, so no notify.
                    tracing::debug!(
                        target: "claude_streamdiag",
                        event_type,
                        turn_id = event_turn_id.as_deref().unwrap_or("<missing>"),
                        session = event_thread_id.as_deref().unwrap_or("<missing>"),
                        active_thread = relay.active_thread_id.as_deref().unwrap_or("-"),
                        "dropped unroutable Claude terminal event",
                    );
                    return;
                }
            }
            relay.notify();
        }

        "status_changed" => {
            let status = string_at(&payload, &["state"]).unwrap_or_else(|| "active".to_string());
            let flags = if status == "requires_action" {
                vec!["waitingOnApproval".to_string()]
            } else {
                Vec::new()
            };
            match claude_thread_route(&relay, event_thread_id.as_deref()) {
                ClaudeThreadRoute::Active => {
                    let tid = relay.active_thread_id.clone().unwrap_or_default();
                    relay.set_thread_status(&tid, status, flags);
                }
                ClaudeThreadRoute::Background(thread_id) => {
                    let now = crate::state::unix_now();
                    relay.bg_set_thread_status(&thread_id, status.clone(), flags.clone(), now);
                    relay.set_thread_status(&thread_id, status, flags);
                }
                ClaudeThreadRoute::Drop => return,
            }
            relay.notify();
        }

        "error" => {
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            relay.push_log("error", format!("Claude worker error: {message}"));
            relay.notify();
        }

        _ => {}
    }
}

/// The sanitized failure reason if a Claude terminal reported a FAILED turn.
/// Only the worker's failed `result` sets `failed: true` (mapped onto `done`),
/// carrying a bounded, subtype-only `reason`; a clean `done` and an explicit
/// a plain `session_stopped` (user cancel) do not. Returns `None` for non-failures, so
/// the failure entry is injected exactly for genuine turn failures.
fn claude_failed_turn_reason(payload: &Value) -> Option<String> {
    if !payload
        .get("failed")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    Some(
        string_at(payload, &["reason"])
            .filter(|reason| !reason.is_empty())
            .unwrap_or_else(|| "Claude turn failed.".to_string()),
    )
}

/// The worker's `failure_kind`, decoded through [`TurnFailureKind`] — mirrors
/// `claude_failed_turn_reason`'s guard. `None` covers a non-failure, a failure
/// the worker left unclassified, and a kind a newer worker knows and we do not.
fn claude_failed_turn_kind(payload: &Value) -> Option<TurnFailureKind> {
    if !payload
        .get("failed")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    string_at(payload, &["failure_kind"])
        .as_deref()
        .and_then(TurnFailureKind::from_wire)
}

/// Stable per-turn id for the synthetic failure entry so a re-delivered terminal
/// upserts (never duplicates) the same entry.
fn claude_turn_error_item_id(turn_id: Option<&str>) -> String {
    format!("turn-error:{}", turn_id.unwrap_or("unknown"))
}

/// The SDK's own error row for this turn (a usage limit with its reset time) already
/// says why it failed, so a generic card from the terminal would only repeat it.
fn claude_turn_shows_provider_error(
    relay: &RelayState,
    thread_id: &str,
    turn_id: Option<&str>,
) -> bool {
    let Some(turn_id) = turn_id else {
        return false;
    };
    let synthetic = claude_turn_error_item_id(Some(turn_id));
    relay.runtime_for_thread(thread_id).is_some_and(|runtime| {
        runtime.transcript.iter().any(|row| {
            row.kind == TranscriptEntryKind::Error
                && row.turn_id.as_deref() == Some(turn_id)
                && row.relay_item_id.as_deref() != Some(synthetic.as_str())
        })
    })
}

/// Bill the tokens a finished Claude turn reported.
///
/// The worker forwards three things from the SDK's `result` message:
///
/// - `usage` — the turn's totals, already per-turn (the SDK accumulates it), so
///   unlike Codex there is nothing to difference.
/// - `model_usage` — the same spend split BY MODEL. A single turn can span
///   several: a subagent on a cheaper model, a fallback after a refusal. When
///   present it is strictly better than `usage`, because a report keyed on the
///   thread's configured model would attribute a Haiku subagent's tokens to
///   Opus.
/// - `total_cost_usd` — the SDK's client-side list-price estimate. It is useful
///   as a fallback when the relay has no complete local rate card, but it is
///   not authoritative billing data on either API-key or subscription
///   authentication.
///
/// Cost is attached to the whole turn, so when splitting by model it is
/// attributed to the row with the most tokens rather than divided — a split
/// would invent per-model prices the provider never quoted.
fn record_claude_turn_usage(
    relay: &mut RelayState,
    payload: &serde_json::Value,
    event_thread_id: Option<&str>,
) {
    let thread_id = event_thread_id
        .map(str::to_string)
        .or_else(|| relay.active_thread_id.clone())
        .unwrap_or_default();
    if thread_id.is_empty() {
        return;
    }
    let turn_id = string_at(payload, &["turn_id"]);
    let cost_usd = payload
        .get("total_cost_usd")
        .and_then(serde_json::Value::as_f64);
    // The worker sets this on a turn that errored. A failed turn still spent
    // its tokens, so it is billed — and flagged, so the report can separate
    // work from waste.
    let failed = payload
        .get("failed")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    // `model_usage` and `total_cost_usd` are session-cumulative: bill the delta,
    // or a ten-turn thread reads as the triangular number of its real spend.
    let observation = relay.claude_usage.observe(&thread_id, payload);
    let (per_model, cost_usd) = match observation {
        Some(observation) => (observation.per_model, observation.cost_usd),
        // `model_usage` was there and every per-model delta was ZERO. That is a
        // reported figure of nothing, not a missing one — bill it as an explicit
        // zero so the reviewer gate can tell the two apart. The funnel drops
        // empty usage before the ledger, so no row is written either way.
        None if payload.get("model_usage").is_some() => {
            relay.record_token_usage(
                &thread_id,
                turn_id,
                CLAUDE_PROVIDER_KEY,
                crate::usage::TokenUsage::default(),
                None,
                None,
                None,
                failed,
            );
            return;
        }
        None => (Vec::new(), cost_usd),
    };

    if !per_model.is_empty() {
        let costliest = per_model
            .iter()
            .enumerate()
            .max_by_key(|(_, (_, usage))| usage.total)
            .map(|(index, _)| index);
        for (index, (model, usage)) in per_model.into_iter().enumerate() {
            relay.record_token_usage(
                &thread_id,
                turn_id.clone(),
                CLAUDE_PROVIDER_KEY,
                usage,
                (Some(index) == costliest).then_some(cost_usd).flatten(),
                None,
                Some(model),
                failed,
            );
        }
        return;
    }

    let Some(usage) = payload.get("usage").map(crate::usage::claude_turn_usage) else {
        return;
    };
    relay.record_token_usage(
        &thread_id,
        turn_id,
        CLAUDE_PROVIDER_KEY,
        usage,
        cost_usd,
        None,
        None,
        failed,
    );
}

fn completion_matches_turn(active_turn_id: Option<&str>, event_turn_id: Option<&str>) -> bool {
    match (active_turn_id, event_turn_id) {
        (Some(active), Some(completed)) => active == completed,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

/// Walk a hydrated Claude transcript and insert a synthetic
/// `turn-diff:<turn_id>` entry at the end of every turn that contains at
/// least one `fileChange` tool item.
///
/// LIMITATION, until the turn-identity migration lands: history is grouped per MESSAGE,
/// not per turn — `mapSessionMessages` stamps each row with its own SDK uuid — so a
/// reloaded thread shows one summary per assistant message, and the row built here
/// (`turn-diff:<uuid>`) is a different relay name from the live `turn-diff:claude-turn-N`,
/// which the merge cannot resolve onto it. Both predate the turn-id work and need one
/// identity migration to fix, not a patch here. Mirrors what codex `parse_transcript`
/// does at hydration time so reopening an old thread shows the same
/// per-turn diff summary that lived on the wire.
/// Each returned entry says whether the SDK named it. The `turn-diff:*` rows are
/// this function's own invention and the SDK cannot match them.
fn inject_turn_diff_entries(
    transcript: Vec<TranscriptEntryView>,
) -> Vec<crate::provider::ProviderTranscriptEntry> {
    use crate::provider::ProviderTranscriptEntry;
    let mut out: Vec<ProviderTranscriptEntry> = Vec::with_capacity(transcript.len() + 4);
    let mut current_turn: Option<String> = None;
    let mut current_changes: Vec<crate::protocol::FileChangeDiffView> = Vec::new();

    fn flush(
        out: &mut Vec<crate::provider::ProviderTranscriptEntry>,
        turn_id: Option<String>,
        mut changes: Vec<crate::protocol::FileChangeDiffView>,
    ) {
        let Some(turn_id) = turn_id else { return };
        if changes.is_empty() {
            return;
        }
        let mut merged: Vec<crate::protocol::FileChangeDiffView> = Vec::new();
        for change in changes.drain(..) {
            crate::file_changes::merge_file_change_view(&mut merged, change);
        }
        let entry = crate::codex::build_turn_diff_entry_with_fallback(
            turn_id,
            None,
            "completed",
            merged,
            "Claude",
        );
        out.push(crate::provider::ProviderTranscriptEntry::relay_named(entry));
    }

    for entry in transcript {
        if current_turn.as_deref() != entry.turn_id.as_deref() {
            flush(
                &mut out,
                current_turn.take(),
                std::mem::take(&mut current_changes),
            );
            current_turn = entry.turn_id.clone();
        }
        // A failed edit changed nothing, so it is not part of the turn's changes — same
        // rule as the live collector in RelayState::turn_file_change_summary. Without it
        // a reloaded session shows failed edits as real modifications, and the
        // input-reconstructed diff can make one look like a genuine change.
        // Replay is inherently settled: nothing is still executing in a reloaded
        // transcript, so anything that is not `completed` never finished — a failed edit,
        // or one whose result never arrived because the turn was interrupted. Either way
        // it is not one of this turn's changes.
        let entry_landed = entry.status == "completed";
        if let Some(tool) = entry.tool.as_ref() {
            if tool.item_type == "fileChange" && entry_landed {
                current_changes.extend(tool.file_changes.iter().cloned());
                if current_changes.is_empty() {
                    if let Some(path) = tool.path.clone() {
                        current_changes.push(crate::protocol::FileChangeDiffView {
                            path,
                            change_type: "update".to_string(),
                            diff: String::new(),
                        });
                    }
                }
            }
        }
        out.push(ProviderTranscriptEntry::provider_named(entry));
    }
    flush(&mut out, current_turn, current_changes);
    out
}

/// Build (or refresh) the synthetic `turn-diff:<turn_id>` transcript entry
/// for the current Claude turn. Mirrors the codex flow but synthesizes the
/// entry from `fileChange` tool results since Claude does not emit a
/// dedicated `turn/diff/updated` notification. No-op if the turn has no
/// file-change tools yet.
fn ensure_claude_turn_diff_entry(relay: &mut RelayState, turn_id: &str, status: &str) -> bool {
    // A settled turn recomputes from completed entries only; a live one keeps in-flight
    // edits visible.
    let fallback_file_changes = if status == "completed" {
        relay.settled_turn_file_change_summary(turn_id)
    } else {
        relay.turn_file_change_summary(turn_id)
    };
    let turn_diff_item_id = format!("turn-diff:{turn_id}");
    if fallback_file_changes.is_empty() {
        // Nothing landed. A summary built while an edit was still in flight now claims
        // that edit completed, so rebuild it empty — restatusing keeps the claim, and the
        // snapshot protocol cannot delete the row a client already holds.
        if status != "completed" || relay.relay_named_entry(&turn_diff_item_id).is_none() {
            return false;
        }
    }
    // Nothing landed: rebuild the row empty so no stale detail survives internally, then
    // retract it — emptying alone still reads "Changed files in turn X", and the grouper
    // counts a lone empty summary as one change.
    let retract = fallback_file_changes.is_empty();
    // Addressed in the RELAY namespace, which is where `upsert_relay_named_item`
    // below writes it.
    let existing_diff = relay
        .relay_named_entry(&turn_diff_item_id)
        .and_then(|entry| entry.tool)
        .and_then(|tool| tool.diff);

    let entry = crate::codex::build_turn_diff_entry_with_fallback(
        turn_id.to_string(),
        existing_diff,
        status,
        fallback_file_changes,
        "Claude",
    );
    let Some(item_id) = entry.item_id.clone() else {
        return false;
    };
    // `turn-diff:*` is the relay's own per-turn summary; no provider issued it.
    relay.upsert_relay_named_item(
        item_id,
        entry.kind,
        entry.text,
        entry.status,
        entry.turn_id,
        entry.tool,
    );
    if retract {
        let thread_id = relay.active_thread_id.clone().unwrap_or_default();
        relay.withdraw_relay_named_item_for_thread(&thread_id, &turn_diff_item_id);
    }
    true
}

#[derive(Debug, Clone)]
enum ClaudeThreadRoute {
    Active,
    Background(String),
    Drop,
}

/// The turn a row joins when the worker named none.
///
/// `relay.active_turn_id` mirrors the SELECTED thread, so reaching for it directly
/// files a background thread's row under whatever the user is looking at.
fn route_fallback_turn_id(relay: &RelayState, route: &ClaudeThreadRoute) -> Option<String> {
    match route {
        ClaudeThreadRoute::Background(thread_id) => relay
            .runtime_for_thread(thread_id)
            .and_then(|runtime| runtime.active_turn_id.clone()),
        _ => relay.active_turn_id.clone(),
    }
}

/// `ensure_claude_turn_diff_entry` for a thread that is not the one on screen.
///
/// Split rather than parameterised because every read and write differs: the summary is
/// collected from that thread's own runtime and written through the `bg_` family.
fn ensure_claude_bg_turn_diff_entry(
    relay: &mut RelayState,
    thread_id: &str,
    turn_id: &str,
    status: &str,
) -> bool {
    let fallback_file_changes =
        relay.thread_turn_file_change_summary(thread_id, turn_id, status == "completed");
    let turn_diff_item_id = format!("turn-diff:{turn_id}");
    if fallback_file_changes.is_empty() {
        // Same rule as the active twin: an empty settled summary must clear what a running
        // one claimed, not merely restatus it.
        if status != "completed"
            || relay
                .relay_named_entry_for_thread(thread_id, &turn_diff_item_id)
                .is_none()
        {
            return false;
        }
    }
    let retract = fallback_file_changes.is_empty();
    let existing_diff = relay
        .relay_named_entry_for_thread(thread_id, &turn_diff_item_id)
        .and_then(|entry| entry.tool)
        .and_then(|tool| tool.diff);

    let entry = crate::codex::build_turn_diff_entry_with_fallback(
        turn_id.to_string(),
        existing_diff,
        status,
        fallback_file_changes,
        "Claude",
    );
    let Some(item_id) = entry.item_id.clone() else {
        return false;
    };
    relay.bg_upsert_turn_diff_item(
        thread_id,
        item_id,
        entry.text,
        entry.status,
        entry.turn_id,
        entry.tool,
        crate::state::unix_now(),
    );
    if retract {
        relay.withdraw_relay_named_item_for_thread(thread_id, &turn_diff_item_id);
    }
    true
}

fn claude_thread_route(relay: &RelayState, thread_id: Option<&str>) -> ClaudeThreadRoute {
    match (relay.active_thread_id.as_deref(), thread_id) {
        (None, None) => ClaudeThreadRoute::Active,
        (Some(active), None) if thread_belongs_to_claude(relay, active) => {
            ClaudeThreadRoute::Active
        }
        (_, None) => ClaudeThreadRoute::Drop,
        (None, Some(_)) => ClaudeThreadRoute::Drop,
        (Some(active), Some(thread_id)) if active == thread_id => ClaudeThreadRoute::Active,
        (Some(_), Some(thread_id)) => ClaudeThreadRoute::Background(thread_id.to_string()),
    }
}

fn thread_belongs_to_claude(relay: &RelayState, thread_id: &str) -> bool {
    if let Some(thread) = relay.threads.iter().find(|thread| thread.id == thread_id) {
        return thread.provider == "claude_code" || thread.source == "claude_code";
    }

    relay.provider_name.is_empty() || relay.provider_name == "claude_code"
}

#[cfg(test)]
mod tests {

    #[test]
    fn npm_release_worker_fallback_is_cwd_relative_not_absolute() {
        let path = super::npm_release_claude_worker_path();
        assert_eq!(path, "claude-worker/worker.mjs");
        assert!(
            !std::path::Path::new(path).is_absolute(),
            "release-npm must not bake an absolute builder path into the worker fallback"
        );
        assert!(
            !path.contains("CARGO_MANIFEST_DIR") && !path.starts_with('/'),
            "release-npm worker fallback must stay package-relative"
        );
    }

    #[test]
    fn the_orchestrator_pin_outranks_everything_and_an_ordinary_thread_gets_peer_tools() {
        use super::{resolve_session_tools, SessionTools};

        // The pin wins even when it also looks like a seat: handing it both tool
        // surfaces would give it two overlapping ways to do the same thing.
        assert_eq!(
            resolve_session_tools(
                Some(("dev-1".into(), None)),
                Some("run-1".into()),
                true,
                true
            ),
            SessionTools::Orchestrator {
                device_id: "dev-1".into(),
                system_prompt: None
            }
        );
        assert_eq!(
            resolve_session_tools(None, Some("run-1".into()), true, true),
            SessionTools::Seat {
                run_id: "run-1".into()
            }
        );
        assert_eq!(
            resolve_session_tools(None, None, true, true),
            SessionTools::Peer { unrestricted: true }
        );

        // A reviewer or a Code Flow step: no run owns it, and its permissions are wide
        // because it has to read — only ordinary standalone identity separates it.
        assert_eq!(
            resolve_session_tools(None, None, false, true),
            SessionTools::None,
            "something else drives it, so it is offered nothing",
        );
    }

    #[test]
    fn only_a_session_that_can_already_do_anything_may_bring_in_another_agent() {
        use super::{resolve_session_tools, SessionTools};
        use crate::state::session_is_unrestricted;

        // The escalation is "a restricted agent gets a freer one to act for it".
        // Offering the tool only to an already-unrestricted session removes that
        // case rather than guarding against it: there is nothing to escalate to.
        // Answering whoever asked is only a reply, so that one tool it keeps.
        assert_eq!(
            resolve_session_tools(None, None, true, false),
            SessionTools::Peer {
                unrestricted: false
            },
        );
        assert_eq!(
            super::peer_allowed_tools("sealwire-0a1b2c3d4e5f", false),
            serde_json::json!(["mcp__sealwire-0a1b2c3d4e5f__report_back"]),
            "a restricted session is offered nothing else",
        );

        assert!(session_is_unrestricted(
            "claude_code",
            "bypass",
            "workspace-write"
        ));
        assert!(session_is_unrestricted(
            "codex",
            "never",
            "danger-full-access"
        ));
        for (provider, approval, sandbox) in [
            ("claude_code", "untrusted", "read-only"),
            ("claude_code", "on-request", "workspace-write"),
            ("claude_code", "never", "workspace-write"),
            // Claude ignores the sandbox field, so it cannot lift a session that asks.
            ("claude_code", "never", "danger-full-access"),
            ("codex", "untrusted", "danger-full-access"),
            ("opencode", "never", "danger-full-access"),
            // The reviewer sentinel, which is how a read-only reviewer thread
            // used to end up holding the tool.
            ("claude_code", "review_read_only", "workspace-write"),
        ] {
            assert!(
                !session_is_unrestricted(provider, approval, sandbox),
                "{provider} {approval}+{sandbox} is restricted",
            );
        }
    }

    #[test]
    fn an_ordinary_session_keeps_its_built_in_tools() {
        // `tools: []` strips Bash/Edit. Right for the Orchestrator, fatal for a
        // session that is supposed to keep coding while a peer helps.
        let mut cmd = serde_json::json!({});
        let server = crate::provider::relay_mcp_server_name("tok-9");
        match resolve_session_tools(None, None, true, true) {
            SessionTools::Peer { unrestricted } => {
                cmd["mcpServers"] = super::peer_mcp_config("/w/worker.mjs", "tok-9");
                cmd["allowedTools"] = super::peer_allowed_tools(&server, unrestricted);
            }
            other => panic!("expected Peer, got {other:?}"),
        }
        assert!(cmd.get("tools").is_none(), "built-ins must not be stripped");
        // A project's own `.mcp.json` may name a server `sealwire`; auto-allowing its tools
        // would run them unasked, so the relay's is attached under a name no config can take.
        assert!(cmd["mcpServers"].get("sealwire").is_none(), "{cmd}");

        // The caller's identity comes from the subprocess env, not from the
        // model — the model could otherwise name any thread it liked.
        let env = &cmd["mcpServers"][server.as_str()]["env"];
        assert_eq!(env["SEALWIRE_ASK_TOKEN"], "tok-9");
        assert!(
            env.get("SEALWIRE_DEVICE_ID").is_none(),
            "a peer session proves itself with its token, not a device id"
        );
        // Every peer tool is auto-allowed, or a call stops for an approval
        // nobody is there to answer. Asserted as a SET so adding a tool does not
        // silently drop one from the allowlist.
        let allowed: Vec<&str> = cmd["allowedTools"]
            .as_array()
            .expect("allowedTools is a list")
            .iter()
            .map(|tool| tool.as_str().expect("each is a string"))
            .collect();
        for tool in crate::orchestrator_tools::PEER_TOOLS
            .iter()
            .filter(|name| crate::orchestrator_tools::tool_enabled(name))
        {
            let expected = format!("mcp__{server}__{tool}");
            assert!(
                allowed.contains(&expected.as_str()),
                "{expected} must be auto-allowed",
            );
        }
        assert_eq!(allowed.len(), crate::orchestrator_tools::peer_tools().len());
    }
    use super::*;

    async fn relay_with_thread(thread_id: &str) -> std::sync::Arc<RwLock<RelayState>> {
        let (change_tx, _) = tokio::sync::watch::channel(0_u64);
        let state = std::sync::Arc::new(RwLock::new(RelayState::new(
            "/tmp/project".to_string(),
            change_tx,
            crate::state::SecurityProfile::private(),
        )));
        {
            let mut relay = state.write().await;
            relay.active_thread_id = Some(thread_id.to_string());
            // The runtime the spend is recorded on; a bare id has none.
            relay.set_thread_status(thread_id, "active".to_string(), Vec::new());
        }
        state
    }

    /// The PRODUCTION path for a zero-token Claude turn, parser included.
    ///
    /// `model_usage` present with every delta at zero used to return before the
    /// usage funnel entirely, so the reviewer gate saw "no figure" and opened —
    /// the exact bug the gate exists to close. A test that called
    /// `record_token_usage` directly could not have caught it.
    #[tokio::test]
    async fn a_zero_token_claude_turn_records_a_zero_spend_not_an_absence() {
        let state = relay_with_thread("thread-1").await;
        let mut relay = state.write().await;
        record_claude_turn_usage(
            &mut relay,
            &serde_json::json!({
                "turn_id": "turn-1",
                "model_usage": {
                    "claude-opus-5": {
                        "inputTokens": 0,
                        "outputTokens": 0,
                        "cacheReadInputTokens": 0,
                        "cacheCreationInputTokens": 0,
                    }
                },
            }),
            Some("thread-1"),
        );

        let spend = relay
            .last_turn_spend("thread-1")
            .expect("a reported zero must leave a record, or it reads as no report");
        assert_eq!(spend.turn_id, "turn-1");
        assert_eq!(spend.billed, 0);
    }

    #[tokio::test]
    async fn a_billed_claude_turn_records_what_it_spent() {
        let state = relay_with_thread("thread-1").await;
        let mut relay = state.write().await;
        record_claude_turn_usage(
            &mut relay,
            &serde_json::json!({
                "turn_id": "turn-1",
                "model_usage": {
                    "claude-opus-5": { "inputTokens": 120, "outputTokens": 40 }
                },
            }),
            Some("thread-1"),
        );

        let spend = relay.last_turn_spend("thread-1").expect("a billed turn");
        assert_eq!(spend.turn_id, "turn-1");
        assert_eq!(spend.billed, 160);
    }

    /// A turn that reports NO usage block at all must leave no record, so the
    /// gate takes its documented fallback instead of reading a phantom zero.
    #[tokio::test]
    async fn a_claude_turn_with_no_usage_block_records_nothing() {
        let state = relay_with_thread("thread-1").await;
        let mut relay = state.write().await;
        record_claude_turn_usage(
            &mut relay,
            &serde_json::json!({ "turn_id": "turn-1" }),
            Some("thread-1"),
        );
        assert!(relay.last_turn_spend("thread-1").is_none());
    }
    use std::time::Duration;

    #[test]
    fn new_user_message_uuid_is_rfc4122_v4() {
        // The SDK accepts the uuid we stamp onto the user message and persists it
        // verbatim, so it must be a valid RFC 4122 v4 string (not the old
        // `claude-turn-N`). If this layout drifts, the live id and the
        // history-read id can diverge again.
        let id = new_user_message_uuid();
        let groups: Vec<&str> = id.split('-').collect();
        assert_eq!(groups.len(), 5, "uuid needs five groups: {id}");
        assert_eq!(
            groups.iter().map(|g| g.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12],
            "uuid groups must be 8-4-4-4-12: {id}"
        );
        assert!(
            id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'),
            "uuid must be hex + dashes: {id}"
        );
        assert_eq!(
            groups[2].as_bytes()[0],
            b'4',
            "version nibble must be 4: {id}"
        );
        assert!(
            matches!(groups[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'),
            "variant nibble must be RFC 4122: {id}"
        );
        assert_ne!(
            new_user_message_uuid(),
            new_user_message_uuid(),
            "two draws must differ"
        );
    }

    async fn spawn_or_skip() -> Option<(ClaudeCodeBridge, Arc<RwLock<RelayState>>)> {
        let (tx, _) = tokio::sync::watch::channel(0);
        let state = Arc::new(RwLock::new(RelayState::new(
            "/tmp".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        )));
        match ClaudeCodeBridge::spawn(state.clone()).await {
            Ok(b) => Some((b, state)),
            Err(_) => {
                eprintln!("skipping: claude worker not available (node or SDK missing)");
                None
            }
        }
    }

    async fn wait_for_log(
        state: &Arc<RwLock<RelayState>>,
        contains: &str,
        timeout_secs: u64,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            {
                let relay = state.read().await;
                let snapshot = relay.snapshot();
                for log in &snapshot.logs {
                    if log.message.contains(contains) {
                        return true;
                    }
                }
            }
            if tokio::time::Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn wait_for_threads_idle(
        state: &Arc<RwLock<RelayState>>,
        thread_ids: &[String],
        timeout_secs: u64,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            {
                let relay = state.read().await;
                let all_idle = thread_ids.iter().all(|thread_id| {
                    relay
                        .threads
                        .iter()
                        .find(|thread| thread.id == *thread_id)
                        .map(|thread| thread.status == "idle")
                        .unwrap_or(false)
                });
                if all_idle {
                    return true;
                }
            }
            if tokio::time::Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn wait_for_thread_agent_text(
        bridge: &ClaudeCodeBridge,
        thread_id: &str,
        contains: &str,
        timeout_secs: u64,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            if let Ok(data) = bridge.read_thread(thread_id).await {
                let found = data.views().any(|entry| {
                    entry.kind == TranscriptEntryKind::AgentText
                        && entry
                            .text
                            .as_deref()
                            .map(|text| text.contains(contains))
                            .unwrap_or(false)
                });
                if found {
                    return true;
                }
            }
            if tokio::time::Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    fn claude_auth_unavailable(snapshot: &crate::protocol::SessionSnapshot) -> bool {
        snapshot
            .logs
            .iter()
            .any(|log| log.message.contains("Not logged in"))
    }

    fn live_claude_e2e_enabled() -> bool {
        std::env::var("AGENT_RELAY_LIVE_CLAUDE_E2E")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    }

    fn live_claude_e2e_timeout_secs(default_secs: u64) -> u64 {
        std::env::var("AGENT_RELAY_LIVE_CLAUDE_E2E_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(default_secs)
    }

    async fn activate_test_thread(
        state: &Arc<RwLock<RelayState>>,
        thread: ThreadSummaryView,
        device_id: &str,
    ) {
        let cwd = if thread.cwd.is_empty() {
            "/tmp".to_string()
        } else {
            thread.cwd.clone()
        };
        let mut relay = state.write().await;
        relay.activate_thread(
            thread,
            &cwd,
            "claude-sonnet-4-6",
            "never",
            "workspace-write",
            "high",
            device_id,
        );
        relay.notify();
    }

    pub(super) fn test_thread(id: &str, cwd: &str) -> ThreadSummaryView {
        ThreadSummaryView {
            workspace_trusted: false,
            id: id.to_string(),
            name: None,
            preview: String::new(),
            cwd: cwd.to_string(),
            updated_at: 1,
            source: "claude_code".to_string(),
            status: "idle".to_string(),
            model_provider: "anthropic".to_string(),
            provider: "claude_code".to_string(),
            forked_from: None,
            renamed: false,
            flagged: false,
            terminal: false,
        }
    }

    async fn test_relay_with_active_b() -> Arc<RwLock<RelayState>> {
        let (tx, _) = tokio::sync::watch::channel(0);
        let state = Arc::new(RwLock::new(RelayState::new(
            "/tmp/b".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        )));
        {
            let mut relay = state.write().await;
            relay.upsert_thread(test_thread("thread-a", "/tmp/a"));
            relay.activate_thread(
                test_thread("thread-b", "/tmp/b"),
                "/tmp/b",
                "sonnet",
                "default",
                "workspace-write",
                "medium",
                "device-1",
            );
        }
        state
    }

    // --- bridge <-> scripted fake worker integration (B-layer) ---------------
    //
    // These spawn the REAL ClaudeCodeBridge against fake-claude-worker.mjs (via
    // spawn_with_worker_path, no real SDK / API key). The fake echoes every
    // command it receives to stderr, which lands in relay logs — so we can pin
    // exactly what the bridge sent across settings changes. They need `node` on
    // PATH and skip gracefully otherwise.

    fn fake_worker_path() -> String {
        let crate_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = crate_dir
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".".to_string());
        format!("{workspace_root}/claude-worker/fake-claude-worker.mjs")
    }

    // Faithful deferred-start fake: unlike the dumb fake above it replays the
    // first user message asynchronously (after the start response), so it can
    // reproduce the timing window the remote "first message invisible" bug needs.
    fn pending_repro_worker_path() -> String {
        let crate_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = crate_dir
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".".to_string());
        format!("{workspace_root}/claude-worker/fake-claude-worker-pending-repro.mjs")
    }

    fn list_materialization_race_worker(temp: &tempfile::TempDir) -> String {
        let path = temp
            .path()
            .join("fake-claude-list-materialization-race.mjs");
        std::fs::write(
            &path,
            r#"#!/usr/bin/env node
import { createInterface } from "node:readline";

const REAL_ID = "claude-real-list-race";
let visibleToList = false;
const rl = createInterface({ input: process.stdin });

function send(value) {
  process.stdout.write(`${JSON.stringify(value)}\n`);
}

function thread(cwd = "/tmp") {
  return {
    id: REAL_ID,
    name: null,
    preview: "",
    cwd,
    updated_at: 1,
    source: "claude_code",
    status: "active",
    model_provider: "anthropic",
    provider: "claude_code",
  };
}

for await (const line of rl) {
  const cmd = JSON.parse(line);
  if (cmd.type === "start") {
    visibleToList = true;
    process.stderr.write("RACE START RECEIVED\n");
    setTimeout(() => {
      send({
        type: "session_started",
        provider: "claude_code",
        provider_session_id: REAL_ID,
        pending_thread_id: cmd.pending_thread_id,
        cwd: cmd.cwd,
      });
      send({
        type: "response",
        id: cmd.id,
        ok: true,
        result: { thread: thread(cmd.cwd) },
      });
    }, 1000);
    continue;
  }
  if (cmd.type === "list_sessions") {
    send({
      type: "response",
      id: cmd.id,
      ok: true,
      result: { threads: visibleToList ? [thread()] : [] },
    });
    continue;
  }
  if (cmd.type === "shutdown") process.exit(0);
  if (cmd.id !== undefined && cmd.id !== null) {
    send({ type: "response", id: cmd.id, ok: true, result: {} });
  }
}
"#,
        )
        .expect("write list/materialization race worker");
        path.to_string_lossy().to_string()
    }

    async fn spawn_fake_bridge() -> Option<(ClaudeCodeBridge, Arc<RwLock<RelayState>>)> {
        let (tx, _) = tokio::sync::watch::channel(0);
        let state = Arc::new(RwLock::new(RelayState::new(
            "/tmp".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        )));
        match ClaudeCodeBridge::spawn_with_worker_path(state.clone(), &fake_worker_path()).await {
            Ok(bridge) => Some((bridge, state)),
            Err(_) => {
                eprintln!("skipping bridge<->fake-worker test: node not available");
                None
            }
        }
    }

    #[tokio::test]
    async fn claude_reports_alias_targets_and_the_default_for_a_folder() {
        let Some((bridge, _state)) = spawn_fake_bridge().await else {
            return;
        };
        let catalog = ProviderBridge::list_models(&bridge)
            .await
            .expect("model/list");
        let opus = catalog.iter().find(|row| row.model == "opus[1m]");
        assert_eq!(
            opus.and_then(|row| row.resolved_model.as_deref()),
            Some("claude-opus-5-5[1m]")
        );
        // The fake echoes the folder, proving the probe is made for it.
        assert_eq!(
            ProviderBridge::default_model(&bridge, "/work/repo").await,
            Ok("claude-opus-5-5[1m]@/work/repo".to_string())
        );
    }

    #[tokio::test]
    async fn claude_lists_skills_for_the_folder_it_is_asked_about() {
        let Some((bridge, _state)) = spawn_fake_bridge().await else {
            return;
        };
        let skills = ProviderBridge::list_skills(&bridge, "any-thread", "/work/repo")
            .await
            .expect("skills/list answers")
            .expect("the worker reports skills at runtime");
        assert_eq!(
            skills
                .iter()
                .map(|skill| (skill.name.as_str(), skill.scope.as_str()))
                .collect::<Vec<_>>(),
            vec![("review", "repo"), ("mine", "global")]
        );
        assert_eq!(skills[0].description, "repo review for /work/repo");
        assert_eq!(skills[0].argument_hint.as_deref(), Some("<focus>"));
        assert_eq!(
            bridge.skill_invocation(),
            crate::provider::SkillInvocation::Slash,
            "Claude dispatches its own `/name`, so it never takes a skill by path"
        );
    }

    #[tokio::test]
    async fn list_fails_fast_while_a_deferred_start_materializes_its_stable_binding() {
        use std::collections::HashMap;

        let worker_dir = tempfile::TempDir::new().expect("worker tempdir");
        let worker_path = list_materialization_race_worker(&worker_dir);
        let (tx, _) = tokio::sync::watch::channel(0_u64);
        let relay = Arc::new(RwLock::new(RelayState::new(
            "/tmp".to_string(),
            tx.clone(),
            crate::state::SecurityProfile::private(),
        )));
        let bridge =
            match ClaudeCodeBridge::spawn_with_worker_path(relay.clone(), &worker_path).await {
                Ok(bridge) => Arc::new(bridge),
                Err(_) => {
                    eprintln!("skipping list/materialization race: node not available");
                    return;
                }
            };
        let mut providers: HashMap<String, Arc<dyn crate::provider::ProviderBridge>> =
            HashMap::new();
        providers.insert("claude_code".to_string(), bridge);
        let app = crate::state::AppState::from_parts(relay.clone(), providers, tx);

        let stable_id = app
            .start_session(crate::protocol::StartSessionInput {
                cwd: Some("/tmp".to_string()),
                initial_prompt: None,
                model: Some("claude-sonnet-4-6".to_string()),
                approval_policy: None,
                sandbox: None,
                effort: None,
                device_id: Some("device-1".to_string()),
                provider: Some("claude_code".to_string()),
                project_id: None,
            })
            .await
            .expect("deferred start")
            .active_thread_id
            .expect("stable session id");
        let send_app = app.clone();
        let send_session_id = stable_id.clone();
        let send = tokio::spawn(async move {
            send_app
                .send_message(crate::protocol::SendMessageInput {
                    text: "materialize".to_string(),
                    model: None,
                    effort: None,
                    device_id: Some("device-1".to_string()),
                    thread_id: send_session_id,
                })
                .await
        });
        assert!(
            wait_for_log(&relay, "RACE START RECEIVED", 5).await,
            "the provider start must be in flight before the list races it",
        );

        let during_start = timeout(
            Duration::from_millis(250),
            app.list_threads(50, Some("device-1".to_string())),
        )
        .await
        .expect("a provider list racing a deferred start must fail fast")
        .expect("the app degrades a busy provider list to cached rows");
        assert!(during_start.threads.iter().any(|row| row.id == stable_id));
        assert!(!during_start
            .threads
            .iter()
            .any(|row| row.id == "claude-real-list-race"));
        send.await
            .expect("send task")
            .expect("deferred turn materializes");

        let after = app
            .list_threads(50, Some("device-1".to_string()))
            .await
            .expect("list after materialization");
        assert!(after.threads.iter().any(|row| row.id == stable_id));
        assert!(!after
            .threads
            .iter()
            .any(|row| row.id == "claude-real-list-race"));
        let relay = relay.read().await;
        assert_eq!(
            relay
                .resolve_session_target(&stable_id)
                .expect("stable binding")
                .provider_handle,
            "claude-real-list-race",
        );
        assert!(relay
            .resolve_session_target("claude-real-list-race")
            .is_none());
    }

    /// A thread created with no opening prompt does not exist worker-side yet;
    /// the session is built on the FIRST turn, by a `start` command — not the
    /// `send` the already-materialised path uses. Team seats are all created
    /// this way, so putting effort only on `send` left the first turn (and for a
    /// reviewer, often the only turn) running at the SDK default.
    ///
    /// Found by review: the first version of this guard used an arbitrary
    /// session id, which took the `send` path and passed while the real one
    /// stayed broken.
    #[tokio::test]
    async fn the_first_turn_of_a_deferred_thread_carries_its_effort() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };

        let started = bridge
            .start_thread(
                StartThreadRequest::new("/tmp/deferred", "claude-opus-5", "default", "read-only")
                    .with_effort("medium"),
            )
            .await
            .expect("deferred start");
        assert!(
            started.started_turn_id.is_none(),
            "no prompt means no turn yet — this is the deferred path"
        );

        bridge
            .start_turn(&started.thread.id, "hello", "claude-opus-5", "medium", &[])
            .await
            .expect("first turn materialises the session");

        assert!(
            wait_for_log(
                &state,
                "type=start permissionMode=default model=claude-opus-5 effort=medium",
                5,
            )
            .await,
            "the session the first turn builds must carry the effort it was given",
        );
    }

    /// The other creation path: a thread that opens with a prompt is built
    /// immediately, and that `start` has to carry effort too.
    #[tokio::test]
    async fn a_thread_that_opens_with_a_prompt_carries_its_effort() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };

        bridge
            .start_thread(
                StartThreadRequest::new("/tmp/immediate", "claude-opus-5", "default", "read-only")
                    .with_initial_prompt(Some("go"))
                    .with_effort("xhigh"),
            )
            .await
            .expect("immediate start");

        assert!(
            wait_for_log(
                &state,
                "type=start permissionMode=default model=claude-opus-5 effort=xhigh",
                5,
            )
            .await,
            "a thread created with an opening turn runs that turn at the SDK default",
        );
    }

    /// A seat's MCP config must not carry a device identity: that is the
    /// Orchestrator's key, and it unlocks the write tools.
    #[test]
    fn a_seats_mcp_config_carries_the_run_and_no_device() {
        let config = seat_mcp_config("/tmp/claude-worker/worker.mjs", "run-7");
        let env = config["sealwire"]["env"].as_object().expect("env object");
        assert_eq!(
            env.get("SEALWIRE_SEAT_RUN_ID").and_then(|v| v.as_str()),
            Some("run-7")
        );
        assert!(env.get("SEALWIRE_DEVICE_ID").is_none(), "{env:?}");
        assert!(env.get("SEALWIRE_ASK_TOKEN").is_none(), "{env:?}");
        assert!(env.get("RELAY_API_TOKEN").is_none(), "{env:?}");
    }

    /// `tools: []` is how the Orchestrator is stripped down to a chat surface.
    /// A dev seat that inherited it could not edit the worktree it exists to
    /// edit, and a reviewer could not read it.
    #[tokio::test]
    async fn attaching_a_seat_leaves_its_coding_tools_alone() {
        let (_bridge, state) = match spawn_fake_bridge().await {
            Some(pair) => pair,
            None => return,
        };
        // The thread id has to be set explicitly: `TeamRun::new` leaves it empty,
        // and an empty id matches no seat, so the assertions below would pass
        // against the very regression they exist to catch.
        let thread_id = "seat-thread-1".to_string();
        let mut run = relay_api::team::TeamRun::new(
            "run-seat".to_string(),
            Default::default(),
            "/tmp/seat".to_string(),
            "device-1".to_string(),
        );
        run.tl_thread_id = thread_id.clone();
        run.status = relay_api::team::TeamRunStatus::Running;
        {
            let mut relay = state.write().await;
            relay.insert_team_run(run);
        }

        let mut cmd = json!({ "type": "send" });
        attach_orchestrator_session(
            &state,
            "/tmp/claude-worker/worker.mjs",
            &thread_id,
            &mut cmd,
        )
        .await;
        assert!(
            cmd.get("mcpServers").is_some(),
            "the seat never got its read-only server: {cmd}"
        );
        assert!(cmd.get("tools").is_none(), "{cmd}");
        assert!(cmd.get("allowedTools").is_none(), "{cmd}");
    }

    // Claude never applies the sandbox field, and the UI does not show it for Claude. A
    // full-access value left there (a fork from Pi carries one) must not unlock delegation.
    #[tokio::test]
    async fn a_claude_session_that_still_asks_gets_no_delegation_from_a_hidden_sandbox() {
        let (_bridge, state) = match spawn_fake_bridge().await {
            Some(pair) => pair,
            None => return,
        };
        let thread_id = "claude-thread-hidden-sandbox".to_string();
        state.write().await.remember_thread_settings(
            &thread_id,
            "never",
            "danger-full-access",
            "",
            "",
        );

        let mut cmd = json!({ "type": "send" });
        attach_orchestrator_session(
            &state,
            "/tmp/claude-worker/worker.mjs",
            &thread_id,
            &mut cmd,
        )
        .await;

        let allowed: Vec<&str> = cmd["allowedTools"]
            .as_array()
            .expect("peer tools are listed")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(allowed.len(), 1, "{cmd}");
        assert!(allowed[0].ends_with("__report_back"), "{cmd}");
    }

    #[tokio::test]
    async fn attaching_a_terminal_seat_keeps_seat_mcp_not_peer() {
        let (_bridge, state) = match spawn_fake_bridge().await {
            Some(pair) => pair,
            None => return,
        };
        let thread_id = "seat-thread-done".to_string();
        let mut run = relay_api::team::TeamRun::new(
            "run-done".to_string(),
            Default::default(),
            "/tmp/seat".to_string(),
            "device-1".to_string(),
        );
        run.tl_thread_id = thread_id.clone();
        run.status = relay_api::team::TeamRunStatus::Done;
        {
            let mut relay = state.write().await;
            relay.insert_team_run(run);
            relay.remember_thread_settings(&thread_id, "bypass", "workspace-write", "", "");
        }

        let mut cmd = json!({ "type": "send" });
        attach_orchestrator_session(
            &state,
            "/tmp/claude-worker/worker.mjs",
            &thread_id,
            &mut cmd,
        )
        .await;
        let env = cmd["mcpServers"]["sealwire"]["env"]
            .as_object()
            .expect("seat env");
        assert_eq!(
            env.get("SEALWIRE_SEAT_RUN_ID").and_then(|v| v.as_str()),
            Some("run-done"),
            "terminal Claude seats must keep seat MCP: {cmd}"
        );
        assert!(env.get("SEALWIRE_ASK_TOKEN").is_none(), "{env:?}");
        assert!(env.get("SEALWIRE_DEVICE_ID").is_none(), "{env:?}");
        assert!(cmd.get("allowedTools").is_none(), "{cmd}");
    }

    /// The relay resolves a reasoning effort for every Claude turn — it stores
    /// it per thread, clamps it to what the model supports, and shows it in the
    /// UI — and then `start_turn` bound it to `_effort` and never put it on the
    /// wire. Every effort control upstream was honest; the last hop was not, so
    /// picking "medium" on a Claude thread did nothing at all.
    #[tokio::test]
    async fn a_claude_turn_carries_the_effort_the_relay_resolved() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };

        bridge
            .start_turn("sess-effort", "hello", "claude-opus-5", "medium", &[])
            .await
            .expect("start_turn should send");

        assert!(
            wait_for_log(&state, "model=claude-opus-5 effort=medium", 5).await,
            "the turn dropped the effort the relay had already resolved",
        );
    }

    #[tokio::test]
    async fn start_turn_sends_the_threads_current_permission_mode() {
        // This is the Rust-side guard for the YOLO-still-prompts bug: a turn must
        // carry the thread's *current* settings, freshly read, not a stale mode.
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        {
            let mut relay = state.write().await;
            relay.activate_thread(
                test_thread("sess-1", "/tmp/x"),
                "/tmp/x",
                "claude-sonnet-4-6",
                "bypass",
                "workspace-write",
                "high",
                "device-1",
            );
        }

        bridge
            .start_turn("sess-1", "hello", "claude-sonnet-4-6", "high", &[])
            .await
            .expect("start_turn should send");
        assert!(
            wait_for_log(&state, "type=send permissionMode=bypassPermissions", 5).await,
            "first turn must reach the worker as bypassPermissions",
        );

        // The user flips the thread out of YOLO; the very next turn must carry the
        // new mode, proving settings are re-read per turn rather than cached.
        {
            let mut relay = state.write().await;
            relay.remember_thread_settings(
                "sess-1",
                "untrusted",
                "workspace-write",
                "high",
                "claude-sonnet-4-6",
            );
        }
        bridge
            .start_turn("sess-1", "again", "claude-sonnet-4-6", "high", &[])
            .await
            .expect("second start_turn should send");
        assert!(
            wait_for_log(&state, "type=send permissionMode=default", 5).await,
            "after flipping to untrusted the next turn must reach the worker as default",
        );
    }

    #[tokio::test]
    async fn start_turn_immediately_records_the_user_message_for_existing_session() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        let prompt = "long Claude follow-up ".repeat(512);
        {
            let mut relay = state.write().await;
            relay.activate_thread(
                test_thread("sess-1", "/tmp/x"),
                "/tmp/x",
                "claude-sonnet-4-6",
                "default",
                "workspace-write",
                "high",
                "device-1",
            );
        }

        let turn_id = bridge
            .start_turn("sess-1", &prompt, "claude-sonnet-4-6", "high", &[])
            .await
            .expect("start_turn should send")
            .expect("claude turn id");

        let snapshot = state.read().await.snapshot();
        let user_entry = snapshot
            .transcript
            .iter()
            .find(|entry| {
                entry.kind == TranscriptEntryKind::UserText
                    && entry.turn_id.as_deref() == Some(turn_id.as_str())
            })
            .expect("the user's message should be visible before worker replay events");
        assert_eq!(user_entry.text.as_deref(), Some(prompt.as_str()));
        assert_eq!(user_entry.status, "completed");
    }

    #[tokio::test]
    async fn start_turn_forwards_local_image_payloads_to_the_worker() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        {
            let mut relay = state.write().await;
            relay.activate_thread(
                test_thread("sess-image", "/tmp/x"),
                "/tmp/x",
                "claude-sonnet-4-6",
                "default",
                "workspace-write",
                "high",
                "device-1",
            );
        }
        let images = vec![ProviderImage {
            media_type: "image/png".to_string(),
            data: "iVBORw0KGgo=".to_string(),
        }];

        bridge
            .start_turn("sess-image", "", "claude-sonnet-4-6", "high", &images)
            .await
            .expect("image turn should reach the worker");

        assert!(
            wait_for_log(&state, "type=send permissionMode=default", 5).await
                && wait_for_log(&state, "images=1", 5).await,
            "the bridge command should carry one image without logging its data",
        );
        let transcript = state.read().await.snapshot().transcript;
        let user_entry = transcript
            .iter()
            .find(|entry| entry.kind == TranscriptEntryKind::UserText)
            .expect("image-only turn should have a visible user entry");
        assert_eq!(user_entry.text.as_deref(), Some("[Attached image]"));
    }

    #[tokio::test]
    async fn resume_thread_sends_its_mapped_permission_mode() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        {
            let mut relay = state.write().await;
            relay.upsert_thread(test_thread("sess-7", "/tmp/y"));
        }

        bridge
            .resume_thread("sess-7", "bypass", "workspace-write")
            .await
            .expect("resume should succeed");
        assert!(
            wait_for_log(
                &state,
                "type=resume permissionMode=bypassPermissions model=- effort=- session=sess-7",
                5,
            )
            .await,
            "resume must map its policy to bypassPermissions for the right session",
        );
    }

    fn canonical_temp_dir() -> (tempfile::TempDir, String) {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().canonicalize().expect("canonical tempdir");
        (dir, path.display().to_string())
    }

    async fn assert_every_query_path_sends(
        state: &Arc<RwLock<RelayState>>,
        commands: &[&str],
        sources: &str,
    ) {
        for command in commands {
            let kind = format!("type={command} ");
            assert!(
                wait_for_log(state, &kind, 5).await,
                "{command} never reached the worker"
            );
            let scoped = format!("sources={sources} force=");
            assert_eq!(
                count_worker_logs_containing_all(state, &[&kind, &scoped]).await,
                count_worker_logs_containing_all(state, &[&kind]).await,
                "every {command} must carry sources={sources}",
            );
        }
    }

    // A repo's `.claude/settings.json` hooks and `.mcp.json` servers run as the user
    // when a query is built, before any turn, so every command that builds one decides.
    #[tokio::test]
    async fn an_untrusted_folder_gets_only_the_users_settings_on_every_path() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        let (_dir, cwd) = canonical_temp_dir();
        state
            .write()
            .await
            .upsert_thread(test_thread("sess-u", &cwd));

        let mut request =
            StartThreadRequest::new(&cwd, "claude-sonnet-4-6", "default", "workspace-write");
        request.initial_prompt = Some("hi".into());
        bridge.start_thread(request).await.expect("start");
        bridge
            .resume_thread("sess-u", "default", "workspace-write")
            .await
            .expect("resume");
        bridge
            .start_turn("sess-u", "hello", "claude-sonnet-4-6", "", &[])
            .await
            .expect("send");
        ProviderBridge::list_skills(&bridge, "sess-u", &cwd)
            .await
            .expect("skills/list");
        ProviderBridge::default_model(&bridge, &cwd)
            .await
            .expect("model/default");
        ProviderBridge::list_models(&bridge)
            .await
            .expect("model/list");

        assert_every_query_path_sends(
            &state,
            &[
                "start",
                "resume",
                "send",
                "skills/list",
                "model/default",
                "model/list",
            ],
            "user",
        )
        .await;
    }

    #[tokio::test]
    async fn a_trusted_folder_also_loads_the_repos_own_settings() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        let (_dir, cwd) = canonical_temp_dir();
        {
            let mut relay = state.write().await;
            relay.trusted_workspaces.push(cwd.clone());
            relay.upsert_thread(test_thread("sess-t", &cwd));
        }

        // The deferred start: its `start` is only sent with the first message.
        let pending = bridge
            .start_thread(StartThreadRequest::new(
                &cwd,
                "claude-sonnet-4-6",
                "default",
                "workspace-write",
            ))
            .await
            .expect("deferred start");
        bridge
            .start_turn(&pending.thread.id, "first", "claude-sonnet-4-6", "", &[])
            .await
            .expect("first message");
        bridge
            .resume_thread("sess-t", "default", "workspace-write")
            .await
            .expect("resume");
        bridge
            .start_turn("sess-t", "hello", "claude-sonnet-4-6", "", &[])
            .await
            .expect("send");
        ProviderBridge::list_skills(&bridge, "sess-t", &cwd)
            .await
            .expect("skills/list");
        ProviderBridge::default_model(&bridge, &cwd)
            .await
            .expect("model/default");

        assert_every_query_path_sends(
            &state,
            &["start", "resume", "send", "skills/list", "model/default"],
            "user,project,local",
        )
        .await;
    }

    #[tokio::test]
    async fn withdrawing_trust_closes_only_sessions_that_loaded_the_repos_settings() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        let (_trusted_dir, trusted) = canonical_temp_dir();
        let (_other_dir, other) = canonical_temp_dir();
        {
            let mut relay = state.write().await;
            relay.trusted_workspaces.push(trusted.clone());
            relay.upsert_thread(test_thread("sess-t", &trusted));
            relay.upsert_thread(test_thread("sess-o", &other));
        }
        bridge
            .resume_thread("sess-t", "default", "workspace-write")
            .await
            .expect("resume trusted");
        bridge
            .resume_thread("sess-o", "default", "workspace-write")
            .await
            .expect("resume untrusted");

        state.write().await.trusted_workspaces.clear();
        ProviderBridge::refresh_workspace_trust(&bridge)
            .await
            .expect("refresh");

        assert!(
            wait_for_log(&state, "type=release_session ", 5).await,
            "a session still holding the repo's hooks and MCP servers was left running",
        );
        assert_eq!(
            count_worker_logs_containing_all(
                &state,
                &["type=release_session ", "session=sess-t ", "force=yes"]
            )
            .await,
            1
        );
        assert_eq!(
            count_worker_logs_containing_all(&state, &["type=release_session ", "session=sess-o "])
                .await,
            0,
            "a session that never loaded the repo's settings has nothing to drop",
        );
    }

    async fn pin_orchestrator_thread(state: &Arc<RwLock<RelayState>>, thread_id: &str, cwd: &str) {
        let mut relay = state.write().await;
        relay.test_set_orchestrator_pin(thread_id, "device-orch", "You are the Orchestrator.");
        relay.upsert_thread(test_thread(thread_id, cwd));
    }

    async fn wait_for_worker_log_count(
        state: &Arc<RwLock<RelayState>>,
        needles: &[&str],
        min_count: usize,
        timeout_secs: u64,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            if count_worker_logs_containing_all(state, needles).await >= min_count {
                return true;
            }
            if tokio::time::Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn orchestrator_send_carries_system_prompt_on_every_turn() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        pin_orchestrator_thread(&state, "orch-sess", "/tmp/orch").await;

        bridge
            .start_turn("orch-sess", "hello", "claude-sonnet-4-6", "high", &[])
            .await
            .expect("first orchestrator turn");
        assert!(
            wait_for_log(
                &state,
                "type=send permissionMode=default model=claude-sonnet-4-6 effort=high session=orch-sess",
                5,
            )
            .await
                && wait_for_log(&state, "systemPrompt=yes", 5).await,
            "the first orchestrator send must carry the secretary persona",
        );
        let after_first = count_worker_logs_containing_all(
            &state,
            &["type=send", "session=orch-sess", "systemPrompt=yes"],
        )
        .await;
        assert_eq!(
            after_first, 1,
            "expected exactly one persona-bearing send after the first turn",
        );

        bridge
            .start_turn("orch-sess", "again", "claude-sonnet-4-6", "high", &[])
            .await
            .expect("second orchestrator turn");
        assert!(
            wait_for_worker_log_count(
                &state,
                &["type=send", "session=orch-sess", "systemPrompt=yes"],
                2,
                5,
            )
            .await,
            "later orchestrator sends must re-send the persona, not drop it",
        );
    }

    async fn count_worker_logs_containing_all(
        state: &Arc<RwLock<RelayState>>,
        needles: &[&str],
    ) -> usize {
        state
            .read()
            .await
            .snapshot()
            .logs
            .iter()
            .filter(|log| needles.iter().all(|needle| log.message.contains(needle)))
            .count()
    }

    #[tokio::test]
    async fn orchestrator_resume_carries_system_prompt_after_worker_cold_start() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        pin_orchestrator_thread(&state, "orch-resume", "/tmp/orch").await;

        bridge
            .resume_thread("orch-resume", "never", "workspace-write")
            .await
            .expect("orchestrator resume");
        assert!(
            wait_for_log(
                &state,
                "type=resume permissionMode=acceptEdits model=- effort=- session=orch-resume",
                5,
            )
            .await
                && wait_for_log(&state, "systemPrompt=yes", 5).await,
            "orchestrator resume must reattach persona for a cold worker session",
        );
    }

    #[tokio::test]
    async fn deferred_start_materializes_with_its_permission_mode() {
        // A thread started without a prompt reaches the SDK on its first turn via a
        // `start` command — that command must carry the mode chosen at creation.
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };

        let result = bridge
            .start_thread(StartThreadRequest::new(
                "/tmp/d",
                "claude-sonnet-4-6",
                "bypass",
                "workspace-write",
            ))
            .await
            .expect("deferred start");
        let pending_id = result.thread.id.clone();
        assert!(
            pending_id.starts_with("claude-pending-"),
            "deferred start should yield a pending id, got {pending_id}",
        );

        bridge
            .start_turn(
                &pending_id,
                "first message",
                "claude-sonnet-4-6",
                "high",
                &[],
            )
            .await
            .expect("the first turn creates the session");
        assert!(
            wait_for_log(&state, "type=start permissionMode=bypassPermissions", 5).await,
            "the materializing `start` must carry the deferred thread's mode",
        );
        assert!(
            wait_for_log(&state, "prompt=yes", 5).await,
            "the materializing `start` must include the first user message",
        );
    }

    /// A start carrying its first message builds the SDK session right there, so the
    /// peer tools have to go on that `start`, judged from the request's permissions.
    #[tokio::test]
    async fn a_start_with_a_first_message_attaches_the_tools_its_permissions_allow() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        let start_line = |cwd: &'static str| {
            let state = state.clone();
            async move {
                let relay = state.read().await;
                relay
                    .snapshot()
                    .logs
                    .iter()
                    .map(|log| log.message.clone())
                    .find(|line| {
                        line.contains("type=start") && line.contains(&format!("cwd={cwd} "))
                    })
                    .unwrap_or_default()
            }
        };

        let wide = ProviderBridge::start_thread(
            &bridge,
            StartThreadRequest::new("/tmp/wide", "claude-haiku", "bypass", "workspace-write")
                .with_initial_prompt(Some("hello")),
        )
        .await
        .expect("immediate start");
        assert!(wait_for_log(&state, "cwd=/tmp/wide ", 5).await);
        let line = start_line("/tmp/wide").await;
        // Minted for this start and now bound to the session it started.
        let token = state.write().await.ask_token_for_thread(&wide.thread.id);
        let server = crate::provider::relay_mcp_server_name(&token);
        assert!(line.contains(&format!("mcp={server} ")), "{line}");
        assert!(line.contains(&format!("mcp__{server}__delegate")), "{line}");

        ProviderBridge::start_thread(
            &bridge,
            StartThreadRequest::new("/tmp/narrow", "claude-haiku", "untrusted", "read-only")
                .with_initial_prompt(Some("hello")),
        )
        .await
        .expect("immediate start");
        assert!(wait_for_log(&state, "cwd=/tmp/narrow ", 5).await);
        let line = start_line("/tmp/narrow").await;
        assert!(
            line.contains("__report_back"),
            "every session can answer: {line}"
        );
        assert!(
            !line.contains("__delegate"),
            "a narrow session brings in nobody: {line}"
        );
    }

    /// Through the relay: the session keeps the token its `start` carried, so the next
    /// message neither rebuilds the SDK session nor hides `delegate` from the listing.
    #[tokio::test]
    async fn a_session_started_with_a_message_keeps_its_tools_on_the_next_message() {
        use std::collections::HashMap;

        let (tx, _rx) = tokio::sync::watch::channel(0_u64);
        let relay = Arc::new(RwLock::new(RelayState::new(
            "/tmp".to_string(),
            tx.clone(),
            crate::state::SecurityProfile::private(),
        )));
        let bridge = match ClaudeCodeBridge::spawn_with_worker_path(
            relay.clone(),
            &fake_worker_path(),
        )
        .await
        {
            Ok(bridge) => bridge,
            Err(_) => {
                eprintln!("skipping: claude worker not available (node missing)");
                return;
            }
        };
        let mut providers: HashMap<String, Arc<dyn crate::provider::ProviderBridge>> =
            HashMap::new();
        providers.insert("claude_code".to_string(), Arc::new(bridge));
        let app = crate::state::AppState::from_parts(relay.clone(), providers, tx);

        let session_id = app
            .start_session(crate::protocol::StartSessionInput {
                cwd: Some("/tmp".to_string()),
                initial_prompt: Some("call the delegate tool".to_string()),
                model: Some("haiku".to_string()),
                approval_policy: Some("bypass".to_string()),
                sandbox: None,
                effort: None,
                device_id: Some("device-1".to_string()),
                provider: Some("claude_code".to_string()),
                project_id: None,
            })
            .await
            .expect("start with a first message")
            .active_thread_id
            .expect("session");
        let token = relay.write().await.ask_token_for_thread(&session_id);
        let listed: Vec<String> = app
            .list_peer_tools_for(&token)
            .await
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert!(listed.iter().any(|name| name == "delegate"), "{listed:?}");

        // The fake worker does not finish turns started by `start`.
        {
            let mut relay = relay.write().await;
            relay.set_active_turn(None);
            relay.set_thread_status(&session_id, "idle".to_string(), Vec::new());
        }

        app.send_message(crate::protocol::SendMessageInput {
            text: "and again".to_string(),
            model: None,
            effort: None,
            device_id: Some("device-1".to_string()),
            thread_id: session_id.clone(),
        })
        .await
        .expect("second message");
        assert!(wait_for_log(&relay, "type=send", 5).await);
        let server = crate::provider::relay_mcp_server_name(&token);
        let relay = relay.read().await;
        let lines: Vec<String> = relay
            .snapshot()
            .logs
            .iter()
            .map(|log| log.message.clone())
            .filter(|line| line.contains("type=start") || line.contains("type=send"))
            .collect();
        assert!(!lines.is_empty());
        for line in &lines {
            assert!(line.contains(&format!("mcp={server} ")), "{line}");
        }
    }

    #[tokio::test]
    async fn blank_new_claude_session_sends_its_first_message_through_appstate() {
        // Reproduces the browser flow for a "blank new session": the UI starts a
        // Claude thread with no initial prompt (stable relay id -> pending handle),
        // then the user types the first message into the composer and hits send,
        // which POSTs /api/session/message -> AppState::send_message. This must
        // route to the Claude bridge by the pending handle and succeed without
        // changing the public id.
        use std::collections::HashMap;

        let (tx, _rx) = tokio::sync::watch::channel(0_u64);
        let relay = Arc::new(RwLock::new(RelayState::new(
            "/tmp".to_string(),
            tx.clone(),
            crate::state::SecurityProfile::private(),
        )));
        let bridge = match ClaudeCodeBridge::spawn_with_worker_path(
            relay.clone(),
            &pending_repro_worker_path(),
        )
        .await
        {
            Ok(bridge) => bridge,
            Err(_) => {
                eprintln!("skipping: claude worker not available (node missing)");
                return;
            }
        };
        let mut providers: HashMap<String, Arc<dyn crate::provider::ProviderBridge>> =
            HashMap::new();
        providers.insert("claude_code".to_string(), Arc::new(bridge));
        let app = crate::state::AppState::from_parts(relay.clone(), providers, tx);

        // 1. Blank new session: deferred start with no initial prompt.
        let start = app
            .start_session(crate::protocol::StartSessionInput {
                cwd: Some("/tmp".to_string()),
                initial_prompt: None,
                model: Some("claude-sonnet-4-6".to_string()),
                approval_policy: None,
                sandbox: None,
                effort: None,
                device_id: Some("device-1".to_string()),
                provider: Some("claude_code".to_string()),
                project_id: None,
            })
            .await
            .expect("deferred start should succeed");
        let session_id = start
            .active_thread_id
            .clone()
            .expect("a blank session must leave an active relay session");
        assert!(
            session_id.starts_with("session-"),
            "blank start should yield a stable relay id, got {session_id}",
        );
        let pending_handle = relay
            .read()
            .await
            .resolve_session_target(&session_id)
            .expect("the blank session has a provider binding")
            .provider_handle;
        assert!(pending_handle.starts_with("claude-pending-"));
        assert_ne!(session_id, pending_handle);

        // Regression: the blank conversation must show up in the thread list even
        // though the claude bridge can't list a session the SDK has not created yet
        // (the fake worker returns no sessions). Without preserving the active
        // thread, `list_threads` would overwrite it away and the new session would
        // "never appear" in the sidebar.
        let listed = app
            .list_threads(50, Some("device-1".to_string()))
            .await
            .expect("list_threads should succeed");
        assert!(
            listed.threads.iter().any(|thread| thread.id == session_id),
            "blank Claude session must remain in the thread list under its stable id, got {:?}",
            listed
                .threads
                .iter()
                .map(|thread| thread.id.as_str())
                .collect::<Vec<_>>(),
        );

        // Open another blank thread first so the original pending thread is no
        // longer the relay's live projection. Its first send must still create and
        // focus the correct real Claude session.
        let second = app
            .start_session(crate::protocol::StartSessionInput {
                cwd: Some("/tmp".to_string()),
                initial_prompt: None,
                model: Some("claude-sonnet-4-6".to_string()),
                approval_policy: None,
                sandbox: None,
                effort: None,
                device_id: Some("device-1".to_string()),
                provider: Some("claude_code".to_string()),
                project_id: None,
            })
            .await
            .expect("second deferred start should succeed");
        let second_session_id = second
            .active_thread_id
            .expect("second blank session must become live");

        // 2. Type the first message into the original blank composer and send it.
        let result = app
            .send_message(crate::protocol::SendMessageInput {
                text: "first message".to_string(),
                model: None,
                effort: None,
                device_id: Some("device-1".to_string()),
                thread_id: session_id.clone(),
            })
            .await
            .expect("sending the first message to a background blank session should succeed");

        let focused_id = result
            .active_thread_id
            .expect("targeted send should focus the original relay session");
        assert_ne!(focused_id, second_session_id);
        assert_eq!(focused_id, session_id);
        assert!(
            result
                .transcript
                .iter()
                .any(|entry| entry.text.as_deref() == Some("first message")),
            "the focused session must contain the targeted first message"
        );
    }

    // ----------------------------------------------------------------------
    // Regression for the Claude remote "first message invisible until refresh"
    // bug. The pending path now records the first user message synchronously
    // (like an existing-session send), so it is in the very first snapshot
    // rather than only arriving via the worker's async replay. The faithful fake
    // worker still replays the message afterwards, which lets us prove the live
    // record and the replay collapse to ONE idempotent entry.
    // ----------------------------------------------------------------------

    /// The pending first message is projected the instant `send_message`
    /// returns — and the worker's later `user_message` replay does not duplicate
    /// it, because both carry the relay-minted ids.
    #[tokio::test]
    async fn pending_first_message_is_recorded_synchronously_without_duplicate() {
        use std::collections::HashMap;

        let (tx, _rx) = tokio::sync::watch::channel(0_u64);
        let relay = Arc::new(RwLock::new(RelayState::new(
            "/tmp".to_string(),
            tx.clone(),
            crate::state::SecurityProfile::private(),
        )));
        let bridge = match ClaudeCodeBridge::spawn_with_worker_path(
            relay.clone(),
            &pending_repro_worker_path(),
        )
        .await
        {
            Ok(bridge) => bridge,
            Err(_) => {
                eprintln!("skipping: claude worker not available (node missing)");
                return;
            }
        };
        let mut providers: HashMap<String, Arc<dyn crate::provider::ProviderBridge>> =
            HashMap::new();
        providers.insert("claude_code".to_string(), Arc::new(bridge));
        let app = crate::state::AppState::from_parts(relay.clone(), providers, tx);

        // Blank new session -> stable relay id backed by a pending provider handle.
        let start = app
            .start_session(crate::protocol::StartSessionInput {
                cwd: Some("/tmp".to_string()),
                initial_prompt: None,
                model: Some("claude-sonnet-4-6".to_string()),
                approval_policy: None,
                sandbox: None,
                effort: None,
                device_id: Some("device-1".to_string()),
                provider: Some("claude_code".to_string()),
                project_id: None,
            })
            .await
            .expect("deferred start should succeed");
        let session_id = start
            .active_thread_id
            .clone()
            .expect("a blank session must leave an active relay session");
        assert!(
            session_id.starts_with("session-"),
            "blank start should yield a stable relay id, got {session_id}",
        );
        let pending_handle = relay
            .read()
            .await
            .resolve_session_target(&session_id)
            .expect("the blank session has a provider binding")
            .provider_handle;
        assert!(pending_handle.starts_with("claude-pending-"));
        assert_ne!(session_id, pending_handle);

        // The user types a LONG first message (their empirical trigger) and sends.
        let first_message = "This is the user's first long message. ".repeat(64);
        assert!(first_message.chars().count() > 1_200);
        app.send_message(crate::protocol::SendMessageInput {
            text: first_message.clone(),
            model: None,
            effort: None,
            device_id: Some("device-1".to_string()),
            thread_id: session_id.clone(),
        })
        .await
        .expect("sending the first message should succeed");

        // FIXED: the very first snapshot after send already carries the user's
        // message — no waiting on the worker's async replay, no refresh.
        let immediate = relay.read().await.snapshot();
        assert_eq!(
            immediate.active_thread_id.as_deref(),
            Some(session_id.as_str())
        );
        let immediate_match = immediate.transcript.iter().find(|entry| {
            entry.kind == TranscriptEntryKind::UserText
                && entry.text.as_deref().map(str::trim) == Some(first_message.trim())
        });
        let immediate_turn_id = immediate_match
            .expect(
                "REGRESSION: the pending first message must be projected \
                 synchronously, in the snapshot available the moment send returns",
            )
            .turn_id
            .clone();

        // It carries the relay-minted turn id (claude-turn-N), matching the
        // active turn — not the worker's own replay id. (Fixes the divergence
        // the investigation flagged as doc finding #2.)
        assert!(
            immediate_turn_id
                .as_deref()
                .is_some_and(|id| id.starts_with("claude-turn-")),
            "the projected message must carry the relay turn id, got {immediate_turn_id:?}",
        );

        // Let the worker's async `user_message` replay land, then prove it did
        // NOT create a second copy: same ids in -> one idempotent entry.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let after_replay = relay.read().await.snapshot();
        let user_entries = after_replay
            .transcript
            .iter()
            .filter(|entry| {
                entry.kind == TranscriptEntryKind::UserText
                    && entry.text.as_deref().map(str::trim) == Some(first_message.trim())
            })
            .count();
        assert_eq!(
            user_entries, 1,
            "the worker's replay must upsert onto the live entry, not duplicate it",
        );
    }

    fn relay_with_active_thread() -> RelayState {
        let (tx, _rx) = tokio::sync::watch::channel(0_u64);
        let mut relay = RelayState::new(
            "/tmp".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        );
        relay.activate_thread(
            test_thread("sess-1", "/tmp"),
            "/tmp",
            "claude-sonnet-4-6",
            "default",
            "workspace-write",
            "high",
            "device-1",
        );
        relay
    }

    /// The length amplifier, fixed: a long user message used to be clipped to a
    /// 1200-char "…"-preview in the remote snapshot (so it depended on a
    /// follow-up hydration fetch, the second leg of the disappearance). Now the
    /// remote-surface compaction ships the user's own text in full, so the phone
    /// shows it straight from the snapshot — short OR long.
    #[tokio::test]
    async fn remote_surface_keeps_user_message_text_in_full() {
        let mut relay = relay_with_active_thread();

        let short_message = "hi there, one quick question about the build".to_string();
        // Well over the old 1200-char per-entry cap, but small enough that the
        // whole snapshot still fits the remote byte budget.
        let long_message = "word ".repeat(400); // 2000 chars
        assert!(short_message.chars().count() < 1_200);
        assert!(long_message.chars().count() > 1_200);

        relay.upsert_user_message(
            "user:short".to_string(),
            short_message.clone(),
            "turn-short".to_string(),
        );
        relay.upsert_user_message(
            "user:long".to_string(),
            long_message.clone(),
            "turn-long".to_string(),
        );

        let remote = relay
            .snapshot()
            .compact_for(crate::protocol::SessionSnapshotCompactProfile::RemoteSurface);

        let short_entry = remote
            .transcript
            .iter()
            .find(|entry| entry.item_id.as_deref() == Some("user:short"))
            .expect("short entry present");
        let long_entry = remote
            .transcript
            .iter()
            .find(|entry| entry.item_id.as_deref() == Some("user:long"))
            .expect("long entry present");

        assert_eq!(
            short_entry.text.as_deref(),
            Some(short_message.as_str()),
            "short user message must reach the remote surface intact",
        );
        assert_eq!(
            long_entry.text.as_deref(),
            Some(long_message.as_str()),
            "FIX: a long user message must now reach the remote surface in full, \
             not as a clipped preview",
        );
        assert!(
            !remote.transcript_truncated,
            "with only (full) user messages the remote snapshot is not truncated, \
             so the phone needs no hydration to show them",
        );
    }

    /// Backstop: the byte-budget pass still bounds a pathologically large user
    /// message, so exempting user text from the per-entry cap can't blow the
    /// remote frame. Such a giant message clips and flags the snapshot truncated
    /// (the phone then hydrates the rest) — the honesty invariant holds.
    #[tokio::test]
    async fn remote_surface_still_bounds_a_pathologically_long_user_message() {
        let mut relay = relay_with_active_thread();

        let giant_message = "word ".repeat(8_000); // 40k chars, far over the byte budget
        relay.upsert_user_message(
            "user:giant".to_string(),
            giant_message.clone(),
            "turn-giant".to_string(),
        );

        let remote = relay
            .snapshot()
            .compact_for(crate::protocol::SessionSnapshotCompactProfile::RemoteSurface);
        let giant_entry = remote
            .transcript
            .iter()
            .find(|entry| entry.item_id.as_deref() == Some("user:giant"))
            .expect("giant entry present");

        assert!(
            giant_entry.text.as_deref().map(str::len).unwrap_or(0) < giant_message.len(),
            "an over-budget user message must still be clipped by the byte-budget backstop",
        );
        assert!(
            remote.transcript_truncated,
            "clipping the giant message must flag the snapshot truncated so the \
             phone hydrates the remainder",
        );
    }

    /// The seam bug this caught: both halves were tested and neither was wired.
    /// The bridge forwards `SEALWIRE_DEVICE_ID` (its own test proves it) and every
    /// relay op calls `require_device_id`, which REJECTS `None` — so a config that
    /// omits it yields a toolset where every single call fails "device_id is
    /// required", with nothing in either unit suite to say so.
    #[test]
    fn the_orchestrator_mcp_config_carries_an_identity_to_act_as() {
        let config = orchestrator_mcp_config("/tmp/claude-worker/worker.mjs", "device-1");
        let env = &config["sealwire"]["env"];
        assert_eq!(
            env["SEALWIRE_DEVICE_ID"], "device-1",
            "without this every tool call is refused: {config}"
        );
        assert!(env["SEALWIRE_RELAY_URL"]
            .as_str()
            .unwrap()
            .starts_with("http://"));
    }

    /// The bridge must resolve beside the worker that is actually running, not
    /// beside the one a default path would guess — a custom `CLAUDE_WORKER_PATH`
    /// (which the integration tests use) would otherwise point at another tree.
    #[test]
    fn the_mcp_bridge_resolves_beside_its_worker() {
        let config = orchestrator_mcp_config("/custom/tree/claude-worker/worker.mjs", "d");
        assert_eq!(
            config["sealwire"]["args"][0],
            "/custom/tree/claude-worker/orchestrator-mcp.mjs"
        );
    }

    #[tokio::test]
    async fn start_thread_with_prompt_sends_start_and_returns_a_thread() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };

        let result = bridge
            .start_thread(
                StartThreadRequest::new("/tmp/z", "claude-sonnet-4-6", "bypass", "workspace-write")
                    .with_initial_prompt(Some("hi there")),
            )
            .await
            .expect("start_thread with prompt");
        assert!(!result.thread.id.is_empty());
        assert!(
            wait_for_log(&state, "type=start permissionMode=bypassPermissions", 5).await,
            "an immediate start must reach the worker as a `start` with the mapped mode",
        );
    }

    // --- native forking ----------------------------------------------------
    //
    // A claude_code -> claude_code fork must reach the SDK's `forkSession` via
    // the worker. Without it the bridge inherits `ProviderBridge::fork_thread`'s
    // default `Ok(None)` and every Claude fork silently degrades to the lossy
    // truncated-text replay path.
    #[tokio::test]
    async fn fork_thread_sends_fork_session_with_the_mapped_message_uuid() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };

        let result = bridge
            .fork_thread(ProviderForkRequest {
                source_thread_id: "sess-src".to_string(),
                up_to_item_id: Some("assistant:11111111-2222-4333-8444-555555555555".to_string()),
                cwd: "/tmp/fork".to_string(),
                model: "claude-sonnet-4-6".to_string(),
                approval_policy: "bypass".to_string(),
                sandbox: "workspace-write".to_string(),
            })
            .await
            .expect("fork_thread should reach the worker");

        let started = result.expect("claude must fork NATIVELY, not degrade to transcript replay");
        assert_eq!(started.thread.id, "sess-src-fork");
        assert_eq!(started.thread.provider, "claude_code");
        assert_eq!(started.thread.source, "claude_code");
        assert_eq!(started.thread.cwd, "/tmp/fork");
        assert_eq!(
            started.thread.forked_from, None,
            "the caller stamps lineage"
        );
        assert!(!started.consumed_initial_prompt);
        assert!(started.initial_user_message.is_none());
        assert!(started.started_turn_id.is_none());

        // The transcript item id must reach the worker stripped to the bare SDK
        // message uuid — sending `assistant:<uuid>` would branch at nothing.
        assert!(
            wait_for_log(
                &state,
                "WORKER RECV type=fork_session permissionMode=- model=- effort=- session=sess-src \
                 prompt=no cwd=/tmp/fork \
                 upTo=11111111-2222-4333-8444-555555555555 upToKey=yes",
                5,
            )
            .await,
            "bridge did not send fork_session with the mapped message uuid",
        );
    }

    #[tokio::test]
    async fn fork_thread_without_a_branch_point_omits_up_to_message_id() {
        // Forking the whole thread must NOT send an empty/null branch point —
        // the SDK branches at the tip only when `upToMessageId` is absent.
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };

        bridge
            .fork_thread(ProviderForkRequest {
                source_thread_id: "sess-tip".to_string(),
                up_to_item_id: None,
                cwd: "/tmp/fork".to_string(),
                model: "claude-sonnet-4-6".to_string(),
                approval_policy: "default".to_string(),
                sandbox: "workspace-write".to_string(),
            })
            .await
            .expect("fork_thread should reach the worker")
            .expect("whole-thread fork is native");

        // `upToKey=no` asserts the KEY is absent, not merely null — the SDK
        // branches at the tip only when `upToMessageId` is omitted.
        assert!(
            wait_for_log(&state, "type=fork_session", 5).await,
            "bridge did not send fork_session at all",
        );
        assert!(
            wait_for_log(
                &state,
                "session=sess-tip prompt=no cwd=/tmp/fork upTo=- upToKey=no",
                5
            )
            .await,
            "a tip fork must omit the branch point entirely",
        );
    }

    // The source's own folder may be gone (a worktree removed once merged), and the
    // SDK only finds a session under the folder it was recorded in.
    #[tokio::test]
    async fn fork_thread_finds_the_source_by_its_own_folder_not_the_destination() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };
        state
            .write()
            .await
            .upsert_thread(test_thread("sess-gone", "/repo/.claude/worktrees/gone"));

        bridge
            .fork_thread(ProviderForkRequest {
                source_thread_id: "sess-gone".to_string(),
                up_to_item_id: None,
                cwd: "/repo".to_string(),
                model: "claude-sonnet-4-6".to_string(),
                approval_policy: "default".to_string(),
                sandbox: "workspace-write".to_string(),
            })
            .await
            .expect("fork_thread should reach the worker")
            .expect("a fork into another folder is still native");

        assert!(
            wait_for_log(
                &state,
                "session=sess-gone prompt=no cwd=/repo upTo=- upToKey=no",
                5
            )
            .await,
            "the destination must still ride as `cwd`",
        );
        assert!(
            wait_for_log(&state, "sourceCwd=/repo/.claude/worktrees/gone", 5).await,
            "the source must be looked up in its own folder",
        );
    }

    #[tokio::test]
    async fn a_new_fork_is_read_from_its_destination_before_it_has_a_relay_row() {
        let Some((bridge, state)) = spawn_fake_bridge().await else {
            return;
        };

        let started = bridge
            .fork_thread(ProviderForkRequest {
                source_thread_id: "sess-gone".to_string(),
                up_to_item_id: None,
                cwd: "/repo/fork-target".to_string(),
                model: "claude-sonnet-4-6".to_string(),
                approval_policy: "default".to_string(),
                sandbox: "workspace-write".to_string(),
            })
            .await
            .expect("fork request")
            .expect("native fork");

        bridge
            .read_thread_in_cwd(&started.thread.id, &started.thread.cwd)
            .await
            .expect("the destination-scoped read should find the new fork");
        bridge
            .read_thread_transcript_page_in_cwd(&started.thread.id, None, &started.thread.cwd)
            .await
            .expect("the destination-scoped page read should find the new fork");

        assert!(
            wait_for_log(
                &state,
                "type=read_session permissionMode=- model=- effort=- session=sess-gone-fork prompt=no cwd=/repo/fork-target",
                5,
            )
            .await,
            "the first read must carry the fork destination even though no relay row exists yet",
        );
        assert!(
            wait_for_log(
                &state,
                "type=read_session_page permissionMode=- model=- effort=- session=sess-gone-fork prompt=no cwd=/repo/fork-target",
                5,
            )
            .await,
            "the first paged read must also carry the fork destination",
        );
    }

    // Calls the SHIPPED bridge rather than comparing constants to literals:
    // removing the override must fail here. The capability must agree with
    // fork_thread — claiming native while replaying makes the UI tell the user
    // context was preserved when it was not.
    #[tokio::test]
    async fn the_claude_bridge_declares_the_capability_it_implements() {
        let Some((bridge, _state)) = spawn_fake_bridge().await else {
            return;
        };
        let capability = ProviderBridge::fork_capability(&bridge);
        assert!(capability.native_fork, "claude implements fork_thread");
        assert!(
            capability.native_fork_at_message,
            "the SDK fork takes upToMessageId"
        );
    }

    #[tokio::test]
    async fn fork_thread_on_a_pending_thread_falls_back_to_replay() {
        // A `claude-pending-…` thread has no SDK session yet, so there is
        // nothing to fork. That must be a graceful `Ok(None)` (replay) rather
        // than an error that fails the whole fork.
        let Some((bridge, _state)) = spawn_fake_bridge().await else {
            return;
        };

        let result = bridge
            .fork_thread(ProviderForkRequest {
                source_thread_id: "claude-pending-abc-1".to_string(),
                up_to_item_id: None,
                cwd: "/tmp/fork".to_string(),
                model: "claude-sonnet-4-6".to_string(),
                approval_policy: "default".to_string(),
                sandbox: "workspace-write".to_string(),
            })
            .await
            .expect("a pending fork must not be an error");
        assert!(
            result.is_none(),
            "a pending thread has no SDK session; the caller must fall back to replay",
        );
    }

    #[tokio::test]
    async fn fork_thread_at_an_unmappable_item_falls_back_to_replay() {
        // Only `assistant:<uuid>` / `user:<uuid>` carry an SDK message uuid. A
        // `tool:` item (or an unprefixed id) cannot be mapped, and guessing
        // would branch at the WRONG message — fall back to replay, which
        // truncates correctly.
        let Some((bridge, _state)) = spawn_fake_bridge().await else {
            return;
        };

        for item_id in ["tool:toolu_123", "turn-diff-7", "assistant:", "user:"] {
            let result = bridge
                .fork_thread(ProviderForkRequest {
                    source_thread_id: "sess-src".to_string(),
                    up_to_item_id: Some(item_id.to_string()),
                    cwd: "/tmp/fork".to_string(),
                    model: "claude-sonnet-4-6".to_string(),
                    approval_policy: "default".to_string(),
                    sandbox: "workspace-write".to_string(),
                })
                .await
                .expect("an unmappable fork point must not be an error");
            assert!(
                result.is_none(),
                "`{item_id}` has no SDK message uuid; the caller must fall back to replay",
            );
        }
    }

    #[test]
    fn fork_point_message_uuid_only_maps_message_items() {
        assert_eq!(
            fork_point_message_uuid("assistant:abc-123"),
            Some("abc-123".to_string()),
        );
        assert_eq!(
            fork_point_message_uuid("user:abc-123"),
            Some("abc-123".to_string()),
        );
        assert_eq!(fork_point_message_uuid("tool:toolu_1"), None);
        assert_eq!(fork_point_message_uuid("abc-123"), None);
        assert_eq!(fork_point_message_uuid("assistant:"), None);
    }

    // A completion for a turn a newer one has replaced settles NOTHING — not the live
    // turn, and not the turn it names either.
    //
    // The tempting other choice is to end the named turn, so a caller waiting on it
    // hears something before its budget runs out. It cannot be done safely: the worker
    // can stamp a terminal with a turn that has not run yet (`armSpontaneousTurn` in
    // worker.mjs, and `a_mis_stamped_completion_cannot_settle_a_spontaneous_turn`
    // below), and the relay has no record that tells a mis-stamp from a genuine
    // supersession — the only evidence "this turn ran" would be its own optimistic
    // seed, set on exactly the same race. Ending a turn before it starts is the
    // original `/delegate` bug from the other side, so the slow refusal wins.
    #[tokio::test]
    async fn a_superseded_claude_completion_ends_neither_turn() {
        let state = test_relay_with_active_b().await;
        {
            let mut relay = state.write().await;
            relay.set_active_turn(Some("turn-1".to_string()));
            relay.set_active_turn(Some("turn-2".to_string()));
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "thread-b",
                "turn_id": "turn-1"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(
            relay.turn_terminal("thread-b", "turn-1"),
            None,
            "a terminal that disagrees with the live turn is not trustworthy enough to \
             end anything — see this test's comment for the cost we accept instead"
        );
        assert_eq!(
            relay
                .runtime_for_thread("thread-b")
                .and_then(|runtime| runtime.active_turn_id.clone())
                .as_deref(),
            Some("turn-2"),
            "and the turn actually running must be left alone"
        );
    }

    // A tool that FAILED must not settle as "completed". The worker already reports
    // `is_error: true` on the result event (see sdk-mapping.mjs), but the relay recorded
    // every tool result with a hardcoded "completed" and never read the flag — so a
    // failed Edit rendered exactly like a successful one, and anything downstream that
    // reasons about whether a write landed (e.g. the workspace-diff root suggestion)
    // saw a success.
    #[tokio::test]
    async fn a_failed_tool_result_is_recorded_as_failed_not_completed() {
        let state = test_relay_with_active_b().await;

        handle_worker_event(
            json!({
                "type": "tool_call_result",
                "provider_session_id": "thread-b",
                "id": "toolu_fail",
                "turn_id": "turn-b",
                "is_error": true,
                "tool": {
                    "item_type": "fileChange",
                    "name": "Edit",
                    "title": "Edit",
                    "detail": null,
                    "query": null,
                    "path": "/tmp/b/x.rs",
                    "url": null,
                    "command": null,
                    "input_preview": null,
                    "result_preview": "String to replace not found",
                    "diff": null,
                    "file_changes": []
                }
            }),
            &state,
        )
        .await;

        let snapshot = state.read().await.snapshot();
        let entry = snapshot
            .transcript
            .iter()
            .find(|entry| entry.item_id.as_deref() == Some("tool:toolu_fail"))
            .expect("the failed tool must still appear in the transcript");
        assert_eq!(
            entry.status, "failed",
            "a tool result carrying is_error must be recorded as failed"
        );
    }

    // A background thread's file edits never got a turn summary at all: only the Active
    // branch called `ensure_claude_turn_diff_entry`, and the collector behind it reads the
    // SELECTED runtime, so even reaching it would have summed the wrong thread's changes.
    #[tokio::test]
    async fn a_background_turn_gets_its_own_file_change_summary() {
        let state = test_relay_with_active_b().await;
        {
            let mut relay = state.write().await;
            relay.bg_set_active_turn(
                "thread-a",
                Some("turn-a".to_string()),
                crate::state::unix_now(),
            );
        }

        handle_worker_event(
            json!({
                "type": "tool_call_result",
                "provider_session_id": "thread-a",
                "id": "toolu_bg",
                "turn_id": "turn-a",
                "tool": {
                    "item_type": "fileChange",
                    "name": "Edit",
                    "title": "Edit",
                    "detail": null,
                    "query": null,
                    "path": "/tmp/a/bg.rs",
                    "url": null,
                    "command": null,
                    "input_preview": null,
                    "result_preview": "ok",
                    "diff": null,
                    "file_changes": []
                }
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        let background = relay
            .runtime_for_thread("thread-a")
            .expect("background runtime");
        let summary = background
            .transcript
            .iter()
            .find(|entry| entry.relay_item_id.as_deref() == Some("turn-diff:turn-a"));
        assert!(
            summary.is_some(),
            "the background turn's edits must be summarised too, got rows: {:?}",
            background
                .transcript
                .iter()
                .map(|entry| entry.row_id.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            relay
                .runtime_for_thread("thread-b")
                .map(|runtime| runtime.transcript.iter().count())
                .unwrap_or(0),
            0,
            "and it must not land on the thread the user is looking at"
        );
    }

    // The Active `done` arm rebuilds its summary so an edit that was in flight when the
    // turn ended is dropped. The background arm never did either half — so a background
    // turn's summary stayed "running" forever, still listing an edit that never landed.
    #[tokio::test]
    async fn a_background_turn_settles_its_file_change_summary_on_done() {
        let state = test_relay_with_active_b().await;
        let now = crate::state::unix_now();
        {
            let mut relay = state.write().await;
            relay.bg_set_active_turn("thread-a", Some("turn-a".to_string()), now);
        }

        // `tool_call_result` is terminal by construction (its status is completed or
        // failed), so an edit that is still in flight is a REQUEST whose result never came.
        let tool = |id: &str| {
            json!({
                "item_type": "fileChange", "name": "Edit", "title": "Edit",
                "detail": null, "query": null, "path": format!("/tmp/a/{id}.rs"),
                "url": null, "command": null, "input_preview": null,
                "result_preview": "ok", "diff": null, "file_changes": []
            })
        };
        handle_worker_event(
            json!({
                "type": "tool_call_requested",
                "provider_session_id": "thread-a",
                "id": "inflight",
                "name": "Edit",
                "turn_id": "turn-a",
                "status": "running",
                "tool": tool("inflight")
            }),
            &state,
        )
        .await;
        handle_worker_event(
            json!({
                "type": "tool_call_result",
                "provider_session_id": "thread-a",
                "id": "landed",
                "turn_id": "turn-a",
                "tool": tool("landed")
            }),
            &state,
        )
        .await;

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "thread-a",
                "turn_id": "turn-a"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        let background = relay
            .runtime_for_thread("thread-a")
            .expect("background runtime");
        let summary = background
            .transcript
            .iter()
            .find(|entry| entry.relay_item_id.as_deref() == Some("turn-diff:turn-a"))
            .expect("the background turn must have a summary");
        assert_eq!(
            summary.status, "completed",
            "a settled turn's summary must not stay running"
        );
        let paths: Vec<String> = summary
            .tool
            .as_ref()
            .map(|tool| tool.file_changes.iter().map(|c| c.path.clone()).collect())
            .unwrap_or_default();
        assert!(
            paths.iter().any(|path| path.contains("landed")),
            "the completed edit belongs in the summary, got {paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.contains("inflight")),
            "an edit still running when the turn ended never landed, got {paths:?}"
        );
    }

    // A turn where NOTHING landed must leave no completed summary. The terminal arms read
    // the builder's `false` as "there is no summary row", but it also means "the settled
    // collector came up empty" — so a summary built while an edit was still in flight got
    // restatused to completed with that never-landed edit still listed, Undo and all.
    async fn nothing_landed_leaves_no_completed_summary(session: &str, viewed: bool) {
        nothing_landed_inner(session, viewed, false).await;
    }

    // Same turn, except the never-landed edit carries a real diff — which is what a live
    // edit actually looks like. The summary rebuild feeds the previous diff back in, and
    // the builder re-derives file_changes FROM that diff, so clearing the list is not
    // enough on its own.
    async fn nothing_landed_with_a_diff(session: &str, viewed: bool) {
        nothing_landed_inner(session, viewed, true).await;
    }

    async fn nothing_landed_inner(session: &str, viewed: bool, with_diff: bool) {
        let state = test_relay_with_active_b().await;
        let now = crate::state::unix_now();
        {
            let mut relay = state.write().await;
            if viewed {
                relay.set_active_turn(Some("turn-x".to_string()));
            } else {
                relay.bg_set_active_turn(session, Some("turn-x".to_string()), now);
            }
        }
        let tool = |id: &str| {
            json!({
                "item_type": "fileChange", "name": "Edit", "title": "Edit",
                "detail": null, "query": null, "path": format!("/tmp/{id}.rs"),
                "url": null, "command": null, "input_preview": null,
                "result_preview": null,
                "diff": if with_diff {
                    json!(format!("--- a/{id}.rs\n+++ b/{id}.rs\n@@ -1 +1 @@\n-old\n+new\n"))
                } else {
                    json!(null)
                },
                "file_changes": []
            })
        };
        // Still in flight when the turn ends.
        handle_worker_event(
            json!({
                "type": "tool_call_requested", "provider_session_id": session,
                "id": "pending", "name": "Edit", "turn_id": "turn-x",
                "status": "running", "tool": tool("pending")
            }),
            &state,
        )
        .await;
        // A FAILED result still reaches the summary builder, which is what creates the row.
        handle_worker_event(
            json!({
                "type": "tool_call_result", "provider_session_id": session,
                "id": "failed", "turn_id": "turn-x", "is_error": true,
                "tool": tool("failed")
            }),
            &state,
        )
        .await;
        handle_worker_event(
            json!({"type": "done", "provider_session_id": session, "turn_id": "turn-x"}),
            &state,
        )
        .await;

        let relay = state.read().await;
        let runtime = relay.runtime_for_thread(session).expect("runtime");
        let summary = runtime
            .transcript
            .iter()
            .find(|entry| entry.relay_item_id.as_deref() == Some("turn-diff:turn-x"));
        let listed: Vec<String> = summary
            .and_then(|entry| entry.tool.as_ref())
            .map(|tool| tool.file_changes.iter().map(|c| c.path.clone()).collect())
            .unwrap_or_default();
        assert!(
            listed.is_empty(),
            "nothing landed in this turn, yet the settled summary still lists {listed:?}"
        );
        // Empty is not enough: the row still reads "Changed files in turn X", and the
        // transcript grouper counts a lone empty turnDiff as "1 file change". A turn that
        // changed nothing must retract the row, which is what `withdrawn` is for — the
        // snapshot protocol cannot delete a row a client already holds.
        assert!(
            summary.is_none_or(|entry| entry.withdrawn),
            "a turn that changed nothing must retract its summary, not just empty it"
        );
    }

    #[tokio::test]
    async fn a_viewed_turn_where_nothing_landed_and_had_a_diff_leaves_no_summary() {
        nothing_landed_with_a_diff("thread-b", true).await;
    }

    #[tokio::test]
    async fn a_background_turn_where_nothing_landed_and_had_a_diff_leaves_no_summary() {
        nothing_landed_with_a_diff("thread-a", false).await;
    }

    #[tokio::test]
    async fn a_viewed_turn_where_nothing_landed_leaves_no_completed_summary() {
        nothing_landed_leaves_no_completed_summary("thread-b", true).await;
    }

    #[tokio::test]
    async fn a_background_turn_where_nothing_landed_leaves_no_completed_summary() {
        nothing_landed_leaves_no_completed_summary("thread-a", false).await;
    }

    #[tokio::test]
    async fn a_successful_tool_result_stays_completed() {
        let state = test_relay_with_active_b().await;

        handle_worker_event(
            json!({
                "type": "tool_call_result",
                "provider_session_id": "thread-b",
                "id": "toolu_ok",
                "turn_id": "turn-b",
                "tool": {
                    "item_type": "fileChange",
                    "name": "Edit",
                    "title": "Edit",
                    "detail": null,
                    "query": null,
                    "path": "/tmp/b/x.rs",
                    "url": null,
                    "command": null,
                    "input_preview": null,
                    "result_preview": "ok",
                    "diff": null,
                    "file_changes": []
                }
            }),
            &state,
        )
        .await;

        let snapshot = state.read().await.snapshot();
        let entry = snapshot
            .transcript
            .iter()
            .find(|entry| entry.item_id.as_deref() == Some("tool:toolu_ok"))
            .expect("tool entry");
        assert_eq!(entry.status, "completed");
    }

    // Replay builds turn summaries through a SEPARATE collector, so the live-path filter
    // does not cover it: a reloaded session would still show a failed edit as a change.
    #[test]
    fn hydration_excludes_failed_edits_from_the_turn_summary() {
        fn file_change_entry(
            item_id: &str,
            path: &str,
            diff: &str,
            status: &str,
        ) -> TranscriptEntryView {
            TranscriptEntryView {
                row_id: None,
                // Numbered when it becomes a runtime record; raw provider parses carry none.
                order_seq: None,
                withdrawn: false,
                item_id: Some(item_id.to_string()),
                kind: TranscriptEntryKind::ToolCall,
                text: None,
                status: status.to_string(),
                turn_id: Some("turn-1".to_string()),
                tool: Some(crate::protocol::ToolCallView {
                    item_type: "fileChange".to_string(),
                    name: "Edit".to_string(),
                    title: "Edit".to_string(),
                    kind: None,
                    detail: None,
                    query: None,
                    path: Some(path.to_string()),
                    url: None,
                    command: None,
                    input_preview: None,
                    result_preview: None,
                    diff: None,
                    file_changes: vec![crate::protocol::FileChangeDiffView {
                        path: path.to_string(),
                        change_type: "update".to_string(),
                        diff: diff.to_string(),
                    }],
                    apply_state: None,
                    file_changes_omitted: false,
                    can_apply: None,
                }),
                content_state: crate::protocol::TranscriptContentState::Full,
                injection: None,
            }
        }

        let out = inject_turn_diff_entries(vec![
            file_change_entry("tool:ok", "good.rs", "-old\n+new\n", "completed"),
            file_change_entry("tool:bad", "bad.rs", "", "failed"),
        ]);

        let summary = out
            .iter()
            .find(|entry| {
                entry
                    .view
                    .tool
                    .as_ref()
                    .is_some_and(|tool| tool.item_type == "turnDiff")
            })
            .expect("the landed edit still needs a turn diff");
        let paths: Vec<&str> = summary
            .view
            .tool
            .as_ref()
            .unwrap()
            .file_changes
            .iter()
            .map(|change| change.path.as_str())
            .collect();
        assert!(paths.contains(&"good.rs"), "got {paths:?}");
        assert!(
            !paths.contains(&"bad.rs"),
            "a failed edit must not replay as a file change; got {paths:?}"
        );
    }

    fn pending_file_change(id: &str, path: &str) -> serde_json::Value {
        json!({
            "type": "tool_call_requested",
            "provider_session_id": "thread-b",
            "id": id,
            "turn_id": "turn-b",
            "tool": {
                "item_type": "fileChange", "name": "Edit", "title": "Edit",
                "detail": null, "query": null, "path": path,
                "url": null, "command": null, "input_preview": null,
                "result_preview": null, "diff": null, "file_changes": []
            }
        })
    }

    // An edit still in flight belongs in the LIVE summary — that is the "files being
    // changed right now" feedback. But once the turn ends it never landed, so it must
    // not survive into the settled summary: the turn diff is marked completed at that
    // point, which would claim a finished change to a file nothing ever wrote, and hand
    // it an Undo control.
    //
    // Order matters: the turn diff is (re)built from the summary, so a pending edit only
    // leaks in when it is already present as the diff is built — which is why this is
    // intermittent in practice.
    #[tokio::test]
    async fn an_edit_still_running_when_the_turn_ends_is_not_a_completed_change() {
        let state = test_relay_with_active_b().await;
        {
            let mut relay = state.write().await;
            relay.set_active_turn(Some("turn-b".to_string()));
        }

        handle_worker_event(pending_file_change("pending", "/tmp/b/pending.rs"), &state).await;
        handle_worker_event(
            file_change_result(
                "ok",
                "/tmp/b/good.rs",
                "--- a/good.rs\n+++ b/good.rs\n@@ -1 +1 @@\n-old\n+new\n",
                false,
            ),
            &state,
        )
        .await;

        // While the turn runs, the in-flight edit is legitimately listed.
        let live = state.read().await.turn_file_change_summary("turn-b");
        assert!(
            live.iter().any(|change| change.path.contains("pending.rs")),
            "an in-flight edit must stay visible during the turn; got {:?}",
            live.iter().map(|c| &c.path).collect::<Vec<_>>()
        );

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "thread-b",
                "turn_id": "turn-b"
            }),
            &state,
        )
        .await;

        let snapshot = state.read().await.snapshot();
        let turn_diff = snapshot
            .transcript
            .iter()
            .find(|entry| {
                entry
                    .tool
                    .as_ref()
                    .is_some_and(|tool| tool.item_type == "turnDiff")
            })
            .expect("the landed edit still needs a turn diff");
        let paths: Vec<&str> = turn_diff
            .tool
            .as_ref()
            .unwrap()
            .file_changes
            .iter()
            .map(|change| change.path.as_str())
            .collect();
        assert!(
            paths.iter().any(|path| path.contains("good.rs")),
            "the edit that landed must remain; got {paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.contains("pending.rs")),
            "an edit that never completed must not settle as a finished change; got {paths:?}"
        );
    }

    fn file_change_result(id: &str, path: &str, diff: &str, is_error: bool) -> serde_json::Value {
        json!({
            "type": "tool_call_result",
            "provider_session_id": "thread-b",
            "id": id,
            "turn_id": "turn-b",
            "is_error": is_error,
            "tool": {
                "item_type": "fileChange",
                "name": "Edit",
                "title": "Edit",
                "detail": null,
                "query": null,
                "path": path,
                "url": null,
                "command": null,
                "input_preview": null,
                "result_preview": null,
                "diff": null,
                "file_changes": [
                    { "path": path, "change_type": "update", "diff": diff }
                ]
            }
        })
    }

    fn turn_diff_paths(snapshot: &crate::protocol::SessionSnapshot) -> Option<Vec<String>> {
        snapshot
            .transcript
            .iter()
            .find(|entry| {
                entry
                    .tool
                    .as_ref()
                    .is_some_and(|tool| tool.item_type == "turnDiff")
            })
            .map(|entry| {
                entry
                    .tool
                    .as_ref()
                    .unwrap()
                    .file_changes
                    .iter()
                    .map(|change| change.path.clone())
                    .collect()
            })
    }

    // A turn whose only edit FAILED changed nothing, so it must not produce a turn
    // summary at all — otherwise the transcript claims "1 file change" for a turn that
    // touched nothing, and the synthetic turnDiff carries an Undo control for an edit
    // that was never applied.
    #[tokio::test]
    async fn a_turn_whose_only_edit_failed_produces_no_turn_diff() {
        let state = test_relay_with_active_b().await;

        handle_worker_event(
            file_change_result("toolu_fail", "/tmp/b/x.rs", "", true),
            &state,
        )
        .await;

        let snapshot = state.read().await.snapshot();
        assert_eq!(
            turn_diff_paths(&snapshot),
            None,
            "a failed-only turn must not synthesize a turn diff"
        );
    }

    // Mixed turn: the summary must keep the edit that landed and drop the one that did
    // not, rather than discarding the whole summary or listing both.
    #[tokio::test]
    async fn a_turn_summary_keeps_landed_edits_and_drops_failed_ones() {
        let state = test_relay_with_active_b().await;

        handle_worker_event(
            file_change_result(
                "toolu_ok",
                "/tmp/b/good.rs",
                "--- a/good.rs\n+++ b/good.rs\n@@ -1 +1 @@\n-old\n+new\n",
                false,
            ),
            &state,
        )
        .await;
        handle_worker_event(
            file_change_result("toolu_bad", "/tmp/b/bad.rs", "", true),
            &state,
        )
        .await;

        let snapshot = state.read().await.snapshot();
        let paths = turn_diff_paths(&snapshot).expect("the landed edit still needs a turn diff");
        assert!(
            paths.iter().any(|path| path.contains("good.rs")),
            "the edit that landed must stay in the summary; got {paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.contains("bad.rs")),
            "the failed edit must not appear as a file change; got {paths:?}"
        );
    }

    /// `assistant_delta` carries no item id by contract, so the relay derives one.
    ///
    /// The old fallback was `assistant:latest` — ONE name for the whole session, so
    /// every id-less assistant message in the thread merged into a single row and
    /// each new turn overwrote the last one's text. The derived name must be
    /// per-turn: same-turn deltas coalesce, different turns do not.
    #[tokio::test]
    async fn id_less_assistant_deltas_coalesce_per_turn_and_never_across_turns() {
        let state = test_relay_with_active_b().await;

        let delta = |turn: &str, text: &str| {
            json!({
                "type": "assistant_delta",
                "provider_session_id": "thread-b",
                "turn_id": turn,
                "text": text,
                "status": "streaming"
            })
        };
        handle_worker_event(delta("turn-1", "first "), &state).await;
        handle_worker_event(delta("turn-1", "turn"), &state).await;
        handle_worker_event(delta("turn-2", "second turn"), &state).await;

        let relay = state.read().await;
        let runtime = relay.runtime_for_thread("thread-b").expect("runtime");
        let rows = runtime
            .transcript
            .iter()
            .filter(|row| row.kind == TranscriptEntryKind::AgentText)
            .map(|row| (row.text.clone().unwrap_or_default(), row.turn_id.clone()))
            .collect::<Vec<_>>();

        assert_eq!(
            rows.len(),
            2,
            "one row per turn, not one row for the session: {rows:?}"
        );
        assert_eq!(
            rows[0].0, "first turn",
            "same-turn deltas must coalesce into one row"
        );
        assert_eq!(rows[1].0, "second turn", "a new turn is a new row");
        assert_eq!(rows[0].1.as_deref(), Some("turn-1"));
        assert_eq!(rows[1].1.as_deref(), Some("turn-2"));

        // A derived name is not a provider name: the SDK never issued it, so it must
        // not be offered back as one.
        for row in runtime
            .transcript
            .iter()
            .filter(|row| row.kind == TranscriptEntryKind::AgentText)
        {
            assert_eq!(
                row.provider_item_id, None,
                "a relay-derived assistant id must never claim provider addressability"
            );
            assert!(
                row.relay_item_id.is_some(),
                "and it must be recorded as the relay's own source name"
            );
        }
    }

    #[tokio::test]
    async fn background_claude_assistant_delta_does_not_mutate_active_transcript() {
        let state = test_relay_with_active_b().await;

        handle_worker_event(
            json!({
                "type": "assistant_delta",
                "provider_session_id": "thread-a",
                "item_id": "assistant-a",
                "turn_id": "turn-a",
                "text": "background text",
                "status": "streaming"
            }),
            &state,
        )
        .await;

        let snapshot = state.read().await.snapshot();
        assert_eq!(snapshot.active_thread_id.as_deref(), Some("thread-b"));
        assert!(
            snapshot.transcript.is_empty(),
            "active thread should not receive background Claude text: {:?}",
            snapshot.transcript
        );
    }

    // `relay.active_turn_id` mirrors the SELECTED thread, so falling back to it files a
    // background thread's row under whatever the user happens to be looking at. The
    // `done` arm already reads the background runtime's own turn; these three did not.
    #[tokio::test]
    async fn a_background_row_falls_back_to_its_own_threads_turn() {
        let state = test_relay_with_active_b().await;
        let now = crate::state::unix_now();
        {
            let mut relay = state.write().await;
            relay.bg_set_active_turn("thread-a", Some("turn-a".to_string()), now);
            relay.set_active_turn(Some("turn-b".to_string()));
        }

        for event in [
            json!({
                "type": "assistant_message",
                "provider_session_id": "thread-a",
                "item_id": "assistant:a1",
                "text": "background text",
                "status": "completed"
            }),
            json!({
                "type": "tool_call_requested",
                "provider_session_id": "thread-a",
                "id": "toolu_a",
                "name": "Read",
                "status": "running"
            }),
            json!({
                "type": "tool_call_result",
                "provider_session_id": "thread-a",
                "id": "toolu_a",
                "content": "ok"
            }),
        ] {
            handle_worker_event(event, &state).await;
        }

        let relay = state.read().await;
        let background = relay
            .runtime_for_thread("thread-a")
            .expect("background runtime");
        assert!(
            background.transcript.iter().next().is_some(),
            "the rows must land on the background thread at all"
        );
        for entry in background.transcript.iter() {
            assert_eq!(
                entry.turn_id.as_deref(),
                Some("turn-a"),
                "{} joined the viewed thread's turn instead of its own",
                entry.row_id
            );
        }
    }

    #[tokio::test]
    async fn background_claude_progress_tick_refreshes_its_own_turn_liveness() {
        let state = test_relay_with_active_b().await;
        {
            let mut relay = state.write().await;
            relay.bg_set_active_turn("thread-a", Some("turn-a".to_string()), 100);
            let runtime = relay
                .runtime_for_thread("thread-a")
                .cloned()
                .expect("background runtime");
            assert_eq!(runtime.last_progress_at, Some(100));
            relay.expire_stale_turn_liveness(100 + crate::state::STALE_TURN_PROGRESS_TIMEOUT_SECS);
            assert!(
                relay
                    .runtime_for_thread("thread-a")
                    .is_some_and(|runtime| runtime.liveness_timed_out),
                "precondition: background turn is timed out"
            );
        }

        handle_worker_event(
            json!({
                "type": "progress_tick",
                "provider_session_id": "thread-a",
                "phase": "tool",
                "tool": "Bash"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        let background = relay
            .runtime_for_thread("thread-a")
            .expect("background runtime");
        assert!(!background.liveness_timed_out);
        assert_eq!(background.current_phase.as_deref(), Some("tool"));
        assert_eq!(background.current_tool.as_deref(), Some("Bash"));
        assert_eq!(
            relay.active_thread_id.as_deref(),
            Some("thread-b"),
            "background heartbeat must not steal focus"
        );
        assert_eq!(relay.current_phase, None);
        assert_eq!(relay.current_tool, None);
    }

    #[tokio::test]
    async fn cwd_changed_records_proven_without_clobbering_birth_cwd() {
        let state = test_relay_with_active_b().await;

        handle_worker_event(
            json!({
                "type": "cwd_changed",
                "provider_session_id": "thread-b",
                "cwd": "/tmp/worktree"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(
            relay.thread_workspace("thread-b").proven.as_deref(),
            Some("/tmp/worktree"),
            "a reported cwd is where this session is, even with no file writes"
        );
        assert_eq!(
            relay.thread_cwd("thread-b").as_deref(),
            Some("/tmp/b"),
            "birth cwd stays the directory the thread was created in"
        );
        assert_eq!(
            relay.current_cwd, "/tmp/b",
            "observation must not clobber the relay-wide cwd"
        );
    }

    #[tokio::test]
    async fn cwd_changed_accepts_pending_thread_id_before_the_sdk_session_id() {
        let state = test_relay_with_active_b().await;

        handle_worker_event(
            json!({
                "type": "cwd_changed",
                "pending_thread_id": "thread-b",
                "cwd": "/tmp/worktree"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(
            relay.thread_workspace("thread-b").proven.as_deref(),
            Some("/tmp/worktree"),
            "the first cwd hook can fire before Claude has a real session id"
        );
    }

    // Worker contract: tool_call_requested → tool_call_result → cwd_changed.
    // PostToolUse is deferred until after the completed write is published, so the
    // observation clock outranks that write's seq.
    #[tokio::test]
    async fn post_tool_cwd_after_a_completed_write_keeps_the_observed_tree() {
        let state = test_relay_with_active_b().await;
        handle_worker_event(pending_file_change("write-b", "/tmp/other/file.rs"), &state).await;
        handle_worker_event(
            file_change_result(
                "write-b",
                "/tmp/other/file.rs",
                "--- a/file.rs\n+++ b/file.rs\n@@ -1 +1 @@\n-old\n+new\n",
                false,
            ),
            &state,
        )
        .await;
        handle_worker_event(
            json!({
                "type": "cwd_changed",
                "provider_session_id": "thread-b",
                "cwd": "/tmp/b"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(
            relay.thread_workspace("thread-b").proven.as_deref(),
            Some("/tmp/b"),
            "the PostToolUse cwd must win over the write it followed"
        );
        let write_seq = relay
            .runtime_for_thread("thread-b")
            .and_then(|runtime| {
                runtime
                    .transcript
                    .iter()
                    .find(|entry| entry.row_id == "tool:write-b")
                    .and_then(|entry| entry.last_live_upsert_revision)
            })
            .expect("completed write should have a seq");
        let proven_at = relay
            .thread_workspace("thread-b")
            .proven_at
            .expect("observation should mint a clock");
        assert!(
            proven_at > write_seq,
            "observation clock {proven_at} must be newer than write seq {write_seq}"
        );
    }

    #[tokio::test]
    async fn background_claude_session_started_does_not_steal_active_provider() {
        let (tx, _) = tokio::sync::watch::channel(0);
        let state = Arc::new(RwLock::new(RelayState::new(
            "/tmp/codex".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        )));
        {
            let mut relay = state.write().await;
            relay.set_provider_name("codex".to_string());
            relay.activate_thread(
                ThreadSummaryView {
                    workspace_trusted: false,
                    id: "codex-thread".to_string(),
                    name: None,
                    preview: String::new(),
                    cwd: "/tmp/codex".to_string(),
                    updated_at: 1,
                    source: "codex".to_string(),
                    status: "active".to_string(),
                    model_provider: "codex".to_string(),
                    provider: "codex".to_string(),
                    forked_from: None,
                    renamed: false,
                    flagged: false,
                    terminal: false,
                },
                "/tmp/codex",
                "gpt-5.5",
                "default",
                "workspace-write",
                "medium",
                "device-1",
            );
        }

        handle_worker_event(
            json!({
                "type": "session_started",
                "provider_session_id": "claude-thread",
                "cwd": "/tmp/claude"
            }),
            &state,
        )
        .await;

        let snapshot = state.read().await.snapshot();
        assert_eq!(snapshot.provider, "codex");
        assert_eq!(snapshot.active_thread_id.as_deref(), Some("codex-thread"));
    }

    #[tokio::test]
    async fn background_claude_approval_keeps_thread_id() {
        let state = test_relay_with_active_b().await;

        handle_worker_event(
            json!({
                "type": "approval_requested",
                "provider_session_id": "thread-a",
                "id": "approval-a",
                "tool_name": "Bash",
                "action": "Run command",
                "input": {"command": "echo hi"}
            }),
            &state,
        )
        .await;

        let snapshot = state.read().await.snapshot();
        assert_eq!(snapshot.active_thread_id.as_deref(), Some("thread-b"));
        assert_eq!(snapshot.current_status, "idle");
        assert_eq!(snapshot.pending_approvals.len(), 1);
        let relay = state.read().await;
        let pending = relay
            .pending_approvals
            .get("approval-a")
            .expect("approval should be stored");
        assert_eq!(pending.thread_id, "thread-a");
    }

    #[test]
    fn native_terminal_only_accepts_explicit_full_access() {
        for sandbox in ["workspace-write", "danger-full-access"] {
            assert!(native_terminal_permissions("bypass", sandbox).is_ok());
        }
        for approval in ["never", "on-request", "review_read_only"] {
            assert!(native_terminal_permissions(approval, "workspace-write")
                .unwrap_err()
                .contains("Full access (YOLO)"));
        }
        assert!(native_terminal_permissions("bypass", "read-only").is_err());
    }

    #[test]
    fn never_policy_accepts_edits_instead_of_auto_denying() {
        assert_eq!(
            claude_permission_mode("never", "workspace-write"),
            "acceptEdits"
        );
    }

    #[test]
    fn interactive_policies_use_default_claude_permissions() {
        assert_eq!(
            claude_permission_mode("on-request", "workspace-write"),
            "default"
        );
        assert_eq!(
            claude_permission_mode("on-failure", "workspace-write"),
            "default"
        );
    }

    #[test]
    fn review_read_only_policy_maps_to_the_reviewer_sentinel() {
        // The reviewer thread runs read-only; the worker translates this sentinel to
        // bypassPermissions + a write-tool denylist so the non-interactive review can
        // inspect freely without prompting and still can't edit.
        assert_eq!(
            claude_permission_mode("review_read_only", "workspace-write"),
            "reviewer-read-only"
        );
    }

    #[test]
    fn bypass_policy_maps_to_bypass_permissions() {
        // The unified "Full access" UI option must reach the SDK as
        // `bypassPermissions` so Bash and every other tool runs without a
        // prompt. Sandbox is ignored in this mode.
        assert_eq!(
            claude_permission_mode("bypass", "workspace-write"),
            "bypassPermissions"
        );
        assert_eq!(
            claude_permission_mode("bypass", "danger-full-access"),
            "bypassPermissions"
        );
    }

    fn new_test_state() -> Arc<RwLock<RelayState>> {
        let (tx, _) = tokio::sync::watch::channel(0);
        Arc::new(RwLock::new(RelayState::new(
            "/tmp".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        )))
    }

    #[tokio::test]
    async fn progress_tick_sets_phase_and_tool_and_last_progress_at() {
        let state = new_test_state();
        handle_worker_event(
            json!({ "type": "progress_tick", "phase": "tool", "tool": "Bash" }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(relay.current_phase.as_deref(), Some("tool"));
        assert_eq!(relay.current_tool.as_deref(), Some("Bash"));
        assert!(relay.last_progress_at.is_some());
    }

    #[tokio::test]
    async fn done_event_clears_progress_fields() {
        let state = new_test_state();
        handle_worker_event(
            json!({ "type": "progress_tick", "phase": "thinking" }),
            &state,
        )
        .await;
        assert!(state.read().await.last_progress_at.is_some());

        handle_worker_event(json!({ "type": "done" }), &state).await;
        let relay = state.read().await;
        assert_eq!(relay.current_phase, None);
        assert_eq!(relay.current_tool, None);
        assert_eq!(relay.last_progress_at, None);
    }

    // --- SDK-spontaneous turns (subagent task-notification continuations) ----
    //
    // Every OTHER turn in this relay is armed by our own send path: `start_turn`
    // returns a turn id and `sessions.rs` seeds `active_turn_id` from it. The
    // Claude SDK breaks that assumption — when a background subagent finishes it
    // injects a `<task-notification>` user message and CONTINUES the conversation
    // on the same persistent stream, with no send from us to seed anything.
    //
    // The event stream used to only ever CLEAR liveness (`done` →
    // set_active_turn(None)) and never re-arm it, so such a turn streamed a full
    // transcript while `active_turn_id` stayed None: the sidebar badge, the stop
    // button and the working indicator all showed idle until the user typed
    // again. `turn_started` is the worker's authoritative "a turn is live again"
    // signal; these tests pin that it re-arms liveness on both routes and that it
    // can never resurrect a locally-deleted thread.

    #[tokio::test]
    async fn turn_started_rearms_the_active_threads_turn_after_a_done() {
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
            relay.set_active_turn(Some("turn-1".to_string()));
            relay.set_thread_status("claude-thread", "active".to_string(), Vec::new());
        }

        // The user-initiated turn ends (the agent spawned a background subagent
        // and handed control back).
        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "claude-thread",
                "turn_id": "turn-1"
            }),
            &state,
        )
        .await;
        {
            let relay = state.read().await;
            assert_eq!(
                relay.active_turn_id, None,
                "precondition: the settled turn must clear liveness"
            );
        }

        // The subagent finishes; the SDK injects its task-notification and starts
        // a turn entirely on its own.
        handle_worker_event(
            json!({
                "type": "turn_started",
                "provider_session_id": "claude-thread",
                "turn_id": "turn-auto-1"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(
            relay.active_turn_id.as_deref(),
            Some("turn-auto-1"),
            "an SDK-started turn must re-arm the relay's turn liveness"
        );
        let runtime = relay
            .runtime_for_thread("claude-thread")
            .expect("active runtime");
        assert!(
            runtime.is_working(),
            "the thread must read as working while the SDK-started turn runs"
        );
        // `has_live_turn` is what the send path's busy guard reads
        // (state/app/sessions.rs) — an SDK-started turn must make the thread
        // exclusive too, or a prompt sent into it would race the running agent.
        assert!(
            runtime.has_live_turn(),
            "an SDK-started turn must gate the busy-send check like any other turn"
        );
    }

    #[tokio::test]
    async fn turn_started_rearms_a_background_threads_turn_after_a_done() {
        let state = test_relay_with_active_b().await;
        let now = crate::state::unix_now();
        {
            let mut relay = state.write().await;
            relay.bg_set_active_turn("thread-a", Some("turn-a".to_string()), now);
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "thread-a",
                "turn_id": "turn-a"
            }),
            &state,
        )
        .await;
        {
            let relay = state.read().await;
            assert!(
                relay
                    .runtime_for_thread("thread-a")
                    .is_some_and(|runtime| runtime.active_turn_id.is_none()),
                "precondition: the settled background turn must clear liveness"
            );
        }

        handle_worker_event(
            json!({
                "type": "turn_started",
                "provider_session_id": "thread-a",
                "turn_id": "turn-auto-a"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        let background = relay
            .runtime_for_thread("thread-a")
            .expect("background runtime");
        assert_eq!(
            background.active_turn_id.as_deref(),
            Some("turn-auto-a"),
            "an SDK-started turn on a background thread must re-arm its liveness"
        );
        assert!(background.is_working());
        assert_eq!(
            relay.active_thread_id.as_deref(),
            Some("thread-b"),
            "re-arming a background turn must not steal the active thread"
        );
        assert!(
            relay.active_turn_id.is_none(),
            "a background thread's turn must not leak onto the viewed thread"
        );
        assert!(
            relay
                .snapshot()
                .thread_activity
                .iter()
                .any(|activity| activity.thread_id == "thread-a"),
            "the re-armed background thread must surface in the activity badges"
        );
    }

    // --- the turn_started propagation window ---------------------------------
    //
    // The worker arms a spontaneous turn and announces it, but the relay applies
    // that announcement a few ms later. A send whose busy-check slips into that
    // gap reaches the worker, which overwrites its `currentTurnId` — so the
    // spontaneous turn's terminal arrives stamped with the USER's turn id.
    //
    // These two pin why that cannot corrupt liveness, and are load-bearing for
    // the decision to accept the window (see `armSpontaneousTurn` in worker.mjs):
    // the relay can never adopt the racing turn id, so the mis-stamped terminal
    // can never match — it is rejected as stale, and the user's turn re-arms
    // under its own announcement when the SDK dequeues it.

    #[tokio::test]
    async fn a_mis_stamped_completion_cannot_settle_a_spontaneous_turn() {
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
        }

        handle_worker_event(
            json!({
                "type": "turn_started",
                "provider_session_id": "claude-thread",
                "turn_id": "auto-turn-x"
            }),
            &state,
        )
        .await;

        // The spontaneous turn's terminal, mis-stamped with the racing user turn
        // id because the worker's currentTurnId was overwritten mid-flight.
        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "claude-thread",
                "turn_id": "relay-turn-2"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(
            relay.active_turn_id.as_deref(),
            Some("auto-turn-x"),
            "a completion for a turn we never armed must not settle the live one"
        );
        // Nor end it on paper. `relay-turn-2` is the user's turn, still QUEUED — the
        // worker stamped this terminal with it by accident. Recording a terminal for a
        // turn that has not run is worse than recording nothing: a `/delegate` brief
        // dispatched as that turn wakes at once, finds no reply, and blames the person.
        assert_eq!(
            relay.turn_terminal("claude-thread", "relay-turn-2"),
            None,
            "a turn that never ran cannot have ended"
        );
    }

    #[tokio::test]
    async fn turn_started_bumps_the_turn_revision_so_a_racing_send_cannot_seed() {
        // `send_message_to_thread` captures thread_turn_revision BEFORE calling
        // start_turn and only seeds active_turn_id if it is unchanged
        // (state/app/sessions.rs). Announcing a spontaneous turn must bump it, or
        // a send racing the announcement would overwrite the live spontaneous
        // turn with its own id — and then the mis-stamped terminal above WOULD
        // match and settle a turn that is still running.
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
        }
        let revision_before = state.read().await.thread_turn_revision("claude-thread");

        handle_worker_event(
            json!({
                "type": "turn_started",
                "provider_session_id": "claude-thread",
                "turn_id": "auto-turn-x"
            }),
            &state,
        )
        .await;

        assert_ne!(
            state.read().await.thread_turn_revision("claude-thread"),
            revision_before,
            "an SDK-started turn must bump the turn revision the send path guards on"
        );
    }

    #[tokio::test]
    async fn an_announced_terminal_only_turn_settles_and_keeps_its_failure_visible() {
        // The full racing sequence, end to end. A user send slipped into the
        // turn_started propagation window and made the worker mis-stamp the
        // spontaneous turn's terminal; the queued user turn then FAILS before
        // emitting any output, so its terminal is the only trace it ever leaves.
        //
        // The worker announces that terminal's turn (worker.mjs
        // TURN_REVEALING_EVENTS), which is what lets both invariants hold here:
        // liveness settles instead of stranding until the 600s watchdog, and the
        // durable failure entry survives — claude.rs writes it only PAST the
        // stale-completion guard, so an unmatched terminal would lose it.
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
        }

        handle_worker_event(
            json!({
                "type": "turn_started",
                "provider_session_id": "claude-thread",
                "turn_id": "auto-turn-x"
            }),
            &state,
        )
        .await;
        // The spontaneous turn's terminal, mis-stamped with the racing user turn.
        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "claude-thread",
                "turn_id": "relay-turn-2"
            }),
            &state,
        )
        .await;

        // The queued user turn runs and fails before any output. Its terminal
        // announces itself first, so the relay can match it.
        handle_worker_event(
            json!({
                "type": "turn_started",
                "provider_session_id": "claude-thread",
                "turn_id": "auto-turn-y"
            }),
            &state,
        )
        .await;
        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "claude-thread",
                "turn_id": "auto-turn-y",
                "failed": true,
                "reason": "Claude turn failed: an error occurred during execution"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(
            relay.active_turn_id, None,
            "an announced terminal must settle liveness, not strand it until the watchdog"
        );
        assert_eq!(relay.current_status, "idle");
        let failure = relay
            .snapshot()
            .transcript
            .into_iter()
            .find(|entry| entry.kind == TranscriptEntryKind::Error)
            .expect("a failed turn must leave a durable failure entry, not just a log line");
        assert_eq!(failure.status, "failed");
        assert_eq!(failure.turn_id.as_deref(), Some("auto-turn-y"));
    }

    #[tokio::test]
    async fn turn_started_cannot_resurrect_a_locally_deleted_thread() {
        // A late SDK continuation for a thread the user deleted must not
        // re-create a ghost "working" runtime (SR3 — see background.rs).
        let state = test_relay_with_active_b().await;
        {
            let mut relay = state.write().await;
            relay.mark_thread_deleted("thread-a");
        }

        handle_worker_event(
            json!({
                "type": "turn_started",
                "provider_session_id": "thread-a",
                "turn_id": "turn-auto-a"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert!(
            relay
                .runtime_for_thread("thread-a")
                .is_none_or(|runtime| !runtime.is_working()),
            "a deleted thread must never be resurrected as working by a late turn_started"
        );
        assert!(
            !relay
                .snapshot()
                .thread_activity
                .iter()
                .any(|activity| activity.thread_id == "thread-a"),
            "a deleted thread must not surface in the activity badges"
        );
    }

    #[tokio::test]
    async fn session_stopped_event_is_the_authoritative_cancel_completion() {
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
            relay.active_turn_id = Some("claude-turn".to_string());
            relay.current_status = "active".to_string();
        }

        handle_worker_event(
            json!({
                "type": "session_stopped",
                "provider_session_id": "claude-thread",
                "turn_id": "claude-turn"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(relay.active_turn_id, None);
        assert_eq!(relay.current_status, "idle");
        assert_eq!(
            relay.turn_terminal("claude-thread", "claude-turn"),
            Some(TurnOutcome::Stopped)
        );
        assert!(relay.last_turn_failure("claude-thread").is_none());
        assert!(relay
            .snapshot()
            .logs
            .iter()
            .any(|entry| entry.message == "Claude session stopped."));
    }

    #[tokio::test]
    async fn unexpected_session_stop_records_a_failed_turn() {
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
            relay.set_active_turn(Some("claude-turn".to_string()));
            relay.set_thread_status("claude-thread", "active".to_string(), Vec::new());
        }

        handle_worker_event(
            json!({
                "type": "session_stopped",
                "provider_session_id": "claude-thread",
                "turn_id": "claude-turn",
                "failed": true,
                "reason": "Claude session stream ended before the turn became idle"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(
            relay.turn_terminal("claude-thread", "claude-turn"),
            Some(TurnOutcome::Failed)
        );
        assert_eq!(
            relay
                .last_turn_failure("claude-thread")
                .map(|failure| failure.reason.as_str()),
            Some("Claude session stream ended before the turn became idle")
        );
    }

    #[tokio::test]
    async fn stale_completion_cannot_clear_a_newer_claude_turn() {
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
            relay.set_active_turn(Some("turn-new".to_string()));
            relay.set_thread_status("claude-thread", "active".to_string(), Vec::new());
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "claude-thread",
                "turn_id": "turn-old"
            }),
            &state,
        )
        .await;
        assert_eq!(
            state.read().await.active_turn_id.as_deref(),
            Some("turn-new")
        );

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "claude-thread",
                "turn_id": "turn-new"
            }),
            &state,
        )
        .await;
        assert_eq!(state.read().await.active_turn_id, None);
    }

    #[tokio::test]
    async fn completion_without_turn_id_cannot_clear_an_active_claude_turn() {
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
            relay.set_active_turn(Some("turn-active".to_string()));
            relay.set_thread_status("claude-thread", "active".to_string(), Vec::new());
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "claude-thread"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(relay.active_turn_id.as_deref(), Some("turn-active"));
        assert_eq!(relay.current_status, "active");
    }

    #[tokio::test]
    async fn failed_assistant_message_cannot_recreate_a_deleted_background_thread() {
        let state = test_relay_with_active_b().await;
        state.write().await.mark_thread_deleted("thread-a");
        handle_worker_event(
            json!({
                "type": "assistant_message",
                "provider_session_id": "thread-a",
                "turn_id": "turn-a",
                "item_id": "assistant:error",
                "status": "failed",
                "text": "The selected model is unavailable."
            }),
            &state,
        )
        .await;
        assert!(state.read().await.runtime_for_thread("thread-a").is_none());
    }

    #[tokio::test]
    async fn failed_assistant_messages_are_errors_in_active_and_background_threads() {
        for peer in ["thread-a", "thread-b"] {
            let state = test_relay_with_active_b().await;
            for (item_id, status) in [("answer", "completed"), ("provider-error", "failed")] {
                handle_worker_event(
                    json!({
                        "type": "assistant_message",
                        "provider_session_id": peer,
                        "turn_id": "turn-1",
                        "item_id": item_id,
                        "text": "The selected model is unavailable.",
                        "status": status
                    }),
                    &state,
                )
                .await;
            }

            let relay = state.read().await;
            let rows = relay.runtime_for_thread(peer).unwrap().transcript_views();
            let answer = rows
                .iter()
                .find(|row| row.item_id.as_deref() == Some("answer"))
                .unwrap();
            assert_eq!(answer.kind, TranscriptEntryKind::AgentText);
            let error = rows
                .iter()
                .find(|row| row.item_id.as_deref() == Some("provider-error"))
                .unwrap();
            assert_eq!(
                error.kind,
                TranscriptEntryKind::Error,
                "structured status, not prose, determines the kind on {peer}"
            );
            assert_eq!(error.status, "failed");
            assert_eq!(error.turn_id.as_deref(), Some("turn-1"));
        }
    }

    #[tokio::test]
    async fn a_failed_turn_that_already_showed_the_provider_error_gets_no_second_card() {
        for peer in ["thread-a", "thread-b"] {
            let state = test_relay_with_active_b().await;
            for event in [
                json!({ "type": "turn_started", "provider_session_id": peer, "turn_id": "turn-1" }),
                json!({
                    "type": "assistant_message",
                    "provider_session_id": peer,
                    "turn_id": "turn-1",
                    "item_id": "assistant:limit",
                    "status": "failed",
                    "text": "You've hit your 5-hour limit · resets 10:10pm"
                }),
                json!({
                    "type": "done",
                    "provider_session_id": peer,
                    "turn_id": "turn-1",
                    "failed": true,
                    "failure_kind": "usage_limit",
                    "reason": "Claude turn failed: reached the usage limit"
                }),
            ] {
                handle_worker_event(event, &state).await;
            }

            let relay = state.read().await;
            let runtime = relay.runtime_for_thread(peer).unwrap();
            let errors: Vec<_> = runtime
                .transcript_views()
                .into_iter()
                .filter(|row| row.kind == TranscriptEntryKind::Error)
                .filter_map(|row| row.text)
                .collect();
            assert_eq!(
                errors,
                ["You've hit your 5-hour limit · resets 10:10pm"],
                "one failure, one card on {peer}"
            );
            assert_eq!(
                runtime
                    .last_turn_failure
                    .as_ref()
                    .map(|failure| failure.turn_id.as_str()),
                Some("turn-1"),
                "the turn still counts as failed on {peer}"
            );
        }
    }

    #[tokio::test]
    async fn a_claude_provider_error_cannot_become_a_delegate_answer() {
        let state = test_relay_with_active_b().await;
        let (tx, _rx) = tokio::sync::watch::channel(0_u64);
        let app = crate::state::AppState::from_parts(state.clone(), Default::default(), tx);
        {
            let mut relay = state.write().await;
            relay.set_active_turn(Some("asker-turn".to_string()));
            relay.bg_set_active_turn(
                "thread-a",
                Some("peer-turn".to_string()),
                crate::state::unix_now(),
            );
            let mut ask = crate::state::Ask::new(
                "ask-1".to_string(),
                "thread-b".to_string(),
                "thread-a".to_string(),
                "claude_code".to_string(),
                None,
                None,
                "Review this".to_string(),
                "/tmp/a".to_string(),
                None,
                relay_api::delegation::StartedBy::Agent,
            );
            ask.turn_id = Some("peer-turn".to_string());
            ask.sent_at = Some(crate::state::unix_now());
            relay.insert_ask(ask);
        }
        for event in [
            json!({
                "type": "assistant_message",
                "provider_session_id": "thread-a",
                "turn_id": "peer-turn",
                "item_id": "assistant:error",
                "status": "failed",
                "text": "The selected model is unavailable."
            }),
            json!({
                "type": "done",
                "provider_session_id": "thread-a",
                "turn_id": "peer-turn",
                "failed": true,
                "reason": "Claude turn failed."
            }),
        ] {
            handle_worker_event(event, &state).await;
        }

        app.settle_and_deliver_asks_at(crate::state::unix_now())
            .await;

        let relay = state.read().await;
        let ask = relay.ask("ask-1").unwrap();
        assert_eq!(ask.status, relay_api::delegation::AskStatus::Failed);
        assert_eq!(ask.error.as_deref(), Some("Claude turn failed."));
        assert!(ask.answer.is_none());
        assert!(!ask.nudged, "a provider error has no answer to request");
    }

    #[tokio::test]
    async fn failed_done_records_a_transcript_failure_visible_in_broker_snapshot() {
        // A failed turn must terminate (never hang) AND remain visibly a failure
        // on remote/mobile surfaces. Operator-only logs are stripped from
        // broker-bound snapshots, so the failure has to live in the TRANSCRIPT.
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
            relay.set_active_turn(Some("turn-1".to_string()));
            relay.set_thread_status("claude-thread", "active".to_string(), Vec::new());
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "claude-thread",
                "turn_id": "turn-1",
                "failed": true,
                "reason": "Claude turn failed: error_during_execution"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        // Terminates.
        assert_eq!(relay.active_turn_id, None);
        // Survives broker compaction and is unmistakably a failure.
        let remote = relay
            .snapshot()
            .compact_for(crate::protocol::SessionSnapshotCompactProfile::RemoteSurface);
        let failure = remote
            .transcript
            .iter()
            .find(|entry| entry.kind == TranscriptEntryKind::Error)
            .expect("a failed turn must leave an Error entry in the broker snapshot");
        assert_eq!(failure.status, "failed");
        assert_eq!(failure.turn_id.as_deref(), Some("turn-1"));
        assert!(failure
            .text
            .as_deref()
            .unwrap_or_default()
            .contains("error_during_execution"));
    }

    #[tokio::test]
    async fn a_worker_eviction_mid_turn_records_a_classified_capacity_failure() {
        // worker.mjs `evictSessionsIfNeeded`: its own concurrency cap (distinct
        // from an Anthropic usage limit), reclaiming the LRU session even if a
        // turn is in flight. Before this shape was reported with `failed`/
        // `reason`/`failure_kind`, the turn settled as a clean `done` and an
        // evicted dev that had already emitted text read as Replied, able to
        // open review on a branch nothing more was ever going to land on.
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
            relay.set_active_turn(Some("turn-1".to_string()));
            relay.set_thread_status("claude-thread", "active".to_string(), Vec::new());
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "claude-thread",
                "turn_id": "turn-1",
                "failed": true,
                "reason": "Claude background session was evicted because the session limit was reached",
                "failure_kind": "session_capacity"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(relay.active_turn_id, None);
        let failure = relay
            .snapshot()
            .transcript
            .into_iter()
            .find(|entry| entry.kind == TranscriptEntryKind::Error)
            .expect("an evicted mid-turn must leave a durable failure entry, not a clean done");
        assert_eq!(failure.status, "failed");
        assert_eq!(failure.turn_id.as_deref(), Some("turn-1"));
        assert!(failure
            .text
            .as_deref()
            .unwrap_or_default()
            .contains("session limit was reached"));
        // Distinct from the Anthropic quota, but the same halt: keep the run
        // resumable until a seat is free, rather than ending it as Failed.
        assert_eq!(
            relay
                .last_turn_failure("claude-thread")
                .and_then(|f| f.kind),
            Some(TurnFailureKind::SessionCapacity),
            "the worker's own capacity eviction must halt the run like a usage limit"
        );
    }

    #[tokio::test]
    async fn failed_background_done_surfaces_failure_after_switching_back() {
        // A turn that fails while its thread is in the BACKGROUND must still
        // surface the failure when the user later switches back to that thread.
        let state = new_test_state();
        let now = crate::state::unix_now();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            // A different thread is active; the failing turn runs in the background.
            relay.active_thread_id = Some("active-thread".to_string());
            relay.bg_set_active_turn("bg-thread", Some("turn-bg".to_string()), now);
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "bg-thread",
                "turn_id": "turn-bg",
                "failed": true,
                "reason": "Claude turn failed: error_max_turns"
            }),
            &state,
        )
        .await;

        // While a different thread is active, the failure is not in view.
        {
            let relay = state.read().await;
            let remote = relay
                .snapshot()
                .compact_for(crate::protocol::SessionSnapshotCompactProfile::RemoteSurface);
            assert!(
                !remote
                    .transcript
                    .iter()
                    .any(|entry| entry.kind == TranscriptEntryKind::Error),
                "the background failure must not leak onto the active thread"
            );
        }

        // Switch back to the failed background thread.
        {
            let mut relay = state.write().await;
            relay.active_thread_id = Some("bg-thread".to_string());
            relay.sync_selected_runtime_to_fields();
        }

        let relay = state.read().await;
        let remote = relay
            .snapshot()
            .compact_for(crate::protocol::SessionSnapshotCompactProfile::RemoteSurface);
        assert!(
            remote.transcript.iter().any(|entry| {
                entry.kind == TranscriptEntryKind::Error
                    && entry.status == "failed"
                    && entry
                        .text
                        .as_deref()
                        .unwrap_or_default()
                        .contains("error_max_turns")
            }),
            "switching back to the failed background thread must show the failure"
        );
    }

    #[tokio::test]
    async fn clean_done_records_no_failure_entry() {
        // A clean completion must NOT fabricate a failure entry.
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("claude-thread".to_string());
            relay.set_active_turn(Some("turn-ok".to_string()));
            relay.set_thread_status("claude-thread", "active".to_string(), Vec::new());
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "claude-thread",
                "turn_id": "turn-ok"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(relay.active_turn_id, None);
        assert!(
            !relay
                .snapshot()
                .transcript
                .iter()
                .any(|entry| entry.kind == TranscriptEntryKind::Error),
            "a clean done must not create an Error entry"
        );
    }

    #[tokio::test]
    async fn failed_background_turn_does_not_leak_into_a_remote_devices_snapshot() {
        // A turn failing in the BACKGROUND must not put its failure (the Error
        // entry, its reason) or that thread's identifiers into the broadcast
        // snapshot a remote device sees — which mirrors the operator's ACTIVE
        // thread, not the background one. (Remote snapshots drop operator-only
        // logs; the failure entry is confined to the background thread's own runtime.)
        let state = new_test_state();
        let now = crate::state::unix_now();
        {
            let mut relay = state.write().await;
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("active-thread".to_string());
            relay.set_active_turn(Some("turn-active".to_string()));
            relay.set_thread_status("active-thread", "active".to_string(), Vec::new());
            relay.bg_set_active_turn("bg-secret-thread", Some("turn-bg".to_string()), now);
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "bg-secret-thread",
                "turn_id": "turn-bg",
                "failed": true,
                "reason": "Claude turn failed: error_during_execution"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        let remote = relay
            .snapshot()
            .compact_for(crate::protocol::SessionSnapshotCompactProfile::RemoteSurface);

        // The background failure is not in the broadcast (active-thread) transcript.
        assert!(
            !remote
                .transcript
                .iter()
                .any(|entry| entry.kind == TranscriptEntryKind::Error),
            "background failure leaked into the remote transcript"
        );
        // Operator-only logs (incl. any worker error line) are stripped for remote.
        assert!(
            remote.logs.is_empty(),
            "operator-only logs leaked to the remote snapshot: {:?}",
            remote.logs
        );
        // Neither the failed background thread's id nor its reason appears in the
        // content channels (transcript/logs) of the remote snapshot.
        let transcript_json = serde_json::to_string(&remote.transcript).unwrap();
        let logs_json = serde_json::to_string(&remote.logs).unwrap();
        for channel in [&transcript_json, &logs_json] {
            assert!(
                !channel.contains("bg-secret-thread"),
                "leaked background thread id: {channel}"
            );
            assert!(
                !channel.contains("error_during_execution"),
                "leaked failure reason into a remote content channel: {channel}"
            );
        }
    }

    // A failed Claude turn must notify remote devices (push), not just record a
    // transcript error entry.
    #[tokio::test]
    async fn failed_turn_enqueues_error_push() {
        let state = new_test_state();
        let (push_tx, mut push_rx) = tokio::sync::mpsc::unbounded_channel();
        {
            let mut relay = state.write().await;
            relay.set_push_runtime(push_tx, "test-key".to_string());
            relay.set_provider_name("claude_code".to_string());
            relay.active_thread_id = Some("active-thread".to_string());
            relay.set_active_turn(Some("turn-1".to_string()));
            relay.set_thread_status("active-thread", "active".to_string(), Vec::new());
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": "active-thread",
                "turn_id": "turn-1",
                "failed": true,
                "reason": "Claude turn failed: error_during_execution"
            }),
            &state,
        )
        .await;

        let job = push_rx
            .try_recv()
            .expect("a failed turn must enqueue a push");
        assert_eq!(job.kind, crate::state::PushKind::Error);
        assert_eq!(job.thread_id, "active-thread");
    }

    #[tokio::test]
    async fn tool_call_requested_marks_phase_and_records_tool() {
        let state = new_test_state();
        handle_worker_event(
            json!({
                "type": "tool_call_requested",
                "id": "t1",
                "name": "Read",
                "args": {}
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(relay.current_phase.as_deref(), Some("tool"));
        assert_eq!(relay.current_tool.as_deref(), Some("Read"));
        assert!(relay.last_progress_at.is_some());
    }

    #[tokio::test]
    async fn session_started_keeps_model_matched_to_catalog() {
        let state = new_test_state();
        {
            let mut relay = state.write().await;
            // Catalog exposes a stable "default" alias (shown in the picker as
            // "Default (recommended, Opus 4.8)") alongside concrete ids.
            relay.set_available_models(vec![
                ModelOptionView {
                    model: "default".to_string(),
                    display_name: "Default (recommended, Opus 4.8)".to_string(),
                    provider: "anthropic".to_string(),
                    supported_reasoning_efforts: vec!["high".to_string(), "max".to_string()],
                    default_reasoning_effort: "high".to_string(),
                    hidden: false,
                    is_default: true,
                    resolved_model: None,
                },
                ModelOptionView {
                    model: "claude-sonnet-4-6".to_string(),
                    display_name: "Sonnet 4.6".to_string(),
                    provider: "anthropic".to_string(),
                    supported_reasoning_efforts: vec!["high".to_string()],
                    default_reasoning_effort: "high".to_string(),
                    hidden: false,
                    is_default: false,
                    resolved_model: None,
                },
            ]);
            // User is on the default alias — a catalog value the picker matches.
            relay.model = "default".to_string();
            relay.active_thread_id = Some("sid-1".to_string());
        }

        // SDK init reports the concrete resolved model, which is NOT a catalog
        // value (the catalog exposes it via the "default" alias instead).
        handle_worker_event(
            json!({ "type": "session_started", "model": "claude-opus-4-8" }),
            &state,
        )
        .await;

        let relay = state.read().await;
        // session.model must stay matchable so the model picker doesn't sprout
        // a duplicate "ghost" row for the concrete id.
        assert!(
            relay
                .available_models
                .iter()
                .any(|option| option.model == relay.model),
            "session model {:?} should match a catalog option, catalog = {:?}",
            relay.model,
            relay
                .available_models
                .iter()
                .map(|option| option.model.clone())
                .collect::<Vec<_>>(),
        );
        crate::state::assert_settings_invariants(&relay.snapshot(), "after session_started");
    }

    #[test]
    fn provider_name_is_claude_code() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let bridge = rt.block_on(async {
            let (tx, _) = tokio::sync::watch::channel(0);
            let state = Arc::new(RwLock::new(RelayState::new(
                "/tmp".to_string(),
                tx,
                crate::state::SecurityProfile::private(),
            )));
            ClaudeCodeBridge::spawn(state).await
        });
        if let Ok(b) = bridge {
            assert_eq!(b.provider_name(), "claude_code");
        }
    }

    #[tokio::test]
    async fn e2e_simple_prompt() {
        if !live_claude_e2e_enabled() {
            eprintln!("skipping live Claude e2e; set AGENT_RELAY_LIVE_CLAUDE_E2E=1 to run");
            return;
        }
        let Some((bridge, state)) = spawn_or_skip().await else {
            return;
        };

        // Send a start command with a simple prompt
        bridge
            .send_command(json!({
                "type": "start",
                "cwd": "/tmp",
                "model": "claude-sonnet-4-6",
                "prompt": "say hello"
            }))
            .await
            .expect("send_command should succeed");

        // Wait for the worker to process and emit done
        let done = wait_for_log(&state, "Claude turn completed", 30).await;

        // Debug: dump all logs to understand what happened
        let relay = state.read().await;
        let snap = relay.snapshot();
        eprintln!("=== all logs ({} total) ===", snap.logs.len());
        for log in &snap.logs {
            eprintln!("  [{}] {}", log.kind, log.message);
        }
        eprintln!("=== active_thread_id: {:?} ===", relay.active_thread_id);

        assert!(done, "expected 'Claude turn completed' log within 30s");
        if claude_auth_unavailable(&snap) {
            eprintln!("skipping live Claude assertions: Claude is not logged in");
            return;
        }

        // Verify we have agent logs (assistant_delta events)
        let agent_logs: Vec<_> = snap.logs.iter().filter(|l| l.kind == "agent").collect();
        assert!(
            !agent_logs.is_empty(),
            "should have at least one agent log from assistant_delta"
        );
    }

    #[tokio::test]
    async fn e2e_multi_turn() {
        if !live_claude_e2e_enabled() {
            eprintln!("skipping live Claude e2e; set AGENT_RELAY_LIVE_CLAUDE_E2E=1 to run");
            return;
        }
        let Some((bridge, state)) = spawn_or_skip().await else {
            return;
        };

        // Turn 1: start session with a prompt
        bridge
            .send_command(json!({
                "type": "start",
                "prompt": "reply with just the number 1"
            }))
            .await
            .expect("turn 1 send should succeed");

        let done1 = wait_for_log(&state, "Claude turn completed", 30).await;
        assert!(done1, "turn 1 should complete");

        // Brief pause to let worker loop settle
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Turn 2: same session
        bridge
            .send_command(json!({
                "type": "send",
                "prompt": "multiply that number by 2, reply with just the result"
            }))
            .await
            .expect("turn 2 send should succeed");

        let done2 = wait_for_log(&state, "Claude turn completed", 30).await;

        let relay = state.read().await;
        let snap = relay.snapshot();
        eprintln!("=== multi-turn logs ({} total) ===", snap.logs.len());
        for log in &snap.logs {
            eprintln!("  [{}] {}", log.kind, log.message);
        }

        if claude_auth_unavailable(&snap) {
            eprintln!("skipping live Claude assertions: Claude is not logged in");
            return;
        }

        assert!(done2, "turn 2 should complete");

        let worker_logs: Vec<_> = snap
            .logs
            .iter()
            .filter(|l| l.kind == "claude_worker")
            .map(|l| &l.message)
            .collect();
        eprintln!("worker stderr logs: {:?}", worker_logs);

        let agent_logs: Vec<_> = snap
            .logs
            .iter()
            .filter(|l| l.kind == "agent")
            .map(|l| &l.message)
            .collect();
        assert!(
            agent_logs.len() >= 2,
            "should have at least 2 agent responses"
        );
    }

    #[tokio::test]
    async fn e2e_concurrent_long_outputs_complete_without_pending_requests() {
        if !live_claude_e2e_enabled() {
            eprintln!("skipping live Claude e2e; set AGENT_RELAY_LIVE_CLAUDE_E2E=1 to run");
            return;
        }
        let Some((bridge, state)) = spawn_or_skip().await else {
            return;
        };

        let prompt_a = "Do not use tools or commands. Write exactly 160 numbered lines. Every line must contain AGENT_RELAY_CONCURRENCY_A and its line number. No markdown, no summary.";
        let start_a = match bridge
            .start_thread(
                StartThreadRequest::new("/tmp", "claude-sonnet-4-6", "never", "workspace-write")
                    .with_initial_prompt(Some(prompt_a)),
            )
            .await
        {
            Ok(result) => result,
            Err(error) if error.to_ascii_lowercase().contains("not logged in") => {
                eprintln!("skipping live Claude concurrency e2e: Claude is not logged in");
                return;
            }
            Err(error) => panic!("failed to start concurrent Claude thread A: {error}"),
        };
        let thread_a = start_a.thread.clone();
        activate_test_thread(&state, thread_a.clone(), "device-a").await;

        let prompt_b = "Do not use tools or commands. Write exactly 160 numbered lines. Every line must contain AGENT_RELAY_CONCURRENCY_B and its line number. No markdown, no summary.";
        let start_b = match bridge
            .start_thread(
                StartThreadRequest::new("/tmp", "claude-sonnet-4-6", "never", "workspace-write")
                    .with_initial_prompt(Some(prompt_b)),
            )
            .await
        {
            Ok(result) => result,
            Err(error) if error.to_ascii_lowercase().contains("not logged in") => {
                eprintln!("skipping live Claude concurrency e2e: Claude is not logged in");
                return;
            }
            Err(error) => panic!("failed to start concurrent Claude thread B: {error}"),
        };
        let thread_b = start_b.thread.clone();
        activate_test_thread(&state, thread_b.clone(), "device-a").await;

        {
            let relay = state.read().await;
            let snapshot = relay.snapshot();
            if claude_auth_unavailable(&snapshot) {
                eprintln!("skipping live Claude concurrency e2e: Claude is not logged in");
                return;
            }
            assert!(
                snapshot.pending_approvals.is_empty(),
                "concurrency prompt should not create approval requests: {:?}",
                snapshot.pending_approvals
            );
            assert!(
                snapshot.pending_ask_user_questions.is_empty(),
                "concurrency prompt should not create AskUserQuestion requests: {:?}",
                snapshot.pending_ask_user_questions
            );
        }

        let timeout_secs = live_claude_e2e_timeout_secs(120);
        let both_idle = wait_for_threads_idle(
            &state,
            &[thread_a.id.clone(), thread_b.id.clone()],
            timeout_secs,
        )
        .await;
        {
            let relay = state.read().await;
            let snapshot = relay.snapshot();
            if claude_auth_unavailable(&snapshot) {
                eprintln!("skipping live Claude concurrency e2e: Claude is not logged in");
                return;
            }
            assert!(
                both_idle,
                "both concurrent Claude threads should reach idle within {timeout_secs}s; statuses = {:?}; logs = {:?}",
                relay
                    .threads
                    .iter()
                    .filter(|thread| thread.id == thread_a.id || thread.id == thread_b.id)
                    .map(|thread| (thread.id.clone(), thread.status.clone()))
                    .collect::<Vec<_>>(),
                snapshot.logs
            );
            assert!(
                snapshot.pending_approvals.is_empty(),
                "no approval requests should remain after concurrent text-only turns"
            );
            assert!(
                snapshot.pending_ask_user_questions.is_empty(),
                "no AskUserQuestion requests should remain after concurrent text-only turns"
            );
        }

        assert!(
            wait_for_thread_agent_text(&bridge, &thread_a.id, "AGENT_RELAY_CONCURRENCY_A", 20)
                .await,
            "thread A should persist an assistant response with its marker"
        );
        assert!(
            wait_for_thread_agent_text(&bridge, &thread_b.id, "AGENT_RELAY_CONCURRENCY_B", 20)
                .await,
            "thread B should persist an assistant response with its marker"
        );
    }

    #[tokio::test]
    async fn e2e_cancel_sends_interrupt() {
        if !live_claude_e2e_enabled() {
            eprintln!("skipping live Claude e2e; set AGENT_RELAY_LIVE_CLAUDE_E2E=1 to run");
            return;
        }
        let Some((bridge, state)) = spawn_or_skip().await else {
            return;
        };

        // Start a session without a prompt (just creates the session)
        bridge
            .send_command(json!({
                "type": "start",
                "cwd": "/tmp",
                "model": "claude-sonnet-4-6"
            }))
            .await
            .expect("start should succeed");

        // Send a cancel command
        bridge
            .send_command(json!({"type": "cancel"}))
            .await
            .expect("cancel should succeed");

        // A successful cancel reports the distinct stopped lifecycle event.
        let _stopped = wait_for_log(&state, "Claude session stopped", 5).await;
        // The live provider may have no SDK session yet; just verify no crash.
        let relay = state.read().await;
        let snap = relay.snapshot();
        assert!(!snap
            .logs
            .iter()
            .any(|l| l.kind == "error" && l.message.contains("crash")));
    }
}

/// Worker events name the SDK's session id; each must land on the relay session
/// bound to it.
///
/// Every binding in production is an identity mapping, so each test here injects
/// one whose relay session id and SDK session id are deliberately different
/// strings — the only shape that can tell a translated router apart from one that
/// hands the SDK's id straight to `RelayState`.
#[cfg(test)]
mod session_binding_boundary_tests {
    use super::tests::test_thread;
    use super::*;
    use serde_json::json;

    const HANDLE: &str = "sdk-session-1";
    const SESSION: &str = "session-stable-1";

    async fn bound_relay() -> Arc<RwLock<RelayState>> {
        let (tx, _) = tokio::sync::watch::channel(0);
        let state = Arc::new(RwLock::new(RelayState::new(
            "/tmp/b".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        )));
        {
            let mut relay = state.write().await;
            relay.activate_thread(
                test_thread(SESSION, "/tmp/b"),
                "/tmp/b",
                "sonnet",
                "default",
                "workspace-write",
                "medium",
                "device-1",
            );
            relay.bind_session_to_foreign_handle(SESSION, "claude_code", HANDLE);
        }
        state
    }

    #[tokio::test]
    async fn real_sdk_mcp_events_render_one_card_on_the_bound_tool_row() {
        let state = bound_relay().await;
        {
            let mut relay = state.write().await;
            let mut ask = crate::state::Ask::new(
                "ask-xyz".into(),
                SESSION.into(),
                "peer-xyz".into(),
                "codex".into(),
                None,
                None,
                "Inspect changes".into(),
                "/tmp/b".into(),
                None,
                relay_api::delegation::StartedBy::Agent,
            );
            ask.sent_at = Some(crate::state::unix_now());
            relay.insert_ask(ask);
        }
        let events: Vec<Value> =
            serde_json::from_str(include_str!("fixtures/claude-mcp-delegate-events.json")).unwrap();
        for event in &events {
            handle_worker_event(event.clone(), &state).await;
        }
        handle_worker_event(events.last().unwrap().clone(), &state).await;
        let relay = state.read().await;
        let snapshot = relay.snapshot();
        assert_eq!(snapshot.transcript.len(), 1);
        let row = &snapshot.transcript[0];
        assert_eq!(row.item_id.as_deref(), Some("tool:toolu_test"));
        assert_eq!(
            row.injection.as_ref().unwrap().kind,
            crate::protocol::InjectionKind::DelegateCall
        );
        assert_eq!(row.injection.as_ref().unwrap().delegates()[0].id, "ask-xyz");
        assert!(row
            .tool
            .as_ref()
            .unwrap()
            .result_preview
            .as_ref()
            .unwrap()
            .contains("Do NOT poll"));
    }

    #[tokio::test]
    async fn an_assistant_message_lands_on_the_session_not_the_sdk_id() {
        let state = bound_relay().await;

        handle_worker_event(
            json!({
                "type": "assistant_message",
                "provider_session_id": HANDLE,
                "item_id": "assistant-1",
                "turn_id": "turn-1",
                "text": "hello",
                "status": "completed"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert!(
            relay.runtime_for_thread(HANDLE).is_none(),
            "an untranslated worker event builds a second session under the SDK id",
        );
        assert!(
            relay
                .snapshot()
                .transcript
                .iter()
                .any(|entry| entry.item_id.as_deref() == Some("assistant-1")),
            "the row belongs to the session the SDK id is bound to",
        );
    }

    #[tokio::test]
    async fn a_terminal_settles_the_session_and_bills_it() {
        let state = bound_relay().await;
        {
            let mut relay = state.write().await;
            relay.set_active_turn(Some("turn-1".to_string()));
        }

        handle_worker_event(
            json!({
                "type": "done",
                "provider_session_id": HANDLE,
                "turn_id": "turn-1",
                "model_usage": { "claude-opus-5": { "inputTokens": 120, "outputTokens": 40 } }
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert!(relay.turn_terminal(SESSION, "turn-1").is_some());
        assert!(relay.turn_terminal(HANDLE, "turn-1").is_none());
        assert_eq!(
            relay.last_turn_spend(SESSION).map(|spend| spend.billed),
            Some(160),
            "spend has to be attributed to the session, not the SDK id",
        );
        assert!(relay.last_turn_spend(HANDLE).is_none());
    }

    // A capability-bearing event: the answer is routed by the id stored on the card.
    #[tokio::test]
    async fn an_ask_user_question_is_parked_under_the_session_id() {
        let state = bound_relay().await;

        let reply = handle_worker_event(
            json!({
                "type": "ask_user_question_requested",
                "provider_session_id": HANDLE,
                "id": "ask-1",
                "tool_use_id": "toolu_1",
                "questions": [{
                    "question": "Which one?",
                    "header": "Pick",
                    "multiSelect": false,
                    "options": [{"label": "A", "description": "a"}, {"label": "B", "description": "b"}]
                }]
            }),
            &state,
        )
        .await;
        assert_eq!(reply, None, "a routable question waits for the user");

        let relay = state.read().await;
        let pending = relay
            .pending_ask_user_questions
            .get("ask-1")
            .expect("the question must be parked");
        assert_eq!(pending.thread_id, SESSION);
        assert!(relay.runtime_for_thread(HANDLE).is_none());
    }

    fn has_error_log(relay: &RelayState, needle: &str) -> bool {
        relay
            .snapshot()
            .logs
            .iter()
            .any(|log| log.kind == "error" && log.message.contains(needle))
    }

    fn worker_deny(approval_id: &str) -> Value {
        json!({
            "type": "approval_decision",
            "id": format!("relay-decline:{approval_id}"),
            "approval_id": approval_id,
            "decision": "deny",
            "scope": "once"
        })
    }

    // The worker always stamps a session id; one without it has no session to ask
    // in. It used to be parked on whatever session was active, which is the
    // wrong-session approval this guards against. Deny it, and say so in the log.
    #[tokio::test]
    async fn an_approval_request_without_a_session_id_is_denied_and_logged() {
        let state = bound_relay().await;

        let reply = handle_worker_event(
            json!({
                "type": "approval_requested",
                "id": "approval-orphan",
                "tool_name": "Bash",
                "action": "Claude wants to run a command.",
                "input": { "command": "rm -rf /tmp/x" }
            }),
            &state,
        )
        .await;

        assert_eq!(reply, Some(worker_deny("approval-orphan")));
        let relay = state.read().await;
        assert!(
            relay.pending_approvals.is_empty(),
            "never parked on the active session"
        );
        assert!(has_error_log(&relay, "no session id"));
    }

    // It used to be dropped without a reply, which left the worker's tool call
    // waiting forever.
    #[tokio::test]
    async fn an_approval_request_for_another_providers_session_is_denied() {
        let state = bound_relay().await;
        state.write().await.bind_session_to_foreign_handle(
            "codex-session",
            "codex",
            "codex-handle",
        );

        let reply = handle_worker_event(
            json!({
                "type": "approval_requested",
                "provider_session_id": "codex-session",
                "id": "approval-foreign",
                "tool_name": "Bash",
                "input": { "command": "ls" }
            }),
            &state,
        )
        .await;

        assert_eq!(reply, Some(worker_deny("approval-foreign")));
        let relay = state.read().await;
        assert!(relay.pending_approvals.is_empty());
        assert!(has_error_log(&relay, "codex-session"));
    }

    // The card's cwd is the blast radius being authorised. It used to fall back to
    // the ACTIVE session's cwd, so a background session's request could show
    // another session's directory.
    #[tokio::test]
    async fn an_approval_never_borrows_the_active_sessions_cwd() {
        let state = bound_relay().await;

        let reply = handle_worker_event(
            json!({
                "type": "approval_requested",
                "provider_session_id": "sdk-unlisted",
                "id": "approval-unlisted",
                "tool_name": "Bash",
                "input": { "command": "ls" }
            }),
            &state,
        )
        .await;

        assert_eq!(reply, None);
        let relay = state.read().await;
        let pending = relay
            .pending_approvals
            .get("approval-unlisted")
            .expect("the approval must be parked");
        assert_eq!(pending.thread_id, "sdk-unlisted");
        assert_eq!(pending.cwd, None, "not /tmp/b, the active session's cwd");
    }

    fn worker_decline_question(request_id: &str) -> Value {
        json!({
            "type": "ask_user_question_decline",
            "id": format!("relay-decline:{request_id}"),
            "request_id": request_id
        })
    }

    fn question(extra: Value) -> Value {
        let mut event = json!({
            "type": "ask_user_question_requested",
            "id": "ask-x",
            "tool_use_id": "toolu_x",
            "questions": [{ "question": "Which one?", "header": "Pick", "multiSelect": false,
                "options": [{ "label": "A", "description": "a" }] }]
        });
        for (key, value) in extra.as_object().expect("object") {
            event[key] = value.clone();
        }
        event
    }

    // The handler tests only see the reply the relay DECIDES on. This proves the
    // reader writes it back to the worker; without that the tool call waits forever.
    #[tokio::test]
    async fn the_reader_writes_a_relay_owned_deny_back_to_the_worker() {
        use std::process::Stdio;
        use tokio::{
            process::Command,
            sync::Mutex,
            time::{timeout, Duration},
        };

        let dir = tempfile::TempDir::new().expect("tempdir");
        let out = dir.path().join("reply.json");
        let request = json!({
            "type": "approval_requested",
            "id": "approval-pipe",
            "tool_name": "Bash",
            "input": { "command": "ls" }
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
            .expect("spawn fake worker");
        let stdin = Arc::new(Mutex::new(child.stdin.take().expect("child stdin")));
        let stdout = child.stdout.take().expect("child stdout");
        let state = bound_relay().await;
        spawn_stdout_reader(
            stdout,
            stdin,
            Arc::new(Mutex::new(HashMap::new())),
            state,
            tokio::sync::broadcast::channel(16).0,
            Arc::new(Mutex::new(HashMap::new())),
        );

        let exited = timeout(Duration::from_secs(5), child.wait()).await;
        if exited.is_err() {
            let _ = child.kill().await;
            panic!("no reply reached the fake worker; it is still blocked on its request");
        }
        let reply: Value =
            serde_json::from_str(&std::fs::read_to_string(&out).expect("reply file"))
                .expect("reply json");
        assert_eq!(reply, worker_deny("approval-pipe"));
    }

    #[tokio::test]
    async fn native_output_notifications_only_wake_the_matching_provider_handle() {
        use std::process::Stdio;
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "printf '%s\\n' '{\"type\":\"native_terminal_output\",\"provider_session_id\":\"worker-handle\"}'; cat >/dev/null"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let (matching, mut matching_rx) = tokio::sync::watch::channel(0);
        let (other, other_rx) = tokio::sync::watch::channel(0);
        let signals = Arc::new(Mutex::new(HashMap::from([
            ("worker-handle".to_string(), matching),
            ("local-session-id".to_string(), other),
        ])));
        let relay = bound_relay().await;
        spawn_stdout_reader(
            child.stdout.take().unwrap(),
            Arc::new(Mutex::new(child.stdin.take().unwrap())),
            Arc::new(Mutex::new(HashMap::new())),
            relay,
            tokio::sync::broadcast::channel(16).0,
            signals,
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), matching_rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*matching_rx.borrow(), 1);
        assert_eq!(*other_rx.borrow(), 0);
        child.kill().await.unwrap();
    }

    // Same contract as an approval: never parked on whatever session is active.
    #[tokio::test]
    async fn a_question_without_a_session_id_is_declined_and_logged() {
        let state = bound_relay().await;

        let reply = handle_worker_event(question(json!({})), &state).await;

        assert_eq!(reply, Some(worker_decline_question("ask-x")));
        let relay = state.read().await;
        assert!(relay.pending_ask_user_questions.is_empty());
        assert!(has_error_log(&relay, "no session id"));
    }

    // It used to be dropped without a reply, so the question's tool call waited forever.
    #[tokio::test]
    async fn a_question_for_another_providers_session_is_declined() {
        let state = bound_relay().await;
        state.write().await.bind_session_to_foreign_handle(
            "codex-session",
            "codex",
            "codex-handle",
        );

        let reply = handle_worker_event(
            question(json!({ "provider_session_id": "codex-session" })),
            &state,
        )
        .await;

        assert_eq!(reply, Some(worker_decline_question("ask-x")));
        let relay = state.read().await;
        assert!(relay.pending_ask_user_questions.is_empty());
        assert!(has_error_log(&relay, "codex-session"));
    }

    #[tokio::test]
    async fn an_approval_request_is_parked_under_the_session_id() {
        let state = bound_relay().await;

        let reply = handle_worker_event(
            json!({
                "type": "approval_requested",
                "provider_session_id": HANDLE,
                "id": "approval-1",
                "tool_name": "Bash",
                "action": "Claude wants to run a command.",
                "input": { "command": "rm -rf /tmp/x" }
            }),
            &state,
        )
        .await;
        assert_eq!(reply, None, "a routable request waits for the user");

        let relay = state.read().await;
        let pending = relay
            .pending_approvals
            .get("approval-1")
            .expect("the approval must be parked");
        assert_eq!(pending.thread_id, SESSION);
        assert!(relay.runtime_for_thread(HANDLE).is_none());
    }

    #[tokio::test]
    async fn an_unheard_of_sdk_session_is_adopted_as_its_own_session() {
        let (tx, _) = tokio::sync::watch::channel(0);
        let state = Arc::new(RwLock::new(RelayState::new(
            "/tmp/b".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        )));
        {
            let mut relay = state.write().await;
            relay.active_thread_id = Some("some-other-thread".to_string());
        }

        handle_worker_event(
            json!({
                "type": "status_changed",
                "provider_session_id": "brand-new",
                "state": "active"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        let target = relay
            .resolve_session_target("brand-new")
            .expect("an unknown SDK session is adopted so the event has a session");
        assert_eq!(target.provider, "claude_code");
    }

    #[tokio::test]
    async fn an_sdk_id_that_names_another_providers_session_is_refused() {
        let (tx, _) = tokio::sync::watch::channel(0);
        let state = Arc::new(RwLock::new(RelayState::new(
            "/tmp/b".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        )));
        {
            let mut relay = state.write().await;
            relay
                .register_identity_session_binding("codex", "abc")
                .expect("codex owns abc");
            relay.active_thread_id = Some("some-other-thread".to_string());
        }

        handle_worker_event(
            json!({
                "type": "assistant_message",
                "provider_session_id": "abc",
                "item_id": "assistant-1",
                "turn_id": "turn-1",
                "text": "hello",
                "status": "completed"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert!(
            relay.runtime_for_thread("abc").is_none(),
            "a Claude event must not write into the Codex session that owns `abc`",
        );
        assert_eq!(
            relay
                .resolve_session_target("abc")
                .expect("the binding survives")
                .provider,
            "codex",
        );
    }

    #[tokio::test]
    async fn session_started_materializes_a_deferred_binding_without_moving_public_state() {
        let (tx, _) = tokio::sync::watch::channel(0);
        let state = Arc::new(RwLock::new(RelayState::new(
            "/tmp/b".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        )));
        let stable_id = {
            let mut relay = state.write().await;
            let mut summary = test_thread("claude-pending-1", "/tmp/b");
            let identity = relay
                .adopt_deferred_provider_summary(CLAUDE_PROVIDER_KEY, &mut summary)
                .expect("deferred binding");
            relay.activate_thread(
                summary,
                "/tmp/b",
                "sonnet",
                "default",
                "workspace-write",
                "medium",
                "device-1",
            );
            identity.session_id
        };
        assert!(stable_id.starts_with("session-"));

        handle_worker_event(
            json!({
                "type": "session_started",
                "provider_session_id": "real-sdk-id",
                "pending_thread_id": "claude-pending-1",
                "cwd": "/tmp/b"
            }),
            &state,
        )
        .await;

        let relay = state.read().await;
        assert_eq!(relay.active_thread_id.as_deref(), Some(stable_id.as_str()));
        assert!(relay.thread_settings(&stable_id).is_some());
        assert!(relay.thread_settings("claude-pending-1").is_none());
        assert!(relay.thread_settings("real-sdk-id").is_none());
        assert_eq!(
            relay
                .resolve_session_target(&stable_id)
                .expect("stable binding survives")
                .provider_handle,
            "real-sdk-id",
        );
        assert_eq!(
            relay.session_for_provider_handle(CLAUDE_PROVIDER_KEY, "real-sdk-id"),
            Some(stable_id.clone()),
        );
        assert!(relay
            .session_for_provider_handle(CLAUDE_PROVIDER_KEY, "claude-pending-1")
            .is_none());
        assert!(relay.threads.iter().any(|thread| thread.id == stable_id));
        assert!(!relay
            .threads
            .iter()
            .any(|thread| thread.id == "real-sdk-id" || thread.id == "claude-pending-1"));
    }

    #[tokio::test]
    async fn a_replayed_session_started_moves_no_relay_owned_key() {
        let (tx, _) = tokio::sync::watch::channel(0);
        let state = Arc::new(RwLock::new(RelayState::new(
            "/tmp/b".to_string(),
            tx,
            crate::state::SecurityProfile::private(),
        )));
        let stable_id = {
            let mut relay = state.write().await;
            let mut summary = test_thread("claude-pending-replayed", "/tmp/b");
            let identity = relay
                .adopt_deferred_provider_summary(CLAUDE_PROVIDER_KEY, &mut summary)
                .expect("deferred binding");
            relay.activate_thread(
                summary,
                "/tmp/b",
                "sonnet",
                "default",
                "workspace-write",
                "medium",
                "device-1",
            );
            identity.session_id
        };
        let event = json!({
            "type": "session_started",
            "provider_session_id": "real-sdk-replayed",
            "pending_thread_id": "claude-pending-replayed",
            "cwd": "/tmp/b"
        });

        for delivery in 1..=2 {
            handle_worker_event(event.clone(), &state).await;

            let relay = state.read().await;
            assert_eq!(
                relay.active_thread_id.as_deref(),
                Some(stable_id.as_str()),
                "delivery {delivery} moved the public id",
            );
            assert_eq!(
                relay
                    .resolve_session_target(&stable_id)
                    .expect("stable binding survives every delivery")
                    .provider_handle,
                "real-sdk-replayed",
            );
            assert!(relay.runtime_for_thread(&stable_id).is_some());
            assert!(relay
                .runtime_for_thread("claude-pending-replayed")
                .is_none());
            assert!(relay.runtime_for_thread("real-sdk-replayed").is_none());
            assert!(relay
                .threads
                .iter()
                .all(|thread| thread.id != "claude-pending-replayed"
                    && thread.id != "real-sdk-replayed"));
        }
    }
}
