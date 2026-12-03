mod approval;
mod ask_user_question;
mod background;
mod delegate_marks;
mod device;
mod goal_marks;
mod injections;
mod push;
mod remote_requests;
mod review_marks;
mod runtime;
mod session_binding;
mod transcript;
mod transcript_cursor;
mod transcript_store;

use std::collections::{HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch};

use crate::{
    protocol::{
        ApprovalReceipt, FileChangeApplyState, LocalTranscriptEvent, LogEntryView, ModelOptionView,
        SessionSnapshot, ThreadActivityView, ThreadEntryDetailResponse, ThreadSummaryView,
        ThreadTranscriptResponse, ThreadsResponse, TranscriptDeltaEvent, TranscriptResyncEvent,
        TranscriptResyncReason,
    },
    provider::ThreadSyncData,
};

use super::{
    delegation::Ask, goal::Goal, goal::GoalStatus, persistence::PersistedRelayState, unix_now,
    ReviewJob, RunStatus, SecurityProfile, TeamRun, TeamRunStatus, TeamThreadGate, WorkflowRun,
    CONTROLLER_LEASE_SECS, DEFAULT_APPROVAL_POLICY, DEFAULT_EFFORT, DEFAULT_MODEL, DEFAULT_SANDBOX,
    STALE_TURN_PROGRESS_TIMEOUT_SECS,
};

pub use self::approval::{ApprovalKind, PendingApproval};
pub use self::ask_user_question::{parse_ask_user_questions, PendingAskUserQuestion};
mod mcp_marks;
pub(crate) use self::device::{
    BrokerPendingMessage, ClaimChallenge, CompletedPairing, DeviceRecord, IssuedClaimChallenge,
    PairedDevice, PairingBroker, PendingPairing, PendingPairingRequest, PendingPairingResult,
    PendingTranscriptDelta, TranscriptDeltaKind,
};
pub(crate) use self::injections::{
    clip_chars, injection_kind_from_name, injection_kind_name, CardBodies, DelegateMark, ForkMark,
    GoalMark, HandoverMark, InjectedMessage, InjectionTag, Injections, MessageAnchor, ReviewMark,
    ThreadInjections,
};
mod apns;
#[cfg(test)]
pub(crate) use self::apns::ApnsEnvironment;
pub(crate) use self::apns::{ApnsToken, ApnsTokenInput};
pub(crate) use self::push::{
    import_legacy_vapid_file, is_acceptable_push_endpoint, load_or_generate_vapid,
    PushAttentionTracker, PushDispatcher, PushJob, PushKind, PushSubscription,
    PushSubscriptionInput,
};
pub(crate) use self::runtime::{
    CodexStartReservation, ThreadRuntime, TurnFailure, TurnFailureKind, TurnOutcome, TurnSpend,
};
pub(crate) use self::session_binding::{
    ProviderEventSession, ProviderEventTarget, ResolvedProviderTarget, SessionBinding,
    SessionBindingError, SessionBindingRegistry,
};
pub(crate) use self::transcript::TranscriptRecord;
pub(crate) use self::transcript_cursor::{
    TranscriptCursor, TranscriptCursorRejection, TranscriptKeySpace,
};
pub(crate) use self::transcript_store::{IdSpace, ThreadTranscript};
#[cfg(test)]
pub(crate) use remote_requests::relay_boot_id;
pub(crate) use remote_requests::{
    relay_clock_ms, RequestAdmission, RequestClass, RequestSessionGrant, ReservationToken,
    SignedRequestFacts, WaitOutcome,
};

/// Transcript frames (deltas and resyncs) the broker may hold undelivered.
const MAX_PENDING_TRANSCRIPT_FRAMES: usize = 4096;
const REMOTE_ACTION_REPLAY_TTL_SECS: u64 = 600;
const MAX_REMOTE_ACTION_REPLAY_ENTRIES: usize = 512;
/// Backstop on remembered search routing hints. This grows with how much a user
/// searches, not with time, and the oldest hint is the least likely to be clicked next —
/// so a plain insertion-order FIFO is enough. Comfortably above `SEARCH_SCAN_LIMIT`'s
/// single-query yield, so one broad search cannot evict its own results.
const MAX_SEARCH_ROUTING_HINTS: usize = 2_000;
/// Backstop on retained review jobs so a long-lived relay can't accumulate every
/// recap/review body in memory. Terminal jobs otherwise persist until the user
/// deletes them (the Reviewer panel is a persistent surface), so this cap — not
/// a timer — is what eventually evicts old completed reviews.
const MAX_REVIEW_JOBS: usize = 64;
/// Revisions reserved on disk at a time; a new block is written when half is used.
const TRANSCRIPT_CLOCK_BLOCK: u64 = 10_000;
const MAX_ASKS: usize = 64;
const MAX_HANDOVER_LINKS: usize = 64;
/// The HARD total, across every actor. A reservation past it is refused, not absorbed.
///
/// Per-actor quotas alone are not a bound: pairing has no device cap, so N devices at
/// their own quota each is N × quota records and N is whatever the user pairs. Two
/// limits, and they answer different questions — the quota keeps one actor from filling
/// the relay and is told to that actor in its own terms; this one is the relay's own
/// ceiling and is reported WITHOUT a count, because the pressure behind it is other
/// actors' and telling anyone about it is the leak the fence exists to prevent.
const MAX_HANDOVERS: usize = 64;
/// Who a transcript is being served to, which decides what a handover card may name.
#[derive(Clone, Copy, Debug)]
pub(crate) enum InjectionReader<'a> {
    Operator,
    Device(&'a str),
    /// The session snapshot, sent to every paired device alike.
    Everyone,
}

impl<'a> InjectionReader<'a> {
    pub(crate) fn for_device(device_id: Option<&'a str>) -> Self {
        device_id
            .filter(|id| !id.is_empty())
            .map_or(Self::Operator, Self::Device)
    }
}

/// How many unread outcomes ONE actor may have before it is refused a new handover.
///
/// Per actor, not global, because the records are per actor: a device cannot see or
/// acknowledge another's, so a shared budget would let one phone lock out everybody
/// else and tell them to go and read outcomes they are fenced out of.
const MAX_UNREAD_HANDOVERS_PER_ACTOR: usize = 16;
/// What a refusal says when the relay itself is full rather than this actor.
///
/// Deliberately says nothing about how many, whose, or where: the records holding the
/// ceiling belong to other actors, and an actor cannot be told to go and read what it
/// is fenced out of. Nothing was started, which is the part that matters.
pub(crate) const HANDOVER_STORAGE_FULL_MSG: &str =
    "the relay is holding as many handover outcomes as it can right now, so this one \
was not started. Try again in a little while.";
/// Backstop on retained workflow runs, mirroring `MAX_REVIEW_JOBS`: evict the
/// oldest TERMINAL runs first; non-terminal runs are never auto-evicted (they
/// have a live or restart-recoverable orchestrator).
#[allow(dead_code)]
const MAX_WORKFLOW_RUNS: usize = 64;
/// Per-parent cap on retained reviewer threads. Re-reviewing a parent with a clean
/// reviewer spawns a new hidden reviewer thread; once a parent has more than this,
/// the oldest is evicted (FIFO) and permanently deleted so reviewer threads can't
/// accumulate without bound.
pub(crate) const MAX_REVIEWERS_PER_PARENT: usize = 5;
/// Public alias for tests.
#[cfg(test)]
pub const MAX_REVIEW_JOBS_PUB: usize = MAX_REVIEW_JOBS;

/// Whether a thread's provider-reported status string means a turn is actively
/// in flight. This is a SECONDARY signal — `active_turn_id` is the authoritative
/// live-turn record (see `ThreadRuntime::is_working`); status only catches the
/// brief window before a turn id is surfaced.
///
/// NOT-working set: empty, `idle`, `viewing`, and the terminal/settled vocabulary
/// `completed` / `unknown`. The last two matter because providers don't agree on
/// an idle word: Claude's bridge hardcodes `idle`, but Codex passes through its
/// own `status.type` and a `thread/list` summary with no live status field parses
/// to `unknown` (see codex `parse_status`). Classifying those as "working" made a
/// saved-but-not-running Codex thread look busy forever — wrongly freezing the
/// "Request review" CTA and self-blocking the cwd-quiet check.
///
/// Deliberate trade-off: a Codex session driven by an EXTERNAL client (e.g. the
/// codex CLI) in the same cwd can also surface as `unknown` here, and we no longer
/// treat that as working — `active_turn_id` only covers relay-driven turns, so the
/// cwd mutation-race guard is best-effort for externally-driven sessions (v1
/// already cannot observe foreign turns; a worktree/snapshot mode is the real fix).
/// `notLoaded` belongs to the same class: Codex reports it for a saved thread
/// the app-server has not opened — the most idle state there is — and treating
/// it as working made every saved Codex thread refuse to fork ("a turn is in
/// progress") while Claude threads, which report `idle`, worked fine.
/// Comparison is case-insensitive because the word is provider formatting, not
/// semantics (Codex sends camelCase, the others lowercase).
pub(crate) fn thread_status_is_working(status: &str) -> bool {
    !matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "" | "idle" | "viewing" | "completed" | "unknown" | "notloaded" | "systemerror"
    )
}

/// Whether relay-local state shows a turn in flight on `thread_id`, covering
/// background threads (their own runtime) as well as the selected/control
/// projection. Forking a thread mid-turn would branch from a transcript the
/// provider is still writing.
pub(crate) fn relay_thread_is_busy(relay: &RelayState, thread_id: &str) -> bool {
    relay
        .runtime_for_thread(thread_id)
        .is_some_and(|runtime| runtime.has_live_turn() || runtime.is_working())
        || (relay.active_thread_id.as_deref() == Some(thread_id)
            && relay.active_thread_has_live_turn())
}

/// Whether a status means the turn is DEFINITIVELY over — strictly stronger than
/// `!thread_status_is_working`. Used only by the two destructive turn-end sites
/// (clearing the progress phase, dropping orphaned approval / ask-user requests),
/// which must fire ONLY on a settled status, never on an indeterminate one.
///
/// `unknown` and `completed` are not-working (so they don't freeze the review CTA)
/// but they are NOT settled: `unknown` is "we can't tell" (a `thread/list` summary
/// or a malformed event), and dropping a genuinely-pending approval on an
/// indeterminate status would strand the turn. So those destructive sites keep the
/// original strict set — idle / viewing / empty — and leave pending requests intact
/// on `unknown` / `completed`, preserving the `set_thread_status` SAFETY CONTRACT.
fn thread_status_is_settled(status: &str) -> bool {
    matches!(status.trim(), "" | "idle" | "viewing")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ThreadSessionSettings {
    pub(crate) approval_policy: String,
    pub(crate) sandbox: String,
    pub(crate) reasoning_effort: String,
    #[serde(default)]
    pub(crate) model: String,
}

impl ThreadSessionSettings {
    pub(crate) fn new(
        approval_policy: &str,
        sandbox: &str,
        reasoning_effort: &str,
        model: &str,
    ) -> Self {
        Self {
            approval_policy: approval_policy.to_string(),
            sandbox: sandbox.to_string(),
            reasoning_effort: reasoning_effort.to_string(),
            model: model.to_string(),
        }
    }
}

/// Durable identity of one reviewer thread: which parent it reviews and a strictly
/// increasing registration sequence. `seq` (not a wall-clock time) gives a reliable
/// FIFO order — even for reviewers registered in the same second — so the genuinely
/// oldest reviewer of a parent is the one evicted once the per-parent cap is hit.
/// The counter is restored as `max(seq) + 1` after a restart, so order survives.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReviewerThread {
    pub(crate) parent_thread_id: String,
    #[serde(default)]
    pub(crate) seq: u64,
    /// Task-team reviewers are first-class Sessions; reviewers created by a
    /// foreground Session's Request reviewer flow remain panel-only. Persist the
    /// distinction on reviewer identity itself so pruning the owning run cannot
    /// silently change navigation.
    // `None` exists only while decoding a pre-field snapshot, so restore can
    // distinguish "legacy; infer once" from a current explicit `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) navigation_visible: Option<bool>,
}

/// Paths only. Pin and proven stay separate so a refresh cannot move an explicit choice.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ThreadWorkspace {
    /// Explicit pin; only `set_thread_workspace` writes this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pinned: Option<String>,
    /// Last proven tree. Observation and landed writes; recency is `proven_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) proven: Option<String>,
    /// Transcript clock when this tree was proven. Live writes with `seq > proven_at` are newer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) proven_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) history: Option<super::workspace_scope::ThreadHistoryWorkspace>,
}

impl ThreadWorkspace {
    fn is_empty(&self) -> bool {
        self.pinned.is_none() && self.proven.is_none() && self.history.is_none()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CachedRemoteActionResult {
    pub(crate) action_kind: String,
    pub(crate) ok: bool,
    pub(crate) snapshot: Option<SessionSnapshot>,
    pub(crate) receipt: Option<ApprovalReceipt>,
    pub(crate) ask_user_answer_receipt: Option<crate::protocol::AskUserAnswerReceipt>,
    pub(crate) providers: Option<Vec<String>>,
    pub(crate) models: Option<Vec<ModelOptionView>>,
    pub(crate) threads: Option<ThreadsResponse>,
    pub(crate) thread_entry_detail: Option<ThreadEntryDetailResponse>,
    pub(crate) thread_transcript: Option<ThreadTranscriptResponse>,
    pub(crate) workspace_diff: Option<crate::protocol::WorkspaceDiffResponse>,
    pub(crate) workspace_git_context: Option<crate::protocol::WorkspaceGitContextView>,
    pub(crate) thread_workspace: Option<crate::protocol::ResolvedWorkspace>,
    pub(crate) thread_settings: Option<crate::protocol::ThreadSettingsView>,
    pub(crate) thread_skills: Option<crate::protocol::ThreadSkillsView>,
    pub(crate) terminal: Option<crate::terminal::TerminalFrame>,
    pub(crate) reviews: Option<crate::protocol::ReviewsResponse>,
    pub(crate) workflows: Option<crate::protocol::WorkflowsResponse>,
    pub(crate) devices: Option<crate::protocol::DevicesResponse>,
    pub(crate) projects: Option<crate::protocol::ProjectsResponse>,
    pub(crate) ask_user_question_detail: Option<crate::protocol::AskUserQuestionDetailResponse>,
    pub(crate) ask_detail: Option<crate::protocol::AskDetailResponse>,
    pub(crate) session_claim: Option<String>,
    pub(crate) session_claim_expires_at: Option<u64>,
    pub(crate) session_claim_boot: Option<String>,
    pub(crate) session_claim_relay_ms: Option<u64>,
    pub(crate) claim_challenge_id: Option<String>,
    pub(crate) claim_challenge: Option<String>,
    pub(crate) claim_challenge_expires_at: Option<u64>,
    pub(crate) response_secret: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) error_code: Option<crate::protocol::ClientErrorCode>,
}

#[derive(Debug, Clone)]
pub(crate) enum RemoteActionReplayDecision {
    Execute,
    Replay(CachedRemoteActionResult),
    InFlight(RemoteActionWait),
}

/// A place to wait for an action someone else is already running.
///
/// The ticket is what stops a reply going to a connection that has since been replaced:
/// only the most recent asker publishes, and every earlier one gives way to it.
#[derive(Debug, Clone)]
pub(crate) struct RemoteActionWait {
    pub(crate) finished: std::sync::Arc<tokio::sync::Notify>,
    pub(crate) ticket: u64,
    pub(crate) source: RemoteActionWaitSource,
}

/// Reads wait on the result cache; writes wait on the write ledger, which the result
/// cache cannot evict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteActionWaitSource {
    ResultCache,
    WriteLedger,
}

/// Where something sat in the single order the relay does everything in.
///
/// Process-wide and never reset: a frame left over from a connection that has gone must
/// still lose to anything that happened after it, whichever surface it came from.
pub fn next_relay_ingress() -> u64 {
    static INGRESS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    INGRESS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[derive(Debug, Clone)]
enum CachedRemoteActionState {
    InFlight {
        action_kind: String,
        /// The request's logical content. Same id, other content: refused, not merged.
        digest: String,
        seen_at: u64,
        finished: std::sync::Arc<tokio::sync::Notify>,
        /// Tickets handed out so far. Carried into `Completed` so a waiter can still
        /// tell whether it is the one that should answer.
        waiters: u64,
    },
    Completed {
        result: CachedRemoteActionResult,
        digest: String,
        seen_at: u64,
        waiters: u64,
    },
}

/// One surface's declared watch set, plus the device it belongs to.
///
/// The device id is kept because authorization and delivery are device-level: path
/// scope is a device grant, and the E2EE payload secret is per device. Identity is
/// per surface; permission is per device.
#[derive(Debug, Clone)]
pub(crate) struct WatchedSurface {
    pub(crate) device_id: String,
    pub(crate) thread_ids: HashSet<String>,
    /// Which connection generation owns this entry.
    ///
    /// A surface id is stable across reconnects (it identifies the TAB), so a refreshed
    /// page reuses it. Without a generation, the OLD connection's teardown — which can
    /// run after the new one has already declared — would delete the new connection's
    /// subscription, and the client's dedupe would then suppress re-declaring it.
    pub(crate) generation: u64,
}

pub struct RelayState {
    /// Which run of the relay minted the transcript item ids currently in memory.
    ///
    /// A restart rebuilds every thread from provider history, and that renumbers item
    /// ids — so ids from an earlier run name the same messages differently. Clients
    /// carry this on their caches and their loaded window and refuse to mix the two.
    /// One value per relay, so a reservation id derived from it is unique across runs
    /// without re-randomising per message. Tests assign it directly.
    pub(crate) transcript_generation: String,
    change_tx: watch::Sender<u64>,
    /// Live transcript appends for LOCAL SSE subscribers.
    ///
    /// Deliberately separate from `pending_broker_messages`: the broker publisher
    /// drains that queue with `mem::take`, so a second consumer would steal frames
    /// from it. A broadcast channel instead lets every open `/api/stream` connection
    /// see every delta, and a lagging subscriber drops old frames rather than
    /// stalling the relay — the snapshot that follows repairs any gap.
    delta_tx: broadcast::Sender<LocalTranscriptEvent>,
    revision: u64,
    /// The one clock every transcript revision is drawn from, via
    /// `next_transcript_revision`. Relay-global and persisted, so a revision is
    /// unique across threads and never repeats across a restart.
    ///
    /// A client treats the revision as proof it has missed nothing: it accepts a
    /// delta whose `base_revision` matches what it holds and discards one whose
    /// `revision` is below it. Both halves of that break if a number can be
    /// reused, so no other code may mint one — `transcript_revision` on
    /// `RelayState` and on `ThreadRuntime` are *copies* of a value this handed
    /// out, never counters in their own right.
    transcript_clock: u64,
    /// The highest revision the database has reserved. `None` without a database.
    transcript_clock_ceiling: Option<u64>,
    /// The selected thread's transcript revision, mirrored for `snapshot()` and
    /// for the legacy no-active-thread transcript. A copy of a `transcript_clock`
    /// value — never incremented on its own.
    transcript_revision: u64,
    security: SecurityProfile,
    pub provider_connected: bool,
    pub provider_name: String,
    pub provider_connections: HashMap<String, bool>,
    pub broker_connected: bool,
    /// Whether a broker is configured for this relay lifetime (set once at startup;
    /// broker on/off is a restart, so this never changes at runtime). Transcript
    /// deltas are only ever drained by the broker publisher, so when this is false
    /// (local-only) they are dropped at enqueue instead of accumulating unbounded.
    pub broker_configured: bool,
    pub broker_channel_id: Option<String>,
    pub broker_peer_id: Option<String>,
    /// What a pairing QR from this relay would name now; `None` when it is on no broker.
    pub(crate) current_pairing_broker: Option<PairingBroker>,
    pub active_thread_id: Option<String>,
    pub active_controller_device_id: Option<String>,
    pub active_controller_last_seen_at: Option<u64>,
    pub active_turn_id: Option<String>,
    pub current_status: String,
    pub current_phase: Option<String>,
    pub current_tool: Option<String>,
    pub last_progress_at: Option<u64>,
    pub active_flags: Vec<String>,
    pub current_cwd: String,
    pub model: String,
    pub approval_policy: String,
    pub sandbox: String,
    pub reasoning_effort: String,
    pub(super) thread_settings: HashMap<String, ThreadSessionSettings>,
    /// Fork lineage: forked thread id -> the thread it branched from. Recorded
    /// at fork time because neither provider tracks the relationship, and
    /// retrofitting it once forked threads exist would need a migration.
    pub(super) thread_forked_from: HashMap<String, String>,
    /// Where each relay session currently reaches its provider — the one place a
    /// provider handle is allowed to live. Only the non-identity entries are
    /// persisted; the rest are re-adopted from each provider's thread list.
    pub(super) session_bindings: SessionBindingRegistry,
    /// Per-thread pin/proven paths. Absent = birth cwd.
    pub(super) thread_workspace: HashMap<String, ThreadWorkspace>,
    /// Git `HEAD` observed immediately before the last ordinary author turn for a
    /// thread. Session review uses this durable baseline instead of guessing from
    /// dirty state or blindly treating `HEAD^..HEAD` as new work.
    pub(super) thread_last_turn_base_sha: HashMap<String, String>,
    /// Workspace cwd where `thread_last_turn_base_sha` was observed.
    pub(super) thread_last_turn_base_cwd: HashMap<String, String>,
    /// Static per relay process, seeded from the spawned bridges. Rides the
    /// snapshot so both surfaces learn fork capability through the channel they
    /// already consume, instead of inferring it from provider names.
    pub(super) provider_fork_capabilities: Vec<crate::protocol::ProviderForkCapabilityView>,
    /// Same shape and lifetime as `provider_fork_capabilities`, for archive:
    /// most bridges have no archive at all, and a surface that guesses from the
    /// provider name offers a control that silently changes nothing.
    pub(super) provider_archive_capabilities: Vec<crate::protocol::ProviderArchiveCapabilityView>,
    /// Whether this relay was launched with `sealwire --beta`. Static per
    /// process; carried on every snapshot so both surfaces can gate on it.
    pub(super) beta_features_enabled: bool,
    /// Static per-provider identity + spawn outcome, one entry per configured
    /// provider (in configured order). Combined with `provider_connections` at
    /// snapshot time to derive the live `provider_status` panel — including
    /// providers that failed to launch, which never enter the providers map.
    pub(super) provider_status_base: Vec<crate::provider::ProviderStatusBase>,
    /// What each provider's CLI said at startup, folded into `provider_status`.
    pub(super) provider_accounts: HashMap<String, crate::provider::account::ProviderAccount>,
    /// One signed-out recheck at a time, however often Settings is opened.
    pub(super) provider_recheck_running: bool,
    /// Honest "last real activity" timestamp per thread (unix secs), used as
    /// the thread-list sort/display key INSTEAD of the provider's raw
    /// `updated_at`. A no-prompt resume/selection spins up a live SDK session
    /// that rewrites the session file, bumping the provider's mtime-based
    /// `updated_at` to ~now — which would shove a thread to the top of the list
    /// on a mere click. This map advances only on signals that survive that:
    ///   • live in-relay activity — every per-thread transcript write
    ///     (`touch_thread_last_activity` via `bump_thread_transcript_revision`);
    ///   • on resume, the provider's reported last-activity time, folded in two
    ///     ways depending on `ProviderBridge::read_thread_reports_activity_time`:
    ///     Claude reports a transcript-derived (resume-safe) time → max-fold
    ///     (`observe_*`, which also heals unwitnessed CLI use); other providers
    ///     may report a bumpable mtime → freeze-first (`seed_*`) to avoid creep.
    /// Persisted so the ordering survives a relay restart.
    pub(super) thread_last_activity_at: HashMap<String, u64>,
    /// Persisted Projects (named session groupings), keyed by project id. Orthogonal
    /// to `allowed_roots`/`path_scope` (access-control) — grouping metadata only.
    pub(super) projects: HashMap<String, crate::protocol::ProjectView>,
    /// Session (thread) -> project id membership. Absent = "Unassigned".
    pub(super) thread_project_id: HashMap<String, String>,
    /// User-chosen session titles, keyed by thread id. Relay-owned and PERSISTED,
    /// because the provider's own title is not ours to write and not stable: Claude
    /// and Codex both re-derive a thread's name from its contents as the conversation
    /// grows, so a title the user picked would be silently overwritten mid-session.
    ///
    /// This map is an OVERRIDE, not a seed — once present it wins over the provider's
    /// name forever (see `apply_custom_thread_name`), and clearing the entry is the
    /// only way back to the auto-derived title. That is the entire point of the
    /// feature: a renamed tab must stop drifting.
    ///
    /// Absent = "use whatever the provider called it".
    pub(super) thread_custom_name: HashMap<String, String>,
    /// Sessions the user flagged for follow-up (the "Follow up" bell bucket, plus a
    /// persistent mark on the row). Relay-owned and PERSISTED for the same reason
    /// `thread_custom_name` is: the flag is the point of the feature specifically
    /// because it survives past the moment it was set — an idle flagged session
    /// would otherwise be invisible to the bell forever.
    pub(super) thread_flagged: HashSet<String>,
    /// Sessions the user switched to their native terminal view, kept so the choice
    /// survives a reload, another device and a restart.
    pub(super) thread_terminal: HashSet<String>,
    /// Monotonic cache key for the thread LIST channel; bumped only when a rename
    /// changes a session's title. Rides the snapshot (tiny); the list itself is fetched
    /// separately. In-memory only — a restart resets it to 0, so clients simply refetch
    /// once on the mismatch (harmless), same as `projects_revision`.
    pub(super) threads_revision: u64,
    /// Bumped when any thread's pin or proven tree changes, so a surface viewing a
    /// non-active thread can refetch that thread's workspace without reading the
    /// active session's `thread_workspace_cwd`.
    pub(super) thread_workspaces_revision: u64,
    /// Monotonic cache key for the dedicated Projects channel; bumped on every project
    /// mutation. Rides the snapshot (tiny); the full projects/membership payload is
    /// fetched on demand. In-memory only — a restart resets it to 0, so clients simply
    /// refetch once on the revision mismatch (harmless).
    pub(super) projects_revision: u64,
    pub allowed_roots: Vec<String>,
    /// The relay-wide daily token budget and what to do when it is reached.
    /// Consulted before a turn starts; see `crate::usage::budget`.
    pub(crate) usage_budget: crate::usage::budget::BudgetSettings,
    /// Granted by the local operator only, and never inferred from use. See
    /// `TrustGrants::admit`.
    pub trusted_workspaces: Vec<String>,
    /// Whether the one-time carry-over of `allowed_roots` into `trusted_workspaces` has
    /// run for this relay's state. Persisted; see the field's doc on
    /// `PersistedRelayState` for why it is a marker and not an emptiness check.
    pub(super) allowed_roots_trust_migrated: bool,
    pub available_models: Vec<ModelOptionView>,
    pub device_records: HashMap<String, DeviceRecord>,
    pub paired_devices: HashMap<String, PairedDevice>,
    /// Revoked here with the broker's answer still pending: Clear history must keep their
    /// records, which are the only place a broker failure can be marked for retry.
    pub(crate) broker_revokes_in_flight: HashSet<String>,
    online_surface_peer_ids: HashSet<String>,
    online_surface_peer_devices: HashMap<String, String>,
    /// The lease each present surface is on. A surface takes a new one every time it
    /// arrives and loses it when it leaves, or when the connection carrying it drops.
    ///
    /// Frames carry the lease they were admitted under, so "did this come from a
    /// connection that has gone?" is a comparison — where a list of the departed had to
    /// be bounded by guesswork and could not tell a rejoin from the connection it replaced.
    surface_leases: HashMap<String, u64>,
    next_surface_lease: u64,
    /// The newest broker arrival position that has changed each thread's goal.
    ///
    /// Surfaces are handled on independent workers, so two devices' frames can execute in
    /// either order. Ordering them by making one wait is what starved the relay; refusing
    /// the older one instead needs nothing to wait for anything.
    goal_ingress_by_thread: HashMap<String, u64>,
    /// Which threads each SURFACE is currently looking at, so transcript deltas are
    /// published only where they can be rendered.
    ///
    /// Keyed by surface (one browser tab / one broker peer), NOT by device. "What is on
    /// screen" is a property of a connection: two tabs of the same browser share one
    /// device id, so a per-device set would let whichever tab declared last silence the
    /// other. It also lets a surface be dropped precisely when ITS connection ends,
    /// instead of guessing from unrelated broker presence churn.
    ///
    /// Ephemeral — never persisted. A surface with no entry is not "watching nothing":
    /// it falls back to the active thread (see `device_watches_thread`), which is
    /// exactly the pre-subscription behavior for a client that never declares.
    watched_threads: HashMap<String, WatchedSurface>,
    /// The token ledger. Ephemeral in the sense that matters here — it is never
    /// part of `PersistedRelayState`, because it owns its own SQLite file and
    /// must never be able to take `session.json` down with it (see
    /// `crate::usage::store`). Defaults to disabled, so unit tests and any
    /// construction path that does not install one simply record nothing.
    pub(crate) usage_store: crate::usage::store::UsageStore,
    /// Per-thread baselines that turn Codex's cumulative `tokenUsage.total`
    /// into per-request deltas. Never persisted: a restart deliberately
    /// re-baselines rather than billing a resumed thread's whole history.
    pub(crate) codex_usage: crate::usage::CodexUsageTracker,
    /// The same baselines for Claude, whose `done` payload carries the SDK's
    /// session-cumulative `modelUsage` and `total_cost_usd`.
    pub(crate) claude_usage: crate::usage::ClaudeUsageTracker,
    /// The run phase each team seat's turn STARTED in. Stamped at turn start
    /// because the TL is one session crossing every phase; not persisted.
    team_turn_phases: HashMap<String, String>,
    /// The role id each team seat's turn STARTED as. Flexible team structures can
    /// let one thread play multiple roles, so attribution cannot be permanently
    /// inferred from thread ownership alone.
    team_turn_roles: HashMap<String, String>,
    /// Surface ids that are broker peer ids, so peer-presence pruning touches only
    /// those and never a local tab's subscription.
    broker_surface_ids: HashSet<String>,
    /// Current connection generation per surface id, so a stale connection's teardown
    /// cannot unsubscribe its own replacement.
    surface_generations: HashMap<String, u64>,
    pub pending_pairings: HashMap<String, PendingPairing>,
    /// Bumped by each pairing start; only the latest start may install its QR.
    pub(crate) pairing_generation: u64,
    /// When recent pairing starts were admitted, for the refresh budget.
    pub(crate) pairing_starts: VecDeque<u64>,
    pub pending_pairing_requests: HashMap<String, PendingPairingRequest>,
    /// Pairings whose request an approval has claimed; nobody else may register on them.
    pub(crate) claimed_pairing_requests: HashSet<String>,
    /// Replaced QRs until they expire: their Cloud join ticket still works, so a phone
    /// using one is answered "replaced" instead of silence.
    pub(crate) retired_pairings: HashMap<String, PendingPairing>,
    pub completed_pairings: HashMap<String, CompletedPairing>,
    pub pending_claim_challenges: HashMap<String, ClaimChallenge>,
    pub pending_broker_messages: Vec<BrokerPendingMessage>,
    pub threads: Vec<ThreadSummaryView>,
    /// Search-only routing hints stay separate so a client's search doesn't rewrite
    /// the shared routing inventory. Old hints are evicted as newer searches arrive.
    search_routing_hints: HashMap<String, ThreadSummaryView>,
    search_routing_hint_order: VecDeque<String>,
    locally_deleted_thread_ids: HashSet<String>,
    pub pending_approvals: HashMap<String, PendingApproval>,
    pub pending_ask_user_questions: HashMap<String, PendingAskUserQuestion>,
    /// Stamped onto each pending question so same-second cards keep the order
    /// they were asked in; see `add_pending_ask_user_question`.
    next_ask_user_arrival_seq: u64,
    pub(super) runtimes: HashMap<String, ThreadRuntime>,
    pub(super) transcript: ThreadTranscript,
    pub(super) logs: Vec<LogEntryView>,
    /// In-memory file-change apply state keyed by ROW id (typically
    /// `turn-diff:<turn_id>`, but the minted key when that spelling was taken).
    /// Never persisted: lost on relay restart, which resets entries to the default
    /// "applied" state.
    pub(super) apply_states: HashMap<String, FileChangeApplyState>,
    /// User rows the relay sent on the person's behalf. Loaded from the database.
    pub(crate) injections: Injections,
    recent_remote_actions: HashMap<String, CachedRemoteActionState>,
    remote_requests: remote_requests::RemoteRequestBook,
    /// Relay-owned cross-agent review jobs, keyed by job id. TERMINAL jobs are
    /// persisted whole — including their recap/review text — so the Reviewer panel's
    /// completed cards survive a restart WITH their content, even if the reviewer's
    /// provider session is later pruned (see `PersistedRelayState`). The workspace diff
    /// itself is not stored (only a generated-at marker), and the set is bounded by
    /// `MAX_REVIEW_JOBS`, so the state file stays modest. In-progress jobs are NOT
    /// persisted (their orchestrator dies with the process). `pub(super)` so the
    /// persistence writer can read it.
    pub(super) review_jobs: HashMap<String, ReviewJob>,
    /// Relay-owned delegations, keyed by job id. Same terminal-only persistence
    /// rule as `review_jobs` and for the same reason: an in-flight job's driver
    /// dies with the process, so restoring one would show work that nothing is
    /// doing. Unlike a review, a delegation locks no thread — the worker stays
    /// open so the user can take it over.
    pub(super) asks: HashMap<String, Ask>,
    pub(super) handovers: HashMap<String, crate::state::Handover>,
    /// One goal per thread, keyed by the thread pursuing it.
    ///
    /// Unlike `asks`, ACTIVE goals persist: an in-flight ask has nothing driving
    /// it after a restart, but an objective is the user's and stays worth having.
    /// It comes back `Interrupted`, never running — resuming work unasked, days
    /// later, is its own surprise.
    pub(super) goals: HashMap<String, Goal>,
    /// Unguessable token -> the thread allowed to ask with it.
    ///
    /// The bridge subprocess carries the token in its env, so a tool call proves
    /// which session made it. A thread ID would not: every client can read the
    /// whole list from `/api/threads`, so anything could claim to be any session.
    /// It is also the only identity available to a provider (ACP) that does not
    /// tell us the session id until AFTER the tools are attached.
    /// In memory only — a restart re-mints on the next turn.
    ask_tokens: HashMap<String, String>,
    /// Unbound tokens minted for a restricted session: its tools are listed before
    /// it has an id whose settings could say so.
    restricted_unbound_ask_tokens: HashSet<String>,
    /// Durable identity of reviewer threads: reviewer_thread_id -> parent_thread_id.
    /// This is the *persisted* source of truth for nav-hiding (so reviewer threads
    /// stay hidden across a relay restart and across review-job eviction). An entry
    /// stays until the reviewer thread is actually deleted or explicitly un-hidden
    /// (e.g. the user kept it when deleting its parent). Distinct from
    /// `is_thread_review_locked` (live freeze), which remains in-memory.
    pub(super) reviewer_threads: HashMap<String, ReviewerThread>,
    /// Next reviewer-thread registration sequence (monotonic FIFO order). Restored as
    /// `max(seq) + 1` after a restart so eviction order survives. In-memory only.
    reviewer_thread_seq: u64,
    /// Relay-owned workflow runs, keyed by run id. Unlike `review_jobs`
    /// (terminal-only), NON-terminal runs persist too: a run must survive a restart
    /// so its card can offer "re-run from the last completed step". The restore side
    /// reconciles any non-terminal run to the terminal `Interrupted` state (no
    /// orchestrator survives a restart). `pub(super)` so the persistence writer reads it.
    pub(super) workflow_jobs: HashMap<String, WorkflowRun>,
    /// Relay-owned task team runs, keyed by run id. Like `workflow_jobs`,
    /// NON-terminal runs persist. Unlike every other run map, one non-terminal
    /// status — `Paused` — is restored VERBATIM instead of being reconciled to
    /// `Interrupted`: a paused run has no driver on purpose, and its whole point
    /// is that the user can come back and resume it. The exemption is enforced
    /// inside `TeamRun::mark_interrupted_if_stranded`, not here.
    /// `pub(super)` so the persistence writer reads it.
    pub(super) team_runs: HashMap<String, TeamRun>,
    /// Long-lived Tasks-screen secretary thread (`ensure_orchestrator`). Absent /
    /// `None` until the first visit to Tasks creates one. Persisted so a restart
    /// resumes the same conversation rather than minting a new empty one.
    /// `#[serde(default)]` on the persisted form keeps old state files loadable.
    pub(super) orchestrator_thread_id: Option<String>,
    /// The device the Orchestrator acts as. Kept beside the pin because its tools
    /// have to be re-attached on EVERY turn, not just at creation: the Claude
    /// worker bakes options into the session at `query()` time, and a `send` that
    /// omitted them would look like an options change and rebuild the session
    /// without any tools at all.
    pub(super) orchestrator_device_id: Option<String>,
    /// Authoritative Orchestrator persona, re-sent on every options-bearing
    /// command so a worker rebuild or process restart cannot drop the secretary
    /// instructions while MCP tools remain attached.
    pub(super) orchestrator_system_prompt: Option<String>,
    /// Persona version from the decision layer. Persisted metadata only — prompt
    /// text drives worker rebuilds; this is not used to retire the pinned thread.
    pub(super) orchestrator_system_prompt_version: Option<u32>,
    /// Pending Orchestrator proposals (M4 propose/confirm). Persisted so a
    /// restart does not wipe a card the user was about to confirm.
    pub(super) orchestrator_proposals: Vec<crate::protocol::OrchestratorProposalView>,
    /// Scheduled cards claimed by the watchdog and not yet started: off the list
    /// above (so nothing shows or fires twice) but still saved, because a crash
    /// while the worktree is provisioned would otherwise lose the schedule.
    pub(super) starting_scheduled_proposals: Vec<crate::protocol::OrchestratorProposalView>,
    /// Web Push subscriptions for remote devices, keyed by `device_id` (a device
    /// can have several browser subscriptions; deduped by endpoint). Persisted so
    /// a closed/locked phone keeps receiving pushes across a relay restart.
    pub(super) push_subscriptions: HashMap<String, Vec<PushSubscription>>,
    pub(super) apns_tokens: HashMap<String, ApnsToken>,
    pub(super) push_apns_available: bool,
    /// Sender into the push dispatcher task. State mutations only enqueue here
    /// (non-blocking, lock-safe); all network IO happens off the lock in the
    /// dispatcher. `None` in tests and before the dispatcher is wired.
    push_tx: Option<mpsc::UnboundedSender<PushJob>>,
    /// VAPID public key (base64url, uncompressed P-256 point) surfaced to clients
    /// as `applicationServerKey`. `None` until the dispatcher is wired.
    push_vapid_public_key: Option<String>,
    /// Server-side port of `thread-attention.js`: diffs the published snapshot
    /// stream to fire push notifications on needs_input / completed transitions
    /// even when the remote app is closed. In-memory only.
    push_attention: PushAttentionTracker,
}

/// 32 random characters. This is a capability, not a log id: anything holding
/// it can act as the session it belongs to.
fn new_ask_token() -> String {
    use rand::{distributions::Alphanumeric, Rng};
    let body: String = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(32)
        .map(char::from)
        .collect();
    format!("ask_{body}")
}

impl RelayState {
    pub fn new(
        current_cwd: String,
        change_tx: watch::Sender<u64>,
        security: SecurityProfile,
    ) -> Self {
        // Bounded: a subscriber that falls this far behind gets a Lagged error and
        // resyncs from the next snapshot, which is strictly better than letting one
        // slow SSE reader pin delta history in memory.
        let (delta_tx, _) = broadcast::channel(1024);
        let mut state = Self {
            transcript_generation: super::new_uuid_v4(),
            change_tx,
            delta_tx,
            revision: 0,
            transcript_clock: 0,
            transcript_clock_ceiling: None,
            transcript_revision: 0,
            security,
            provider_connected: false,
            provider_name: String::new(),
            provider_connections: HashMap::new(),
            broker_connected: false,
            broker_configured: false,
            broker_channel_id: None,
            broker_peer_id: None,
            current_pairing_broker: None,
            active_thread_id: None,
            active_controller_device_id: None,
            active_controller_last_seen_at: None,
            active_turn_id: None,
            current_status: "idle".to_string(),
            current_phase: None,
            current_tool: None,
            last_progress_at: None,
            active_flags: Vec::new(),
            current_cwd,
            model: DEFAULT_MODEL.to_string(),
            approval_policy: DEFAULT_APPROVAL_POLICY.to_string(),
            sandbox: DEFAULT_SANDBOX.to_string(),
            reasoning_effort: DEFAULT_EFFORT.to_string(),
            thread_settings: HashMap::new(),
            thread_forked_from: HashMap::new(),
            session_bindings: SessionBindingRegistry::default(),
            thread_workspace: HashMap::new(),
            thread_last_turn_base_sha: HashMap::new(),
            thread_last_turn_base_cwd: HashMap::new(),
            provider_fork_capabilities: Vec::new(),
            provider_archive_capabilities: Vec::new(),
            beta_features_enabled: false,
            provider_status_base: Vec::new(),
            provider_accounts: HashMap::new(),
            provider_recheck_running: false,
            thread_last_activity_at: HashMap::new(),
            projects: HashMap::new(),
            thread_project_id: HashMap::new(),
            thread_custom_name: HashMap::new(),
            thread_flagged: HashSet::new(),
            thread_terminal: HashSet::new(),
            threads_revision: 0,
            thread_workspaces_revision: 0,
            projects_revision: 0,
            allowed_roots: Vec::new(),
            usage_budget: crate::usage::budget::BudgetSettings::default(),
            trusted_workspaces: Vec::new(),
            // A relay with no state file has no legacy roots to carry over, so it starts
            // already migrated — otherwise a brand-new install would turn the roots it
            // configures today into execution grants at its next restart, which is the
            // exact conflation the split removed. A restore overwrites this with what the
            // state file says.
            allowed_roots_trust_migrated: true,
            available_models: Vec::new(),
            device_records: HashMap::new(),
            paired_devices: HashMap::new(),
            broker_revokes_in_flight: HashSet::new(),
            online_surface_peer_ids: HashSet::new(),
            online_surface_peer_devices: HashMap::new(),
            surface_leases: HashMap::new(),
            next_surface_lease: 1,
            goal_ingress_by_thread: HashMap::new(),
            watched_threads: HashMap::new(),
            usage_store: crate::usage::store::UsageStore::disabled(),
            codex_usage: crate::usage::CodexUsageTracker::new(),
            claude_usage: crate::usage::ClaudeUsageTracker::new(),
            team_turn_phases: HashMap::new(),
            team_turn_roles: HashMap::new(),
            broker_surface_ids: HashSet::new(),
            surface_generations: HashMap::new(),
            pending_pairings: HashMap::new(),
            pairing_generation: 0,
            pairing_starts: VecDeque::new(),
            pending_pairing_requests: HashMap::new(),
            claimed_pairing_requests: HashSet::new(),
            retired_pairings: HashMap::new(),
            completed_pairings: HashMap::new(),
            pending_claim_challenges: HashMap::new(),
            pending_broker_messages: Vec::new(),
            threads: Vec::new(),
            search_routing_hints: HashMap::new(),
            search_routing_hint_order: VecDeque::new(),
            locally_deleted_thread_ids: HashSet::new(),
            pending_approvals: HashMap::new(),
            pending_ask_user_questions: HashMap::new(),
            next_ask_user_arrival_seq: 0,
            runtimes: HashMap::new(),
            transcript: ThreadTranscript::new(),
            logs: Vec::new(),
            apply_states: HashMap::new(),
            injections: Injections::default(),
            recent_remote_actions: HashMap::new(),
            remote_requests: remote_requests::RemoteRequestBook::default(),
            review_jobs: HashMap::new(),
            asks: HashMap::new(),
            handovers: HashMap::new(),
            goals: HashMap::new(),
            ask_tokens: HashMap::new(),
            restricted_unbound_ask_tokens: HashSet::new(),
            reviewer_threads: HashMap::new(),
            reviewer_thread_seq: 0,
            workflow_jobs: HashMap::new(),
            team_runs: HashMap::new(),
            orchestrator_thread_id: None,
            orchestrator_device_id: None,
            orchestrator_system_prompt: None,
            orchestrator_system_prompt_version: None,
            orchestrator_proposals: Vec::new(),
            starting_scheduled_proposals: Vec::new(),
            push_subscriptions: HashMap::new(),
            apns_tokens: HashMap::new(),
            push_apns_available: false,
            push_tx: None,
            push_vapid_public_key: None,
            push_attention: PushAttentionTracker::new(),
        };
        // Provider-neutral: which bridges are configured is decided later (and a
        // relay running only Cursor is not waiting for Codex at all).
        state.push_log("info", "Relay booted. Waiting for an agent provider.");
        state
    }

    pub fn notify(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        // `send` REFUSES to store the value when no receiver is alive, which would leave
        // the channel advertising a stale revision. The local snapshot cache keys off
        // that value, so a dropped-to-zero receiver count would pin every surface to the
        // last snapshot built while someone happened to be listening. `send_replace`
        // always stores; notifying nobody is fine, forgetting the revision is not.
        let _ = self.change_tx.send_replace(self.revision);
    }

    /// Subscribe to live transcript deltas and resync notices (local SSE surfaces).
    pub fn subscribe_transcript_events(&self) -> broadcast::Receiver<LocalTranscriptEvent> {
        self.delta_tx.subscribe()
    }

    /// Fan an event out to local SSE subscribers. `send` fails only when nobody is
    /// subscribed, which is the common case for a headless relay — not an error.
    fn emit_local_transcript_event(&self, event: LocalTranscriptEvent) {
        let _ = self.delta_tx.send(event);
    }

    fn local_transcript_delta(delta: &PendingTranscriptDelta) -> TranscriptDeltaEvent {
        TranscriptDeltaEvent {
            thread_id: delta.thread_id.clone(),
            // Deltas were the one payload that carried no generation, so a delta in
            // flight across a restart could be applied to a transcript that had
            // since been renumbered. Stamped by `queue_broker_message`.
            transcript_generation: delta.transcript_generation.clone(),
            base_revision: delta.base_revision,
            revision: delta.revision,
            entry_seq: delta.entry_seq,
            order_seq: delta.order_seq,
            server_time: delta.server_time,
            row_id: delta.row_id.clone(),
            // Compatibility: the same value. See `TranscriptEntryView::item_id`.
            item_id: delta.row_id.clone(),
            turn_id: delta.turn_id.clone(),
            delta: delta.delta.clone(),
            delta_kind: match delta.kind {
                TranscriptDeltaKind::AgentText => "agent_text".to_string(),
                TranscriptDeltaKind::CommandOutput => "command_output".to_string(),
            },
            text_offset: delta.text_offset,
        }
    }

    // --- Web Push --------------------------------------------------------

    /// Install the dispatcher sender + VAPID public key (production wiring only;
    /// tests leave these unset so no dispatcher is required).
    pub(crate) fn set_push_runtime(
        &mut self,
        tx: mpsc::UnboundedSender<PushJob>,
        vapid_public_key: String,
    ) {
        self.push_tx = Some(tx);
        self.push_vapid_public_key = Some(vapid_public_key);
    }

    /// Enqueue a push job (best-effort; no-op when the dispatcher isn't wired).
    pub(crate) fn enqueue_push(&self, job: PushJob) {
        if let Some(tx) = &self.push_tx {
            let _ = tx.send(job);
        }
    }

    /// Register/replace a remote device's push subscription. The device must be
    /// paired; subscriptions are deduped by endpoint.
    pub(crate) fn register_push_subscription(
        &mut self,
        input: PushSubscriptionInput,
    ) -> Result<(), String> {
        let device_id = input
            .device_id
            .clone()
            .ok_or_else(|| "push subscription is missing a device id".to_string())?;
        if !self.paired_devices.contains_key(&device_id) {
            return Err("device is not paired".to_string());
        }
        if input.endpoint.is_empty() || input.keys.p256dh.is_empty() || input.keys.auth.is_empty() {
            return Err("push subscription is incomplete".to_string());
        }
        if !is_acceptable_push_endpoint(&input.endpoint) {
            return Err("push endpoint must be a public https URL".to_string());
        }
        // Idempotent no-op when this exact subscription is already stored. The
        // client re-asserts its subscription on every load (the register action is
        // fire-and-forget and can be lost in transit), so this keeps that reconcile
        // free of spurious re-inserts / notify() broadcasts. A rotated key on the
        // same endpoint differs here, so it still updates below.
        if let Some(existing) = self.push_subscriptions.get(&device_id) {
            if existing.iter().any(|s| {
                s.endpoint == input.endpoint
                    && s.p256dh == input.keys.p256dh
                    && s.auth == input.keys.auth
            }) {
                return Ok(());
            }
        }
        let subscription = PushSubscription {
            endpoint: input.endpoint,
            p256dh: input.keys.p256dh,
            auth: input.keys.auth,
            device_id: device_id.clone(),
            created_at: unix_now(),
        };
        let entry = self.push_subscriptions.entry(device_id).or_default();
        entry.retain(|existing| existing.endpoint != subscription.endpoint);
        entry.push(subscription);
        self.notify();
        Ok(())
    }

    /// Remove a subscription by endpoint, scoped to the owning device so one
    /// paired device cannot unregister another device's subscription.
    pub(crate) fn unregister_push_subscription(&mut self, device_id: &str, endpoint: &str) {
        let Some(subs) = self.push_subscriptions.get_mut(device_id) else {
            return;
        };
        let before = subs.len();
        subs.retain(|s| s.endpoint != endpoint);
        let changed = subs.len() != before;
        if subs.is_empty() {
            self.push_subscriptions.remove(device_id);
        }
        if changed {
            self.notify();
        }
    }

    /// Drop subscriptions a push service reported as gone (404/410). Does not
    /// `notify()` — the dispatcher does that once after pruning.
    pub(crate) fn prune_push_subscriptions(&mut self, gone_endpoints: &[String]) {
        if gone_endpoints.is_empty() {
            return;
        }
        self.push_subscriptions.retain(|_, subs| {
            subs.retain(|s| !gone_endpoints.iter().any(|e| e == &s.endpoint));
            !subs.is_empty()
        });
    }

    /// Drop any push subscription whose device is no longer paired — e.g. a stale
    /// entry restored from a state file written before revoke-time pruning existed.
    pub(crate) fn prune_orphaned_push_subscriptions(&mut self) {
        let paired: HashSet<String> = self.paired_devices.keys().cloned().collect();
        self.push_subscriptions
            .retain(|device_id, _| paired.contains(device_id));
        self.apns_tokens
            .retain(|device_id, _| paired.contains(device_id));
    }

    /// Flattened snapshot of every stored subscription for a CURRENTLY-PAIRED
    /// device (for the dispatcher). Orphaned subscriptions — a revoked device, or a
    /// stale entry restored from an old state file — are excluded so the dispatcher
    /// never sends to an unpaired device.
    pub(crate) fn push_subscriptions_vec(&self) -> Vec<PushSubscription> {
        self.push_subscriptions
            .iter()
            .filter(|(device_id, _)| self.paired_devices.contains_key(device_id.as_str()))
            .flat_map(|(_, subs)| subs.iter().cloned())
            .collect()
    }

    /// The database beside `session.json`, and what it remembers.
    pub(crate) fn install_database(&mut self, store: crate::usage::store::UsageStore) {
        let loaded = store.load_injections("the relay restarted before this finished");
        self.injections = Injections::load(
            loaded.handovers,
            loaded.reviews,
            loaded.delegates,
            loaded.goals,
            loaded.messages,
        );
        for fork in loaded.forks {
            self.injections.put_fork(fork);
        }
        self.usage_store = store;
    }

    /// The marks `thread_id`'s rows can carry for `reader`, ready to apply as served.
    pub(crate) fn thread_injections(
        &self,
        thread_id: &str,
        reader: InjectionReader<'_>,
    ) -> ThreadInjections {
        self.thread_marks(thread_id, reader, CardBodies::Preview)
    }

    /// The same marks with every card body whole, for a row's detail.
    pub(crate) fn thread_card_details(
        &self,
        thread_id: &str,
        reader: InjectionReader<'_>,
    ) -> ThreadInjections {
        self.thread_marks(thread_id, reader, CardBodies::Whole)
    }

    fn thread_marks(
        &self,
        thread_id: &str,
        reader: InjectionReader<'_>,
        bodies: CardBodies,
    ) -> ThreadInjections {
        let may_see = |peer: &str| {
            if matches!(reader, InjectionReader::Operator) {
                return true;
            }
            let Some(peer_cwd) = self.thread_history_cwd(peer) else {
                return false;
            };
            match reader {
                InjectionReader::Operator => true,
                InjectionReader::Device(device_id) => self
                    .ensure_thread_history_readable(peer, &peer_cwd, Some(device_id))
                    .is_ok(),
                // One payload for every device: only a peer in the same folder is
                // visible to exactly whoever can see this thread.
                InjectionReader::Everyone => self.thread_history_cwd(thread_id) == Some(peer_cwd),
            }
        };
        self.injections.for_thread(
            thread_id,
            |id| self.thread_display_name(id),
            may_see,
            bodies,
        )
    }

    /// Resolve a thread's label for cards, session selection and notifications.
    pub(crate) fn thread_display_name(&self, thread_id: &str) -> Option<String> {
        self.thread_custom_name(thread_id).or_else(|| {
            self.threads
                .iter()
                .find(|thread| thread.id == thread_id)
                .and_then(Self::thread_summary_title)
        })
    }

    fn thread_summary_title(thread: &ThreadSummaryView) -> Option<String> {
        thread
            .name
            .as_ref()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .or_else(|| super::delegation::intent_title_line(&thread.preview))
    }

    /// Feed the published snapshot to the attention tracker and enqueue any
    /// needs_input / completed transitions. Called once per state change by a
    /// dedicated background task (see `spawn_push_attention_task`).
    pub(crate) fn note_snapshot_for_push(&mut self, snapshot: &SessionSnapshot) {
        if self.push_tx.is_none() {
            return;
        }
        let jobs = self.push_attention.ingest(snapshot);
        for mut job in jobs {
            job.thread_name = self.thread_display_name(&job.thread_id);
            self.enqueue_push(job);
        }
    }

    /// Notify that an error ended a thread's turn. Suppresses the work→idle
    /// "completed" the tracker would otherwise emit for the same edge, then
    /// enqueues an explicit error push.
    pub(crate) fn enqueue_error_push(&mut self, thread_id: &str, reason: impl Into<String>) {
        if self.push_tx.is_none() {
            return;
        }
        self.push_attention.suppress_completed(thread_id);
        let name = self.thread_display_name(thread_id);
        let job = PushJob::new(PushKind::Error, thread_id)
            .with_name(name)
            .with_reason(reason);
        self.enqueue_push(job);
    }

    pub(crate) fn transcript_clock(&self) -> u64 {
        self.transcript_clock
    }

    /// Hand out the next transcript revision. This is the ONLY place a transcript
    /// revision is minted; everything else copies what this returns.
    ///
    /// Saturating rather than wrapping on purpose: wrapping would let the clock
    /// walk back under a client's cursor, and a client that sees the number rewind
    /// discards content. Saturating instead parks at the ceiling, which costs gap
    /// detection but never data. A real relay reaches neither.
    /// The revision every row born from here on will exceed. Sampled before a
    /// provider read so the merge afterwards can tell "arrived while I was
    /// reading" from "history the read already covered".
    pub(crate) fn transcript_revision_floor(&self) -> u64 {
        self.transcript_clock
    }

    pub(super) fn next_transcript_revision(&mut self) -> u64 {
        self.transcript_clock = self.transcript_clock.saturating_add(1);
        if self.transcript_clock_ceiling.is_some_and(|ceiling| {
            self.transcript_clock
                .saturating_add(TRANSCRIPT_CLOCK_BLOCK / 2)
                > ceiling
        }) {
            // Half a block is still reserved, so a failure here is retried on the next
            // revision rather than stopping the clock.
            if let Err(error) = self.reserve_transcript_clock() {
                tracing::error!(%error, "could not reserve transcript revisions ahead");
            }
        }
        self.transcript_clock
    }

    /// Put the next block of revisions on disk before any of them is handed out, so a
    /// restart never re-issues a revision a surviving client already holds.
    pub(crate) fn reserve_transcript_clock(&mut self) -> Result<(), String> {
        if !self.usage_store.is_enabled() {
            return Ok(());
        }
        let wanted = self.transcript_clock.saturating_add(TRANSCRIPT_CLOCK_BLOCK);
        let reserved = self
            .usage_store
            .with_connection(|conn| super::core_store::raise_clock_ceiling(conn, wanted))?;
        self.transcript_clock_ceiling = Some(reserved);
        Ok(())
    }

    /// The durable state as it is now, to write after the relay lock is released.
    pub(crate) fn capture_core(&self) -> Option<super::core_store::CoreCapture> {
        self.usage_store.is_enabled().then(|| {
            super::core_store::CoreCapture::new(
                &self.usage_store,
                PersistedRelayState::from_relay(self),
            )
        })
    }

    /// Write every durable change since the last commit, while holding the relay lock.
    pub(crate) fn commit_core(&self) -> Result<(), String> {
        self.capture_core()
            .map_or(Ok(()), super::core_store::CoreCapture::commit)
    }

    pub(super) fn bump_transcript_revision(&mut self) -> (u64, u64) {
        let Some(thread_id) = self.active_thread_id.clone() else {
            // Legacy no-active-thread transcript. It draws from the same clock as
            // every thread, so it can never mint a number a thread also uses.
            let base_revision = self.transcript_revision;
            self.transcript_revision = self.next_transcript_revision();
            return (base_revision, self.transcript_revision);
        };

        self.bump_thread_transcript_revision(&thread_id)
    }

    pub(super) fn bump_thread_transcript_revision(&mut self, thread_id: &str) -> (u64, u64) {
        // Every per-thread transcript mutation (agent message start/deltas,
        // tool calls, user messages, turn-completion status, file-change apply)
        // funnels through here, so this is the one place to record genuine
        // activity for the honest sort key. Resume's bulk history load rebuilds
        // the runtime via `ThreadRuntime::from_sync_data`/`merge_fresh_history`
        // and never calls this, so a mere session selection won't reorder.
        self.touch_thread_last_activity(thread_id);
        // Materialize BEFORE drawing the revision. Creating a runtime draws one of
        // its own to seed it, so allocating first would leave the seed above the
        // revision being issued and emit a delta whose base is ahead of it.
        //
        // Guarded because this is the streaming-delta hot path and
        // `ensure_runtime_for_thread` scans and clones from `self.threads` even when
        // the runtime already exists.
        if !self.runtimes.contains_key(thread_id) {
            self.ensure_runtime_for_thread(thread_id);
        }
        let revision = self.next_transcript_revision();
        let runtime = self
            .runtimes
            .get_mut(thread_id)
            .expect("runtime materialized above");
        let base_revision = runtime.transcript_revision;
        runtime.transcript_revision = revision;
        if self.active_thread_id.as_deref() == Some(thread_id) {
            self.transcript_revision = revision;
        }
        (base_revision, revision)
    }

    pub(crate) fn selected_runtime(&self) -> Option<&ThreadRuntime> {
        self.active_thread_id
            .as_deref()
            .and_then(|thread_id| self.runtimes.get(thread_id))
    }

    pub(crate) fn runtime_for_thread(&self, thread_id: &str) -> Option<&ThreadRuntime> {
        self.runtimes.get(thread_id)
    }

    /// The thread's runtime only while it is the one `key_space` belongs to: a rebuilt
    /// runtime keys its rows anew, so nothing read for its predecessor may reach it.
    pub(crate) fn runtime_in_key_space(
        &self,
        thread_id: &str,
        key_space: &TranscriptKeySpace,
    ) -> Option<&ThreadRuntime> {
        self.runtimes
            .get(thread_id)
            .filter(|runtime| runtime.transcript_key_space == *key_space)
    }

    pub(crate) fn runtime_in_key_space_mut(
        &mut self,
        thread_id: &str,
        key_space: &TranscriptKeySpace,
    ) -> Option<&mut ThreadRuntime> {
        self.runtimes
            .get_mut(thread_id)
            .filter(|runtime| runtime.transcript_key_space == *key_space)
    }

    /// Record a bridge's sanitized classification of a turn that ended failed.
    /// Never cleared — callers must match `turn_id`, not presence (see
    /// [`TurnFailure`]).
    pub(crate) fn set_last_turn_failure(
        &mut self,
        thread_id: &str,
        turn_id: String,
        kind: Option<TurnFailureKind>,
        reason: String,
    ) {
        if let Some(runtime) = self.runtimes.get_mut(thread_id) {
            runtime.last_turn_failure = Some(TurnFailure {
                turn_id,
                kind,
                reason,
            });
        }
    }

    pub(crate) fn last_turn_failure(&self, thread_id: &str) -> Option<&TurnFailure> {
        self.runtime_for_thread(thread_id)
            .and_then(|runtime| runtime.last_turn_failure.as_ref())
    }

    /// Publish that `turn_id` is over. Call it as the LAST write of the lock hold
    /// that recorded the turn's rows — see [`FinishedTurn`] for why the order is the
    /// whole contract.
    ///
    /// Unconditional on the live marker: the turn this terminal names may already have
    /// been superseded by another, and it still ended.
    pub(crate) fn record_turn_terminal(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        outcome: TurnOutcome,
    ) {
        // No `ensure_`: a thread deleted mid-turn must not be resurrected to hold a
        // record nobody can read.
        if let Some(runtime) = self.runtimes.get_mut(thread_id) {
            runtime.record_finished_turn(turn_id, outcome);
        }
        self.settle_handovers_for_turn(thread_id, turn_id);
    }

    pub(crate) fn turn_terminal(&self, thread_id: &str, turn_id: &str) -> Option<TurnOutcome> {
        self.runtime_for_thread(thread_id)
            .and_then(|runtime| runtime.finished_turn(turn_id))
    }

    /// Note what a provider said one turn cost. See [`TurnSpend`] — the record
    /// exists so a reader can tell a reported zero from no report at all.
    ///
    /// ACCUMULATES within a turn: both bridges report more than once per turn
    /// (Claude per model, Codex per model request), so overwriting would let a
    /// later zero erase spend already reported for the same turn. `failed` is
    /// sticky once true: a later successful chunk must not clear it.
    fn note_turn_spend(
        &mut self,
        thread_id: &str,
        turn_id: Option<&str>,
        usage: &crate::usage::TokenUsage,
        failed: bool,
    ) {
        // Usage with no turn id cannot be matched to a dispatched turn, and a
        // reader that cannot match must treat it as empty rather than guess.
        let Some(turn_id) = turn_id else {
            return;
        };
        let billed = usage.total.max(usage.sum_of_parts());
        let Some(runtime) = self.runtimes.get_mut(thread_id) else {
            return;
        };
        match runtime.last_turn_spend.as_mut() {
            Some(spend) if spend.turn_id == turn_id => {
                spend.billed = spend.billed.saturating_add(billed);
                spend.failed = spend.failed || failed;
            }
            _ => {
                runtime.last_turn_spend = Some(TurnSpend {
                    turn_id: turn_id.to_string(),
                    billed,
                    failed,
                });
            }
        }
    }

    /// Stamp the in-memory spend record failed, matching
    /// [`crate::usage::store::UsageStore::mark_turn_failed`] for bridges that
    /// bill before they know the outcome.
    pub(crate) fn mark_turn_spend_failed(&mut self, thread_id: &str, turn_id: &str) {
        if turn_id.is_empty() {
            return;
        }
        if let Some(spend) = self
            .runtimes
            .get_mut(thread_id)
            .and_then(|runtime| runtime.last_turn_spend.as_mut())
        {
            if spend.turn_id == turn_id {
                spend.failed = true;
            }
        }
    }

    pub(crate) fn last_turn_spend(&self, thread_id: &str) -> Option<&TurnSpend> {
        self.runtime_for_thread(thread_id)
            .and_then(|runtime| runtime.last_turn_spend.as_ref())
    }

    pub(crate) fn thread_turn_revision(&self, thread_id: &str) -> u64 {
        self.runtime_for_thread(thread_id)
            .map(|runtime| runtime.turn_revision)
            .unwrap_or(0)
    }

    /// True if any thread runtime (e.g. a backgrounded thread) is still working in
    /// `cwd`. A review reads the live working tree, so a concurrent turn in the
    /// same workspace could mutate files mid-review; v1 refuses rather than racing.
    pub(crate) fn has_working_thread_in_cwd(&self, cwd: &str) -> bool {
        let reviewers = self.reviewer_thread_ids();
        self.runtimes.iter().any(|(thread_id, runtime)| {
            runtime.current_cwd == cwd
                && runtime.is_working()
                // Reviewer threads are read-only background threads — they can't mutate the
                // workspace, so a running review must never gate a NEW review request.
                && !reviewers.contains(thread_id)
                // A locally-deleted thread is gone. A stray late event can resurrect its
                // runtime (the delete tombstone is enforced on the thread list, not the
                // runtime map), so a deleted thread must not keep blocking reviews.
                && !self.locally_deleted_thread_ids.contains(thread_id)
        })
    }

    /// True if any thread is mid-turn anywhere inside `tree`. Containment, not equality:
    /// an agent started in a subfolder still has its files changed by a branch switch.
    /// Reviewers count too — a switch would change the tree under their reading.
    /// Whether a working agent can reach files in `tree`: it works inside it, or in a folder
    /// above it. One inside `nested` (another worktree's own checkout) does not count.
    pub(crate) fn has_working_thread_over(&self, tree: &str, nested: &[String]) -> bool {
        let tree = std::path::Path::new(tree);
        self.runtimes.iter().any(|(thread_id, runtime)| {
            if !runtime.is_working()
                || runtime.current_cwd.is_empty()
                || self.locally_deleted_thread_ids.contains(thread_id)
            {
                return false;
            }
            let cwd = std::path::Path::new(&runtime.current_cwd);
            (cwd.starts_with(tree) && !nested.iter().any(|inner| cwd.starts_with(inner)))
                || tree.starts_with(cwd)
        })
    }

    /// The workspace cwd for an arbitrary thread (not just the active one): its live
    /// runtime's `current_cwd`, falling back to the cached thread row. Used to scope a
    /// review at the NAMED parent thread's workspace instead of the active thread's.
    /// `None` when the thread can't be resolved (so the caller can reject the request).
    pub(crate) fn thread_cwd(&self, thread_id: &str) -> Option<String> {
        self.runtime_for_thread(thread_id)
            .map(|runtime| runtime.current_cwd.clone())
            .filter(|cwd| !cwd.is_empty())
            .or_else(|| {
                self.threads
                    .iter()
                    .find(|thread| thread.id == thread_id)
                    .map(|thread| thread.cwd.clone())
                    .filter(|cwd| !cwd.is_empty())
            })
    }

    pub(crate) fn thread_history_cwd(&self, thread_id: &str) -> Option<String> {
        self.thread_cwd(thread_id).or_else(|| {
            self.thread_workspace
                .get(thread_id)?
                .history
                .as_ref()
                .map(|history| history.cwd().to_string())
        })
    }

    pub(crate) fn history_working_directories(&self, provider: &str) -> Vec<String> {
        self.thread_workspace
            .keys()
            .chain(self.threads.iter().map(|thread| &thread.id))
            .filter(|id| {
                self.session_bindings
                    .binding(id)
                    .is_some_and(|binding| binding.provider == provider)
            })
            .filter_map(|id| self.thread_history_cwd(id))
            .collect()
    }

    fn thread_history_in_scope(&self, thread_id: &str, device_id: Option<&str>) -> bool {
        match self.thread_history_cwd(thread_id) {
            Some(cwd) => self
                .ensure_thread_history_readable(thread_id, &cwd, device_id)
                .is_ok(),
            None => self.workspace_scope(device_id).is_unrestricted(),
        }
    }

    /// What is remembered about this thread's working tree. Empty → birth cwd.
    pub(crate) fn thread_workspace(&self, thread_id: &str) -> ThreadWorkspace {
        self.thread_workspace
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn thread_last_turn_base(&self, thread_id: &str) -> Option<(String, String)> {
        let sha = self.thread_last_turn_base_sha.get(thread_id)?.clone();
        let cwd = self.thread_last_turn_base_cwd.get(thread_id)?.clone();
        Some((cwd, sha))
    }

    pub(crate) fn record_thread_last_turn_base(
        &mut self,
        thread_id: &str,
        cwd: String,
        sha: String,
    ) {
        if thread_id.is_empty() || cwd.is_empty() || sha.is_empty() {
            return;
        }
        self.thread_last_turn_base_sha
            .insert(thread_id.to_string(), sha);
        self.thread_last_turn_base_cwd
            .insert(thread_id.to_string(), cwd);
    }

    /// Pin (`Some`) or drop the pin (`None`). Caller validates roots + device scope.
    pub(super) fn set_thread_workspace(&mut self, thread_id: &str, cwd: Option<&str>) -> bool {
        let entry = self
            .thread_workspace
            .entry(thread_id.to_string())
            .or_default();
        let pinned = cwd.map(str::to_string);
        if entry.pinned == pinned {
            // Still prune: an empty pin is a persisted row no other cleanup would reach.
            if entry.is_empty() {
                self.thread_workspace.remove(thread_id);
            }
            return false;
        }
        entry.pinned = pinned;
        if entry.is_empty() {
            self.thread_workspace.remove(thread_id);
        }
        self.thread_workspaces_revision = self.thread_workspaces_revision.wrapping_add(1);
        true
    }

    /// Agent-reported cwd (hooks / command cwd). Does not pin and does not rewrite birth cwd.
    /// Same path still advances recency: a later "still here" observation outranks intervening writes.
    pub(crate) fn observe_thread_cwd(&mut self, thread_id: &str, cwd: &str) {
        if thread_id.is_empty() || cwd.is_empty() {
            return;
        }
        let at = self.next_transcript_revision();
        self.record_proven_thread_workspace_at(thread_id, cwd, at);
    }

    /// Internal side effect of `resolve_thread_workspace` (roots + scope already checked). Notifies on a real change so persistence can save even when the caller returns without touching job state.
    pub(crate) fn record_proven_thread_workspace(&mut self, thread_id: &str, tree: &str) {
        if self.thread_workspace(thread_id).proven.as_deref() == Some(tree) {
            return;
        }
        let at = self.next_transcript_revision();
        self.record_proven_thread_workspace_at(thread_id, tree, at);
    }

    #[cfg(test)]
    pub(crate) fn restore_thread_workspace_from_json(&mut self, thread_id: &str, json: &str) {
        let workspace: ThreadWorkspace = serde_json::from_str(json).expect("thread workspace json");
        self.thread_workspace
            .insert(thread_id.to_string(), workspace);
    }

    pub(crate) fn record_inferred_thread_workspace(
        &mut self,
        thread_id: &str,
        tree: &str,
        at: Option<u64>,
    ) {
        // Unsequenced evidence is older than any observation; never mint a clock at write-back.
        self.record_proven_thread_workspace_at(thread_id, tree, at.unwrap_or(0));
    }

    pub(crate) fn record_proven_thread_workspace_at(
        &mut self,
        thread_id: &str,
        tree: &str,
        at: u64,
    ) {
        let entry = self
            .thread_workspace
            .entry(thread_id.to_string())
            .or_default();
        if entry.proven_at.is_some_and(|current| current > at) {
            return;
        }
        if entry.proven.as_deref() == Some(tree) && entry.proven_at == Some(at) {
            return;
        }
        let path_changed = entry.proven.as_deref() != Some(tree);
        entry.proven = Some(tree.to_string());
        entry.proven_at = Some(at);
        if path_changed {
            self.thread_workspaces_revision = self.thread_workspaces_revision.wrapping_add(1);
        }
        self.notify();
    }

    /// The project a thread belongs to, if any (`None` = "Unassigned").
    pub(crate) fn project_for_thread(
        &self,
        thread_id: &str,
    ) -> Option<&crate::protocol::ProjectView> {
        let project_id = self.thread_project_id.get(thread_id)?;
        self.projects.get(project_id)
    }

    /// All projects as a stable (name, then id) sorted list for clients.
    pub(crate) fn projects_view(&self) -> Vec<crate::protocol::ProjectView> {
        let mut projects: Vec<_> = self.projects.values().cloned().collect();
        projects.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        projects
    }

    /// Create a new (empty) project with a caller-chosen id.
    pub(super) fn create_project(
        &mut self,
        id: String,
        name: String,
    ) -> crate::protocol::ProjectView {
        let project = crate::protocol::ProjectView {
            id: id.clone(),
            name,
            instructions: None,
        };
        self.projects.insert(id, project.clone());
        project
    }

    pub(super) fn rename_project(&mut self, project_id: &str, name: String) -> Result<(), String> {
        let project = self
            .projects
            .get_mut(project_id)
            .ok_or_else(|| format!("project `{project_id}` not found"))?;
        project.name = name;
        Ok(())
    }

    /// Delete a project; its member sessions fall back to "Unassigned".
    pub(super) fn delete_project(&mut self, project_id: &str) -> Result<(), String> {
        if self.projects.remove(project_id).is_none() {
            return Err(format!("project `{project_id}` not found"));
        }
        self.thread_project_id.retain(|_, pid| pid != project_id);
        Ok(())
    }

    /// Move a session into a project (replaces any prior membership). Rejects
    /// nav-hidden reviewers — they have no row to file — but not visible task
    /// reviewers, which offer the same Project menu as their sibling seats. An
    /// ordinary session id that isn't loaded into the thread list is still
    /// assignable on purpose — membership is metadata, not gated on load state.
    pub(super) fn assign_thread_to_project(
        &mut self,
        thread_id: &str,
        project_id: &str,
    ) -> Result<(), String> {
        if !self.projects.contains_key(project_id) {
            return Err(format!("project `{project_id}` not found"));
        }
        if self
            .navigation_hidden_reviewer_thread_ids()
            .contains(thread_id)
        {
            return Err(format!(
                "`{thread_id}` is a reviewer thread and cannot be assigned to a project"
            ));
        }
        self.thread_project_id
            .insert(thread_id.to_string(), project_id.to_string());
        Ok(())
    }

    /// Move a session out of its project → "Unassigned". Returns whether it changed.
    pub(super) fn unassign_thread_from_project(&mut self, thread_id: &str) -> bool {
        self.thread_project_id.remove(thread_id).is_some()
    }

    /// Bump the Projects cache key. Call after any project mutation so clients know
    /// to refetch the dedicated payload.
    pub(super) fn bump_projects_revision(&mut self) {
        self.projects_revision = self.projects_revision.wrapping_add(1);
    }

    /// Set (`Some`) or clear (`None`) a session's user-chosen title. Returns whether
    /// anything actually changed, so the caller can skip the revision bump / notify on
    /// a no-op rename (re-submitting the same name from a stale UI).
    ///
    /// The caller is responsible for trimming/validating the name — `AppState::rename_thread`
    /// owns the bounds, exactly as `project_action` owns `validate_project_name`.
    pub(super) fn set_thread_custom_name(&mut self, thread_id: &str, name: Option<String>) -> bool {
        let changed = match name {
            Some(name) => self
                .thread_custom_name
                .insert(thread_id.to_string(), name.clone())
                .is_none_or(|previous| previous != name),
            None => self.thread_custom_name.remove(thread_id).is_some(),
        };
        if changed {
            // The routing/display cache holds already-rendered rows. Re-overlay this
            // thread's now so the very next `relay.threads` read agrees with the map,
            // instead of waiting for the next provider list to refresh it.
            self.refresh_custom_thread_name(thread_id);
            // Tell every OTHER client the list it is holding is stale. Their next
            // snapshot carries the new revision and they refetch — this is what makes a
            // rename on the phone land on the desktop tab strip in ~a second instead of
            // whenever the 12s thread poll next fires.
            self.threads_revision = self.threads_revision.wrapping_add(1);
        }
        changed
    }

    /// Set or clear a session's follow-up flag. Returns whether anything actually
    /// changed, so the caller can skip the revision bump / notify on a no-op toggle.
    ///
    /// The caller (`AppState::set_thread_flag`) owns validation/scope checks, exactly
    /// as `AppState::rename_thread` owns bounds for `set_thread_custom_name`.
    pub(super) fn set_thread_flag(&mut self, thread_id: &str, flagged: bool) -> bool {
        let changed = if flagged {
            self.thread_flagged.insert(thread_id.to_string())
        } else {
            self.thread_flagged.remove(thread_id)
        };
        if changed {
            self.refresh_thread_flag(thread_id);
            self.threads_revision = self.threads_revision.wrapping_add(1);
        }
        changed
    }

    /// Record whether a session shows its native terminal. Returns whether it changed.
    pub(super) fn set_thread_terminal(&mut self, thread_id: &str, terminal: bool) -> bool {
        let changed = if terminal {
            self.thread_terminal.insert(thread_id.to_string())
        } else {
            self.thread_terminal.remove(thread_id)
        };
        if changed {
            self.refresh_thread_flag(thread_id);
            self.threads_revision = self.threads_revision.wrapping_add(1);
        }
        changed
    }

    pub(crate) fn thread_terminal(&self, thread_id: &str) -> bool {
        self.thread_terminal.contains(thread_id)
    }

    /// Whether a session currently carries the follow-up flag.
    pub(crate) fn thread_flagged(&self, thread_id: &str) -> bool {
        self.thread_flagged.contains(thread_id)
    }

    /// How many sessions currently carry the flag (the persisted set's size, for the
    /// caller's entry-count bound).
    pub(crate) fn flagged_thread_count(&self) -> usize {
        self.thread_flagged.len()
    }

    /// Whether this thread was PERMANENTLY deleted while the relay was up.
    ///
    /// Deletion tombstones outlive the thread row, so a stale client can still name a
    /// thread that is gone. Metadata writes must consult this or they resurrect a
    /// persisted entry for a session nothing will ever clean up again.
    pub(crate) fn thread_is_locally_deleted(&self, thread_id: &str) -> bool {
        self.locally_deleted_thread_ids.contains(thread_id)
    }

    /// A session's user-chosen title, if it has one.
    pub(crate) fn thread_custom_name(&self, thread_id: &str) -> Option<String> {
        self.thread_custom_name.get(thread_id).cloned()
    }

    /// How many sessions currently carry a user-chosen title (the persisted map's size,
    /// for the caller's entry-count bound).
    pub(crate) fn custom_thread_name_count(&self) -> usize {
        self.thread_custom_name.len()
    }

    /// Overlay the user's chosen title onto a provider-supplied summary. THE override
    /// point: the custom name always wins, because the provider re-derives its own
    /// title as the conversation grows and would otherwise clobber the user's choice
    /// on the next list refresh.
    pub(crate) fn apply_custom_thread_name(&self, thread: &mut ThreadSummaryView) {
        // Always stamp `renamed`, including the false case: these rows are rebuilt from
        // the providers, so leaving a stale `true` would tell the client a session is
        // still renamed after it was reset.
        match self.thread_custom_name.get(&thread.id) {
            Some(name) => {
                thread.name = Some(name.clone());
                thread.renamed = true;
            }
            None => {
                thread.name = Self::thread_summary_title(thread);
                thread.renamed = false;
            }
        }
    }

    /// Overlay the follow-up flag onto a provider-supplied summary. Mirrors
    /// `apply_custom_thread_name`'s role for the flag map — called at every site a
    /// `ThreadSummaryView` row is (re)built, so a rebuilt row never drops the flag.
    pub(crate) fn apply_thread_flag(&self, thread: &mut ThreadSummaryView) {
        thread.flagged = self.thread_flagged.contains(&thread.id);
        thread.terminal = self.thread_terminal.contains(&thread.id);
    }

    /// Remember how to route a thread a search surfaced from beyond the normal page.
    ///
    /// Called only from the search path. See the field's doc for why this is not simply
    /// pushed into `threads`.
    pub(super) fn remember_search_routing_hint(&mut self, thread: &ThreadSummaryView) {
        if thread.id.is_empty() {
            return;
        }
        if self
            .search_routing_hints
            .insert(thread.id.clone(), thread.clone())
            .is_none()
        {
            self.search_routing_hint_order.push_back(thread.id.clone());
        }
        while self.search_routing_hint_order.len() > MAX_SEARCH_ROUTING_HINTS {
            if let Some(evicted) = self.search_routing_hint_order.pop_front() {
                self.search_routing_hints.remove(&evicted);
            }
        }
    }

    /// Routing hint for a searched thread, if we still hold one.
    pub(super) fn search_routing_hint(&self, thread_id: &str) -> Option<&ThreadSummaryView> {
        self.search_routing_hints.get(thread_id)
    }

    /// Drop a hint when the thread goes away, so an archived/deleted id cannot be routed
    /// back to life by a stale search result.
    pub(super) fn forget_search_routing_hint(&mut self, thread_id: &str) {
        if self.search_routing_hints.remove(thread_id).is_some() {
            self.search_routing_hint_order.retain(|id| id != thread_id);
        }
    }

    /// Re-apply the override across the cached rows (`threads` + per-thread runtime
    /// summaries) for ONE thread, right after its override changed. Those rows were
    /// built from an older provider list, so without this they keep the previous title
    /// until the next list refresh or provider event.
    ///
    /// Clearing is the asymmetric case and the reason this takes the id. The overlay is
    /// destructive — installing an override overwrites the provider's own title in the
    /// cached row, and the relay keeps no shadow copy of it — so on a RESET there is
    /// nothing to restore and leaving `name` alone would keep showing the title the
    /// user just removed. `None` is the honest answer ("we no longer know what the
    /// agent calls it"): the authoritative `list_threads` rebuilds from the provider
    /// and re-overlays anyway, and `upsert_thread`'s merge refills the cache from the
    /// next provider event.
    fn refresh_custom_thread_name(&mut self, thread_id: &str) {
        let name = self.thread_custom_name.get(thread_id).cloned();
        let overlay = |thread: &mut ThreadSummaryView| {
            thread.renamed = name.is_some();
            thread.name = name.clone();
        };
        for thread in self.threads.iter_mut().filter(|row| row.id == thread_id) {
            overlay(thread);
        }
        if let Some(summary) = self
            .runtimes
            .get_mut(thread_id)
            .and_then(|runtime| runtime.summary.as_mut())
        {
            overlay(summary);
        }
    }

    /// Re-apply the flag across the cached rows (`threads` + per-thread runtime
    /// summary) for ONE thread, right after it changed — same reasoning as
    /// `refresh_custom_thread_name`: those rows were built from an older provider
    /// list and would otherwise keep showing the old flag state until the next
    /// provider event.
    fn refresh_thread_flag(&mut self, thread_id: &str) {
        let flagged = self.thread_flagged.contains(thread_id);
        let terminal = self.thread_terminal.contains(thread_id);
        let overlay = |thread: &mut ThreadSummaryView| {
            thread.flagged = flagged;
            thread.terminal = terminal;
        };
        for thread in self.threads.iter_mut().filter(|row| row.id == thread_id) {
            overlay(thread);
        }
        if let Some(summary) = self
            .runtimes
            .get_mut(thread_id)
            .and_then(|runtime| runtime.summary.as_mut())
        {
            overlay(summary);
        }
    }

    /// The full, uncompacted Projects payload for the dedicated fetch channel.
    pub(crate) fn projects_response(&self) -> crate::protocol::ProjectsResponse {
        crate::protocol::ProjectsResponse {
            projects_revision: self.projects_revision,
            projects: self.projects_view(),
            thread_project_id: self.thread_project_id.clone(),
        }
    }

    /// Whether the ACTIVE thread's agent is mid-turn per its provider-reported
    /// status. Semantic mirror of the frontend `canRequestReview` gate: callers
    /// that need a "is the agent busy right now" check must use this, NOT a literal
    /// `current_status == "idle"` test, so providers that report a non-`idle` settled
    /// status (Codex's `unknown` / `completed`) aren't treated as busy.
    #[allow(dead_code)]
    pub(crate) fn active_agent_is_working(&self) -> bool {
        self.selected_runtime()
            .map(ThreadRuntime::is_working)
            .unwrap_or_else(|| thread_status_is_working(&self.current_status))
    }

    pub(crate) fn active_thread_has_live_turn(&self) -> bool {
        self.selected_runtime()
            .map(ThreadRuntime::has_live_turn)
            .unwrap_or_else(|| self.active_turn_id.is_some())
    }

    pub(crate) fn expire_stale_turn_liveness(&mut self, now: u64) -> Vec<String> {
        let mut expired = Vec::new();
        for (thread_id, runtime) in &mut self.runtimes {
            if runtime.expire_stale_liveness(now, STALE_TURN_PROGRESS_TIMEOUT_SECS) {
                expired.push(thread_id.clone());
            }
        }
        if !expired.is_empty() {
            self.sync_selected_runtime_to_fields();
            for thread_id in &expired {
                self.enqueue_error_push(
                    thread_id,
                    "stalled with no progress; the turn was stopped.",
                );
            }
        }
        expired
    }

    pub(crate) fn stale_turn_stop_candidates(&self) -> Vec<(String, String)> {
        self.runtimes
            .iter()
            .filter_map(|(thread_id, runtime)| {
                (runtime.liveness_timed_out && !runtime.liveness_stop_requested)
                    .then(|| {
                        runtime
                            .active_turn_id
                            .as_ref()
                            .map(|turn_id| (thread_id.clone(), turn_id.clone()))
                    })
                    .flatten()
            })
            .collect()
    }

    pub(crate) fn mark_stale_turn_stop_requested(&mut self, thread_id: &str, turn_id: &str) {
        let Some(runtime) = self.runtimes.get_mut(thread_id) else {
            return;
        };
        if runtime.liveness_timed_out && runtime.active_turn_id.as_deref() == Some(turn_id) {
            runtime.liveness_stop_requested = true;
        }
    }

    pub(crate) fn insert_review_job(&mut self, job: ReviewJob) {
        self.prune_review_jobs();
        self.review_jobs.insert(job.id.clone(), job);
    }

    pub(crate) fn remove_review_job(&mut self, id: &str) -> Option<ReviewJob> {
        self.review_jobs.remove(id)
    }

    /// Drop any review jobs whose reviewer thread is `reviewer_id` — called when
    /// that reviewer thread is deleted or un-hidden into an ordinary thread, so
    /// the Reviewer panel can't show a stale card pointing at it.
    pub(crate) fn drop_review_jobs_for_reviewer(&mut self, reviewer_id: &str) {
        self.review_jobs
            .retain(|_, job| job.reviewer_thread_id.as_deref() != Some(reviewer_id));
    }

    /// Drop terminal workflow cards whose owned reviewer thread was deleted or
    /// un-hidden into an ordinary thread. Non-terminal workflow runs are protected by
    /// `reviewers_to_evict` and by the workflow lock guards.
    pub(crate) fn drop_workflow_runs_for_reviewer(&mut self, reviewer_id: &str) {
        self.workflow_jobs.retain(|_, run| {
            !run.status.is_terminal()
                || !run
                    .step_threads
                    .values()
                    .any(|owned_thread_id| owned_thread_id == reviewer_id)
        });
    }

    /// Drop only the TERMINAL review jobs for `reviewer_id`. Used by `delete_review`,
    /// which collapses a reviewer's finished run-cards but must NOT delete a
    /// concurrently-started in-progress job for the same reviewer (created in the window
    /// between the delete's terminality check and this write) — doing so would orphan
    /// that run's orchestrator and unlock its threads mid-turn.
    pub(crate) fn drop_terminal_review_jobs_for_reviewer(&mut self, reviewer_id: &str) {
        self.review_jobs.retain(|_, job| {
            !(job.reviewer_thread_id.as_deref() == Some(reviewer_id) && job.status.is_terminal())
        });
    }

    /// Thread ids that are reviewer threads. This is the semantic set used by the
    /// read-only and workspace-concurrency guards; navigation applies the narrower
    /// `navigation_hidden_reviewer_thread_ids` view below. Backed by the DURABLE
    /// `reviewer_threads` map (persisted), so reviewer identity survives a relay
    /// restart and review-job eviction. Unioned with live `review_jobs` reviewer ids
    /// for safety (the map is populated atomically with thread registration, so this
    /// union is belt-and-suspenders).
    fn collect_reviewer_thread_ids(&self) -> HashSet<String> {
        self.reviewer_threads
            .keys()
            .cloned()
            .chain(
                self.review_jobs
                    .values()
                    .filter_map(|job| job.reviewer_thread_id.clone()),
            )
            .chain(
                // Workflow reviewer threads are OWNED by their run (not the review
                // map), so review's per-parent FIFO eviction can never delete them.
                // Hide them by deriving from each run's step_threads.
                self.workflow_jobs
                    .values()
                    .flat_map(|run| run.step_threads.values().cloned()),
            )
            .collect()
    }

    pub(crate) fn reviewer_thread_ids(&self) -> HashSet<String> {
        self.collect_reviewer_thread_ids()
    }

    pub(crate) fn is_semantic_reviewer_thread(&self, thread_id: &str) -> bool {
        self.collect_reviewer_thread_ids().contains(thread_id)
    }

    /// Reviewer sessions that are implementation details of a foreground Session and
    /// therefore stay out of navigation. A task-team reviewer is different: it is a
    /// first-class seat in the task worktree, alongside the visible TL and Dev seats,
    /// so it belongs in the Session list too. That origin is persisted directly on the
    /// reviewer record: task-run pruning/deletion must not make a Session disappear.
    /// The full set remains available alongside the nav-hidden subset so callers that
    /// need both do not rebuild the workflow/review unions under the same lock.
    pub(crate) fn reviewer_thread_ids_and_navigation_hidden(
        &self,
    ) -> (HashSet<String>, HashSet<String>) {
        let reviewer_ids = self.collect_reviewer_thread_ids();
        let mut hidden = reviewer_ids.clone();
        for (thread_id, reviewer) in &self.reviewer_threads {
            if reviewer.navigation_visible == Some(true) {
                hidden.remove(thread_id);
            }
        }
        (reviewer_ids, hidden)
    }

    pub(crate) fn navigation_hidden_reviewer_thread_ids(&self) -> HashSet<String> {
        self.reviewer_thread_ids_and_navigation_hidden().1
    }

    /// Whether this reviewer originated as a task-team seat and therefore has a
    /// first-class Session row. Reviewer identity still makes the thread read-only;
    /// this predicate controls only the user-facing lifecycle of that visible row.
    pub(crate) fn is_task_reviewer_thread(&self, thread_id: &str) -> bool {
        self.reviewer_threads
            .get(thread_id)
            .is_some_and(|reviewer| reviewer.navigation_visible == Some(true))
    }

    /// Persistently record a reviewer thread's identity (reviewer id -> parent id).
    /// Foreground Session and workflow reviewers stay hidden from navigation across
    /// restarts and job eviction. Assigns a strictly increasing `seq` for FIFO
    /// eviction ordering.
    pub(crate) fn register_reviewer_thread(&mut self, reviewer_id: String, parent_id: String) {
        self.register_reviewer_thread_with_navigation(reviewer_id, parent_id, false);
    }

    /// Persistently record a task-team reviewer as a semantic reviewer that is also a
    /// first-class Session. Registration and visibility are one write, so a thread-list
    /// poll cannot observe the seat briefly hidden while its run bookkeeping catches up.
    pub(crate) fn register_task_reviewer_thread(&mut self, reviewer_id: String, parent_id: String) {
        self.register_reviewer_thread_with_navigation(reviewer_id, parent_id, true);
    }

    fn register_reviewer_thread_with_navigation(
        &mut self,
        reviewer_id: String,
        parent_id: String,
        navigation_visible: bool,
    ) {
        let seq = self.reviewer_thread_seq;
        self.reviewer_thread_seq += 1;
        // Hidden reviewers need stable labels even when provider summaries are
        // absent or replaced by review-prompt titles.
        if !navigation_visible && self.thread_custom_name(&reviewer_id).is_none() {
            let name = self.default_reviewer_thread_name(&parent_id, seq);
            self.set_thread_custom_name(&reviewer_id, Some(name));
        }
        self.reviewer_threads.insert(
            reviewer_id,
            ReviewerThread {
                parent_thread_id: parent_id,
                seq,
                navigation_visible: Some(navigation_visible),
            },
        );
    }

    fn default_reviewer_thread_name(&self, parent_id: &str, seq: u64) -> String {
        let title = format!("Reviewer {}", seq + 1);
        let parent_name = self
            .thread_custom_name(parent_id)
            .or_else(|| self.thread_display_name(parent_id));
        match parent_name {
            Some(parent_name) => format!("{title} · {parent_name}"),
            None => title,
        }
        .chars()
        .take(96)
        .collect()
    }

    /// State written before reviewer origin was persisted inferred task reviewers from
    /// run ownership on every list poll. Preserve that one-time inference on restore,
    /// then keep the answer durable even after the run is pruned or deleted.
    fn migrate_task_reviewer_navigation_visibility(&mut self) {
        if self
            .reviewer_threads
            .values()
            .all(|reviewer| reviewer.navigation_visible.is_some())
        {
            return;
        }
        let task_thread_ids: HashSet<String> = self
            .team_runs
            .values()
            .flat_map(|run| run.owned_thread_ids())
            .collect();
        for (thread_id, reviewer) in &mut self.reviewer_threads {
            if reviewer.navigation_visible.is_none() {
                reviewer.navigation_visible = Some(task_thread_ids.contains(thread_id));
            }
        }
    }

    /// Stop hiding a reviewer thread — either because it was actually deleted, or
    /// because the user chose to keep it as a normal (visible) thread when deleting
    /// its parent. Returns the parent id it was associated with, if any.
    pub(crate) fn forget_reviewer_thread(&mut self, reviewer_id: &str) -> Option<String> {
        self.reviewer_threads
            .remove(reviewer_id)
            .map(|record| record.parent_thread_id)
    }

    /// After restoring `reviewer_threads` from a snapshot, resume the registration
    /// counter past the largest restored `seq`, so newly registered reviewers always
    /// sort after the restored ones (FIFO order survives a restart).
    fn recompute_reviewer_thread_seq(&mut self) {
        self.reviewer_thread_seq = self
            .reviewer_threads
            .values()
            .map(|record| record.seq)
            .max()
            .map_or(0, |max| max + 1);
    }

    /// Nav-hidden reviewer thread ids owned by `parent_id`.
    ///
    /// These are implementation children of a foreground Session and therefore
    /// participate in its delete/archive prompt and reuse flow. A visible task
    /// reviewer is a sibling Session with its own lifecycle: deleting its TL must
    /// never silently delete it, and a foreground review must not claim it by reuse.
    pub(crate) fn reviewer_threads_of_parent(&self, parent_id: &str) -> Vec<String> {
        self.reviewer_threads
            .iter()
            .filter(|(_, record)| {
                record.parent_thread_id == parent_id && record.navigation_visible != Some(true)
            })
            .map(|(reviewer, _)| reviewer.clone())
            .collect()
    }

    /// Reviewer threads of `parent_id` to evict so it keeps at most `keep`: the
    /// oldest by registration `seq` beyond the cap, FIFO. Reviewers currently bound
    /// to a non-terminal review/workflow job are protected (never evicted mid-turn).
    /// Returns ids only; the caller performs the actual provider delete.
    pub(crate) fn reviewers_to_evict(&self, parent_id: &str, keep: usize) -> Vec<String> {
        let mut owned: Vec<(&String, u64)> = self
            .reviewer_threads
            .iter()
            .filter(|(_, record)| {
                record.parent_thread_id == parent_id && record.navigation_visible != Some(true)
            })
            .map(|(reviewer, record)| (reviewer, record.seq))
            .collect();
        if owned.len() <= keep {
            return Vec::new();
        }
        // Oldest first (seq is unique; id is a defensive tiebreak only).
        owned.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));
        let protected: HashSet<String> = self
            .review_jobs
            .values()
            .filter(|job| !job.status.is_terminal())
            .filter_map(|job| job.reviewer_thread_id.clone())
            .chain(
                self.workflow_jobs
                    .values()
                    .filter(|run| !run.status.is_terminal())
                    .flat_map(|run| run.step_threads.values().cloned()),
            )
            .collect();
        let excess = owned.len() - keep;
        let mut evict = Vec::new();
        for (reviewer, _) in owned {
            if evict.len() >= excess {
                break;
            }
            if protected.contains(reviewer.as_str()) {
                continue;
            }
            evict.push(reviewer.clone());
        }
        evict
    }

    /// The in-process summary for a reviewer thread, preferring its live runtime
    /// and falling back to the cached thread row. `None` after a restart (runtimes
    /// and the thread cache are not persisted — only the reviewer→parent map is).
    fn reviewer_thread_summary(&self, reviewer_id: &str) -> Option<&ThreadSummaryView> {
        self.runtimes
            .get(reviewer_id)
            .and_then(|runtime| runtime.summary.as_ref())
            .or_else(|| self.threads.iter().find(|thread| thread.id == reviewer_id))
    }

    /// The provider key for a reviewer thread: its summary's `provider`, then the
    /// routing-cache row's `provider`. NEVER `source` — that is the session ORIGIN
    /// (e.g. "vscode" for codex running inside an editor), not a provider key. Surfacing
    /// the source made the re-review reuse picker filter the reviewer out (its "vscode"
    /// did not match the job's "codex") and the backend reuse-validation reject it. The
    /// cache row is consulted because codex's empty-provider refreshes can blank the live
    /// runtime summary's provider while the (stamped) cache row still carries it. `None`
    /// if no provider is known in-process (e.g. after a restart) — callers re-derive via
    /// `find_thread_provider`.
    pub(crate) fn reviewer_thread_provider(&self, reviewer_id: &str) -> Option<String> {
        self.reviewer_thread_summary(reviewer_id)
            .map(|summary| summary.provider.clone())
            .filter(|provider| !provider.is_empty())
            .or_else(|| {
                self.threads
                    .iter()
                    .find(|thread| thread.id == reviewer_id)
                    .map(|thread| thread.provider.clone())
                    .filter(|provider| !provider.is_empty())
            })
            .or_else(|| {
                // Last resort: the review job recorded the reviewer's provider definitively
                // at creation. Using it means a reviewer always groups under its REAL
                // provider in the reuse picker, instead of being left unknown (which would
                // leak it under every provider — e.g. a codex reviewer showing under Claude).
                self.review_jobs
                    .values()
                    .find(|job| job.reviewer_thread_id.as_deref() == Some(reviewer_id))
                    .map(|job| job.reviewer_provider.clone())
                    .filter(|provider| !provider.is_empty())
            })
    }

    /// Compact views of nav-hidden foreground-reviewer records for the snapshot.
    /// The local UI uses these both for the delete/archive prompt and the reviewer
    /// reuse picker. Visible task reviewers already live in the Session list and are
    /// deliberately excluded: listing them here too would give one seat two owners.
    /// Each view is enriched best-effort from its in-process summary and sorted for a
    /// stable snapshot.
    pub(crate) fn reviewer_thread_views(&self) -> Vec<crate::protocol::ReviewerThreadView> {
        let mut views: Vec<_> = self
            .reviewer_threads
            .iter()
            .filter(|(_, record)| record.navigation_visible != Some(true))
            .map(|(reviewer, record)| {
                let summary = self.reviewer_thread_summary(reviewer);
                let settings = self.thread_settings(reviewer);
                let known = |value: String| Some(value).filter(|value| !value.is_empty());
                crate::protocol::ReviewerThreadView {
                    reviewer_thread_id: reviewer.clone(),
                    parent_thread_id: record.parent_thread_id.clone(),
                    reviewer_provider: self.reviewer_thread_provider(reviewer),
                    name: Some(
                        self.thread_custom_name(reviewer)
                            .or_else(|| summary.and_then(|s| s.name.clone()))
                            .filter(|name| !name.trim().is_empty())
                            .unwrap_or_else(|| {
                                self.default_reviewer_thread_name(
                                    &record.parent_thread_id,
                                    record.seq,
                                )
                            }),
                    ),
                    updated_at: summary.map(|s| s.updated_at),
                    // The reviewer's OWN tree, not its parent's: the parent may have
                    // moved since, and the reuse gate compares against the reviewer.
                    cwd: self.thread_cwd(reviewer),
                    model: settings.clone().and_then(|settings| known(settings.model)),
                    reasoning_effort: settings
                        .and_then(|settings| known(settings.reasoning_effort)),
                }
            })
            .collect();
        views.sort_by(|a, b| a.reviewer_thread_id.cmp(&b.reviewer_thread_id));
        views
    }

    /// The device the Orchestrator acts as, when `thread_id` IS the Orchestrator.
    ///
    /// Asked per turn rather than remembered by the bridge, so it survives a relay
    /// restart without a second copy to keep in sync.
    pub(crate) fn orchestrator_tools_device(&self, thread_id: &str) -> Option<String> {
        if self.orchestrator_thread_id.as_deref() == Some(thread_id) {
            self.orchestrator_device_id.clone()
        } else {
            None
        }
    }

    /// Device id + persona for an Orchestrator turn/resume. `None` when the thread
    /// is not the pin, the device id was lost, or the acting device is explicitly
    /// revoked in device records. Unpaired ids are allowed — the local browser
    /// surface uses a localStorage UUID that never enters `paired_devices`.
    /// Live scheduling: the currently live Task run driving this thread, if any.
    ///
    /// Terminal and otherwise retained ownership is intentionally excluded —
    /// engine turn ownership, team locks, and "is a driver active" all need the
    /// live axis. Durable seat identity (MCP, peer eligibility) uses
    /// [`retained_seat_run_id_for_thread`] / [`thread_is_retained_team_seat`].
    ///
    /// Never picks an arbitrary run from map iteration: exactly one live owner
    /// yields that run id; zero or more than one live owner yields `None`.
    pub(crate) fn seat_run_id_for_thread(&self, thread_id: &str) -> Option<String> {
        let live: Vec<&TeamRun> = self
            .team_runs
            .values()
            .filter(|run| run.is_live_in_current_build())
            .filter(|run| {
                run.owned_thread_ids()
                    .iter()
                    .any(|owned| owned == thread_id)
            })
            .collect();
        match live.as_slice() {
            [run] => Some(run.id.clone()),
            _ => None,
        }
    }

    /// Whether any retained Task run still lists this thread as a member seat.
    ///
    /// Durable ownership axis: includes terminal and reopenable runs, and inert
    /// backend records that are still on the session. Used so finishing a Task
    /// does not silently turn a seat into an ordinary standalone session.
    pub(crate) fn thread_is_retained_team_seat(&self, thread_id: &str) -> bool {
        self.team_runs.values().any(|run| {
            run.owned_thread_ids()
                .iter()
                .any(|owned| owned == thread_id)
        })
    }

    /// Durable Task-seat identity for MCP attachment and related classification.
    ///
    /// Never picks an arbitrary run from map iteration. Resolution:
    /// 1. Exactly one retained owner → that run.
    /// 2. Several owners, but exactly one of them is live → the live run.
    /// 3. Zero owners, or ambiguous among live / among terminal-only → `None`
    ///    (callers must not mint Peer MCP either; see [`thread_is_standalone`]).
    pub(crate) fn retained_seat_run_id_for_thread(&self, thread_id: &str) -> Option<String> {
        let owners: Vec<&TeamRun> = self
            .team_runs
            .values()
            .filter(|run| {
                run.owned_thread_ids()
                    .iter()
                    .any(|owned| owned == thread_id)
            })
            .collect();
        match owners.as_slice() {
            [] => None,
            [run] => Some(run.id.clone()),
            many => {
                let live: Vec<&TeamRun> = many
                    .iter()
                    .copied()
                    .filter(|run| run.is_live_in_current_build())
                    .collect();
                match live.as_slice() {
                    [run] => Some(run.id.clone()),
                    _ => None,
                }
            }
        }
    }

    pub(crate) fn orchestrator_session_options(
        &self,
        thread_id: &str,
    ) -> Option<(String, Option<String>)> {
        if self.orchestrator_thread_id.as_deref() != Some(thread_id) {
            return None;
        }
        let device_id = self.orchestrator_device_id.clone()?;
        if self.orchestrator_acting_device_is_revoked(&device_id) {
            return None;
        }
        Some((device_id, self.orchestrator_system_prompt.clone()))
    }

    /// True when device records explicitly mark the id revoked. Unknown ids —
    /// including local browser operators — are not blocked.
    pub(crate) fn orchestrator_acting_device_is_revoked(&self, device_id: &str) -> bool {
        matches!(
            self.device_records
                .get(device_id)
                .map(|record| record.lifecycle_state),
            Some(crate::protocol::DeviceLifecycleState::Revoked)
        )
    }

    /// Restore acting-device identity on a live pin when persistence predates
    /// `orchestrator_device_id`, or replace a stored id that was revoked without
    /// clearing the pin. Keeps the pinned thread; only the acting identity moves.
    pub(crate) fn backfill_orchestrator_acting_device(&mut self, device_id: &str) {
        if self.orchestrator_thread_id.is_none() {
            return;
        }
        let replace = match self.orchestrator_device_id.as_deref() {
            None => true,
            Some(stored) if self.orchestrator_acting_device_is_revoked(stored) => true,
            Some(_) => false,
        };
        if replace {
            self.orchestrator_device_id = Some(device_id.to_string());
        }
    }

    /// Drop the Orchestrator pin when its acting device is revoked. The old thread
    /// is left in place; only the pin and persisted acting identity are cleared.
    pub(crate) fn clear_orchestrator_pin_if_device(&mut self, device_id: &str) {
        if self.orchestrator_device_id.as_deref() != Some(device_id) {
            return;
        }
        if let Some(previous) = self.orchestrator_thread_id.take() {
            self.push_log(
                "info",
                format!(
                    "Retired the Orchestrator thread ({previous}): its acting device ({device_id}) was revoked."
                ),
            );
        }
        self.orchestrator_device_id = None;
        self.orchestrator_system_prompt = None;
        self.orchestrator_system_prompt_version = None;
    }

    #[cfg(test)]
    pub(crate) fn test_set_orchestrator_pin(
        &mut self,
        thread_id: &str,
        device_id: &str,
        persona: &str,
    ) {
        self.orchestrator_thread_id = Some(thread_id.to_string());
        self.orchestrator_device_id = Some(device_id.to_string());
        self.orchestrator_system_prompt = Some(persona.to_string());
    }

    /// Whether any non-terminal review job exists. Used to enforce one active
    /// review at a time (the review no longer holds the global session guard).
    pub(crate) fn has_active_review(&self) -> bool {
        self.review_jobs
            .values()
            .any(|job| !job.status.is_terminal())
    }

    /// Resolve the non-terminal review targeted by a user stop. Legacy callers may
    /// omit `job_id` only while exactly one review is active; once reviews run
    /// concurrently the operation must be explicit.
    pub(crate) fn active_review_job_ids(
        &self,
        job_id: Option<&str>,
    ) -> Result<(String, String, Option<String>), String> {
        let active = self
            .review_jobs
            .values()
            .filter(|job| !job.status.is_terminal())
            .collect::<Vec<_>>();
        let job = match job_id {
            Some(job_id) => active
                .into_iter()
                .find(|job| job.id == job_id)
                .ok_or_else(|| "there is no active review with that id".to_string())?,
            None => match active.as_slice() {
                [] => return Err("there is no active review to stop".to_string()),
                [job] => *job,
                _ => {
                    return Err(
                        "review_job_id is required when more than one review is active".to_string(),
                    )
                }
            },
        };
        Ok((
            job.id.clone(),
            job.parent_thread_id.clone(),
            job.reviewer_thread_id.clone(),
        ))
    }

    /// Whether `thread_id` is owned by a non-terminal review (its parent OR its
    /// reviewer thread). Such a thread is frozen for send/stop while the review
    /// runs; all other threads stay fully usable. A Blocked job is non-terminal,
    /// so this keeps its threads locked with no held guard.
    pub(crate) fn is_thread_review_locked(&self, thread_id: &str) -> bool {
        self.review_jobs.values().any(|job| {
            !job.status.is_terminal()
                && (job.parent_thread_id == thread_id
                    || job.reviewer_thread_id.as_deref() == Some(thread_id))
        })
    }

    /// Whether an approval parked on `thread_id` could ever reach a person.
    ///
    /// A reviewer, workflow or team thread is driven by the relay, not by a
    /// user: `decide_approval` refuses a decision on one, and the review waiter
    /// treats a pending approval on its thread as an outright failure. So a card
    /// parked there is not "waiting" — it is a run already broken.
    ///
    /// A bridge with a *mandatory* question (a shell command needs a yes or a
    /// no) should still park, and let the owning run's policy resolve it. This
    /// exists for the other case: an approval the bridge could reasonably answer
    /// itself, where parking would turn a normal event into a failure. See the
    /// ACP bridge's `cursor/create_plan` handling.
    pub(crate) fn approval_can_reach_a_user(&self, thread_id: &str) -> bool {
        !self.is_thread_review_locked(thread_id)
            && !self.is_thread_or_cwd_workflow_locked(thread_id)
            && !self.is_thread_or_cwd_team_locked(thread_id)
    }

    /// Whether `thread_id` is owned by a non-terminal workflow run (its parent OR
    /// any workflow-owned step thread). A `Blocked` workflow is intentionally
    /// non-terminal, so this lock remains until recovery/restart reconciliation.
    pub(crate) fn is_thread_workflow_locked(&self, thread_id: &str) -> bool {
        self.workflow_jobs.values().any(|run| {
            !run.status.is_terminal()
                && (run.parent_thread_id == thread_id
                    || run
                        .step_threads
                        .values()
                        .any(|owned_thread_id| owned_thread_id == thread_id))
        })
    }

    /// Whether a non-terminal workflow currently owns the workspace at `cwd`.
    /// Workflow author turns mutate the working tree, so the lock is workspace-
    /// scoped, not just parent-thread scoped.
    pub(crate) fn is_cwd_workflow_locked(&self, cwd: &str) -> bool {
        self.workflow_jobs
            .values()
            .any(|run| !run.status.is_terminal() && run.cwd == cwd)
    }

    pub(crate) fn is_thread_or_cwd_workflow_locked(&self, thread_id: &str) -> bool {
        self.is_thread_workflow_locked(thread_id)
            || self
                .thread_cwd(thread_id)
                .is_some_and(|cwd| self.is_cwd_workflow_locked(&cwd))
    }

    /// Whether a non-terminal team run owns `thread_id` — any seat, including
    /// retired TL generations and run-level threads.
    ///
    /// A team thread is not a thread the user talks to. The run drives it, and a
    /// message typed into one would interleave with the driver's own turn. The one
    /// deliberate exception is the AskUserQuestion channel, which is the run's only
    /// way to ask a person something — see `team_thread_gate`.
    pub(crate) fn is_thread_team_locked(&self, thread_id: &str) -> bool {
        self.team_runs.values().any(|run| {
            run.is_live_in_current_build()
                && run
                    .owned_thread_ids()
                    .iter()
                    .any(|owned| owned == thread_id)
        })
    }

    /// Which team run and seat a thread belongs to, if any.
    ///
    /// Attribution has to happen at WRITE time. A ledger row records what was
    /// true when the tokens were spent; a run can finish, be pruned, or have its
    /// worktree removed long before anyone opens the usage report, so there is
    /// no join to fall back on later.
    ///
    /// Terminal runs are included here, unlike `is_thread_team_locked` — that
    /// asks "may the user type here", which stops mattering once a run ends,
    /// whereas "who spent this" never stops being true.
    /// Stamp the phase a team seat's turn is starting in, so its spend is filed
    /// under the prompt that ran rather than whatever the driver advanced to.
    pub(crate) fn note_team_turn_phase(
        &mut self,
        thread_id: &str,
        phase: relay_api::team::TeamPhase,
        role_id: &str,
    ) {
        self.team_turn_phases
            .insert(thread_id.to_string(), phase.as_str().to_string());
        if !role_id.trim().is_empty() {
            self.team_turn_roles
                .insert(thread_id.to_string(), role_id.to_string());
        }
    }

    /// Whether `note_team_turn_phase` was ever called for this thread — proves
    /// a turn that must not run (e.g. on an already-settled task) took no
    /// bookkeeping side effect either.
    #[cfg(test)]
    pub(crate) fn team_turn_phase_stamped(&self, thread_id: &str) -> bool {
        self.team_turn_phases.contains_key(thread_id)
    }

    pub(crate) fn thread_attribution(&self, thread_id: &str) -> TeamAttribution {
        for run in self.team_runs.values() {
            if !run
                .owned_thread_ids()
                .iter()
                .any(|owned| owned == thread_id)
            {
                continue;
            }
            // Which sub-task, so repeated spend can be traced to one step
            // rather than only to a role — every dev turn in a run shares the
            // role, so `role` alone cannot answer "the same migration step".
            let sub_task_id = run
                .sub_tasks
                .iter()
                .find(|task| {
                    task.dev_thread_id.as_deref() == Some(thread_id)
                        || task.reviewer_thread_id.as_deref() == Some(thread_id)
                        || task.owned_thread_ids.iter().any(|owned| owned == thread_id)
                })
                .map(|task| task.id.clone());
            let role = if let Some(role) = self.team_turn_roles.get(thread_id) {
                Some(role.as_str())
            } else if run.tl_thread_id == thread_id
                || run
                    .tl_succession
                    .iter()
                    .any(|generation| generation.thread_id == thread_id)
            {
                Some(run.team_structure.bindings.lead.as_str())
            } else if run.mr_dev_thread_id.as_deref() == Some(thread_id) {
                Some(run.team_structure.bindings.mr_dev.as_str())
            } else if run.reviewer_thread_id.as_deref() == Some(thread_id) {
                Some(run.team_structure.bindings.reviewer.as_str())
            } else if run
                .sub_tasks
                .iter()
                .any(|task| task.dev_thread_id.as_deref() == Some(thread_id))
            {
                Some(run.team_structure.bindings.dev.as_str())
            } else if run
                .sub_tasks
                .iter()
                .any(|task| task.reviewer_thread_id.as_deref() == Some(thread_id))
            {
                Some(run.team_structure.bindings.reviewer.as_str())
            } else {
                // A run-owned thread: the design reviewer, an MR-gate reviewer,
                // or the dev that addresses MR findings. Recorded at start where
                // the seat is known; still `None` rather than a guess when not.
                run.run_owned_thread_roles
                    .get(thread_id)
                    .map(|role| match role.as_str() {
                        "reviewer" => run.team_structure.bindings.reviewer.as_str(),
                        "tl" | "lead" => run.team_structure.bindings.lead.as_str(),
                        "dev" => run.team_structure.bindings.dev.as_str(),
                        other => other,
                    })
            };
            return TeamAttribution {
                team_run_id: Some(run.id.clone()),
                role: role.map(str::to_string),
                // The stamp, or the run's phase when a resume lost it.
                phase: Some(
                    self.team_turn_phases
                        .get(thread_id)
                        .cloned()
                        .unwrap_or_else(|| run.phase.as_str().to_string()),
                ),
                sub_task_id,
                // Copied from the run's pin. Configurable teams (M3) will offer
                // more than the builtin Default; the join still has to happen
                // here because a pruned run leaves no row to look up later.
                team_id: run.team_id.clone(),
            };
        }
        // Outside a run, reviewing is still reviewing. `role` is the seat and
        // `team_run_id` is where it sat; overloading `role` with both would
        // split "what did review cost me" across two buckets.
        if self.is_reviewer_thread(thread_id) {
            return TeamAttribution {
                role: Some("reviewer".to_string()),
                ..TeamAttribution::default()
            };
        }
        TeamAttribution::default()
    }

    /// Whether this thread has ordinary standalone-session identity.
    ///
    /// True only when it is not the Orchestrator pin, not a retained Task seat
    /// (live or terminal), not a reviewer, and not workflow-locked. Shared by
    /// Peer MCP configuration, peer-tool authorization, and existing-peer
    /// admission. Goals intentionally use a split model (non-ordinary identity
    /// plus live competing-driver / review locks) and do not call this
    /// predicate. Not a claim that a live Task driver is currently sending
    /// turns (see [`seat_run_id_for_thread`] / team locks for that live axis).
    pub(crate) fn thread_is_standalone(&self, thread_id: &str) -> bool {
        self.orchestrator_thread_id.as_deref() != Some(thread_id)
            && !self.thread_is_retained_team_seat(thread_id)
            // The AUTHOR's own session while a Code Flow drives it, not only the steps:
            // `is_reviewer_thread` sees the steps, and the run owns both.
            && !self.is_thread_workflow_locked(thread_id)
            && !self.is_reviewer_thread(thread_id)
    }

    /// Whether a thread is a reviewer outside any team run — a standalone
    /// review, a review job, or a workflow step.
    fn is_reviewer_thread(&self, thread_id: &str) -> bool {
        self.reviewer_threads.contains_key(thread_id)
            || self
                .review_jobs
                .values()
                .any(|job| job.reviewer_thread_id.as_deref() == Some(thread_id))
            || self
                .workflow_jobs
                .values()
                .any(|run| run.step_threads.values().any(|id| id == thread_id))
    }

    /// Record one turn's token usage against a thread.
    ///
    /// Best-effort by construction: the ledger swallows its own failures, and an
    /// empty observation is dropped rather than written as a zero-token row.
    pub(crate) fn record_token_usage(
        &mut self,
        thread_id: &str,
        turn_id: Option<String>,
        provider: &str,
        usage: crate::usage::TokenUsage,
        cost_usd: Option<f64>,
        context_window: Option<u64>,
        model_hint: Option<String>,
        failed: bool,
    ) {
        // BEFORE the empty-usage return below, on purpose. "The provider said
        // zero" and "the provider said nothing" are different facts, and the
        // reviewer gate has to tell them apart; dropping the zero here would
        // collapse them back together.
        self.note_turn_spend(thread_id, turn_id.as_deref(), &usage, failed);
        if usage.is_empty() {
            return;
        }
        // Prefer what the provider said this turn ran on, then what the thread
        // is configured for, then the active session's model — and stop rather
        // than substituting a default. An unknown model is its own bucket in the
        // report; inventing one would put spend under a model that never ran.
        let non_empty = |value: String| (!value.is_empty()).then_some(value);
        let model = model_hint
            .and_then(non_empty)
            .or_else(|| {
                self.runtime_for_thread(thread_id)
                    .map(|runtime| runtime.model.clone())
                    .and_then(non_empty)
            })
            .or_else(|| {
                self.thread_settings
                    .get(thread_id)
                    .map(|settings| settings.model.clone())
                    .and_then(non_empty)
            })
            .or_else(|| {
                (self.active_thread_id.as_deref() == Some(thread_id))
                    .then(|| self.model.clone())
                    .and_then(non_empty)
            });

        let attribution = self.thread_attribution(thread_id);
        self.usage_store.record(&crate::usage::store::TokenEvent {
            at: unix_now(),
            provider: provider.to_string(),
            model,
            thread_id: thread_id.to_string(),
            turn_id,
            team_run_id: attribution.team_run_id,
            role: attribution.role,
            sub_task_id: attribution.sub_task_id,
            team_id: attribution.team_id,
            phase: attribution.phase,
            usage,
            cost_usd,
            context_window,
            failed,
        });
    }

    /// Whether a non-terminal team run owns the workspace at `cwd`.
    ///
    /// The reciprocal of the run's own isolation: a review or workflow started
    /// against the task worktree would walk into a tree three agents are already
    /// editing under an orchestrator that knows nothing about it.
    ///
    /// Containment, NOT string equality. `has_working_thread_in_cwd` compares
    /// exact strings and can afford to — it asks "is this same session busy". This
    /// asks "would this touch the task's files", and a thread started in
    /// `<worktree>/src` is in the very same git worktree. Exact matching let
    /// precisely the writer this lock exists to exclude in through a subdirectory.
    pub(crate) fn is_cwd_team_locked(&self, cwd: &str) -> bool {
        let candidate = super::normalize_cwd(cwd);
        self.team_runs.values().any(|run| {
            run.is_live_in_current_build()
                && !run.cwd.is_empty()
                && std::path::Path::new(&candidate).starts_with(&run.cwd)
        })
    }

    /// The worktree of the non-terminal team run that owns `thread_id`.
    ///
    /// The authority a user action on a team thread is authorized against: the
    /// run's own cwd path-scope, exactly as pause / stop / resume use. A team
    /// thread has no other workspace of its own to check. This is not a lock:
    /// inert records must stay non-actionable, but their non-terminal lingering
    /// questions still need the run's path scope rather than a device-only
    /// fallback. Terminal history is excluded so a stale question from a finished
    /// run cannot bypass the foreground-session approval gate.
    pub(crate) fn team_run_cwd_for_thread(&self, thread_id: &str) -> Option<String> {
        self.team_runs
            .values()
            .find(|run| {
                !run.status.is_terminal() && run.owned_thread_ids().iter().any(|id| id == thread_id)
            })
            .map(|run| run.cwd.clone())
    }

    pub(crate) fn is_thread_or_cwd_team_locked(&self, thread_id: &str) -> bool {
        self.is_thread_team_locked(thread_id)
            || self
                .thread_cwd(thread_id)
                .is_some_and(|cwd| self.is_cwd_team_locked(&cwd))
    }

    /// What the user may do with a thread a team run owns.
    ///
    /// One function so every lock call site gets ONE consistent answer, rather
    /// than each guard inventing its own notion of "is this thread busy".
    pub(crate) fn team_thread_gate(&self, thread_id: &str) -> TeamThreadGate {
        for run in self.team_runs.values() {
            if !run.is_live_in_current_build() {
                continue;
            }
            if !run.owned_thread_ids().iter().any(|id| id == thread_id) {
                continue;
            }
            // The team lead is conversable while the run is parked — that is where
            // a user redirects the task. Only while `Paused`, though: at any other
            // moment the driver owns the next turn on that thread. This runs BEFORE
            // the workspace rule below, which would otherwise swallow it: the team
            // lead lives in the very worktree that rule locks.
            if run.tl_thread_id == thread_id && matches!(run.status, TeamRunStatus::Paused) {
                return TeamThreadGate::TlWhilePaused;
            }
            return TeamThreadGate::Locked;
        }
        // A thread the run does not own but which sits in its worktree is locked
        // all the same. The isolation a task run buys is a property of the
        // WORKSPACE — three agents are editing those files — not of a thread list.
        if self
            .thread_cwd(thread_id)
            .is_some_and(|cwd| self.is_cwd_team_locked(&cwd))
        {
            return TeamThreadGate::Locked;
        }
        TeamThreadGate::Free
    }

    /// Hard-cap the total retained review jobs (evicting the oldest terminal jobs
    /// first) so review bodies can't pile up. Terminal jobs are NOT dropped by age
    /// — the persistent Reviewer panel keeps them until the user deletes them.
    fn prune_review_jobs(&mut self) {
        // Use strict `<` so there is always room for the caller's insertion:
        // prune when len == MAX_REVIEW_JOBS (not only when it exceeds it).
        if self.review_jobs.len() < MAX_REVIEW_JOBS {
            return;
        }
        let mut terminal: Vec<(String, u64)> = self
            .review_jobs
            .iter()
            .filter(|(_, job)| job.status.is_terminal())
            .map(|(id, job)| (id.clone(), job.updated_at))
            .collect();
        terminal.sort_by_key(|(_, updated_at)| *updated_at);
        for (id, _) in terminal {
            if self.review_jobs.len() < MAX_REVIEW_JOBS {
                break;
            }
            self.review_jobs.remove(&id);
        }
    }

    fn prune_asks(&mut self) {
        // Strict `<` so there is always room for the caller's insertion.
        if self.asks.len() < MAX_ASKS {
            return;
        }
        let mut terminal: Vec<(String, u64)> = self
            .asks
            .iter()
            // Never an answer the asker has yet to get; those and live asks may take it
            // past the cap instead.
            .filter(|(_, job)| job.status.is_terminal() && job.delivered)
            .map(|(id, job)| (id.clone(), job.updated_at))
            .collect();
        terminal.sort_by_key(|(_, updated_at)| *updated_at);
        for (id, _) in terminal {
            if self.asks.len() < MAX_ASKS {
                break;
            }
            self.asks.remove(&id);
        }
    }

    pub(crate) fn insert_ask(&mut self, job: Ask) {
        self.prune_asks();
        self.record_delegate_mark(&job);
        self.asks.insert(job.id.clone(), job);
    }

    /// Make room among the outcomes nobody needs any more.
    ///
    /// ONLY read ones. An unread failure is the single record whose entire purpose is to
    /// be seen, and evicting one — even into the relay's log — is the false success this
    /// whole lifecycle was built to make impossible; a log drawer is not a channel the
    /// person reads. Live ones are not evicted either: something is still driving them.
    /// The cap is held at the other end instead, by refusing a new handover while the
    /// unread ones are stacked up (see `unread_handover_pressure`).
    fn prune_handovers(&mut self) {
        // Strict `<` so there is always room for the caller's insertion.
        if self.handovers.len() < MAX_HANDOVERS {
            return;
        }
        let owner = |handover: &crate::state::Handover| match handover.device_id.clone() {
            Some(device_id) => crate::state::HandoverActor::Device(device_id),
            None => crate::state::HandoverActor::LocalOperator,
        };
        let mut spent: Vec<(String, u64)> = self
            .handovers
            .iter()
            .filter(|(_, handover)| {
                handover.status.is_terminal()
                    // Read, or unreachable by the only actor that could read it — a
                    // device whose scope was narrowed away from the source. Neither can
                    // still be shown to anybody, so neither is what the cap is for.
                    && (handover.acknowledged
                        || !self.handover_is_visible_to(handover, &owner(handover)))
            })
            .map(|(id, handover)| (id.clone(), handover.updated_at))
            .collect();
        spent.sort_by_key(|(_, updated_at)| *updated_at);
        for (id, _) in spent {
            if self.handovers.len() < MAX_HANDOVERS {
                break;
            }
            self.handovers.remove(&id);
        }
    }

    /// May `actor` actually see this record?
    ///
    /// Ownership first, then the device's path scope — which can be narrowed AFTER a
    /// handover was made, and what a device may see has to follow that. ONE predicate,
    /// because a record counted against a quota its owner cannot spend, and a record
    /// served on a channel it may not read, are the same bug in opposite directions.
    fn handover_is_visible_to(
        &self,
        handover: &crate::state::Handover,
        actor: &crate::state::HandoverActor,
    ) -> bool {
        if !handover.belongs_to(actor) {
            return false;
        }
        match actor {
            crate::state::HandoverActor::LocalOperator => true,
            crate::state::HandoverActor::Device(device_id) => self
                .thread_history_cwd(&handover.source_thread_id)
                .is_some_and(|cwd| {
                    self.ensure_thread_history_readable(
                        &handover.source_thread_id,
                        &cwd,
                        Some(device_id),
                    )
                    .is_ok()
                }),
        }
    }

    /// How many records THIS actor is being kept waiting on.
    ///
    /// Only what it can actually see. A record it has been fenced out of — its scope
    /// narrowed, its source deleted — is one it can never read or acknowledge, so
    /// counting it would lock the actor out for good over something invisible.
    pub(crate) fn unread_handover_pressure_for(
        &self,
        actor: &crate::state::HandoverActor,
    ) -> usize {
        self.handovers
            .values()
            .filter(|handover| handover.needs_attention())
            .filter(|handover| self.handover_is_visible_to(handover, actor))
            .count()
    }

    /// The point at which ONE actor is refused a new handover rather than an outcome of
    /// its own being dropped.
    pub(crate) const fn handover_quota_per_actor() -> usize {
        MAX_UNREAD_HANDOVERS_PER_ACTOR
    }

    /// The relay's own hard total, whatever the actors add up to.
    pub(crate) const fn handover_storage_ceiling() -> usize {
        MAX_HANDOVERS
    }

    /// Retire every handover whose source session this was.
    ///
    /// An outcome is only ever shown on its source thread's composer, so deleting or
    /// archiving that session removes the only place it could be read — and the person
    /// did that deliberately. Keeping it would hold quota for ever against something
    /// nobody can reach. Live ones go too: the background half then finds no record to
    /// settle and writes nothing, which is what stops one coming back afterwards as a
    /// failure about a session that no longer exists.
    fn retire_handovers_for_thread(&mut self, thread_id: &str) {
        self.handovers
            .retain(|_, handover| handover.source_thread_id != thread_id);
    }

    /// Retire every handover a device asked for, because that device is gone.
    ///
    /// Revoking is the other way an actor stops existing. Its records can no longer be
    /// read or acknowledged by anybody — ownership is the fence — so keeping them holds
    /// the relay's ceiling against something nobody will ever look at, and that is what
    /// turns "quota × actors" into no bound at all.
    pub(super) fn retire_handovers_for_device(&mut self, device_id: &str) {
        self.handovers
            .retain(|_, handover| handover.device_id.as_deref() != Some(device_id));
    }

    /// Reserve `target_thread_id` for this handover, or say who already has it.
    ///
    /// The reservation and the check are one write, which is the whole point: two
    /// handovers aimed at the same idle session both pass admission before either
    /// of them starts, and the second would then send into a session the first is
    /// about to fill.
    pub(crate) fn reserve_handover(
        &mut self,
        handover: crate::state::Handover,
    ) -> Result<(), String> {
        // The quota is enforced HERE, in the same write that takes the slot. Checked
        // only before starting anything it is advisory: several requests at quota-1 all
        // read room, all start a provider session, and all insert.
        let actor = match handover.device_id.clone() {
            Some(device_id) => crate::state::HandoverActor::Device(device_id),
            None => crate::state::HandoverActor::LocalOperator,
        };
        let waiting = self.unread_handover_pressure_for(&actor);
        if waiting >= MAX_UNREAD_HANDOVERS_PER_ACTOR {
            return Err(format!(
                "there are already {waiting} handovers of yours whose outcome you have \
not read, which is as many as the relay holds at once. Open those sessions to read what \
happened, then hand over again."
            ));
        }
        // Reclaim first, then the relay's own ceiling. Pruning only ever takes records
        // nobody can still act on (read, or unreachable by their owner), so what is left
        // holding the line is somebody's unread outcome — and there is nothing this
        // caller can do about that, which is why it is told so in general terms.
        self.prune_handovers();
        if self.handovers.len() >= MAX_HANDOVERS {
            return Err(HANDOVER_STORAGE_FULL_MSG.to_string());
        }
        // A fresh target has no id yet — it is started only once this slot is owned — so
        // there is nothing it could collide with.
        if !handover.target_thread_id.is_empty()
            && self.handovers.values().any(|other| {
                !other.status.is_terminal()
                    && other.id != handover.id
                    && other.target_thread_id == handover.target_thread_id
            })
        {
            // Deliberately does not name the other side. A device can share the
            // TARGET's workspace without sharing the other source's, and a refusal
            // that names it would hand over a thread id the asker may not see.
            return Err("another handover is already on its way to that agent".to_string());
        }
        self.handovers.insert(handover.id.clone(), handover);
        Ok(())
    }

    /// Fill in the target a reserved handover went on to start.
    ///
    /// The slot is taken before that session exists, so this is the other half of the
    /// reservation: until it runs, the record holds quota under an empty target.
    /// Answers whether the record was still there. A silent miss would let a handover
    /// whose record had been retired mid-start report itself accepted, with a session
    /// created and nothing accounting for it.
    #[must_use]
    pub(crate) fn bind_handover_target(
        &mut self,
        handover_id: &str,
        target_thread_id: String,
        target_activity: Option<String>,
    ) -> bool {
        match self.handovers.get_mut(handover_id) {
            Some(handover) => {
                handover.target_thread_id = target_thread_id;
                handover.target_activity = target_activity;
                true
            }
            None => false,
        }
    }

    /// Give a reserved slot back, for a handover that never got off the ground.
    ///
    /// Only called on one whose target was never started and whose caller is being told
    /// why to its face — so there is nothing for anybody to read later, and holding the
    /// slot would charge them for a refusal.
    pub(crate) fn release_handover(&mut self, handover_id: &str) {
        self.handovers.remove(handover_id);
    }

    pub(crate) fn handover(&self, handover_id: &str) -> Option<&crate::state::Handover> {
        self.handovers.get(handover_id)
    }

    pub(crate) fn update_handover<F: FnOnce(&mut crate::state::Handover)>(
        &mut self,
        handover_id: &str,
        update: F,
    ) -> bool {
        match self.handovers.get_mut(handover_id) {
            Some(handover) => {
                update(handover);
                true
            }
            None => false,
        }
    }

    /// The handovers THIS actor is shown: its own, still wanting attention, newest
    /// first. A delivered one is not news and never reaches any wire.
    ///
    /// Never broadcast. The session snapshot goes to every paired device as one
    /// payload with no regard for path scope, so a handover's outcome — two of the
    /// person's session ids and what went wrong with their work — is fetched per
    /// actor instead, exactly as the reviewer panel's cards are.
    pub(crate) fn handovers_for(
        &self,
        actor: &crate::state::HandoverActor,
    ) -> Vec<crate::protocol::HandoverView> {
        let mut mine: Vec<&crate::state::Handover> = self
            .handovers
            .values()
            .filter(|handover| handover.needs_attention())
            .filter(|handover| self.handover_is_visible_to(handover, actor))
            .collect();
        mine.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        mine.into_iter().map(|handover| handover.view()).collect()
    }

    /// A cache key for the handover feed, and the ONLY thing about handovers on the
    /// broadcast snapshot.
    ///
    /// A scalar derived from ids and stamps: it tells a client "go and ask again",
    /// and tells anyone else nothing but that something, somewhere, moved. Same
    /// bargain `reviews_revision` already makes.
    pub(crate) fn handovers_revision(&self) -> u64 {
        let mut revision: u64 = 0;
        for handover in self.handovers.values() {
            if !handover.needs_attention() {
                continue;
            }
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&handover.id, &mut hasher);
            std::hash::Hash::hash(&handover.updated_at, &mut hasher);
            std::hash::Hash::hash(&handover.status.as_str(), &mut hasher);
            // XOR so the order the map iterates in cannot change the answer.
            revision ^= std::hash::Hasher::finish(&hasher);
        }
        revision
    }

    /// Every ask this session made, live or settled. The caps read it, and so
    /// does the "may I talk to this peer" check — a session may only carry on
    /// with an agent it brought in itself.
    /// A stable token for this thread, minted on first use.
    ///
    /// Stable so re-attaching on every turn does not change the config — the
    /// Claude worker rebuilds its whole SDK session when `mcpServers` differs.
    pub(crate) fn ask_token_for_thread(&mut self, thread_id: &str) -> String {
        if let Some((token, _)) = self
            .ask_tokens
            .iter()
            .find(|(_, owner)| owner.as_str() == thread_id)
        {
            return token.clone();
        }
        let token = new_ask_token();
        self.ask_tokens.insert(token.clone(), thread_id.to_string());
        token
    }

    /// Mint a token whose owner is not known yet — ACP hands the session id back
    /// only after the tools are already attached.
    pub(crate) fn mint_unbound_ask_token(&mut self, unrestricted: bool) -> String {
        let token = new_ask_token();
        self.ask_tokens.insert(token.clone(), String::new());
        if !unrestricted {
            self.restricted_unbound_ask_tokens.insert(token.clone());
        }
        token
    }

    pub(crate) fn unbound_ask_token_is_restricted(&self, token: &str) -> bool {
        self.restricted_unbound_ask_tokens.contains(token)
    }

    /// Bind a token minted before its session existed. Refuses to re-point a
    /// token that already has an owner: a token is one session's, for good.
    pub(crate) fn bind_ask_token(&mut self, token: &str, thread_id: &str) {
        if let Some(owner) = self.ask_tokens.get_mut(token) {
            if owner.is_empty() {
                *owner = thread_id.to_string();
            }
        }
        self.restricted_unbound_ask_tokens.remove(token);
    }

    /// Which thread may ask with this token, if any.
    pub(crate) fn thread_for_ask_token(&self, token: &str) -> Option<String> {
        self.ask_tokens
            .get(token)
            .filter(|owner| !owner.is_empty())
            .cloned()
    }

    pub(crate) fn goal_for_thread(&self, thread_id: &str) -> Option<&Goal> {
        self.goals.get(thread_id)
    }

    pub(crate) fn set_goal(&mut self, goal: Goal) {
        self.goals.insert(goal.thread_id.clone(), goal);
    }

    pub(crate) fn update_goal<F: FnOnce(&mut Goal)>(&mut self, thread_id: &str, update: F) -> bool {
        match self.goals.get_mut(thread_id) {
            Some(goal) => {
                update(goal);
                true
            }
            None => false,
        }
    }

    /// Threads whose goal the relay should be driving right now.
    pub(crate) fn threads_with_driving_goals(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .goals
            .values()
            .filter(|goal| goal.status.is_driving())
            .map(|goal| goal.thread_id.clone())
            .collect();
        ids.sort();
        ids
    }

    pub(crate) fn goals_view(&self) -> Vec<crate::protocol::GoalView> {
        let mut goals: Vec<&Goal> = self.goals.values().filter(|g| g.status.is_live()).collect();
        goals.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        goals
            .into_iter()
            .map(|goal| crate::protocol::GoalView {
                provider: self.provider_of_thread(&goal.thread_id),
                ..goal.view()
            })
            .collect()
    }

    pub(crate) fn asks_of_asker(&self, asker_thread_id: &str) -> Vec<&Ask> {
        self.asks
            .values()
            .filter(|ask| ask.asker_thread_id == asker_thread_id)
            .collect()
    }

    /// Everyone who is (transitively) waiting on `thread_id` through a live ask.
    ///
    /// The cycle guard: if the thread you want to ask is already waiting on you,
    /// asking it back means both sides wait forever and neither is ever woken.
    /// Walks the whole chain, so A→B→C→A is caught as well as A→B→A.
    pub(crate) fn live_ask_ancestors(&self, thread_id: &str) -> std::collections::HashSet<String> {
        let mut seen = std::collections::HashSet::new();
        let mut frontier = vec![thread_id.to_string()];
        // The data could itself contain a loop; bound the walk rather than trust it.
        for _ in 0..64 {
            let Some(current) = frontier.pop() else { break };
            for ask in self.asks.values() {
                if ask.status.is_terminal() || ask.peer_thread_id != current {
                    continue;
                }
                if seen.insert(ask.asker_thread_id.clone()) {
                    frontier.push(ask.asker_thread_id.clone());
                }
            }
        }
        seen
    }

    pub(crate) fn ask(&self, ask_id: &str) -> Option<&Ask> {
        self.asks.get(ask_id)
    }

    pub(crate) fn update_ask<F: FnOnce(&mut Ask)>(&mut self, ask_id: &str, update: F) -> bool {
        match self.asks.get_mut(ask_id) {
            Some(job) => {
                update(job);
                self.sync_delegate_mark(ask_id);
                true
            }
            None => false,
        }
    }

    /// Newest first. The card list, and the only ordering clients should rely on.
    pub(crate) fn asks_view(&self) -> Vec<crate::protocol::AskView> {
        let mut jobs: Vec<&Ask> = self.asks.values().collect();
        jobs.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        jobs.into_iter()
            .map(|job| {
                let mut view = job.view();
                view.asker_available = self.ask_thread_available(&job.asker_thread_id);
                view.peer_available = self.ask_thread_available(&job.peer_thread_id);
                // Older asks predate the persisted stamp; fill from the live list.
                if view.asker_provider.is_none() {
                    view.asker_provider = self.provider_hint_for_thread(&job.asker_thread_id);
                }
                // Reused peers can land with peer_provider "" when the runtime had no
                // summary at insert time. Outbound cards group on that field.
                if view.peer_provider.is_empty() {
                    if let Some(provider) = self.provider_hint_for_thread(&job.peer_thread_id) {
                        view.peer_provider = provider;
                    }
                }
                view
            })
            .collect()
    }

    fn ask_thread_available(&self, thread_id: &str) -> bool {
        // Delegation and handover require a runtime or a cached thread row.
        // A persisted binding or history folder alone cannot pass their checks.
        !thread_id.is_empty()
            && !self.locally_deleted_thread_ids.contains(thread_id)
            && self.thread_cwd(thread_id).is_some()
    }

    /// Best-effort provider for a thread id from the in-process caches. Used to
    /// stamp ask cards; never a substitute for `find_thread_provider` routing.
    pub(crate) fn provider_hint_for_thread(&self, thread_id: &str) -> Option<String> {
        self.threads
            .iter()
            .find(|thread| thread.id == thread_id)
            .map(|thread| thread.provider.clone())
            .filter(|provider| !provider.is_empty())
            .or_else(|| {
                self.search_routing_hints
                    .get(thread_id)
                    .map(|thread| thread.provider.clone())
                    .filter(|provider| !provider.is_empty())
            })
    }

    pub(crate) fn update_review_job<F: FnOnce(&mut ReviewJob)>(
        &mut self,
        id: &str,
        update: F,
    ) -> bool {
        match self.review_jobs.get_mut(id) {
            Some(job) => {
                update(job);
                self.sync_review_mark(id);
                true
            }
            None => false,
        }
    }

    pub(crate) fn review_job(&self, id: &str) -> Option<&ReviewJob> {
        self.review_jobs.get(id)
    }

    pub(crate) fn insert_workflow_run(&mut self, run: WorkflowRun) {
        self.prune_workflow_runs();
        self.workflow_jobs.insert(run.id.clone(), run);
    }

    #[allow(dead_code)]
    pub(crate) fn remove_workflow_run(&mut self, id: &str) -> Option<WorkflowRun> {
        self.workflow_jobs.remove(id)
    }

    pub(crate) fn update_workflow_run<F: FnOnce(&mut WorkflowRun)>(
        &mut self,
        id: &str,
        update: F,
    ) -> bool {
        match self.workflow_jobs.get_mut(id) {
            Some(run) => {
                update(run);
                true
            }
            None => false,
        }
    }

    pub(crate) fn workflow_run(&self, id: &str) -> Option<&WorkflowRun> {
        self.workflow_jobs.get(id)
    }

    pub(crate) fn begin_resolving_workflow_run(
        &mut self,
        run_id: Option<&str>,
        device_id: &str,
    ) -> Result<(String, String, String, Vec<String>), String> {
        let blocked = self.blocked_workflow_run_ids(run_id)?;
        let run = self
            .workflow_jobs
            .get(&blocked)
            .ok_or_else(|| "blocked workflow was not found".to_string())?;
        self.workspace_scope(Some(device_id)).ensure(&run.cwd)?;

        let run = self
            .workflow_jobs
            .get_mut(&blocked)
            .ok_or_else(|| "blocked workflow was not found".to_string())?;
        if !run.begin_resolving_blocked() {
            return Err("workflow is already resolving or no longer blocked".to_string());
        }

        let mut owned_threads = vec![run.parent_thread_id.clone()];
        for thread_id in run.step_threads.values() {
            if !owned_threads.contains(thread_id) {
                owned_threads.push(thread_id.clone());
            }
        }
        Ok((
            blocked,
            run.parent_thread_id.clone(),
            run.cwd.clone(),
            owned_threads,
        ))
    }

    pub(crate) fn blocked_workflow_run_ids(&self, run_id: Option<&str>) -> Result<String, String> {
        if let Some(run_id) = run_id {
            return match self.workflow_jobs.get(run_id) {
                Some(run) if matches!(run.status, RunStatus::Blocked) => Ok(run.id.clone()),
                Some(run) if matches!(run.status, RunStatus::Resolving) => {
                    Err("workflow is already resolving".to_string())
                }
                Some(_) => Err("workflow is not blocked".to_string()),
                None => Err("there is no blocked workflow with that id".to_string()),
            };
        }

        let blocked = self
            .workflow_jobs
            .values()
            .filter(|run| matches!(run.status, RunStatus::Blocked))
            .collect::<Vec<_>>();
        match blocked.as_slice() {
            [] => Err("there is no blocked workflow to resolve".to_string()),
            [run] => Ok(run.id.clone()),
            _ => Err(
                "workflow_run_id is required when more than one workflow is blocked".to_string(),
            ),
        }
    }

    /// Whether any workflow run is still non-terminal. One workflow at a time
    /// (mirrors `has_active_review`); checked while holding the session slot so the
    /// check + insert is atomic against a concurrent start.
    pub(crate) fn has_active_workflow(&self) -> bool {
        self.workflow_jobs
            .values()
            .any(|run| !run.status.is_terminal())
    }

    /// Hard-cap retained workflow runs, evicting the oldest TERMINAL runs first
    /// (mirrors `prune_review_jobs`). Non-terminal runs are never auto-evicted —
    /// they have a live or restart-recoverable orchestrator.
    fn prune_workflow_runs(&mut self) {
        if self.workflow_jobs.len() < MAX_WORKFLOW_RUNS {
            return;
        }
        let mut terminal: Vec<(String, u64)> = self
            .workflow_jobs
            .iter()
            .filter(|(_, run)| run.status.is_terminal())
            .map(|(id, run)| (id.clone(), run.updated_at))
            .collect();
        terminal.sort_by_key(|(_, updated_at)| *updated_at);
        for (id, _) in terminal {
            if self.workflow_jobs.len() < MAX_WORKFLOW_RUNS {
                break;
            }
            self.workflow_jobs.remove(&id);
        }
    }

    pub(crate) fn insert_team_run(&mut self, run: TeamRun) {
        self.prune_team_runs();
        self.team_runs.insert(run.id.clone(), run);
    }

    pub(crate) fn team_run(&self, id: &str) -> Option<&TeamRun> {
        self.team_runs.get(id)
    }

    /// Every recorded team run, in no particular order.
    pub(crate) fn team_runs_snapshot(&self) -> impl Iterator<Item = &TeamRun> {
        self.team_runs.values()
    }

    #[allow(dead_code)]
    pub(crate) fn update_team_run<F: FnOnce(&mut TeamRun)>(&mut self, id: &str, update: F) -> bool {
        match self.team_runs.get_mut(id) {
            Some(run) => {
                let orchestration_backend_before = run.orchestration_backend.clone();
                let execution_started_before = run.orchestration_execution_started();
                update(run);
                if execution_started_before
                    && run.orchestration_backend != orchestration_backend_before
                {
                    run.orchestration_backend = orchestration_backend_before;
                    false
                } else {
                    true
                }
            }
            None => false,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn remove_team_run(&mut self, id: &str) -> Option<TeamRun> {
        self.team_runs.remove(id)
    }

    /// Whether any team run is still live. M1 allows one at a time globally, so
    /// this gates starting another. A `Paused` run counts: it still owns its
    /// worktree and threads and expects to be resumed.
    #[allow(dead_code)]
    /// Resolve the run a whole-run action targets.
    ///
    /// An omitted id is allowed only while it is unambiguous. Tasks run
    /// concurrently, so the ambiguity is real and checked rather than assumed,
    /// because the resolution belongs here and not in any one caller. This has
    /// to keep telling the truth when that policy relaxes.
    pub(crate) fn active_team_run_id(&self, run_id: Option<&str>) -> Result<String, String> {
        if let Some(run_id) = run_id {
            return match self.team_runs.get(run_id) {
                Some(run) => Ok(run.id.clone()),
                None => Err("there is no task with that id".to_string()),
            };
        }
        let live: Vec<&TeamRun> = self
            .team_runs
            .values()
            .filter(|run| run.is_live_in_current_build())
            .collect();
        match live.as_slice() {
            [] => Err("there is no active task".to_string()),
            [run] => Ok(run.id.clone()),
            _ => Err("team_run_id is required when more than one task is active".to_string()),
        }
    }

    /// Resolve the run a mark action targets.
    ///
    /// Unlike [`active_team_run_id`], this reaches terminal runs so a finished
    /// task can be dismissed without reopening it.
    pub(crate) fn team_run_id_for_mark(&self, run_id: Option<&str>) -> Result<String, String> {
        if let Some(run_id) = run_id {
            return match self.team_runs.get(run_id) {
                Some(run) => Ok(run.id.clone()),
                None => Err("there is no task with that id".to_string()),
            };
        }
        let live: Vec<&TeamRun> = self
            .team_runs
            .values()
            .filter(|run| run.is_live_in_current_build())
            .collect();
        match live.as_slice() {
            [run] => Ok(run.id.clone()),
            [] => match self.team_runs.len() {
                0 => Err("there is no task".to_string()),
                1 => Ok(self.team_runs.keys().next().expect("len is 1").clone()),
                _ => Err("team_run_id is required when more than one task exists".to_string()),
            },
            _ => Err("team_run_id is required when more than one task is active".to_string()),
        }
    }

    /// Resolve the run a `Blocked` recovery targets, refusing anything that is not
    /// actually blocked so a recovery cannot drain a healthy run's threads.
    pub(crate) fn blocked_team_run_id(&self, run_id: Option<&str>) -> Result<String, String> {
        if let Some(run_id) = run_id {
            return match self.team_runs.get(run_id) {
                Some(run) if !run.is_executable_by_current_build() => Err(run
                    .non_executing_backend_reason()
                    .unwrap_or("this task is pinned to an orchestration backend this relay build cannot execute")
                    .to_string()),
                Some(run) if matches!(run.status, TeamRunStatus::Blocked) => Ok(run.id.clone()),
                Some(run) if matches!(run.status, TeamRunStatus::Resolving) => {
                    Err("this task is already being resolved".to_string())
                }
                Some(_) => Err("this task is not blocked".to_string()),
                None => Err("there is no task with that id".to_string()),
            };
        }
        let blocked: Vec<&TeamRun> = self
            .team_runs
            .values()
            .filter(|run| run.is_live_in_current_build())
            .filter(|run| matches!(run.status, TeamRunStatus::Blocked))
            .collect();
        match blocked.as_slice() {
            [] => Err("there is no blocked task to resolve".to_string()),
            [run] => Ok(run.id.clone()),
            _ => Err("team_run_id is required when more than one task is blocked".to_string()),
        }
    }

    /// Resolve the run a reopen targets. A terminal run whose work may continue
    /// qualifies: finished cleanly, escalated, or interrupted after a lost driver.
    pub(crate) fn reopenable_team_run_id(&self, run_id: Option<&str>) -> Result<String, String> {
        let finished = |run: &TeamRun| run.status.is_reopenable();
        if let Some(run_id) = run_id {
            return match self.team_runs.get(run_id) {
                Some(run) if finished(run) => Ok(run.id.clone()),
                Some(run) => Err(format!(
                    "only a finished task can be reopened; this one is {}",
                    run.status.as_str()
                )),
                None => Err("there is no task with that id".to_string()),
            };
        }
        let done: Vec<&TeamRun> = self
            .team_runs
            .values()
            .filter(|run| run.is_executable_by_current_build())
            .filter(|run| finished(run))
            .collect();
        match done.as_slice() {
            [] => Err("no task has finished, so there is nothing to reopen".to_string()),
            [run] => Ok(run.id.clone()),
            _ => Err("team_run_id is required when more than one task has finished".to_string()),
        }
    }

    fn prune_team_runs(&mut self) {
        if self.team_runs.len() < MAX_WORKFLOW_RUNS {
            return;
        }
        // Soft cap for terminal Task records that still own seat thread ids:
        // this helper is synchronous and cannot delete provider sessions, so
        // evicting the metadata would promote surviving seats to ordinary/Peer
        // identity. Only prune terminal history whose owned-seat set is empty
        // (seats already released by the explicit delete lifecycle).
        let mut terminal: Vec<(String, u64)> = self
            .team_runs
            .iter()
            .filter(|(_, run)| run.status.is_terminal() && run.owned_thread_ids().is_empty())
            .map(|(id, run)| (id.clone(), run.updated_at))
            .collect();
        terminal.sort_by_key(|(_, updated_at)| *updated_at);
        for (id, _) in terminal {
            if self.team_runs.len() < MAX_WORKFLOW_RUNS {
                break;
            }
            self.team_runs.remove(&id);
        }
    }

    /// Clone persisted team runs for restore.
    ///
    /// Restore delegates to `TeamRun` so every persisted run shape is reconciled
    /// by one state-machine rule:
    /// - Future or unknown orchestration backends are kept in the session but
    ///   inert; non-terminal unsupported active records fail closed with an
    ///   appended backend-pin diagnostic.
    /// - `Paused` remains recoverable but clears transient pause, stop, and
    ///   awaiting markers left by the dead process.
    /// - `PausePending` / `AwaitingUser` settle to `Paused`; `AwaitingUser`
    ///   additionally rolls its round back because the pending question lived
    ///   only in memory.
    /// - other stranded executable legacy records reconcile to `Interrupted`.
    fn restored_team_runs(persisted: &HashMap<String, TeamRun>) -> HashMap<String, TeamRun> {
        persisted
            .iter()
            .map(|(id, run)| {
                let mut run = run.clone();
                run.reconcile_after_restore();
                (id.clone(), run)
            })
            .collect()
    }

    /// Settle the delegations a restart left unrecoverable. One whose peer exists stays
    /// live on purpose: the sweep reads that peer's transcript, so failing it here would
    /// overwrite an answer with a failure that did not happen.
    #[cfg(test)]
    pub(crate) fn restored_asks_for_test(persisted: &HashMap<String, Ask>) -> HashMap<String, Ask> {
        Self::restored_asks(persisted)
    }

    fn restored_asks(persisted: &HashMap<String, Ask>) -> HashMap<String, Ask> {
        persisted
            .iter()
            .map(|(id, ask)| {
                let mut ask = ask.clone();
                // A sent task may have been answered already, and the sweep settles it by
                // reading the peer's transcript — failing it here would overwrite that.
                // One never sent has nothing to read back, unless it still waits on a
                // person: that decision can still be made.
                if !ask.status.is_terminal()
                    && ask.sent_at.is_none()
                    && !ask.awaiting_model_decision()
                {
                    ask.fail("it never got started before the relay restarted".to_string());
                }
                (id.clone(), ask)
            })
            .collect()
    }

    /// Settle every handover a restart caught mid-flight.
    ///
    /// Unlike an ask there is nothing to recover from and nothing to read back: the
    /// summary turn was being driven in this process and its result was written
    /// nowhere. Restoring one live would leave it "under way" with nobody driving
    /// it — which is the false success this record exists to make impossible.
    /// Resuming is worse still: it would spend a turn the person never asked for.
    fn restored_handovers(
        persisted: &HashMap<String, crate::state::Handover>,
    ) -> HashMap<String, crate::state::Handover> {
        persisted
            .iter()
            .map(|(id, handover)| {
                let mut handover = handover.clone();
                if !handover.status.is_terminal() {
                    // Never "it is empty": the transcripts are rebuilt from the
                    // providers after this runs, so there is nothing here to inspect,
                    // and the session may well have been opened and used in the
                    // meantime. Advising someone to close a session on a guess is the
                    // one outcome worse than saying too little.
                    let reason = if handover.target_started {
                        format!(
                            "the relay restarted while this session was writing the handover, \
so {} never got it. That session was started for this handover — look at it before \
reusing or closing it, and hand over again when you are ready.",
                            handover.target_thread_id
                        )
                    } else {
                        format!(
                            "the relay restarted while this session was writing the handover, \
so {} never got it — hand over again when you are ready.",
                            handover.target_thread_id
                        )
                    };
                    handover.fail(reason);
                }
                (id.clone(), handover)
            })
            .collect()
    }

    fn restored_workflow_jobs(
        persisted: &HashMap<String, WorkflowRun>,
    ) -> HashMap<String, WorkflowRun> {
        persisted
            .iter()
            .map(|(id, run)| {
                let mut run = run.clone();
                run.mark_interrupted_if_stranded();
                (id.clone(), run)
            })
            .collect()
    }

    /// Compact views of retained review jobs for the snapshot. ONE card per reviewer
    /// thread: when a reviewer thread is reused across several reviews, only the
    /// most-recently-updated job for it is shown (older runs collapse into the latest);
    /// jobs not yet bound to a reviewer thread are each kept. Terminal jobs persist here
    /// (the Reviewer panel keeps them until deleted). Ordered newest-updated first so
    /// recently used reviewers stay at the top of the Reviewer panel.
    pub(crate) fn active_review_jobs_view(&self) -> Vec<crate::protocol::ReviewJobView> {
        let mut latest_by_reviewer: std::collections::HashMap<&str, &ReviewJob> =
            std::collections::HashMap::new();
        let mut unbound: Vec<&ReviewJob> = Vec::new();
        for job in self.review_jobs.values() {
            match job.reviewer_thread_id.as_deref() {
                Some(reviewer) => {
                    let newer = match latest_by_reviewer.get(reviewer) {
                        Some(existing) => {
                            // Prefer the most-recently-updated run; on a same-second tie,
                            // prefer a NON-terminal (in-progress) job so a live run is
                            // never hidden behind a just-completed one — the Stop /
                            // in-progress affordances read this deduped view.
                            (
                                job.updated_at,
                                u8::from(!job.status.is_terminal()),
                                job.id.as_str(),
                            ) > (
                                existing.updated_at,
                                u8::from(!existing.status.is_terminal()),
                                existing.id.as_str(),
                            )
                        }
                        None => true,
                    };
                    if newer {
                        latest_by_reviewer.insert(reviewer, job);
                    }
                }
                None => unbound.push(job),
            }
        }
        let mut views: Vec<_> = latest_by_reviewer
            .values()
            .copied()
            .chain(unbound)
            .map(|job| self.review_job_view(job))
            .collect();
        views.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        views
    }

    /// The round the reviewer is reading, off the review's cards. Rides the per-device
    /// reviews channel: the snapshot goes to devices that may not see this folder.
    fn review_job_view(&self, job: &ReviewJob) -> crate::protocol::ReviewJobView {
        let mut view = job.view();
        let reading = self
            .injections
            .review(&job.id)
            .and_then(|mark| mark.rounds.last())
            .filter(|round| round.finished_at.is_none() && !job.status.is_terminal());
        if let Some(round) = reading {
            view.round = round.round;
            view.reviewing_since = round.started_at;
            view.files = round.files;
        }
        view
    }

    /// Content revision of the reviewer-panel data (review jobs + reviewer threads). A
    /// cheap order-independent hash over each card's identity + mutable facets (status,
    /// updated_at, verdict, round) and each reviewer thread's identity + provider. The
    /// reviewer panel re-fetches the uncompacted `reviews_response()` only when this
    /// changes, so it does NOT refetch on every snapshot frame. It's a plain scalar on the
    /// snapshot, so byte-budget compaction never drops it (unlike `active_review_jobs`).
    /// Also covers asks: they ride the same channel, so a change to one must
    /// move the key the client caches on — otherwise the panel never refetches.
    pub(crate) fn reviews_revision(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        // XOR per-entry hashes so the result is independent of map iteration order.
        // Handovers ride this channel, so they have to move this key too — otherwise a
        // failure lands in the payload and no client ever asks for it. Rotated so a
        // handover change cannot cancel an identical review hash.
        let mut acc: u64 = self.handovers_revision().rotate_left(3);
        for job in self.active_review_jobs_view() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            job.id.hash(&mut h);
            job.status.hash(&mut h);
            job.updated_at.hash(&mut h);
            job.round.hash(&mut h);
            job.max_rounds.hash(&mut h);
            job.verdict.hash(&mut h);
            job.reviewer_thread_id.hash(&mut h);
            job.reviewer_provider.hash(&mut h);
            job.reviewing_since.hash(&mut h);
            job.files.hash(&mut h);
            // A round's findings are written once, as it finishes.
            if let Some(mark) = self.injections.review(&job.id) {
                for round in &mark.rounds {
                    (round.round, round.finished_at).hash(&mut h);
                }
            }
            acc ^= h.finish();
        }
        for view in self.reviewer_thread_views() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            view.reviewer_thread_id.hash(&mut h);
            view.parent_thread_id.hash(&mut h);
            view.reviewer_provider.hash(&mut h);
            view.name.hash(&mut h);
            view.updated_at.hash(&mut h);
            // Rotate so a reviewer-thread change can't cancel an identical job hash.
            acc ^= h.finish().rotate_left(1);
        }
        for ask in self.asks.values() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            ask.id.hash(&mut h);
            ask.status.as_str().hash(&mut h);
            ask.updated_at.hash(&mut h);
            ask.peer_thread_id.hash(&mut h);
            self.ask_thread_available(&ask.asker_thread_id).hash(&mut h);
            self.ask_thread_available(&ask.peer_thread_id).hash(&mut h);
            ask.delivered.hash(&mut h);
            // Starting can follow the decision within the same second, including
            // on an existing peer. The card must then show the effective model.
            ask.sent_at.hash(&mut h);
            ask.peer_model.hash(&mut h);
            // A decision moves nothing above, and the card must stop offering it.
            ask.model_request
                .as_ref()
                .map(|request| request.decision.as_str())
                .hash(&mut h);
            // A different rotation again, for the same reason.
            acc ^= h.finish().rotate_left(2);
        }
        for mark in self.injections.handovers() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            mark.id.hash(&mut h);
            mark.source_thread_id.hash(&mut h);
            mark.target_thread_id.hash(&mut h);
            mark.status.hash(&mut h);
            mark.updated_at.hash(&mut h);
            mark.goal.hash(&mut h);
            mark.finished_at.hash(&mut h);
            acc ^= h.finish().rotate_left(4);
        }
        for goal in self.goals.values() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            goal.id.hash(&mut h);
            goal.status.as_str().hash(&mut h);
            goal.turns.hash(&mut h);
            goal.updated_at.hash(&mut h);
            // The text itself, because a reword inside one second moves nothing
            // else — and the card would keep showing a goal that is no longer
            // the one being driven.
            goal.objective.hash(&mut h);
            goal.outcome.hash(&mut h);
            // An agent moves several steps inside one second.
            goal.steps.hash(&mut h);
            goal.left_for_you.hash(&mut h);
            goal.options.hash(&mut h);
            acc ^= h.finish().rotate_left(3);
        }
        // The session names the panel is sent: a session is often named after it starts.
        let named: std::collections::HashSet<&str> = self
            .asks
            .values()
            .flat_map(|ask| [ask.asker_thread_id.as_str(), ask.peer_thread_id.as_str()])
            .chain(self.injections.handovers().flat_map(|mark| {
                [
                    mark.source_thread_id.as_str(),
                    mark.target_thread_id.as_str(),
                ]
            }))
            .filter(|id| !id.is_empty())
            .collect();
        if !named.is_empty() {
            for id in named {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                id.hash(&mut h);
                self.thread_display_name(id).hash(&mut h);
                acc ^= h.finish().rotate_left(5);
            }
        }
        acc
    }

    /// The dedicated reviewer-panel payload (review cards + reviewer threads + the matching
    /// revision). Served on demand via `/api/session/reviews` (local) and the `fetch_reviews`
    /// broker action (remote), decoupled from the byte-budgeted snapshot so the panel stays
    /// populated even while a live turn drains `active_review_jobs`. Ask entries are bounded
    /// ledger previews; full bodies are on `ask_detail` (`GET /api/session/asks/:ask_id`).
    pub(crate) fn reviews_response(
        &self,
        device_id: Option<&str>,
    ) -> crate::protocol::ReviewsResponse {
        // Scope the payload to the requesting device's workspace, exactly like the other
        // on-demand read channels (workspace diff, transcripts): a paired device must not
        // learn review metadata for parents outside its allowed paths. `None` (the local
        // operator) sees everything. `reviews_revision` stays global (it matches the
        // snapshot's — the client's cache key); only the lists are filtered.
        let scope = self.workspace_scope(device_id);
        let in_scope = |parent_thread_id: &str| -> bool {
            match self.thread_cwd(parent_thread_id) {
                Some(cwd) => scope.allows(&cwd),
                // Unknown workspace: it cannot be proven in bounds unless there are none.
                None => scope.is_unrestricted(),
            }
        };
        crate::protocol::ReviewsResponse {
            reviews_revision: self.reviews_revision(),
            review_jobs: self
                .active_review_jobs_view()
                .into_iter()
                .filter(|job| self.thread_history_in_scope(&job.parent_thread_id, device_id))
                .map(|mut job| {
                    // Here, not in `review_job_view`: that one is hashed on every snapshot.
                    job.result = self
                        .injections
                        .review(&job.id)
                        .and_then(|mark| mark.result_view(&job.status));
                    job
                })
                .collect(),
            reviewer_threads: self
                .reviewer_thread_views()
                .into_iter()
                .filter(|view| self.thread_history_in_scope(&view.parent_thread_id, device_id))
                .collect(),
            // BOTH ends, not either: an exchange is only visible to a device that may see
            // the whole of it. Even previews disclose user work, so half a fence is no fence.
            asks: self
                .asks_view()
                .into_iter()
                // An ask accepted but not yet started has no peer to place. Requiring one
                // is about not surfacing an agent from another workspace; an agent that
                // does not exist reveals nothing, and hiding it hides the card entirely.
                .filter(|ask| {
                    self.thread_history_in_scope(&ask.asker_thread_id, device_id)
                        && (ask.peer_thread_id.is_empty()
                            || self.thread_history_in_scope(&ask.peer_thread_id, device_id))
                })
                .map(|mut ask| {
                    ask.asker_title = self.thread_display_name(&ask.asker_thread_id);
                    ask.peer_title = self
                        .thread_display_name(&ask.peer_thread_id)
                        .or_else(|| (!ask.title.is_empty()).then(|| ask.title.clone()));
                    ask
                })
                .collect(),
            // Same fence: the objective is the user's own words.
            goals: self
                .goals_view()
                .into_iter()
                .filter(|goal| in_scope(&goal.thread_id))
                .collect(),
            // Fenced by OWNERSHIP first, which is stricter than the path scope around
            // it: a handover's outcome belongs to the door it was typed at, so sharing
            // a workspace with it is not enough to read — or to silence — it.
            handovers: self.handovers_for(&match device_id {
                Some(device_id) => crate::state::HandoverActor::Device(device_id.to_string()),
                None => crate::state::HandoverActor::LocalOperator,
            }),
            // A failed one handed nothing over; the composer that typed it says so. A
            // removed end is blanked; absence from the thread page proves nothing.
            handover_links: {
                let mut marks: Vec<_> = self
                    .injections
                    .handovers()
                    .filter(|mark| mark.status != "failed")
                    .filter(|mark| {
                        [
                            (&mark.source_thread_id, &mark.source_cwd),
                            (&mark.target_thread_id, &mark.target_cwd),
                        ]
                        .into_iter()
                        .all(|(id, recorded)| {
                            // Off the thread page nothing says where a session is, so
                            // fall back to where it was when the work was handed over.
                            let cwd = self
                                .thread_cwd(id)
                                .or_else(|| (!recorded.is_empty()).then(|| recorded.clone()));
                            !id.is_empty()
                                && cwd.map_or(scope.is_unrestricted(), |cwd| scope.allows(&cwd))
                        })
                    })
                    .collect();
                // A record lasts as long as its transcript rows, so the list is bounded.
                marks.sort_by(|a, b| {
                    b.created_at
                        .cmp(&a.created_at)
                        .then_with(|| b.id.cmp(&a.id))
                });
                marks.truncate(MAX_HANDOVER_LINKS);
                marks
                    .into_iter()
                    .map(|mark| crate::protocol::HandoverLinkView {
                        id: mark.id.clone(),
                        source_thread_id: mark.source_thread_id.clone(),
                        source_title: self.thread_display_name(&mark.source_thread_id),
                        source_provider: mark.source_provider.clone(),
                        target_thread_id: mark.target_thread_id.clone(),
                        target_title: self.thread_display_name(&mark.target_thread_id),
                        target_provider: mark.target_provider.clone(),
                        status: mark.status.clone(),
                        goal: mark.goal.clone(),
                        state: mark.state.clone(),
                        next: mark.next.clone(),
                        finished_at: mark.finished_at,
                        outcome: mark.outcome.clone(),
                        result: mark.result.clone(),
                        created_at: mark.created_at,
                    })
                    .collect()
            },
        }
    }

    /// Full ask body for on-demand reads. Same workspace fence as `reviews_response`:
    /// both ends must be in scope, and an out-of-scope id looks like a missing ask
    /// so the detail channel cannot confirm another workspace's exchange exists.
    pub(crate) fn ask_detail(
        &self,
        ask_id: &str,
        device_id: Option<&str>,
    ) -> Result<crate::protocol::AskDetailResponse, String> {
        let ask = self
            .ask(ask_id)
            .ok_or_else(|| "there is no such ask".to_string())?;
        let in_scope = |thread_id: &str| self.thread_history_in_scope(thread_id, device_id);
        if !in_scope(&ask.asker_thread_id)
            || (!ask.peer_thread_id.is_empty() && !in_scope(&ask.peer_thread_id))
        {
            return Err("there is no such ask".to_string());
        }
        Ok(ask.detail())
    }

    /// Minimal, non-terminal review state that must arrive synchronously with a
    /// session frame for locking and navigation decisions. Full cards and
    /// reviewer identities are fetched from `reviews_response()`.
    pub(crate) fn review_activity_view(&self) -> Vec<crate::protocol::ReviewActivityView> {
        let active_thread_id = self.active_thread_id.as_deref();
        let mut jobs = self
            .review_jobs
            .values()
            .filter(|job| !job.status.is_terminal())
            .collect::<Vec<_>>();
        jobs.sort_by(|left, right| {
            let involves_active = |job: &ReviewJob| {
                active_thread_id.is_some_and(|active| {
                    job.parent_thread_id == active
                        || job.reviewer_thread_id.as_deref() == Some(active)
                })
            };
            involves_active(right)
                .cmp(&involves_active(left))
                .then_with(|| {
                    (right.status.as_str() == "blocked").cmp(&(left.status.as_str() == "blocked"))
                })
                .then_with(|| right.updated_at.cmp(&left.updated_at))
                .then_with(|| right.id.cmp(&left.id))
        });
        jobs.truncate(crate::protocol::MAX_REVIEW_ACTIVITY_JOBS);
        jobs.into_iter()
            .map(|job| crate::protocol::ReviewActivityView {
                id: job.id.clone(),
                parent_thread_id: job.parent_thread_id.clone(),
                reviewer_thread_id: job.reviewer_thread_id.clone(),
                status: job.status.as_str().to_string(),
            })
            .collect()
    }

    pub(crate) fn review_activity_summary(&self) -> (usize, bool) {
        let mut total = 0;
        let mut blocked = false;
        for job in self
            .review_jobs
            .values()
            .filter(|job| !job.status.is_terminal())
        {
            total += 1;
            blocked |= job.status.as_str() == "blocked";
        }
        (total, blocked)
    }

    /// Compact views of retained workflow runs for the snapshot. Workflow runs
    /// are serialized one at a time for now but terminal runs remain visible
    /// briefly, mirroring review cards.
    pub(crate) fn active_workflow_runs_view(&self) -> Vec<crate::protocol::WorkflowRunView> {
        let mut views: Vec<_> = self
            .workflow_jobs
            .values()
            .map(|run| {
                let mut view = run.view();
                if !run.status.is_terminal() {
                    view.locked_thread_ids = self.workflow_locked_thread_ids(run);
                }
                view
            })
            .collect();
        views.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        views
    }

    pub(crate) fn workflows_revision(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut acc: u64 = 0;
        for run in self.active_workflow_runs_view() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            run.id.hash(&mut h);
            run.workflow_id.hash(&mut h);
            run.parent_thread_id.hash(&mut h);
            run.status.hash(&mut h);
            run.current_step.hash(&mut h);
            run.round.hash(&mut h);
            run.reviewer_thread_id.hash(&mut h);
            run.locked_thread_ids.hash(&mut h);
            run.last_verdict.hash(&mut h);
            run.updated_at.hash(&mut h);
            run.error.hash(&mut h);
            acc ^= h.finish();
        }
        acc
    }

    /// Cache key for the Teams channel.
    ///
    /// Hashes the VIEW, so the key moves for exactly what a client can see — a
    /// sub-task advancing included, which a hash over the run's own fields would
    /// miss. XOR-accumulated per run because `team_runs_snapshot` yields
    /// `HashMap::values()`: a single hasher fed in iteration order would produce a
    /// different key each snapshot and refetch forever.
    ///
    /// A content hash rather than a bumped counter, for the reason
    /// `workflows_revision` is one: team runs mutate from a dozen places in the
    /// driver, and a hash has no bump site to forget.
    pub(crate) fn teams_revision(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut acc: u64 = 0;
        for run in self.team_runs_snapshot() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            crate::state::app::team::team_run_view(run).hash(&mut h);
            acc ^= h.finish();
        }
        acc
    }

    /// Hashes the serialized cards, so it moves for exactly what a client can see.
    pub(crate) fn orchestrator_proposals_revision(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        if self.orchestrator_proposals.is_empty() {
            return 0;
        }
        let bytes = serde_json::to_vec(&self.orchestrator_proposals).unwrap_or_default();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        // Masked to 53 bits so the page's JS number holds it exactly; 0 is reserved
        // for "no cards", so a real set never lands on it.
        (hasher.finish() & ((1_u64 << 53) - 1)).max(1)
    }

    /// Minimal, non-terminal workflow state retained in SessionSnapshot.
    pub(crate) fn workflow_activity_view(&self) -> Vec<crate::protocol::WorkflowActivityView> {
        let mut runs = self
            .workflow_jobs
            .values()
            .filter(|run| !run.status.is_terminal())
            .collect::<Vec<_>>();
        runs.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        runs.truncate(crate::protocol::MAX_WORKFLOW_ACTIVITY_RUNS);
        runs.into_iter()
            .map(|run| crate::protocol::WorkflowActivityView {
                id: run.id.clone(),
                parent_thread_id: run.parent_thread_id.clone(),
                status: run.status.as_str().to_string(),
                locked_thread_ids: self.workflow_activity_locked_thread_ids(run),
            })
            .collect()
    }

    /// Full workflow cards, served outside the byte-budgeted snapshot.
    pub(crate) fn workflows_response(
        &self,
        device_id: Option<&str>,
    ) -> crate::protocol::WorkflowsResponse {
        let scope = self.workspace_scope(device_id);
        let in_scope = |parent_thread_id: &str| -> bool {
            match self.thread_cwd(parent_thread_id) {
                Some(cwd) => scope.allows(&cwd),
                None => scope.is_unrestricted(),
            }
        };
        crate::protocol::WorkflowsResponse {
            workflows_revision: self.workflows_revision(),
            workflow_runs: self
                .active_workflow_runs_view()
                .into_iter()
                .filter(|run| in_scope(&run.parent_thread_id))
                .collect(),
        }
    }

    fn workflow_locked_thread_ids(&self, run: &WorkflowRun) -> Vec<String> {
        let mut ids = vec![run.parent_thread_id.clone()];
        ids.extend(run.step_threads.values().cloned());
        ids.extend(
            self.runtimes
                .iter()
                .filter(|(thread_id, runtime)| {
                    runtime.current_cwd == run.cwd
                        && !self.locally_deleted_thread_ids.contains(thread_id.as_str())
                })
                .map(|(thread_id, _)| thread_id.clone()),
        );
        ids.extend(
            self.threads
                .iter()
                .filter(|thread| {
                    thread.cwd == run.cwd
                        && !self.locally_deleted_thread_ids.contains(thread.id.as_str())
                })
                .map(|thread| thread.id.clone()),
        );
        ids.sort();
        ids.dedup();
        ids
    }

    fn workflow_activity_locked_thread_ids(&self, run: &WorkflowRun) -> Vec<String> {
        let all_locked = self.workflow_locked_thread_ids(run);
        let mut prioritized = Vec::new();
        let mut add_if_locked = |candidate: Option<&String>| {
            let Some(candidate) = candidate else {
                return;
            };
            if all_locked.binary_search(candidate).is_ok()
                && !prioritized.iter().any(|existing| existing == candidate)
            {
                prioritized.push(candidate.clone());
            }
        };

        // Exact state for the workflow parent and the currently rendered thread
        // must survive the cap. Background/view-only threads get their exact
        // lock bit from the transcript channel's `thread_state.workflow_locked`.
        add_if_locked(Some(&run.parent_thread_id));
        add_if_locked(self.active_thread_id.as_ref());
        for thread_id in run.step_threads.values() {
            add_if_locked(Some(thread_id));
        }
        drop(add_if_locked);

        for thread_id in all_locked {
            if !prioritized.contains(&thread_id) {
                prioritized.push(thread_id);
            }
            if prioritized.len() >= crate::protocol::MAX_WORKFLOW_ACTIVITY_LOCKED_THREAD_IDS {
                break;
            }
        }
        prioritized.truncate(crate::protocol::MAX_WORKFLOW_ACTIVITY_LOCKED_THREAD_IDS);
        prioritized
    }

    pub(crate) fn ensure_runtime_for_thread(&mut self, thread_id: &str) -> &mut ThreadRuntime {
        if self.active_thread_id.as_deref() == Some(thread_id)
            && !self.runtimes.contains_key(thread_id)
        {
            self.materialize_selected_runtime_from_fields();
        }
        let now = unix_now();
        let summary = self
            .threads
            .iter()
            .find(|thread| thread.id == thread_id)
            .cloned();
        // Draw the revision only when we are actually about to build a runtime, and
        // before the closure borrows `self`.
        let seed_revision = if self.runtimes.contains_key(thread_id) {
            0
        } else {
            self.next_transcript_revision()
        };
        let remembered = self.thread_settings.get(thread_id).cloned();
        self.runtimes
            .entry(thread_id.to_string())
            .or_insert_with(|| {
                let mut runtime = ThreadRuntime::placeholder(thread_id, now, seed_revision);
                if let Some(summary) = summary {
                    runtime.current_status = summary.status.clone();
                    runtime.current_cwd = summary.cwd.clone();
                    runtime.summary = Some(summary);
                }
                // A lazily-materialized runtime carries no live turn (placeholder sets
                // active_turn_id = None), and its status is read-derived — from a
                // `self.threads` summary (which upsert_thread keeps at the raw provider
                // string) or, with no summary, the placeholder's own "active" default.
                // Neither is a liveness signal, so a working value here is a ghost
                // is_working() (mirrors from_sync_data / upsert_thread). Settle it; a
                // live turn/status event re-asserts working afterwards.
                if thread_status_is_working(&runtime.current_status) {
                    runtime.current_status = "idle".to_string();
                }
                // The THREAD's own remembered settings, and only then the session
                // mirror: the mirror is whatever the user last chatted with, so
                // seeding from it runs this thread's next background turn on another
                // session's model — across providers, on a model that cannot resolve.
                let own = |remembered: Option<&String>, session: &str| {
                    remembered
                        .filter(|value| !value.is_empty())
                        .cloned()
                        .unwrap_or_else(|| session.to_string())
                };
                runtime.model = own(remembered.as_ref().map(|s| &s.model), &self.model);
                runtime.approval_policy = own(
                    remembered.as_ref().map(|s| &s.approval_policy),
                    &self.approval_policy,
                );
                runtime.sandbox = own(remembered.as_ref().map(|s| &s.sandbox), &self.sandbox);
                runtime.reasoning_effort = own(
                    remembered.as_ref().map(|s| &s.reasoning_effort),
                    &self.reasoning_effort,
                );
                runtime
            })
    }

    pub(crate) fn sync_selected_runtime_to_fields(&mut self) {
        let Some(runtime) = self.selected_runtime().cloned() else {
            // Park at the clock, not 0. A snapshot reporting 0 for a thread a client
            // tracks at N is rejected as stale — and a rejected snapshot is also the
            // repair the client needed. Every issued revision is <= the clock, so
            // this is the lowest value that is still safe, and it is stable until
            // the next transition.
            self.transcript_revision = self.transcript_clock;
            self.active_turn_id = None;
            self.current_status = "idle".to_string();
            self.current_phase = None;
            self.current_tool = None;
            self.last_progress_at = None;
            self.active_flags.clear();
            self.transcript.clear();
            self.apply_states.clear();
            return;
        };
        self.transcript_revision = runtime.transcript_revision;
        self.active_turn_id = runtime.active_turn_id;
        self.current_status = runtime.current_status;
        self.current_phase = runtime.current_phase;
        self.current_tool = runtime.current_tool;
        self.last_progress_at = runtime.last_progress_at;
        self.active_flags = runtime.active_flags;
        self.current_cwd = runtime.current_cwd;
        self.model = runtime.model;
        self.approval_policy = runtime.approval_policy;
        self.sandbox = runtime.sandbox;
        self.reasoning_effort = runtime.reasoning_effort;
        self.transcript = runtime.transcript;
        self.apply_states = runtime.apply_states;
    }

    pub(crate) fn materialize_selected_runtime_from_fields(&mut self) {
        let Some(thread_id) = self.active_thread_id.clone() else {
            return;
        };
        if self.runtimes.contains_key(&thread_id) {
            return;
        }
        let now = unix_now();
        // Draw from the clock rather than adopting the mirror. The mirror is 0 on a
        // freshly restored relay (and can even hold the OUTGOING thread's value when
        // a provider reassigns `active_thread_id` directly), so adopting it would
        // seed this thread below a revision its client already holds — and a client
        // that far ahead rejects the repairing snapshot too, not just the deltas.
        let seed_revision = self.next_transcript_revision();
        let mut runtime = ThreadRuntime::placeholder(&thread_id, now, seed_revision);
        if let Some(summary) = self
            .threads
            .iter()
            .find(|thread| thread.id == thread_id)
            .cloned()
        {
            runtime.summary = Some(summary.clone());
            runtime.current_cwd = if self.current_cwd.is_empty() {
                summary.cwd
            } else {
                self.current_cwd.clone()
            };
        } else {
            runtime.current_cwd = self.current_cwd.clone();
        }
        runtime.active_turn_id = self.active_turn_id.clone();
        runtime.current_status = self.current_status.clone();
        runtime.current_phase = self.current_phase.clone();
        runtime.current_tool = self.current_tool.clone();
        runtime.last_progress_at = self.last_progress_at;
        runtime.active_flags = self.active_flags.clone();
        runtime.model = self.model.clone();
        runtime.approval_policy = self.approval_policy.clone();
        runtime.sandbox = self.sandbox.clone();
        runtime.reasoning_effort = self.reasoning_effort.clone();
        runtime.transcript = self.transcript.clone();
        // The copied rows carry keys the placeholder's fresh cursors know nothing
        // about; without this the next append reissues an already-published key.
        runtime.reset_order_seq_cursors_from_transcript();
        runtime.apply_states = self.apply_states.clone();
        runtime.pending_approvals = self
            .pending_approvals
            .iter()
            .filter(|(_, pending)| pending.thread_id == thread_id)
            .map(|(key, pending)| (key.clone(), pending.clone()))
            .collect();
        runtime.pending_ask_user_questions = self
            .pending_ask_user_questions
            .iter()
            .filter(|(_, pending)| pending.thread_id == thread_id)
            .map(|(key, pending)| (key.clone(), pending.clone()))
            .collect();
        self.runtimes.insert(thread_id, runtime);
    }

    /// Move the legacy control focus to an already-known runtime without
    /// resuming or re-reading the provider session. Viewing is client-local;
    /// this is used only after a targeted write has successfully started.
    pub(crate) fn focus_thread_runtime(&mut self, thread_id: &str, device_id: &str) {
        self.materialize_selected_runtime_from_fields();
        self.ensure_runtime_for_thread(thread_id);
        self.active_thread_id = Some(thread_id.to_string());
        self.assign_active_controller(device_id, unix_now());
        self.sync_selected_runtime_to_fields();
    }

    /// Live per-thread activity for the activity badges: the active thread (if
    /// it has an in-flight turn or progress phase) plus every backgrounded
    /// thread that still has a turn in flight. This is the only place the
    /// snapshot describes threads other than the active one.
    fn thread_activity_view(&self) -> Vec<ThreadActivityView> {
        let mut activity = Vec::new();
        for (thread_id, runtime) in &self.runtimes {
            if !runtime.is_working() {
                continue;
            }
            // A locally-deleted thread whose runtime was resurrected by a stray late
            // event must not show up as a working/ghost thread.
            if self.locally_deleted_thread_ids.contains(thread_id) {
                continue;
            }
            activity.push(ThreadActivityView {
                thread_id: thread_id.clone(),
                phase: runtime.current_phase.clone(),
                tool: runtime.current_tool.clone(),
            });
        }
        activity
    }

    fn device_views(
        &self,
        now: u64,
    ) -> (
        Vec<crate::protocol::DeviceRecordView>,
        Vec<crate::protocol::PairedDeviceView>,
        Vec<crate::protocol::PendingPairingRequestView>,
    ) {
        let live_requests = self
            .pending_pairing_requests
            .values()
            .filter(|request| request.expires_at > now);
        let mut device_records = self.device_records.clone();
        // A re-pair of a live device must not take it off the list where it is revoked.
        for request in live_requests
            .clone()
            .filter(|request| !self.paired_devices.contains_key(&request.device_id))
        {
            device_records.insert(
                request.device_id.clone(),
                DeviceRecord {
                    device_id: request.device_id.clone(),
                    label: request.label.clone(),
                    lifecycle_state: crate::protocol::DeviceLifecycleState::Pending,
                    created_at: request.requested_at,
                    state_changed_at: request.requested_at,
                    last_seen_at: None,
                    last_peer_id: Some(request.broker_peer_id.clone()),
                    device_verify_key: request.device_verify_key.clone(),
                    broker_join_ticket_expires_at: None,
                    path_scope: request.path_scope.clone(),
                    broker_revoke_pending: false,
                },
            );
        }
        let mut device_records = device_records
            .values()
            .cloned()
            .map(|record| {
                let mut view = record.to_view();
                self.fill_pairing_broker(&mut view);
                view
            })
            .collect::<Vec<_>>();
        device_records.sort_by(|left, right| {
            device_state_sort_key(left.lifecycle_state)
                .cmp(&device_state_sort_key(right.lifecycle_state))
                .then_with(|| left.label.cmp(&right.label))
                .then_with(|| left.device_id.cmp(&right.device_id))
        });
        let mut paired_devices = self
            .paired_devices
            .values()
            .cloned()
            .map(|device| device.to_view())
            .collect::<Vec<_>>();
        paired_devices.sort_by(|left, right| left.label.cmp(&right.label));
        let mut pending_pairing_requests = live_requests
            .cloned()
            .map(|request| request.to_view())
            .collect::<Vec<_>>();
        pending_pairing_requests.sort_by(|left, right| left.requested_at.cmp(&right.requested_at));
        (device_records, paired_devices, pending_pairing_requests)
    }

    fn fill_pairing_broker(&self, view: &mut crate::protocol::DeviceRecordView) {
        let pairing = match view.lifecycle_state {
            // A phone still waiting can only have come through the broker the relay is on.
            crate::protocol::DeviceLifecycleState::Pending => self.current_pairing_broker.as_ref(),
            _ => self
                .paired_devices
                .get(&view.device_id)
                .and_then(|device| device.pairing_broker.as_ref()),
        };
        view.pairing_broker_url = pairing.map(|pairing| pairing.broker_url.clone());
        view.pairing_broker_current =
            pairing.is_some() && pairing == self.current_pairing_broker.as_ref();
    }

    fn devices_revision_for(
        device_records: &[crate::protocol::DeviceRecordView],
        paired_devices: &[crate::protocol::PairedDeviceView],
        pending_pairing_requests: &[crate::protocol::PendingPairingRequestView],
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        device_records.hash(&mut hasher);
        paired_devices.hash(&mut hasher);
        pending_pairing_requests.hash(&mut hasher);
        hasher.finish()
    }

    pub(crate) fn devices_response(&self) -> crate::protocol::DevicesResponse {
        let (device_records, paired_devices, pending_pairing_requests) =
            self.device_views(unix_now());
        let devices_revision =
            Self::devices_revision_for(&device_records, &paired_devices, &pending_pairing_requests);
        crate::protocol::DevicesResponse {
            devices_revision,
            device_records,
            paired_devices,
            pending_pairing_requests,
        }
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        let devices_revision = {
            let (records, paired, pending) = self.device_views(unix_now());
            Self::devices_revision_for(&records, &paired, &pending)
        };
        let (review_activity_total, review_blocked) = self.review_activity_summary();
        let selected = self.selected_runtime();
        // The mirror, NOT the live clock. This value is a client-side cache key, so
        // it may only move when the transcript it describes moves; reading the clock
        // here would churn it on every poll as unrelated background threads stream.
        // The mirror is kept at or above the high-water mark by the transitions that
        // would otherwise leave it at 0 (see `sync_selected_runtime_to_fields`,
        // `clear_active_session`, `apply_persisted`).
        let transcript_revision = selected
            .map(|runtime| runtime.transcript_revision)
            .unwrap_or(self.transcript_revision);
        let active_turn_id = selected
            .filter(|runtime| runtime.has_live_turn())
            .and_then(|runtime| runtime.active_turn_id.clone())
            .or_else(|| {
                selected
                    .is_none()
                    .then(|| self.active_turn_id.clone())
                    .flatten()
            });
        let current_status = selected
            .map(|runtime| {
                if runtime.liveness_timed_out {
                    "idle".to_string()
                } else {
                    runtime.current_status.clone()
                }
            })
            .unwrap_or_else(|| self.current_status.clone());
        let current_phase = selected
            .and_then(|runtime| runtime.current_phase.clone())
            .or_else(|| self.current_phase.clone());
        let current_tool = selected
            .and_then(|runtime| runtime.current_tool.clone())
            .or_else(|| self.current_tool.clone());
        let last_progress_at = selected
            .and_then(|runtime| runtime.last_progress_at)
            .or(self.last_progress_at);
        let active_flags = selected
            .map(|runtime| runtime.active_flags.clone())
            .unwrap_or_else(|| self.active_flags.clone());
        let current_cwd = selected
            .map(|runtime| runtime.current_cwd.clone())
            .unwrap_or_else(|| self.current_cwd.clone());
        // A field read, never a `stat`: see `ThreadRuntime::workspace_missing`. This
        // function runs under the relay lock on every notify, and a blocking filesystem
        // call here would stall every session rather than one banner.
        let workspace_missing = selected.and_then(|runtime| runtime.workspace_missing.clone());
        let model = selected
            .map(|runtime| runtime.model.clone())
            .unwrap_or_else(|| self.model.clone());
        let approval_policy = selected
            .map(|runtime| runtime.approval_policy.clone())
            .unwrap_or_else(|| self.approval_policy.clone());
        let sandbox = selected
            .map(|runtime| runtime.sandbox.clone())
            .unwrap_or_else(|| self.sandbox.clone());
        let reasoning_effort = selected
            .map(|runtime| runtime.reasoning_effort.clone())
            .unwrap_or_else(|| self.reasoning_effort.clone());
        let marks = self
            .active_thread_id
            .as_deref()
            .map(|thread_id| self.thread_injections(thread_id, InjectionReader::Everyone))
            .unwrap_or_default();
        let mut transcript = selected
            .map(|runtime| runtime.client_transcript_views(&marks))
            .unwrap_or_else(|| {
                self.transcript
                    .iter()
                    .map(|record| {
                        let mut view = record.to_view();
                        runtime::overlay_apply_state(record, &mut view, &self.apply_states);
                        marks.apply(&self.transcript, record, &mut view);
                        view
                    })
                    .collect()
            });
        // Snapshots carry only a file-change summary; the full diffs ride the
        // entry-detail fetch so a large diff can't bloat the size-bounded
        // snapshot. The authoritative read/detail paths keep full diffs.
        crate::protocol::strip_file_change_diffs_for_snapshot(&mut transcript);

        SessionSnapshot {
            transcript_generation: self.transcript_generation.clone(),
            provider_fork_capabilities: self.provider_fork_capabilities.clone(),
            provider_archive_capabilities: self.provider_archive_capabilities.clone(),
            relay_resolves_fork_points: true,
            provider_status: self.provider_status_view(),
            revision: self.revision,
            transcript_revision,
            server_time: unix_now(),
            provider: self.provider_name.clone(),
            native_terminal_providers: crate::terminal::supported_providers(),
            service_ready: true,
            provider_connected: self.provider_connected,
            broker_connected: self.broker_connected,
            broker_channel_id: self.broker_channel_id.clone(),
            broker_peer_id: self.broker_peer_id.clone(),
            security_mode: self.security.mode(),
            e2ee_enabled: self.security.e2ee_enabled(),
            broker_can_read_content: self.security.broker_can_read_content(),
            audit_enabled: self.security.audit_enabled(),
            beta_features_enabled: self.beta_features_enabled,
            active_thread_id: self.active_thread_id.clone(),
            active_thread_task_reviewer: self
                .active_thread_id
                .as_deref()
                .is_some_and(|id| self.is_task_reviewer_thread(id)),
            active_controller_device_id: self.active_controller_device_id.clone(),
            active_controller_last_seen_at: self.active_controller_last_seen_at,
            controller_lease_expires_at: self.controller_lease_expires_at(),
            controller_lease_seconds: CONTROLLER_LEASE_SECS,
            active_turn_id,
            current_status,
            current_phase,
            current_tool,
            last_progress_at,
            active_flags,
            thread_activity: self.thread_activity_view(),
            current_cwd,
            thread_workspace_cwd: self.active_thread_id.as_deref().and_then(|id| {
                let remembered = self.thread_workspace(id);
                remembered.pinned.or(remembered.proven)
            }),
            workspace_missing,
            model,
            available_models: self.available_models.clone(),
            approval_policy,
            sandbox,
            reasoning_effort,
            allowed_roots: self.allowed_roots.clone(),
            device_records: Vec::new(),
            paired_devices: Vec::new(),
            pending_pairing_requests: Vec::new(),
            devices_revision,
            pending_approvals: self
                .pending_approvals
                .values()
                .cloned()
                .map(|approval| approval.to_view())
                .collect(),
            pending_ask_user_questions: {
                let mut pending = self
                    .pending_ask_user_questions
                    .values()
                    .cloned()
                    .collect::<Vec<_>>();
                // Stable ordering keeps the UI from reshuffling cards as
                // unrelated state updates trigger snapshot recomputations.
                pending.sort_by(|a, b| {
                    a.requested_at
                        .cmp(&b.requested_at)
                        .then_with(|| a.arrival_seq.cmp(&b.arrival_seq))
                        .then_with(|| a.request_id.cmp(&b.request_id))
                });
                pending
                    .into_iter()
                    .map(|question| {
                        let row_id = self
                            .ask_user_transcript_row_id(&question.thread_id, &question.tool_use_id);
                        question.to_view().with_transcript_row(row_id)
                    })
                    .collect::<Vec<_>>()
            },
            transcript_truncated: false,
            transcript,
            logs: self.logs.clone(),
            active_review_jobs: Vec::new(),
            reviewer_threads: Vec::new(),
            review_activity: self.review_activity_view(),
            review_activity_total,
            review_blocked,
            reviews_revision: self.reviews_revision(),
            active_workflow_runs: Vec::new(),
            workflow_activity: self.workflow_activity_view(),
            workflows_revision: self.workflows_revision(),
            push_vapid_public_key: self.push_vapid_public_key.clone(),
            push_apns_available: self.push_apns_available,
            projects_revision: self.projects_revision,
            threads_revision: self.threads_revision,
            thread_workspaces_revision: self.thread_workspaces_revision,
            teams_revision: self.teams_revision(),
            orchestrator_thread_id: self.orchestrator_thread_id.clone(),
            orchestrator_proposals_revision: self.orchestrator_proposals_revision(),
        }
    }

    #[allow(dead_code)]
    pub fn activate_thread(
        &mut self,
        thread: ThreadSummaryView,
        cwd: &str,
        model: &str,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        device_id: &str,
    ) {
        let now = unix_now();
        let thread_id = thread.id.clone();
        self.materialize_selected_runtime_from_fields();
        self.assign_active_controller(device_id, now);
        self.active_thread_id = Some(thread_id.clone());
        let transcript_revision = self.next_transcript_revision();
        self.runtimes.insert(
            thread_id.clone(),
            ThreadRuntime::new(
                thread.clone(),
                cwd,
                model,
                approval_policy,
                sandbox,
                effort,
                now,
                transcript_revision,
            ),
        );
        self.remember_thread_settings(&thread_id, approval_policy, sandbox, effort, model);
        self.sync_selected_runtime_to_fields();
        self.upsert_thread(thread);
    }

    pub(crate) fn activate_started_thread(
        &mut self,
        mut thread: ThreadSummaryView,
        cwd: &str,
        model: &str,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        device_id: &str,
    ) {
        let now = unix_now();
        let thread_id = thread.id.clone();
        self.materialize_selected_runtime_from_fields();
        self.assign_active_controller(device_id, now);
        self.active_thread_id = Some(thread_id.clone());
        if let Some(runtime) = self.runtimes.get_mut(&thread_id) {
            // Provider events can race the start response and create this runtime
            // before start_session activates it. Keep their transcript and turn
            // lifecycle instead of replacing a completed turn with fresh active state.
            thread.status = runtime.current_status.clone();
            runtime.summary = Some(thread.clone());
            runtime.current_cwd = cwd.to_string();
            runtime.model = model.to_string();
            runtime.approval_policy = approval_policy.to_string();
            runtime.sandbox = sandbox.to_string();
            runtime.reasoning_effort = effort.to_string();
            runtime.touch(now);
        } else {
            let transcript_revision = self.next_transcript_revision();
            self.runtimes.insert(
                thread_id.clone(),
                ThreadRuntime::new(
                    thread.clone(),
                    cwd,
                    model,
                    approval_policy,
                    sandbox,
                    effort,
                    now,
                    transcript_revision,
                ),
            );
        }
        self.remember_thread_settings(&thread_id, approval_policy, sandbox, effort, model);
        self.sync_selected_runtime_to_fields();
        self.upsert_thread(thread);
    }

    /// Register a thread as a BACKGROUND runtime without touching the active
    /// thread, controller, provider, or model. Used to spin up a reviewer thread
    /// that runs concurrently with (and never disturbs) the user's active
    /// conversation. The thread summary is added to `relay.threads` so
    /// `find_thread_provider` can route to it; the subsequent reviewer identity
    /// registration decides whether it is a hidden foreground-review child or a
    /// visible task-team Session.
    pub fn register_background_thread(
        &mut self,
        thread: ThreadSummaryView,
        cwd: &str,
        model: &str,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
    ) {
        let now = unix_now();
        let thread_id = thread.id.clone();
        let transcript_revision = self.next_transcript_revision();
        self.runtimes.insert(
            thread_id.clone(),
            ThreadRuntime::new(
                thread.clone(),
                cwd,
                model,
                approval_policy,
                sandbox,
                effort,
                now,
                transcript_revision,
            ),
        );
        self.remember_thread_settings(&thread_id, approval_policy, sandbox, effort, model);
        self.upsert_thread(thread);
    }

    /// Re-attach a BACKGROUND runtime for an existing thread from freshly-read
    /// provider data, WITHOUT touching the active thread/controller. Used to revive
    /// a reused reviewer thread that lost its runtime (e.g. after a relay restart):
    /// the orchestrator needs a runtime so `wait_for_thread_idle_outcome` can
    /// observe the re-review turn and the read-back can bind to a *fresh* assistant
    /// message instead of replaying the thread's prior review. No-op if a runtime
    /// already exists. The hydrated transcript supplies the read-back baseline.
    pub(crate) fn hydrate_background_runtime(
        &mut self,
        data: ThreadSyncData,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        model: &str,
    ) {
        self.hydrate_background_runtime_inner(
            data,
            approval_policy,
            sandbox,
            effort,
            model,
            true,
            None,
        );
    }

    /// Same, for a cold page read that may have LOST the hydration race: if a
    /// live event built the runtime while the provider read was in flight, the
    /// fetched history is merged into it under `read_started_at_revision`
    /// instead of being dropped.
    pub(crate) fn hydrate_background_runtime_after_read_start(
        &mut self,
        data: ThreadSyncData,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        model: &str,
        remember_settings: bool,
        read_started_at_revision: u64,
    ) {
        self.hydrate_background_runtime_inner(
            data,
            approval_policy,
            sandbox,
            effort,
            model,
            remember_settings,
            Some(read_started_at_revision),
        );
    }

    pub(crate) fn hydrate_background_runtime_without_remembering_settings(
        &mut self,
        data: ThreadSyncData,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        model: &str,
    ) {
        self.hydrate_background_runtime_inner(
            data,
            approval_policy,
            sandbox,
            effort,
            model,
            false,
            None,
        );
    }

    fn hydrate_background_runtime_inner(
        &mut self,
        data: ThreadSyncData,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        model: &str,
        remember_settings: bool,
        read_started_at_revision: Option<u64>,
    ) {
        let thread_id = data.thread.id.clone();
        if self.runtimes.contains_key(&thread_id) {
            // A live event built this runtime while the provider read was in
            // flight. The page we just fetched is still real history — dropping
            // it here while the caller goes on to record its cursor claims the
            // runtime covers history it never absorbed. Merge instead, under the
            // read-start boundary, so rows born during the read keep their place.
            let Some(read_started_at_revision) = read_started_at_revision else {
                return;
            };
            let transcript_revision = self.next_transcript_revision();
            let fresh = ThreadRuntime::from_sync_data(
                data.clone(),
                approval_policy,
                sandbox,
                effort,
                model,
                unix_now(),
                transcript_revision,
            );
            if let Some(existing) = self.runtimes.get_mut(&thread_id) {
                if existing.merge_fresh_history_after_read_start(fresh, read_started_at_revision) {
                    existing.transcript_revision = transcript_revision;
                }
            }
            if remember_settings {
                self.remember_thread_settings(&thread_id, approval_policy, sandbox, effort, model);
            }
            self.sync_selected_runtime_to_fields();
            self.upsert_thread(data.thread);
            return;
        }
        let now = unix_now();
        let transcript_revision = self.next_transcript_revision();
        let runtime = ThreadRuntime::from_sync_data(
            data.clone(),
            approval_policy,
            sandbox,
            effort,
            model,
            now,
            transcript_revision,
        );
        self.runtimes.insert(thread_id.clone(), runtime);
        if remember_settings {
            self.remember_thread_settings(&thread_id, approval_policy, sandbox, effort, model);
        }
        self.upsert_thread(data.thread);
    }

    pub fn set_available_models(&mut self, models: Vec<ModelOptionView>) {
        // Never heal onto a flagship just because nothing was marked.
        let preferred = models
            .iter()
            .find(|model| model.is_default)
            .or_else(|| {
                models.iter().find(|model| {
                    !model.hidden
                        && crate::model_policy::flagship_in(&model.model, &models).is_none()
                })
            })
            .cloned();
        self.available_models = models;

        let current_model_known = self
            .available_models
            .iter()
            .any(|option| option.model == self.model);

        if let Some(default_model) = preferred {
            if self.model == DEFAULT_MODEL || !current_model_known {
                self.model = default_model.model.clone();
            }

            // Only resolve the effort when it is the unset sentinel. A
            // deliberately chosen effort (e.g. Claude "max") must survive a
            // catalog (re)load — otherwise switching/resuming, or a startup
            // refresh, silently rewrites the user's choice to the model
            // default. The send/resume paths handle the rare case where the
            // chosen effort isn't valid for the active model.
            if self.reasoning_effort == DEFAULT_EFFORT {
                self.reasoning_effort = default_model.default_reasoning_effort;
            }
        }
        // Push the resolved model/effort down to the active thread — but ONLY if
        // that thread belongs to the provider this catalog describes.
        //
        // `start_session` loads the NEW provider's catalog and calls this while
        // `active_thread_id` still points at the OUTGOING provider's thread
        // (`activate_started_thread` runs after). Unguarded, starting a codex
        // session therefore stamps codex's default model onto the Claude thread
        // the user just left; switching back to it then shows — and sends — a
        // codex model id on a Claude thread. A model id is only meaningful to
        // the provider that published it.
        //
        // An unknown provider on either side keeps the old unconditional
        // behaviour, so a thread whose summary hasn't been stamped yet (e.g.
        // codex's empty-provider refreshes) still gets synced.
        let catalog_provider = self
            .available_models
            .iter()
            .map(|option| option.provider.clone())
            .find(|provider| !provider.is_empty());
        if let Some(thread_id) = self.active_thread_id.clone() {
            let model = self.model.clone();
            let effort = self.reasoning_effort.clone();
            if let Some(runtime) = self.runtimes.get_mut(&thread_id) {
                let runtime_provider = runtime
                    .summary
                    .as_ref()
                    .map(|summary| summary.provider.clone())
                    .filter(|provider| !provider.is_empty());
                let crosses_providers = matches!(
                    (&catalog_provider, &runtime_provider),
                    (Some(catalog), Some(thread)) if catalog != thread
                );
                if !crosses_providers {
                    runtime.model = model;
                    runtime.reasoning_effort = effort;
                }
            }
        }
    }

    pub fn load_thread_data(
        &mut self,
        data: ThreadSyncData,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        model: &str,
        device_id: &str,
    ) {
        self.load_thread_data_inner(
            data,
            approval_policy,
            sandbox,
            effort,
            model,
            device_id,
            None,
        );
    }

    pub(crate) fn load_thread_data_after_read_start(
        &mut self,
        data: ThreadSyncData,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        model: &str,
        device_id: &str,
        read_started_at_revision: u64,
    ) {
        self.load_thread_data_inner(
            data,
            approval_policy,
            sandbox,
            effort,
            model,
            device_id,
            Some(read_started_at_revision),
        );
    }

    fn load_thread_data_inner(
        &mut self,
        data: ThreadSyncData,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        model: &str,
        device_id: &str,
        read_started_at_revision: Option<u64>,
    ) {
        let now = unix_now();
        let thread_id = data.thread.id.clone();
        let model_for_runtime = if model.is_empty() {
            self.model.clone()
        } else {
            model.to_string()
        };
        self.materialize_selected_runtime_from_fields();
        self.assign_active_controller(device_id, now);
        self.active_thread_id = Some(thread_id.clone());
        let transcript_revision = self.next_transcript_revision();
        let runtime = ThreadRuntime::from_sync_data(
            data.clone(),
            approval_policy,
            sandbox,
            effort,
            &model_for_runtime,
            now,
            transcript_revision,
        );
        // A re-read rebuilds this thread's transcript. Whether it merges into a live
        // runtime or replaces a dropped one, the revision must move FORWARD: a client
        // that sees it advance repairs the gap, whereas one that sees it rewind
        // silently discards every delta until the counter climbs back.
        let changed = match self.runtimes.get_mut(&thread_id) {
            Some(existing) => match read_started_at_revision {
                Some(read_started_at_revision) => {
                    existing.merge_fresh_history_after_read_start(runtime, read_started_at_revision)
                }
                None => existing.merge_fresh_history(runtime),
            },
            None => {
                self.runtimes.insert(thread_id.clone(), runtime);
                false
            }
        };
        if changed {
            if let Some(existing) = self.runtimes.get_mut(&thread_id) {
                existing.transcript_revision = transcript_revision;
            }
        }
        self.remember_thread_settings(
            &thread_id,
            approval_policy,
            sandbox,
            effort,
            &model_for_runtime,
        );
        self.sync_selected_runtime_to_fields();
        self.upsert_thread(data.thread);
    }

    pub(super) fn restore_thread_data(
        &mut self,
        data: ThreadSyncData,
        persisted: &PersistedRelayState,
    ) {
        let now = unix_now();
        let thread_id = data.thread.id.clone();
        self.active_thread_id = Some(thread_id.clone());
        self.active_controller_device_id = persisted.active_controller_device_id.clone();
        self.active_controller_last_seen_at = persisted.active_controller_last_seen_at;
        let settings = persisted.settings_for_thread(&data.thread.id);
        let model = if settings.model.is_empty() {
            persisted.model.clone()
        } else {
            settings.model.clone()
        };
        // Resume the clock before drawing from it — this function restores the clock
        // itself further down, and allocating first would seed the restored thread
        // from a clock that has not yet caught up to its high-water mark.
        self.transcript_clock = self.transcript_clock.max(persisted.transcript_clock);
        let transcript_revision = self.next_transcript_revision();
        let runtime = ThreadRuntime::from_sync_data(
            data.clone(),
            &settings.approval_policy,
            &settings.sandbox,
            &settings.reasoning_effort,
            &model,
            now,
            transcript_revision,
        );
        self.runtimes.insert(thread_id.clone(), runtime);
        self.thread_settings = persisted.thread_settings.clone();
        let mut materialized = settings;
        if materialized.model.is_empty() {
            materialized.model = model;
        }
        self.thread_settings
            .entry(data.thread.id.clone())
            .or_insert(materialized);
        self.thread_forked_from = persisted.thread_forked_from.clone();
        self.thread_workspace = persisted.thread_workspace.clone();
        self.thread_last_turn_base_sha = persisted.thread_last_turn_base_sha.clone();
        self.thread_last_turn_base_cwd = persisted.thread_last_turn_base_cwd.clone();
        self.projects = persisted.projects.clone();
        self.thread_project_id = persisted.thread_project_id.clone();
        self.thread_custom_name = persisted.thread_custom_name.clone();
        self.thread_flagged = persisted.thread_flagged.clone();
        self.thread_terminal = persisted.thread_terminal.clone();
        self.projects_revision = persisted.projects_revision;
        // Normalize: a state file written before `projects_revision` existed restores
        // it as 0 while carrying projects; a fresh client (also 0) would then never
        // fetch them. Advertise a nonzero revision whenever project data is present.
        if self.projects_revision == 0
            && (!self.projects.is_empty() || !self.thread_project_id.is_empty())
        {
            self.projects_revision = 1;
        }
        // Resume the shared transcript clock at its high-water mark. `max` rather than
        // assignment so a restore can only ever move it forward — restoring twice, or
        // restoring an older state file over a clock that has already issued
        // revisions, must not hand the same number out again.
        self.transcript_clock = self.transcript_clock.max(persisted.transcript_clock);
        // The restored active thread has no runtime yet, so the snapshot falls back
        // to the mirror. Start it at the high-water mark rather than 0, or the first
        // snapshot after a restart is below what a surviving client holds.
        self.transcript_revision = self.transcript_clock;
        self.allowed_roots = persisted.allowed_roots.clone();
        self.usage_budget = crate::usage::budget::BudgetSettings {
            daily_cap: persisted.usage_daily_cap,
            policy: crate::usage::budget::BudgetPolicy::parse(&persisted.usage_budget_policy),
        };
        self.trusted_workspaces = persisted.trusted_workspaces.clone();
        self.allowed_roots_trust_migrated = persisted.allowed_roots_trust_migrated;
        // Ordered after the two assignments above: it reads one and writes the other.
        self.migrate_allowed_roots_into_trust();
        self.device_records = persisted.device_records.clone();
        self.paired_devices = persisted.paired_devices.clone();
        self.push_subscriptions = persisted.push_subscriptions.clone();
        self.apns_tokens = persisted.apns_tokens.clone();
        self.prune_orphaned_push_subscriptions();
        // Durable reviewer-thread identity + completed (terminal) review-job cards
        // survive restart. The writer only persists terminal jobs, and we re-apply the
        // same filter here (defense-in-depth): a non-terminal job from a corrupt or
        // future-build snapshot must never be restored, or it would re-lock its parent
        // with no orchestrator left to release it.
        self.reviewer_threads = persisted.reviewer_threads.clone();
        self.review_jobs = persisted
            .review_jobs
            .iter()
            .filter(|(_, job)| job.status.is_terminal())
            .map(|(id, job)| (id.clone(), job.clone()))
            .collect();
        // Kept across a restart rather than dropped: one whose peer exists stays live for
        // the sweep to settle from that peer's transcript, and only one that never got a
        // peer is settled here.
        self.asks = Self::restored_asks(&persisted.asks);
        self.resync_delegate_marks();
        self.handovers = Self::restored_handovers(&persisted.handovers);
        // A goal survives, but never running: whatever was driving it died with
        // the process, and picking the work back up unasked — minutes or days
        // later — is its own surprise.
        self.goals = persisted
            .goals
            .iter()
            .map(|(thread_id, goal)| {
                let mut goal = goal.clone();
                if goal.status.is_driving() {
                    goal.status = GoalStatus::Interrupted;
                }
                // Whatever turn was outstanding died with the process, so nothing
                // may report against it.
                goal.close_dispatch_on_restore();
                (thread_id.clone(), goal)
            })
            .collect();
        // Workflow runs persist NON-terminal too; reconcile any stranded run to the
        // terminal `Interrupted` here — no orchestrator survives a restart (see
        // workflow.rs / `restored_workflow_jobs`).
        self.workflow_jobs = Self::restored_workflow_jobs(&persisted.workflow_jobs);
        // Team runs persist non-terminal too, and `Paused` survives verbatim —
        // see `restored_team_runs` for why that one is not reconciled.
        self.team_runs = Self::restored_team_runs(&persisted.team_runs);
        self.migrate_task_reviewer_navigation_visibility();
        self.orchestrator_thread_id = persisted
            .orchestrator_thread_id
            .clone()
            .filter(|id| self.session_is_materialized(id));
        self.orchestrator_device_id = persisted.orchestrator_device_id.clone();
        self.orchestrator_system_prompt = persisted.orchestrator_system_prompt.clone();
        self.orchestrator_system_prompt_version = persisted.orchestrator_system_prompt_version;
        self.orchestrator_proposals = persisted.orchestrator_proposals.clone();
        self.recompute_reviewer_thread_seq();
        self.online_surface_peer_ids.clear();
        self.surface_leases.clear();
        self.online_surface_peer_devices.clear();
        self.backfill_device_records_from_paired_devices();
        self.pending_pairings.clear();
        self.pending_pairing_requests.clear();
        self.claimed_pairing_requests.clear();
        self.retired_pairings.clear();
        self.completed_pairings.clear();
        self.pending_claim_challenges.clear();
        self.pending_broker_messages.clear();
        self.pending_approvals.clear();
        self.pending_ask_user_questions.clear();
        self.recent_remote_actions.clear();
        self.remote_requests.clear();
        self.locally_deleted_thread_ids.clear();
        self.sync_selected_runtime_to_fields();
        self.upsert_thread(data.thread);
    }

    pub fn upsert_thread(&mut self, mut thread: ThreadSummaryView) {
        if self.locally_deleted_thread_ids.contains(&thread.id) {
            return;
        }
        if !thread.cwd.is_empty() {
            let workspace = self.thread_workspace.entry(thread.id.clone()).or_default();
            if !workspace
                .history
                .as_ref()
                .is_some_and(|history| history.matches(&thread.cwd))
            {
                workspace.history = Some(super::workspace_scope::ThreadHistoryWorkspace::capture(
                    &thread.cwd,
                ));
            }
        }
        // A user-renamed session keeps its title through every provider event. This is
        // the live-event funnel (a turn finishing re-derives Claude's summary), so
        // without the override here a rename would visibly revert mid-conversation
        // even though the persisted map still held it.
        self.apply_custom_thread_name(&mut thread);
        self.apply_thread_flag(&mut thread);
        if let Some(existing) = self
            .threads
            .iter()
            .find(|existing| existing.id == thread.id)
        {
            if thread.name.is_none() {
                thread.name = existing.name.clone();
            }
            if thread.preview.is_empty() {
                thread.preview = existing.preview.clone();
            }
            if thread.cwd.is_empty() {
                thread.cwd = existing.cwd.clone();
            }
            if thread.source.is_empty() {
                thread.source = existing.source.clone();
            }
            if thread.model_provider.is_empty() {
                thread.model_provider = existing.model_provider.clone();
            }
        }
        // Codex thread summaries carry an empty `provider` key (see codex.rs
        // `parse_thread_summary`). Routing a BACKGROUND thread relies on that key —
        // a reviewer thread is never the active thread, so the active-provider
        // fallback in `find_thread_provider` can't save it. We stamp the provider
        // when a reviewer thread is registered, but the provider's own event stream
        // later upserts the same thread with an empty provider, which would clobber
        // the stamp and make the reviewer unroutable mid-review ("thread '…' was not
        // found on any provider"). Preserve a previously-known provider whenever the
        // incoming summary doesn't carry one. (A thread never changes providers, so
        // this can only ever restore the correct value.)
        if thread.provider.is_empty() {
            if let Some(known) = self
                .runtimes
                .get(&thread.id)
                .and_then(|runtime| runtime.summary.as_ref())
                .map(|summary| summary.provider.clone())
                .filter(|provider| !provider.is_empty())
                .or_else(|| {
                    self.threads
                        .iter()
                        .find(|existing| existing.id == thread.id)
                        .map(|existing| existing.provider.clone())
                        .filter(|provider| !provider.is_empty())
                })
            {
                thread.provider = known;
            }
        }
        if let Some(runtime) = self.runtimes.get_mut(&thread.id) {
            runtime.summary = Some(thread.clone());
            // A thread summary (a provider list/read row) is NOT a liveness signal —
            // only live turn/status events are. A summary that reports a working status
            // for a thread with no live turn must not overwrite the runtime into
            // "working": that is the read-status ghost (Codex's read/list surfaces a
            // stale `status.type`; the same status from_sync_data just settled would be
            // resurrected here, e.g. via restore_thread_data's closing upsert). Keep a
            // working status only when a turn is actually in flight; otherwise settle to
            // idle. A settled string (idle/viewing/completed/unknown) applies verbatim.
            // The display row in `self.threads` below keeps the raw status; list working
            // badges read `runtime.is_working()`, not the summary string.
            runtime.current_status =
                if runtime.active_turn_id.is_some() || !thread_status_is_working(&thread.status) {
                    thread.status.clone()
                } else {
                    "idle".to_string()
                };
            if runtime.current_cwd.is_empty() {
                runtime.current_cwd = thread.cwd.clone();
            }
        }
        if let Some(existing) = self.threads.iter_mut().find(|item| item.id == thread.id) {
            *existing = thread;
        } else {
            self.threads.insert(0, thread);
        }
    }

    /// Record genuine activity for a thread (user send, agent output, tool /
    /// file-change entry). Always advances to now — real activity is, by
    /// definition, the most recent thing to happen to the thread.
    pub(super) fn touch_thread_last_activity(&mut self, thread_id: &str) {
        self.thread_last_activity_at
            .insert(thread_id.to_string(), unix_now());
    }

    /// Fold a resume-HONEST activity timestamp into the tracked value, keeping
    /// the most recent. Only call this with a value that a no-prompt resume
    /// can't inflate — i.e. a provider whose `read_thread.updated_at` is the
    /// transcript's last real message time (`read_thread_reports_activity_time`
    /// == true, currently Claude). Because the input is never resume-polluted,
    /// the max is safe (can't reintroduce click-to-top reordering) AND heals
    /// activity the relay never witnessed (e.g. CLI use between views) on open.
    pub(super) fn observe_thread_last_activity(&mut self, thread_id: &str, activity_at: u64) {
        let entry = self
            .thread_last_activity_at
            .entry(thread_id.to_string())
            .or_insert(activity_at);
        *entry = (*entry).max(activity_at);
    }

    /// Seed a thread's activity baseline WITHOUT clobbering an existing value.
    /// Used on resume for providers whose `read_thread.updated_at` may be a
    /// session-file mtime that resume bumps (anything other than Claude). The
    /// or-insert freeze means a polluted mtime is recorded at most once, so
    /// repeated selection can't creep the thread up the list — the same
    /// provider-agnostic safety the non-Claude path had before honest sourcing.
    pub(super) fn seed_thread_last_activity(&mut self, thread_id: &str, updated_at: u64) {
        self.thread_last_activity_at
            .entry(thread_id.to_string())
            .or_insert(updated_at);
    }

    /// Honest sort/display timestamp for a thread: the tracked activity time if
    /// we have one, else the provider-reported `updated_at` (which is only ever
    /// polluted for threads we've resumed, and those are exactly the ones we
    /// have a tracked value for).
    pub(super) fn thread_last_activity_or(&self, thread_id: &str, provider_updated_at: u64) -> u64 {
        self.thread_last_activity_at
            .get(thread_id)
            .copied()
            .unwrap_or(provider_updated_at)
    }

    pub fn thread_settings(&self, thread_id: &str) -> Option<ThreadSessionSettings> {
        self.remembered_thread_settings(thread_id)
            .or_else(|| self.runtimes.get(thread_id).map(ThreadRuntime::settings))
    }

    pub fn remembered_thread_settings(&self, thread_id: &str) -> Option<ThreadSessionSettings> {
        self.thread_settings.get(thread_id).cloned()
    }

    pub fn set_provider_fork_capabilities(
        &mut self,
        capabilities: Vec<crate::protocol::ProviderForkCapabilityView>,
    ) {
        self.provider_fork_capabilities = capabilities;
    }

    pub fn set_provider_archive_capabilities(
        &mut self,
        capabilities: Vec<crate::protocol::ProviderArchiveCapabilityView>,
    ) {
        self.provider_archive_capabilities = capabilities;
    }

    pub fn set_provider_status_base(&mut self, base: Vec<crate::provider::ProviderStatusBase>) {
        self.provider_status_base = base;
    }

    /// An answer that cannot tell (a timed-out or failed CLI) keeps what the last one
    /// knew; dropping a "signed out" would also stop the rechecks for that provider.
    pub fn set_provider_account(
        &mut self,
        provider_key: &str,
        account: crate::provider::account::ProviderAccount,
    ) {
        let merged = match self.provider_accounts.remove(provider_key) {
            Some(previous) if account.signed_in.is_none() => {
                crate::provider::account::ProviderAccount {
                    version: account.version.or(previous.version),
                    signed_in: previous.signed_in,
                    plan: account.plan.or(previous.plan),
                    login_command: account.login_command.or(previous.login_command),
                }
            }
            Some(previous) => crate::provider::account::ProviderAccount {
                version: account.version.or(previous.version),
                ..account
            },
            None => account,
        };
        self.provider_accounts
            .insert(provider_key.to_string(), merged);
    }

    /// Claims the providers last seen signed out; empty if none, or a recheck is already running.
    pub fn begin_signed_out_recheck(&mut self) -> Vec<String> {
        if self.provider_recheck_running {
            return Vec::new();
        }
        let keys: Vec<String> = self
            .provider_accounts
            .iter()
            .filter(|(_, account)| account.signed_in == Some(false))
            .map(|(key, _)| key.clone())
            .collect();
        self.provider_recheck_running = !keys.is_empty();
        keys
    }

    pub fn finish_signed_out_recheck(&mut self) {
        self.provider_recheck_running = false;
    }

    pub fn set_beta_features_enabled(&mut self, enabled: bool) {
        self.beta_features_enabled = enabled;
    }

    pub fn beta_features_enabled(&self) -> bool {
        self.beta_features_enabled
    }

    /// Derive the live per-provider status panel: static spawn outcome folded
    /// with the current connection map. Recomputed on every snapshot so a
    /// disconnect/reconnect streams to clients without any extra plumbing.
    pub(crate) fn provider_status_view(&self) -> Vec<crate::protocol::ProviderStatusView> {
        use crate::protocol::{ProviderStatusKind, ProviderStatusView};
        self.provider_status_base
            .iter()
            .map(|base| {
                let (status, connected, reason) = match &base.spawn_error {
                    // Spawn failed: classify why, and carry the raw reason.
                    Some(reason) => (
                        crate::provider::classify_spawn_error(reason),
                        false,
                        Some(reason.clone()),
                    ),
                    // Spawn succeeded: fold in the live connection signal.
                    None => match self.provider_connections.get(&base.provider_key) {
                        Some(true) => (ProviderStatusKind::Connected, true, None),
                        Some(false) => (ProviderStatusKind::Disconnected, false, None),
                        None => (ProviderStatusKind::Starting, false, None),
                    },
                };
                let account = self.provider_accounts.get(&base.provider_key);
                let signed_in = account.and_then(|account| account.signed_in);
                ProviderStatusView {
                    provider: base.provider_key.clone(),
                    display_name: base.display_name.clone(),
                    status,
                    connected,
                    reason,
                    version: account.and_then(|account| account.version.clone()),
                    signed_in,
                    plan: account.and_then(|account| account.plan.clone()),
                    login_command: account
                        .filter(|_| signed_in == Some(false))
                        .and_then(|account| account.login_command)
                        .map(str::to_string),
                }
            })
            .collect()
    }

    pub fn set_thread_forked_from(&mut self, thread_id: &str, source_thread_id: &str) {
        if thread_id.is_empty() || source_thread_id.is_empty() {
            return;
        }
        self.thread_forked_from
            .insert(thread_id.to_string(), source_thread_id.to_string());
    }

    pub fn thread_forked_from(&self, thread_id: &str) -> Option<String> {
        self.thread_forked_from.get(thread_id).cloned()
    }

    /// Drop a lineage row for a fork that never started. The map is persisted,
    /// so a row pointing at a thread that was created but never given its first
    /// turn would otherwise outlive every restart.
    ///
    /// Notifies on a real removal: the persistence task only saves in response
    /// to a watch-channel change, so a silent in-memory removal would never
    /// reach disk and the stale row would return on the next restart. A no-op
    /// removal stays silent rather than waking every client for nothing.
    pub fn clear_thread_forked_from(&mut self, thread_id: &str) {
        if self.thread_forked_from.remove(thread_id).is_some() {
            self.notify();
        }
    }

    pub fn remember_thread_settings(
        &mut self,
        thread_id: &str,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        model: &str,
    ) {
        self.thread_settings.insert(
            thread_id.to_string(),
            ThreadSessionSettings::new(approval_policy, sandbox, effort, model),
        );
        if let Some(runtime) = self.runtimes.get_mut(thread_id) {
            runtime.approval_policy = approval_policy.to_string();
            runtime.sandbox = sandbox.to_string();
            runtime.reasoning_effort = effort.to_string();
            runtime.model = model.to_string();
        }
    }

    pub fn remember_active_thread_settings(&mut self) {
        let Some(thread_id) = self.active_thread_id.clone() else {
            return;
        };
        let approval_policy = self.approval_policy.clone();
        let sandbox = self.sandbox.clone();
        let reasoning_effort = self.reasoning_effort.clone();
        let model = self.model.clone();
        self.remember_thread_settings(
            &thread_id,
            &approval_policy,
            &sandbox,
            &reasoning_effort,
            &model,
        );
    }

    pub fn can_archive_thread(&self, thread_id: &str) -> Result<bool, String> {
        let is_active = self.active_thread_id.as_deref() == Some(thread_id);
        let running = self
            .runtimes
            .get(thread_id)
            .is_some_and(ThreadRuntime::has_live_turn)
            || (is_active && self.active_thread_has_live_turn());
        if running {
            // No provider name: this is reached by every provider, and naming
            // one tells most users their session is held by an agent they are
            // not running. (The `cannot archive` prefix is load-bearing — the
            // HTTP handler keys the 400-vs-502 split on it.)
            return Err(
                "cannot archive the active session while the agent is still running".to_string(),
            );
        }

        Ok(is_active)
    }

    pub fn can_delete_thread(&self, thread_id: &str) -> Result<bool, String> {
        let is_active = self.active_thread_id.as_deref() == Some(thread_id);
        let running = self
            .runtimes
            .get(thread_id)
            .is_some_and(ThreadRuntime::has_live_turn)
            || (is_active && self.active_thread_has_live_turn());
        if running {
            // Same reasoning as `can_archive_thread` above, and the
            // `cannot permanently delete` prefix is load-bearing the same way.
            return Err(
                "cannot permanently delete the active session while the agent is still running"
                    .to_string(),
            );
        }

        Ok(is_active)
    }

    pub fn remove_thread(&mut self, thread_id: &str) -> bool {
        let before_len = self.threads.len();
        self.threads.retain(|thread| thread.id != thread_id);
        self.thread_settings.remove(thread_id);
        self.thread_last_activity_at.remove(thread_id);
        // Goals persist, so one left behind outlives a permanent delete as the
        // user's own words in session.json — and keeps the driver sweeping a
        // thread that is gone.
        self.goals.remove(thread_id);
        // The user's title goes with the session, on ARCHIVE as well as delete — this is
        // the shared path. The relay has no un-archive, so an override left behind here
        // could never be reached again: it would hold a slot under the persisted cap
        // forever and wait to be inherited by a reused id. It joins the two persisted
        // per-thread maps this function already clears, rather than being a special case.
        self.thread_custom_name.remove(thread_id);
        // Same reasoning again for the follow-up flag: the relay has no un-archive, so
        // a flag left behind here could never be reached again — it would just wait to
        // be inherited by a reused id.
        self.thread_flagged.remove(thread_id);
        self.thread_terminal.remove(thread_id);
        // Same reasoning again for the thread's working tree: another persisted
        // per-thread map, whose entry could otherwise never be reached again and would
        // wait to be inherited by a reused id — pointing a future review at a tree that
        // thread was never in.
        self.thread_workspace.remove(thread_id);
        // Same reasoning for the last-turn review baseline: a deleted session
        // must not leave a base SHA for a future thread with the same id.
        self.thread_last_turn_base_sha.remove(thread_id);
        self.thread_last_turn_base_cwd.remove(thread_id);
        // Same reasoning: a hint left behind would keep an archived/deleted session
        // routable from a stale search result the client still has on screen.
        self.forget_search_routing_hint(thread_id);
        // Both callers (archive and permanent delete) run the provider operation FIRST
        // and only reach here on success, so a failed one leaves the binding intact —
        // and a future thread reusing this id cannot inherit this one's provider.
        self.session_bindings.remove(thread_id);
        self.runtimes.remove(thread_id);
        self.drop_pending_requests_for_thread(thread_id);
        // An outcome is only ever shown on its source thread's composer, so taking that
        // session away takes the only place it could ever be read. Shared by archive and
        // permanent delete, like everything else here.
        self.retire_handovers_for_thread(thread_id);
        // Archive as well as delete: either way nothing can route to it, so a handover
        // link to it would open nothing. The other end's cards keep the mark.
        for mark in self.injections.detach_handover_end(thread_id) {
            self.usage_store.save_handover_mark(&mark);
        }
        for mark in self.injections.detach_fork_source(thread_id) {
            self.usage_store.save_fork_mark(&mark);
        }
        self.threads.len() != before_len
    }

    pub fn mark_thread_deleted(&mut self, thread_id: &str) {
        self.locally_deleted_thread_ids
            .insert(thread_id.to_string());
        // Clear project membership on PERMANENT deletion specifically (not in the
        // shared `remove_thread`, which archive also uses): otherwise the persisted
        // `thread_project_id` keeps a durable orphan entry, and a reused id could
        // silently regain its old project. Bump the Projects revision when membership
        // actually changed so passive clients drop the stale mapping (a reused id
        // would otherwise still render under its former Project).
        if self.thread_project_id.remove(thread_id).is_some() {
            self.bump_projects_revision();
        }
        // Permanent only: an archived session can come back with its cards.
        let orphaned = self.injections.forget_thread(thread_id);
        self.usage_store
            .forget_thread_injections(thread_id, &orphaned);
        // The user's title is cleared by `remove_thread` below, which archive shares —
        // unlike project membership above, it needs no permanent-delete-only placement.
        self.remove_thread(thread_id);
    }

    fn drop_pending_requests_for_thread(&mut self, thread_id: &str) {
        self.pending_approvals
            .retain(|_, pending| pending.thread_id != thread_id);
        self.pending_ask_user_questions
            .retain(|_, pending| pending.thread_id != thread_id);
        if let Some(runtime) = self.runtimes.get_mut(thread_id) {
            runtime.pending_approvals.clear();
            runtime.pending_ask_user_questions.clear();
        }
    }

    /// Backstop: every provider declines a request it cannot attribute before it
    /// gets here, so one without a session is refused rather than parked unseen.
    pub fn add_pending_approval(&mut self, pending: PendingApproval) {
        if pending.thread_id.is_empty() {
            self.push_log(
                "error",
                format!(
                    "Refused approval {}: it has no session id.",
                    pending.request_id
                ),
            );
            return;
        }
        self.ensure_runtime_for_thread(&pending.thread_id)
            .pending_approvals
            .insert(pending.request_id.clone(), pending.clone());
        self.pending_approvals
            .insert(pending.request_id.clone(), pending);
    }

    pub fn remove_pending_approval(&mut self, request_id: &str) -> Option<PendingApproval> {
        let pending = self.pending_approvals.remove(request_id)?;
        if let Some(runtime) = self.runtimes.get_mut(&pending.thread_id) {
            runtime.pending_approvals.remove(request_id);
        }
        Some(pending)
    }

    /// Same backstop as `add_pending_approval`.
    pub fn add_pending_ask_user_question(&mut self, mut pending: PendingAskUserQuestion) {
        if pending.thread_id.is_empty() {
            self.push_log(
                "error",
                format!(
                    "Refused question {}: it has no session id.",
                    pending.request_id
                ),
            );
            return;
        }
        self.next_ask_user_arrival_seq = self.next_ask_user_arrival_seq.saturating_add(1);
        pending.arrival_seq = self.next_ask_user_arrival_seq;
        self.ensure_runtime_for_thread(&pending.thread_id)
            .pending_ask_user_questions
            .insert(pending.request_id.clone(), pending.clone());
        self.pending_ask_user_questions
            .insert(pending.request_id.clone(), pending);
    }

    pub fn remove_pending_ask_user_question(
        &mut self,
        request_id: &str,
    ) -> Option<PendingAskUserQuestion> {
        let pending = self.pending_ask_user_questions.remove(request_id)?;
        if let Some(runtime) = self.runtimes.get_mut(&pending.thread_id) {
            runtime.pending_ask_user_questions.remove(request_id);
        }
        Some(pending)
    }

    /// The session id that owns a provider handle, or `None` if nothing claims it.
    /// Provider-qualified because the same native id may exist under two providers.
    pub(crate) fn session_for_provider_handle(
        &self,
        provider: &str,
        handle: &str,
    ) -> Option<String> {
        self.session_bindings
            .session_for_provider_handle(provider, handle)
            .map(str::to_string)
    }

    /// Translate the thread/session field of ONE arriving provider event.
    ///
    /// The single event-routing seam: every router calls this before it
    /// compares against `active_thread_id`, picks a runtime, or writes any
    /// relay-owned record, so a provider handle never becomes a relay key.
    ///
    /// Caller holds the relay write lock already — resolution has to happen inside
    /// the same critical section as the mutation it addresses, or an adoption and a
    /// concurrent rebind can interleave.
    pub(crate) fn session_for_provider_event(
        &mut self,
        provider: &str,
        handle: Option<&str>,
    ) -> ProviderEventSession {
        let Some(handle) = handle.filter(|handle| !handle.is_empty()) else {
            return ProviderEventSession::Unnamed;
        };
        match self.session_bindings.route_provider_event(provider, handle) {
            ProviderEventTarget::Bound(session_id) | ProviderEventTarget::Adopted(session_id) => {
                ProviderEventSession::Session(session_id)
            }
            ProviderEventTarget::Refused { owner_provider } => {
                // Not `push_log`: this is a should-never-happen on a hot path, and a
                // provider that emits it once emits it per event.
                tracing::warn!(
                    provider,
                    handle,
                    owner_provider,
                    "dropped a provider event whose handle names another provider's session",
                );
                ProviderEventSession::Refused
            }
            // Blank provider key: routing on it would collide every unbound event on
            // the empty key, which is the one mistake worse than dropping.
            ProviderEventTarget::Unroutable => ProviderEventSession::Refused,
        }
    }

    /// Session id -> what to call the provider with. Use this, not
    /// `find_thread_provider`, at every provider boundary.
    pub(crate) fn resolve_session_target(
        &self,
        session_id: &str,
    ) -> Option<ResolvedProviderTarget> {
        self.session_bindings.resolve(session_id)
    }

    /// Canonicalize one public/API id before it is used as a relay-domain key.
    pub(crate) fn canonical_session_id(&self, value: &str) -> Result<String, String> {
        self.session_bindings
            .canonical_session_id(value)
            .map_err(|owners| {
                format!(
                    "provider handle '{value}' is ambiguous between relay sessions: {}",
                    owners.join(", ")
                )
            })
    }

    /// Record the compatibility binding `session_id == provider handle == native id`.
    ///
    /// Re-binding to a different provider is allowed on purpose: restore seeds the
    /// PERSISTED provider and then corrects itself from whichever provider actually
    /// resumed the session.
    pub(crate) fn register_identity_session_binding(
        &mut self,
        provider: &str,
        session_id: &str,
    ) -> Result<(), SessionBindingError> {
        self.session_bindings.bind_identity(provider, session_id)
    }

    /// Bring one provider row under a relay session id before anything routes,
    /// filters, or renders it.
    ///
    /// Adoption is identity-only, so `id` moves only when a non-identity binding
    /// already owns the handle. A native id already owned by another provider is
    /// refused: adoption mints no second public id to represent both sessions safely.
    pub(crate) fn adopt_provider_summary(
        &mut self,
        provider: &str,
        summary: &mut ThreadSummaryView,
    ) -> Result<crate::provider::AdoptedProviderSession, SessionBindingError> {
        let identity = self
            .session_bindings
            .adopt_provider_handle(provider, &summary.id)?;
        identity.canonicalize_summary(summary);
        Ok(identity)
    }

    /// Adopt a provider start whose bridge handle exists before its native
    /// provider thread. The generated id is relay-owned and is the only value
    /// allowed into summaries, runtimes, and domain records.
    pub(crate) fn adopt_deferred_provider_summary(
        &mut self,
        provider: &str,
        summary: &mut ThreadSummaryView,
    ) -> Result<crate::provider::AdoptedProviderSession, SessionBindingError> {
        let provider_handle = summary.id.clone();
        let session_id = loop {
            let candidate = format!("session-{}", super::new_uuid_v4());
            if self.session_bindings.binding(&candidate).is_none() {
                break candidate;
            }
        };
        self.session_bindings
            .bind_deferred(&session_id, provider, &provider_handle)?;
        let identity = crate::provider::AdoptedProviderSession {
            provider: provider.to_string(),
            provider_handle,
            session_id,
        };
        identity.canonicalize_summary(summary);
        Ok(identity)
    }

    /// Bind a `session_started` SDK id to the session that owns its pending
    /// bridge handle. The registry updates both indexes in one mutation.
    pub(crate) fn materialize_deferred_session_binding(
        &mut self,
        provider: &str,
        pending_handle: &str,
        provider_thread_id: &str,
    ) -> Result<Option<String>, SessionBindingError> {
        self.session_bindings
            .materialize_deferred(provider, pending_handle, provider_thread_id)
    }

    /// Recognize a replayed materialization event through the provider's real
    /// handle, after the pending reverse route has already been removed.
    pub(crate) fn materialized_non_identity_session_for_provider_handle(
        &self,
        provider: &str,
        provider_handle: &str,
    ) -> Option<String> {
        self.session_bindings
            .materialized_non_identity_session_for_provider_handle(provider, provider_handle)
            .map(str::to_string)
    }

    /// Whether a relay session has a durable provider thread behind it.
    ///
    /// The binding is the only authority. An id with no binding is historical
    /// identity state — its own provider row IS the durable thread — so it counts
    /// as materialized. Reading the id's SPELLING instead is exactly what this
    /// replaced: it dropped a live session's settings whenever an id happened to
    /// look like a bridge handle, and it answered for ids the relay never minted.
    pub(crate) fn session_is_materialized(&self, session_id: &str) -> bool {
        self.session_bindings
            .binding(session_id)
            .map(SessionBinding::is_materialized)
            .unwrap_or(true)
    }

    pub(super) fn persistable_session_bindings(&self) -> HashMap<String, SessionBinding> {
        self.session_bindings.persistable()
    }

    /// Point a session at a provider handle that is NOT its own id.
    ///
    /// Test-only because that is the point: an identity binding cannot tell a call
    /// site that resolves from one that passes the session id straight through.
    #[cfg(test)]
    pub(crate) fn bind_session_to_foreign_handle(
        &mut self,
        session_id: &str,
        provider: &str,
        provider_handle: &str,
    ) {
        self.session_bindings.remove(provider_handle);
        self.session_bindings
            .bind(
                session_id,
                SessionBinding {
                    provider: provider.to_string(),
                    provider_handle: provider_handle.to_string(),
                    provider_thread_id: Some(provider_handle.to_string()),
                },
            )
            .expect("test binding");
    }

    /// A session whose provider has not created its thread yet — the deferred
    /// shape, and the only one `session_is_materialized` may answer `false` for.
    #[cfg(test)]
    pub(crate) fn bind_session_to_pending_handle(
        &mut self,
        session_id: &str,
        provider: &str,
        provider_handle: &str,
    ) {
        self.session_bindings
            .bind_deferred(session_id, provider, provider_handle)
            .expect("test deferred binding");
    }

    pub fn filter_deleted_threads(
        &self,
        threads: Vec<ThreadSummaryView>,
    ) -> Vec<ThreadSummaryView> {
        threads
            .into_iter()
            .filter(|thread| !self.locally_deleted_thread_ids.contains(&thread.id))
            .collect()
    }

    pub fn set_provider_connection(&mut self, provider: &str, connected: bool) {
        self.provider_connections
            .insert(provider.to_string(), connected);
        self.provider_connected = self.provider_connections.values().any(|c| *c);
    }

    pub fn set_provider_name(&mut self, name: String) {
        // A genuine provider switch invalidates the shared model catalog: it was
        // loaded for the OLD provider, so leaving it in place makes the snapshot
        // report `provider=<new>` with `available_models=<old provider's catalog>`
        // — the cross-provider model leak (Codex showing Claude's models when a
        // persisted Codex session is restored on top of a boot-time Claude
        // catalog, and the Codex catalog load hasn't landed yet). Drop it; the
        // next catalog load (start/resume/refresh, or the client's per-provider
        // fetch) repopulates it for the new provider. The initial assignment (from
        // an empty provider) keeps any prewarmed catalog.
        if !self.provider_name.is_empty() && self.provider_name != name {
            self.available_models.clear();
        }
        self.provider_name = name;
    }

    pub fn set_broker_connection(&mut self, connected: bool) {
        self.broker_connected = connected;
        if !connected {
            // Every surface we knew about goes to DEPARTED, not to forgotten. Their
            // frames are still draining on detached workers, and a connection that drops
            // before delivering a Left is the ordinary case, not the exotic one.
            let known = std::mem::take(&mut self.online_surface_peer_ids);
            for peer_id in known {
                self.revoke_surface_lease(&peer_id);
            }
            self.online_surface_peer_devices.clear();
            // Broker surfaces are gone with the connection, so their watch sets go too
            // (the client re-declares on reconnect). LOCAL tabs are NOT affected — they
            // are still connected over SSE, and wiping them here would silently
            // downgrade the local live tail to polling every time the broker blipped.
            let broker_surfaces = std::mem::take(&mut self.broker_surface_ids);
            self.watched_threads
                .retain(|surface_id, _| !broker_surfaces.contains(surface_id));
        }
    }

    pub fn set_broker_target(
        &mut self,
        channel_id: Option<String>,
        peer_id: Option<String>,
        pairing_broker: Option<PairingBroker>,
    ) {
        self.broker_channel_id = channel_id;
        self.broker_peer_id = peer_id;
        self.current_pairing_broker = pairing_broker;
    }

    pub fn set_active_turn(&mut self, turn_id: Option<String>) {
        let now = unix_now();
        if let Some(thread_id) = self.active_thread_id.clone() {
            let runtime = self.ensure_runtime_for_thread(&thread_id);
            runtime.clear_codex_reservation_for_active_turn(turn_id.as_deref());
            runtime.active_turn_id = turn_id;
            runtime.liveness_timed_out = false;
            runtime.liveness_stop_requested = false;
            runtime.last_progress_at = runtime.active_turn_id.as_ref().map(|_| now);
            runtime.note_turn_event();
            runtime.touch(now);
        }
        self.sync_selected_runtime_to_fields();
    }

    /// A provider worker died mid-turn (its stream closed). Any turn it was running
    /// can never emit a terminal event, so settle every thread that belongs to this
    /// provider and still carries a live `active_turn_id` to idle. The worker's death
    /// IS the authoritative terminal signal here — this is where the "idle + stale
    /// turn" ghost is killed, NOT in `merge_fresh_history` (C5: a history re-read is
    /// never authoritative about turn liveness). Without this a ghost `active_turn_id`
    /// keeps is_working() true forever, blocking reviews in that cwd until restart.
    pub fn fail_in_flight_turns_for_provider(&mut self, provider: &str) {
        let now = unix_now();
        let stuck_threads: Vec<(String, Option<String>)> = self
            .runtimes
            .iter()
            .filter(|(_, runtime)| {
                runtime.active_turn_id.is_some()
                    && runtime
                        .summary
                        .as_ref()
                        .is_some_and(|summary| summary.provider == provider)
            })
            .map(|(thread_id, runtime)| (thread_id.clone(), runtime.active_turn_id.clone()))
            .collect();
        for (thread_id, dead_turn_id) in stuck_threads {
            if self.active_thread_id.as_deref() == Some(thread_id.as_str()) {
                self.set_active_turn(None);
                self.set_thread_status(&thread_id, "idle".to_string(), Vec::new());
                self.clear_progress();
            } else {
                self.bg_set_active_turn(&thread_id, None, now);
                self.bg_set_thread_status(&thread_id, "idle".to_string(), Vec::new(), now);
            }
            // A running turn died — notify remote devices (and suppress the
            // work→idle "completed" the snapshot diff would otherwise emit).
            self.enqueue_error_push(&thread_id, "stopped unexpectedly — the agent exited.");
            // The provider is gone, so no further row for this turn is coming: the
            // transcript is as complete as it will ever be, which is exactly what a
            // terminal claims. Without it a waiter on that turn sits out its whole
            // budget waiting for a process that has exited.
            if let Some(turn_id) = dead_turn_id.as_deref() {
                self.record_turn_terminal(&thread_id, turn_id, TurnOutcome::Failed);
            }
        }
        // Once this process is gone, an unresolved Codex start can no longer emit
        // the notification that owns its placeholder. Release that fail-closed
        // fence so a replacement provider can accept another turn.
        let codex_threads: Vec<String> = self
            .runtimes
            .iter()
            .filter(|(thread_id, runtime)| {
                runtime.codex_start_reservation.is_some()
                    && (runtime
                        .summary
                        .as_ref()
                        .is_some_and(|summary| summary.provider == provider)
                        || (self.active_thread_id.as_deref() == Some(thread_id.as_str())
                            && self.provider_name == provider))
            })
            .map(|(thread_id, _)| thread_id.clone())
            .collect();
        for thread_id in codex_threads {
            self.abandon_codex_start_reservation(&thread_id);
        }
    }

    pub fn mark_surface_peer_online(&mut self, peer_id: &str) -> bool {
        self.online_surface_peer_devices.remove(peer_id);
        self.open_surface_lease(peer_id);
        self.online_surface_peer_ids.insert(peer_id.to_string())
    }

    /// Whether this surface is still in the room, as of the last presence frame.
    ///
    /// Read by the broker writer to abandon a chunked reply whose surface has left.
    /// Only meaningful because the read loop no longer blocks while the writer paces
    /// (see `broker/writer.rs`): before that, presence could not change mid-train.
    pub fn surface_peer_is_online(&self, peer_id: &str) -> bool {
        self.online_surface_peer_ids.contains(peer_id)
    }

    /// Start this surface's lease over. Queued requests and replies from the old
    /// connection are stale; work already accepted keeps its operation record.
    pub fn open_surface_lease(&mut self, peer_id: &str) -> u64 {
        let lease = self.next_surface_lease;
        self.next_surface_lease = self.next_surface_lease.saturating_add(1);
        self.surface_leases.insert(peer_id.to_string(), lease);
        lease
    }

    pub fn revoke_surface_lease(&mut self, peer_id: &str) {
        self.surface_leases.remove(peer_id);
    }

    pub fn current_surface_lease(&self, peer_id: &str) -> Option<u64> {
        self.surface_leases.get(peer_id).copied()
    }

    /// Whether a frame admitted under this lease still speaks for its surface.
    pub fn surface_lease_is_current(&self, peer_id: &str, lease: u64) -> bool {
        self.surface_leases.get(peer_id) == Some(&lease)
    }

    /// Claim this arrival position for a thread's goal, or refuse because something later
    /// already changed it.
    ///
    /// `None` is a caller with no position of its own — the relay's own web surface, which
    /// is not read off the broker socket. It takes one NOW, which is exactly its place:
    /// after everything already admitted, before anything admitted afterwards.
    pub fn claim_goal_ingress(&mut self, thread_id: &str, ingress: Option<u64>) -> bool {
        let ingress = ingress.unwrap_or_else(next_relay_ingress);
        match self.goal_ingress_by_thread.get(thread_id) {
            Some(applied) if *applied >= ingress => false,
            _ => {
                self.goal_ingress_by_thread
                    .insert(thread_id.to_string(), ingress);
                true
            }
        }
    }

    pub fn mark_surface_peer_offline(&mut self, peer_id: &str) -> bool {
        self.online_surface_peer_devices.remove(peer_id);
        self.revoke_surface_lease(peer_id);
        self.drop_request_sessions_for_peer(peer_id);
        let removed = self.online_surface_peer_ids.remove(peer_id);
        self.prune_offline_broker_surfaces();
        removed
    }

    pub fn replace_online_surface_peers<I>(&mut self, peer_ids: I)
    where
        I: IntoIterator<Item = String>,
    {
        self.online_surface_peer_ids = peer_ids.into_iter().collect();
        // A welcome is a fresh arrival for everyone it lists, so each takes a new lease
        // and anything still queued under the old one stops speaking for them.
        let online = self.online_surface_peer_ids.clone();
        self.surface_leases
            .retain(|peer_id, _| online.contains(peer_id));
        self.drop_request_sessions_except_peers(&online);
        for peer_id in &online {
            self.open_surface_lease(peer_id);
        }
        self.online_surface_peer_devices.clear();
        self.prune_offline_broker_surfaces();
    }

    /// Drop watch sets for BROKER surfaces whose peer has gone.
    ///
    /// Scoped to surfaces keyed by a broker peer id. A local browser tab is also a
    /// surface but has no broker peer, so a blanket "retain only surfaces with an
    /// online peer" would delete every local tab's subscription the moment any phone
    /// joined or left — silently downgrading the local live tail to polling.
    fn prune_offline_broker_surfaces(&mut self) {
        // Retain by VALUE first so the closures below don't borrow `self` twice.
        let online = self.online_surface_peer_ids.clone();
        let broker_surfaces = std::mem::take(&mut self.broker_surface_ids);
        self.watched_threads.retain(|surface_id, _| {
            !broker_surfaces.contains(surface_id) || online.contains(surface_id)
        });
        // Also drop the departed ids themselves: a phone that reconnects mints a new
        // peer id every time, so keeping the old ones grows this set without bound for
        // as long as the relay's own broker connection stays up.
        self.broker_surface_ids = broker_surfaces
            .into_iter()
            .filter(|surface_id| online.contains(surface_id))
            .collect();
    }

    /// Replace a surface's watch set, keeping only threads the DEVICE is allowed to
    /// read. Returns true when the stored set changed.
    ///
    /// Scope is enforced here because a watch declaration is a content grant: the relay
    /// streams the thread's transcript to whoever declares it. Every other content path
    /// (transcript pages, approvals, fork, review, workflow) checks its
    /// `WorkspaceScope`, and a subscription must not be the one way
    /// around it. E2EE does not mitigate this — the declaring device holds the key.
    ///
    /// A thread whose runtime is not loaded has no known cwd, so it cannot be proven
    /// in scope and is refused. Unscoped devices (empty `path_scope`) are unaffected.
    pub fn set_watched_threads(
        &mut self,
        surface_id: &str,
        device_id: &str,
        thread_ids: Vec<String>,
    ) -> bool {
        self.set_watched_threads_for_generation(surface_id, device_id, thread_ids, None)
    }

    /// As `set_watched_threads`, but refuses a declaration from a superseded connection.
    ///
    /// `generation` is what the caller's SSE stream was given. `None` means the client
    /// did not supply one (an older client), in which case the declaration is accepted —
    /// the same backwards-compatible posture as a missing watch set.
    pub fn set_watched_threads_for_generation(
        &mut self,
        surface_id: &str,
        device_id: &str,
        thread_ids: Vec<String>,
        generation: Option<u64>,
    ) -> bool {
        if let Some(generation) = generation {
            let current = self
                .surface_generations
                .get(surface_id)
                .copied()
                .unwrap_or(0);
            if generation < current {
                // A stale page's POST arriving after its replacement declared.
                return false;
            }
        }
        let next: HashSet<String> = thread_ids
            .into_iter()
            .filter(|id| !id.is_empty())
            // Reject only what is PROVABLY out of bounds. A thread whose runtime is not
            // loaded has no cwd to judge, and local navigation declares the watch BEFORE
            // the transcript fetch loads it — filtering it here muted that thread until
            // the next reconnect, because the client has already recorded the declaration
            // as delivered and dedupes the retry.
            //
            // Nothing is lost by admitting it: delivery re-checks readability on every
            // frame (`thread_is_readable_by_device`), so an unloaded or out-of-scope
            // thread still sends nothing. Declaration-time filtering is an early reject;
            // delivery is the gate.
            .filter(|thread_id| match self.runtime_for_thread(thread_id) {
                Some(runtime) if !runtime.current_cwd.trim().is_empty() => {
                    self.thread_is_readable_by_device(thread_id, device_id)
                }
                _ => true,
            })
            .collect();

        // An explicit declaration ALWAYS replaces, including an empty one. Removing the
        // entry instead would restore the never-declared fallback (the active thread),
        // which is how a fully-filtered-out declaration used to hand a scoped device the
        // very content the filter had just refused.
        match self.watched_threads.get(surface_id) {
            Some(current)
                if current.thread_ids == next
                    && current.device_id == device_id
                    && current.generation
                        == self
                            .surface_generations
                            .get(surface_id)
                            .copied()
                            .unwrap_or(0) =>
            {
                false
            }
            _ => {
                let generation = self
                    .surface_generations
                    .get(surface_id)
                    .copied()
                    .unwrap_or(0);
                let newly_watched = next
                    .iter()
                    .filter(|thread_id| {
                        !self
                            .watched_threads
                            .get(surface_id)
                            .is_some_and(|current| current.thread_ids.contains(*thread_id))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                self.watched_threads.insert(
                    surface_id.to_string(),
                    WatchedSurface {
                        device_id: device_id.to_string(),
                        thread_ids: next,
                        generation,
                    },
                );
                // The client read the tail and declared this watch as two requests; a
                // row written in between was in neither.
                for thread_id in newly_watched {
                    self.resync_new_watcher(&thread_id);
                }
                true
            }
        }
    }

    /// Mark a surface id as belonging to a broker peer, so it is pruned when that peer
    /// goes offline. Local surfaces are never registered here.
    pub fn register_broker_surface(&mut self, surface_id: &str) {
        self.broker_surface_ids.insert(surface_id.to_string());
    }

    /// Test hook: whether a surface id is still tracked as a broker surface.
    #[cfg(test)]
    pub fn broker_surface_id_is_tracked(&self, surface_id: &str) -> bool {
        self.broker_surface_ids.contains(surface_id)
    }

    /// Record a connection generation for a surface id, returning the one now in force.
    /// A reconnect on the same surface id supersedes the previous connection.
    ///
    /// `claimed` is the client's own value (its connect timestamp), which survives a page
    /// reload — a purely server-minted counter would restart at 1 and could not tell a
    /// reloaded page from its predecessor. An older or absent claim never lowers what is
    /// already in force.
    pub fn open_surface_generation(&mut self, surface_id: &str, claimed: Option<u64>) -> u64 {
        let current = self
            .surface_generations
            .get(surface_id)
            .copied()
            .unwrap_or(0);
        let next = match claimed {
            Some(claimed) if claimed > current => claimed,
            Some(_) => current,
            None => current.saturating_add(1),
        };
        self.surface_generations
            .insert(surface_id.to_string(), next);
        next
    }

    /// Drop a surface's watch set ONLY if `generation` is still the current one.
    ///
    /// The teardown of a closed connection races the setup of its replacement (a page
    /// refresh reuses the surface id). Unconditional removal here would silently
    /// unsubscribe the live connection.
    pub fn drop_watched_surface_generation(&mut self, surface_id: &str, generation: u64) -> bool {
        if self.surface_generations.get(surface_id).copied() != Some(generation) {
            return false;
        }
        self.surface_generations.remove(surface_id);
        self.broker_surface_ids.remove(surface_id);
        self.watched_threads.remove(surface_id).is_some()
    }

    /// Drop one surface's watch set unconditionally (peer left; no generation race).
    pub fn drop_watched_surface(&mut self, surface_id: &str) -> bool {
        self.surface_generations.remove(surface_id);
        self.broker_surface_ids.remove(surface_id);
        self.watched_threads.remove(surface_id).is_some()
    }

    /// Drop every watch set belonging to a device (device revoked / unpaired).
    pub fn clear_watched_threads_for_device(&mut self, device_id: &str) -> bool {
        let before = self.watched_threads.len();
        self.watched_threads
            .retain(|_, watched| watched.device_id != device_id);
        before != self.watched_threads.len()
    }

    /// Whether a specific SURFACE should receive deltas for `thread_id`. This is the
    /// filter a local SSE connection uses, so two tabs get exactly what each is showing.
    pub fn surface_watches_thread(&self, surface_id: &str, thread_id: &str) -> bool {
        match self.watched_threads.get(surface_id) {
            Some(watched) => {
                watched.thread_ids.contains(thread_id)
                    && self.thread_is_readable_by_device(thread_id, &watched.device_id)
            }
            // Never declared: the pre-subscription behavior was the active thread — but
            // still only if this device may read it.
            None => self.active_thread_id.as_deref() == Some(thread_id),
        }
    }

    /// Whether a device may read a thread's content at all, re-derived from CURRENT
    /// scope and roots. Checked on every delivery, not just at declaration time: a
    /// device whose scope (or the relay's allowed roots) is tightened afterwards must
    /// stop receiving a thread it was already watching.
    pub fn thread_is_readable_by_device(&self, thread_id: &str, device_id: &str) -> bool {
        match self
            .runtime_for_thread(thread_id)
            .map(|r| r.current_cwd.trim())
        {
            Some(cwd) if !cwd.is_empty() => self
                .ensure_thread_history_readable(thread_id, cwd, Some(device_id))
                .is_ok(),
            _ => self.workspace_scope(Some(device_id)).is_unrestricted(),
        }
    }

    /// Whether `device_id` may see and answer what `thread_id` is waiting on. A device with
    /// no folder limit of its own skips this; the relay-wide folders bind where sessions start.
    pub fn device_reaches_thread(&self, thread_id: &str, device_id: &str) -> bool {
        if !self.device_is_folder_limited(device_id) {
            return true;
        }
        match self.team_run_cwd_for_thread(thread_id) {
            Some(cwd) => self.workspace_scope(Some(device_id)).allows(&cwd),
            None => self.thread_is_readable_by_device(thread_id, device_id),
        }
    }

    fn device_is_folder_limited(&self, device_id: &str) -> bool {
        !self.device_folder_limit(device_id).is_empty()
    }

    /// What a message sealed with `secret` may show `device_id`. Outer `None`: nothing, as a
    /// revoke or re-pair replaced that secret. Inner `None`: the whole snapshot.
    pub(crate) fn snapshot_for_secret(
        &self,
        snapshot: &SessionSnapshot,
        device_id: &str,
        secret: &str,
    ) -> Option<Option<SessionSnapshot>> {
        if self.paired_devices.get(device_id)?.payload_secret != secret {
            return None;
        }
        if !self.device_is_folder_limited(device_id) {
            return Some(None);
        }
        let reaches = |thread_id: &str| self.device_reaches_thread(thread_id, device_id);
        let mut scoped = snapshot.clone();
        scoped
            .pending_approvals
            .retain(|approval| reaches(&approval.thread_id));
        scoped
            .pending_ask_user_questions
            .retain(|question| reaches(&question.thread_id));
        scoped
            .thread_activity
            .retain(|activity| reaches(&activity.thread_id));
        scoped
            .reviewer_threads
            .retain(|reviewer| reaches(&reviewer.parent_thread_id));
        if scoped
            .active_thread_id
            .as_deref()
            .is_some_and(|thread_id| !reaches(thread_id))
        {
            scoped.transcript.clear();
            scoped.transcript_truncated = false;
            scoped.current_cwd.clear();
            scoped.thread_workspace_cwd = None;
            scoped.workspace_missing = None;
            scoped.current_tool = None;
        }
        Some(Some(scoped))
    }

    /// Whether a DEVICE should receive deltas for `thread_id` — true when any of its
    /// surfaces is watching. Broker delivery is per device (the payload secret is), so
    /// one device with two surfaces gets the union.
    pub fn device_watches_thread(&self, device_id: &str, thread_id: &str) -> bool {
        let mut declared = false;
        let mut wants = false;
        for watched in self.watched_threads.values() {
            if watched.device_id != device_id {
                continue;
            }
            declared = true;
            if watched.thread_ids.contains(thread_id) {
                wants = true;
                break;
            }
        }
        if !declared {
            // No declaration from this device at all -> pre-subscription behavior.
            wants = self.active_thread_id.as_deref() == Some(thread_id);
        }
        // Re-derived every time, so tightening a scope revokes an existing watch.
        wants && self.thread_is_readable_by_device(thread_id, device_id)
    }

    /// True when at least one surface wants deltas for this thread. Providers use this
    /// to skip queueing entirely for a thread nobody is looking at.
    pub fn any_device_watches_thread(&self, thread_id: &str) -> bool {
        if self.active_thread_id.as_deref() == Some(thread_id) {
            return true;
        }
        self.watched_threads
            .values()
            .any(|watched| watched.thread_ids.contains(thread_id))
    }

    pub fn bind_surface_peer_to_device(&mut self, device_id: &str, peer_id: &str) {
        self.online_surface_peer_devices
            .insert(peer_id.to_string(), device_id.to_string());
    }

    /// Queue a message for the broker publisher to drain. Transcript deltas are only
    /// ever consumed by that publisher, so when no broker is configured (local-only)
    /// they are dropped at the door instead of growing an unconsumed queue forever;
    /// when a broker IS configured the delta backlog is capped (dropped deltas are
    /// recoverable — the broker republishes an authoritative snapshot on reconnect).
    /// Pairing results have their own retention semantics and are always kept.
    /// The transcript row a pending question's tool call lives on.
    ///
    /// Resolved in the PROVIDER namespace, because `tool:<tool_use_id>` is the name
    /// the bridge recorded for that row — not necessarily the row's own key, which
    /// may have had to mint. Resolved fresh on every snapshot so a question that
    /// arrives before its tool row, or one on a background thread, still finds it
    /// once the row exists.
    pub(crate) fn ask_user_transcript_row_id(
        &self,
        thread_id: &str,
        tool_use_id: &str,
    ) -> Option<String> {
        let runtime = self.runtime_for_thread(thread_id)?;
        // PROVIDER namespace only. Every producer of a pending question — the
        // Claude bridge and the fake provider; ACP refuses AskUserQuestion
        // outright — writes that row through a provider-named writer, so there is
        // no producer a row-namespace fallback would serve.
        //
        // It would actively harm: an unrelated relay-owned row can hold the
        // spelling `tool:<id>` while the real tool row has not arrived yet, and
        // falling back would answer with that row. Naming the wrong row is worse
        // than naming none — `None` simply means "not placed yet", and the next
        // snapshot resolves it once the row exists.
        runtime
            .transcript
            .resolve_provider(&format!("tool:{tool_use_id}"))
            .map(str::to_string)
    }

    pub fn queue_broker_message(&mut self, mut message: BrokerPendingMessage) {
        // Stamped HERE, not at the producers: this is the single funnel, so the local
        // tee below and the broker payload downstream cannot disagree about which run
        // a row id or revision belongs to.
        match &mut message {
            BrokerPendingMessage::TranscriptDelta(delta) => delta
                .transcript_generation
                .clone_from(&self.transcript_generation),
            BrokerPendingMessage::TranscriptResync(resync) => resync
                .transcript_generation
                .clone_from(&self.transcript_generation),
            BrokerPendingMessage::PairingResult(_) => {}
        }
        // Tee to the local SSE subscribers FIRST — before the broker-only guard below.
        // A relay with no broker still has a local surface, and that surface still wants
        // a live tail. Every provider funnels through here, so this is the one place
        // that has to be right.
        let local = match &message {
            BrokerPendingMessage::TranscriptDelta(delta) => Some(LocalTranscriptEvent::Delta(
                Self::local_transcript_delta(delta),
            )),
            BrokerPendingMessage::TranscriptResync(resync) => {
                Some(LocalTranscriptEvent::Resync(resync.clone()))
            }
            BrokerPendingMessage::PairingResult(_) => None,
        };
        if let Some(event) = local {
            self.emit_local_transcript_event(event);
            if !self.broker_configured {
                return;
            }
        }
        if let Some(thread_id) = message.transcript_thread_id() {
            // Safe to skip: a phone that opens this thread later re-reads its tail. The
            // publisher still re-checks, for a phone that opens it while the frame waits.
            if self.broker_targets_for_thread(thread_id).is_empty() {
                return;
            }
        }
        if let BrokerPendingMessage::TranscriptResync(resync) = &message {
            if self.merge_into_queued_resync(resync) {
                return;
            }
        }
        self.pending_broker_messages.push(message);
        self.bound_pending_transcript_frames();
    }

    /// Absorbs `resync` into a queued one that is its thread's latest frame: with nothing
    /// for that thread between them, one notice at the newer revision says both.
    fn merge_into_queued_resync(&mut self, resync: &TranscriptResyncEvent) -> bool {
        let latest = self
            .pending_broker_messages
            .iter_mut()
            .rev()
            .find(|message| message.transcript_thread_id() == Some(resync.thread_id.as_str()));
        let Some(BrokerPendingMessage::TranscriptResync(queued)) = latest else {
            return false;
        };
        queued.revision = queued.revision.max(resync.revision);
        queued.reason = resync.reason;
        true
    }

    /// Past the cap, the transcript backlog becomes one resync per thread it held: a
    /// watcher that lost frames re-reads the tail they would have built.
    fn bound_pending_transcript_frames(&mut self) {
        let frames = self
            .pending_broker_messages
            .iter()
            .filter(|message| message.transcript_thread_id().is_some())
            .count();
        if frames <= MAX_PENDING_TRANSCRIPT_FRAMES {
            return;
        }
        let mut seen = HashSet::new();
        let mut dropped_threads = Vec::new();
        self.pending_broker_messages.retain(|message| {
            let Some(thread_id) = message.transcript_thread_id() else {
                return true;
            };
            if seen.insert(thread_id.to_string()) {
                dropped_threads.push(thread_id.to_string());
            }
            false
        });
        for thread_id in dropped_threads {
            let Some(revision) = self
                .runtime_for_thread(&thread_id)
                .map(|runtime| runtime.transcript_revision)
            else {
                continue;
            };
            let mut resync = TranscriptResyncEvent::new(
                &thread_id,
                revision,
                TranscriptResyncReason::FramesDropped,
            );
            resync
                .transcript_generation
                .clone_from(&self.transcript_generation);
            self.pending_broker_messages
                .push(BrokerPendingMessage::TranscriptResync(resync));
        }
    }

    pub fn drain_pending_broker_messages(&mut self) -> Vec<BrokerPendingMessage> {
        std::mem::take(&mut self.pending_broker_messages)
    }

    pub fn can_device_approve(&self, _device_id: &str) -> bool {
        self.active_thread_id.is_some()
    }

    pub fn ensure_device_can_approve(&self, device_id: &str) -> Result<(), String> {
        if self.can_device_approve(device_id) {
            Ok(())
        } else {
            Err("there is no active session to approve for".to_string())
        }
    }

    #[allow(dead_code)]
    pub fn set_active_controller(&mut self, device_id: &str) -> bool {
        self.assign_active_controller(device_id, unix_now())
    }

    pub fn refresh_controller_lease(&mut self, device_id: &str, now: u64) -> bool {
        if self.active_thread_id.is_none() {
            return false;
        }

        if self.active_controller_device_id.as_deref() != Some(device_id) {
            return false;
        }

        if self.active_controller_last_seen_at == Some(now) {
            return false;
        }

        self.active_controller_last_seen_at = Some(now);
        true
    }

    pub fn controller_lease_expires_at(&self) -> Option<u64> {
        self.active_controller_last_seen_at
            .map(|last_seen| last_seen.saturating_add(CONTROLLER_LEASE_SECS))
    }

    pub fn expire_stale_controller(&mut self, now: u64) -> Option<String> {
        if self.active_thread_id.is_none() {
            self.active_controller_device_id = None;
            self.active_controller_last_seen_at = None;
            return None;
        }

        let active_device_id = self.active_controller_device_id.clone()?;
        let Some(expires_at) = self.controller_lease_expires_at() else {
            self.active_controller_device_id = None;
            self.active_controller_last_seen_at = None;
            return Some(active_device_id);
        };

        if now < expires_at {
            return None;
        }

        self.active_controller_device_id = None;
        self.active_controller_last_seen_at = None;
        Some(active_device_id)
    }

    pub fn set_thread_status(
        &mut self,
        thread_id: &str,
        status: String,
        active_flags: Vec<String>,
    ) {
        {
            let runtime = self.ensure_runtime_for_thread(thread_id);
            runtime.current_status = status.clone();
            runtime.active_flags = active_flags.clone();
            // A SETTLED status means the turn is over: drop any lingering phase/tool so it
            // can't go stale. Phase is only refreshed for the ACTIVE thread, so a background
            // thread that finished a turn would otherwise keep a ghost "thinking"/"tool"
            // phase forever. Use the strict settled set (not merely `!working`) so an
            // indeterminate `unknown`/`completed` doesn't wipe a still-relevant phase.
            if thread_status_is_settled(&status) {
                runtime.current_phase = None;
                runtime.current_tool = None;
            }
            runtime.touch(unix_now());
        }

        // The same "turn is over" signal also means any approval / ask-user
        // request the agent paused on is now orphaned: there is no live turn to
        // consume an answer. Drop them so a cancelled or abnormally-ended turn
        // doesn't leave an unanswerable prompt pinned — which clients surface
        // forever as a "needs input" badge with nothing to resolve it.
        //
        // SAFETY CONTRACT: this only drops genuinely-orphaned requests because
        // every provider sets a *working* status BEFORE adding a pending request
        // (claude.rs `approval_requested`/`ask_user_question_requested`, codex
        // `requestApproval`) and keeps the turn suspended while it is pending. So
        // a non-working status here always means the request can no longer be
        // answered. A future handler that adds a pending request without first
        // marking the thread active would break this and must not.
        //
        // Gated on the strict SETTLED set, not merely `!working`: an indeterminate
        // `unknown` (a stray refresh / malformed event) must NEVER orphan-drop a live
        // approval. Only a definitively-over status (idle / viewing / empty) drops.
        if thread_status_is_settled(&status) {
            self.drop_pending_requests_for_thread(thread_id);
        }

        if let Some(thread) = self.threads.iter_mut().find(|item| item.id == thread_id) {
            thread.status = status;
        }
        if self.active_thread_id.as_deref() == Some(thread_id) {
            self.sync_selected_runtime_to_fields();
        }
    }

    pub(super) fn apply_persisted(&mut self, persisted: &PersistedRelayState) {
        self.active_thread_id = persisted.active_thread_id.clone();
        self.active_controller_device_id = persisted.active_controller_device_id.clone();
        self.active_controller_last_seen_at = persisted.active_controller_last_seen_at;
        self.current_cwd = persisted.current_cwd.clone();
        self.model = persisted.model.clone();
        self.approval_policy = persisted.approval_policy.clone();
        self.sandbox = persisted.sandbox.clone();
        self.reasoning_effort = persisted.reasoning_effort.clone();
        self.thread_settings = persisted.thread_settings.clone();
        self.thread_last_activity_at = persisted.thread_last_activity_at.clone();
        if let Some(thread_id) = self.active_thread_id.clone() {
            let mut settings = self
                .thread_settings
                .get(&thread_id)
                .cloned()
                .unwrap_or_else(|| {
                    ThreadSessionSettings::new(
                        &self.approval_policy,
                        &self.sandbox,
                        &self.reasoning_effort,
                        &self.model,
                    )
                });
            if settings.model.is_empty() {
                settings.model = self.model.clone();
            }
            self.approval_policy = settings.approval_policy.clone();
            self.sandbox = settings.sandbox.clone();
            self.reasoning_effort = settings.reasoning_effort.clone();
            self.model = settings.model.clone();
            self.thread_settings.entry(thread_id).or_insert(settings);
        }
        self.thread_forked_from = persisted.thread_forked_from.clone();
        // The reverse index is derived, so it is rebuilt here rather than read.
        let (bindings, dropped) = SessionBindingRegistry::restore(&persisted.session_bindings);
        self.session_bindings = bindings;
        for session_id in dropped {
            tracing::warn!(
                session_id = %session_id,
                "dropped a persisted session binding: another session already claims its handle"
            );
        }
        // A state file can carry no binding for the restored active session at all —
        // every file written before this map existed, and every file since whose
        // sessions are all identity-bound (those are deliberately not written). Its
        // provider is the one persisted beside it; every other session re-adopts from
        // the first provider list, and `restore_persisted_session` corrects this one if
        // the resume proves a different owner.
        if let Some(active) = self.active_thread_id.clone() {
            if !persisted.provider_name.is_empty()
                && self.session_bindings.binding(&active).is_none()
            {
                let _ = self
                    .session_bindings
                    .bind_identity(&persisted.provider_name, &active);
            }
        }
        self.thread_workspace = persisted.thread_workspace.clone();
        self.thread_last_turn_base_sha = persisted.thread_last_turn_base_sha.clone();
        self.thread_last_turn_base_cwd = persisted.thread_last_turn_base_cwd.clone();
        self.projects = persisted.projects.clone();
        self.thread_project_id = persisted.thread_project_id.clone();
        self.thread_custom_name = persisted.thread_custom_name.clone();
        self.thread_flagged = persisted.thread_flagged.clone();
        self.thread_terminal = persisted.thread_terminal.clone();
        self.projects_revision = persisted.projects_revision;
        // Normalize: a state file written before `projects_revision` existed restores
        // it as 0 while carrying projects; a fresh client (also 0) would then never
        // fetch them. Advertise a nonzero revision whenever project data is present.
        if self.projects_revision == 0
            && (!self.projects.is_empty() || !self.thread_project_id.is_empty())
        {
            self.projects_revision = 1;
        }
        // Resume the shared transcript clock at its high-water mark. `max` rather than
        // assignment so a restore can only ever move it forward — restoring twice, or
        // restoring an older state file over a clock that has already issued
        // revisions, must not hand the same number out again.
        self.transcript_clock = self.transcript_clock.max(persisted.transcript_clock);
        // The restored active thread has no runtime yet, so the snapshot falls back
        // to the mirror. Start it at the high-water mark rather than 0, or the first
        // snapshot after a restart is below what a surviving client holds.
        self.transcript_revision = self.transcript_clock;
        self.allowed_roots = persisted.allowed_roots.clone();
        self.usage_budget = crate::usage::budget::BudgetSettings {
            daily_cap: persisted.usage_daily_cap,
            policy: crate::usage::budget::BudgetPolicy::parse(&persisted.usage_budget_policy),
        };
        self.trusted_workspaces = persisted.trusted_workspaces.clone();
        self.allowed_roots_trust_migrated = persisted.allowed_roots_trust_migrated;
        // Ordered after the two assignments above: it reads one and writes the other.
        self.migrate_allowed_roots_into_trust();
        self.device_records = persisted.device_records.clone();
        self.paired_devices = persisted.paired_devices.clone();
        self.push_subscriptions = persisted.push_subscriptions.clone();
        self.apns_tokens = persisted.apns_tokens.clone();
        self.prune_orphaned_push_subscriptions();
        // Durable reviewer-thread identity + completed (terminal) review-job cards
        // survive restart. The writer only persists terminal jobs, and we re-apply the
        // same filter here (defense-in-depth): a non-terminal job from a corrupt or
        // future-build snapshot must never be restored, or it would re-lock its parent
        // with no orchestrator left to release it.
        self.reviewer_threads = persisted.reviewer_threads.clone();
        self.review_jobs = persisted
            .review_jobs
            .iter()
            .filter(|(_, job)| job.status.is_terminal())
            .map(|(id, job)| (id.clone(), job.clone()))
            .collect();
        // Kept across a restart rather than dropped: one whose peer exists stays live for
        // the sweep to settle from that peer's transcript, and only one that never got a
        // peer is settled here.
        self.asks = Self::restored_asks(&persisted.asks);
        self.resync_delegate_marks();
        self.handovers = Self::restored_handovers(&persisted.handovers);
        // A goal survives, but never running: whatever was driving it died with
        // the process, and picking the work back up unasked — minutes or days
        // later — is its own surprise.
        self.goals = persisted
            .goals
            .iter()
            .map(|(thread_id, goal)| {
                let mut goal = goal.clone();
                if goal.status.is_driving() {
                    goal.status = GoalStatus::Interrupted;
                }
                // Whatever turn was outstanding died with the process, so nothing
                // may report against it.
                goal.close_dispatch_on_restore();
                (thread_id.clone(), goal)
            })
            .collect();
        // Workflow runs persist NON-terminal too; reconcile any stranded run to the
        // terminal `Interrupted` here — no orchestrator survives a restart (see
        // workflow.rs / `restored_workflow_jobs`).
        self.workflow_jobs = Self::restored_workflow_jobs(&persisted.workflow_jobs);
        // Team runs persist non-terminal too, and `Paused` survives verbatim —
        // see `restored_team_runs` for why that one is not reconciled.
        self.team_runs = Self::restored_team_runs(&persisted.team_runs);
        self.migrate_task_reviewer_navigation_visibility();
        self.orchestrator_thread_id = persisted
            .orchestrator_thread_id
            .clone()
            .filter(|id| self.session_is_materialized(id));
        self.orchestrator_device_id = persisted.orchestrator_device_id.clone();
        self.orchestrator_system_prompt = persisted.orchestrator_system_prompt.clone();
        self.orchestrator_system_prompt_version = persisted.orchestrator_system_prompt_version;
        self.orchestrator_proposals = persisted.orchestrator_proposals.clone();
        self.recompute_reviewer_thread_seq();
        self.online_surface_peer_ids.clear();
        self.surface_leases.clear();
        self.online_surface_peer_devices.clear();
        self.backfill_device_records_from_paired_devices();
        self.pending_pairings.clear();
        self.pending_pairing_requests.clear();
        self.claimed_pairing_requests.clear();
        self.retired_pairings.clear();
        self.completed_pairings.clear();
        self.pending_broker_messages.clear();
        self.pending_approvals.clear();
        self.pending_ask_user_questions.clear();
        self.recent_remote_actions.clear();
        self.remote_requests.clear();
        self.locally_deleted_thread_ids.clear();
        self.runtimes.clear();
    }

    pub fn clear_active_session(&mut self) {
        if let Some(thread_id) = self.active_thread_id.clone() {
            self.runtimes.remove(&thread_id);
        }
        self.active_thread_id = None;
        self.active_controller_device_id = None;
        self.active_controller_last_seen_at = None;
        self.active_turn_id = None;
        self.current_status = "idle".to_string();
        self.current_phase = None;
        self.current_tool = None;
        self.last_progress_at = None;
        self.active_flags.clear();
        self.transcript_revision = self.transcript_clock;
        self.transcript.clear();
        self.apply_states.clear();
        self.pending_approvals.clear();
        self.pending_ask_user_questions.clear();
    }

    /// Worker emitted a real event or a progress_tick. `phase` and `tool`
    /// are advisory; pass None to leave them unchanged.
    pub fn touch_progress(&mut self, phase: Option<&str>, tool: Option<&str>) {
        if let Some(thread_id) = self.active_thread_id.clone() {
            self.touch_thread_progress(&thread_id, phase, tool);
        } else {
            self.last_progress_at = Some(unix_now());
            if let Some(p) = phase {
                self.current_phase = Some(p.to_string());
            }
            if let Some(t) = tool {
                self.current_tool = Some(t.to_string());
            }
        }
    }

    pub fn touch_thread_progress(
        &mut self,
        thread_id: &str,
        phase: Option<&str>,
        tool: Option<&str>,
    ) {
        let now = unix_now();
        let runtime = self.ensure_runtime_for_thread(thread_id);
        runtime.last_progress_at = Some(now);
        runtime.liveness_timed_out = false;
        runtime.liveness_stop_requested = false;
        runtime.touch(now);
        if let Some(p) = phase {
            runtime.current_phase = Some(p.to_string());
        }
        if let Some(t) = tool {
            runtime.current_tool = Some(t.to_string());
        }
        if self.active_thread_id.as_deref() == Some(thread_id) {
            self.sync_selected_runtime_to_fields();
        }
    }

    pub fn clear_progress(&mut self) {
        if let Some(thread_id) = self.active_thread_id.clone() {
            self.clear_thread_progress(&thread_id);
        } else {
            self.current_phase = None;
            self.current_tool = None;
            self.last_progress_at = None;
        }
    }

    pub fn clear_thread_progress(&mut self, thread_id: &str) {
        let runtime = self.ensure_runtime_for_thread(thread_id);
        runtime.current_phase = None;
        runtime.current_tool = None;
        runtime.last_progress_at = None;
        runtime.liveness_timed_out = false;
        runtime.liveness_stop_requested = false;
        runtime.touch(unix_now());
        if self.active_thread_id.as_deref() == Some(thread_id) {
            self.sync_selected_runtime_to_fields();
        }
    }

    pub(super) fn assign_active_controller(&mut self, device_id: &str, now: u64) -> bool {
        let changed = self.active_controller_device_id.as_deref() != Some(device_id)
            || self.active_controller_last_seen_at != Some(now);
        self.active_controller_device_id = Some(device_id.to_string());
        self.active_controller_last_seen_at = Some(now);
        changed
    }

    fn backfill_device_records_from_paired_devices(&mut self) {
        for device in self.paired_devices.values() {
            self.device_records
                .entry(device.device_id.clone())
                .or_insert_with(|| DeviceRecord::approved_from(device));
        }
    }

    pub fn broker_targets(&self) -> Vec<(String, String, String)> {
        self.online_surface_peer_ids
            .iter()
            .filter_map(|peer_id| {
                let device_id = self.online_surface_peer_devices.get(peer_id)?;
                let device = self.paired_devices.get(device_id)?;
                Some((
                    device.device_id.clone(),
                    peer_id.clone(),
                    device.payload_secret.clone(),
                ))
            })
            .collect()
    }

    /// Broker targets narrowed to the devices watching `thread_id`. This is what makes
    /// "stream every thread" affordable: without it, opening N background threads on
    /// one phone would fan every thread's deltas out to every other paired surface.
    pub fn broker_targets_for_thread(&self, thread_id: &str) -> Vec<(String, String, String)> {
        self.broker_targets()
            .into_iter()
            .filter(|(device_id, peer_id, _)| {
                // Filter by the PEER's own declaration, not the device's union: two tabs
                // on one phone are two peers, and sending each of them both tabs' threads
                // defeats the point of declaring. Permission is still device-level —
                // surface_watches_thread re-checks scope via the surface's device.
                if self.watched_threads.contains_key(peer_id) {
                    return self.surface_watches_thread(peer_id, thread_id);
                }
                // Peer has not declared (an older client). Its fallback must be
                // INDEPENDENT — the active thread, subject to the current ACL. Using the
                // device-level answer would union in whatever a NEWER tab on the same
                // device declared, so that tab opening a background thread would both
                // push B at the legacy tab and stop sending it the active thread A it is
                // actually rendering — i.e. its live tail would just stop.
                self.active_thread_id.as_deref() == Some(thread_id)
                    && self.thread_is_readable_by_device(thread_id, device_id)
            })
            .collect()
    }

    pub fn set_allowed_roots(&mut self, allowed_roots: Vec<String>) -> bool {
        if self.allowed_roots == allowed_roots {
            return false;
        }
        self.allowed_roots = allowed_roots;
        true
    }

    /// One-time carry-over: grant the `allowed_roots` this relay already had.
    ///
    /// Until the trust split, an `allowed_root` matched exactly WAS permission to run git
    /// in that directory. Landing the split with no migration would silently restrict
    /// every existing user's roots — git stops being read in the directories that worked
    /// yesterday, with nothing on screen to explain it — so today's behaviour is
    /// preserved verbatim, once.
    ///
    /// Once, and the marker is what makes it once. An emptiness check would re-grant a
    /// root the operator went out of their way to withdraw, on the very next restart; a
    /// withdrawal that does not stick is not a withdrawal. Both load paths call this,
    /// because both re-read the same on-disk snapshot and the second would otherwise
    /// undo the first within the same boot.
    fn migrate_allowed_roots_into_trust(&mut self) {
        if self.allowed_roots_trust_migrated {
            return;
        }
        self.allowed_roots_trust_migrated = true;
        for root in &self.allowed_roots {
            if !self.trusted_workspaces.contains(root) {
                self.trusted_workspaces.push(root.clone());
            }
        }
    }

    pub fn reserve_remote_action(
        &mut self,
        device_id: &str,
        action_id: &str,
        action_kind: &str,
        now: u64,
    ) -> Result<RemoteActionReplayDecision, String> {
        self.reserve_remote_action_with_digest(device_id, action_id, action_kind, "", now)
    }

    pub fn reserve_remote_action_with_digest(
        &mut self,
        device_id: &str,
        action_id: &str,
        action_kind: &str,
        digest: &str,
        now: u64,
    ) -> Result<RemoteActionReplayDecision, String> {
        self.prune_remote_action_replays(now);
        let key = remote_action_cache_key(device_id, action_id);
        let Some(entry) = self.recent_remote_actions.get_mut(&key) else {
            self.recent_remote_actions.insert(
                key,
                CachedRemoteActionState::InFlight {
                    action_kind: action_kind.to_string(),
                    digest: digest.to_string(),
                    seen_at: now,
                    finished: std::sync::Arc::new(tokio::sync::Notify::new()),
                    waiters: 0,
                },
            );
            return Ok(RemoteActionReplayDecision::Execute);
        };

        match entry {
            CachedRemoteActionState::InFlight {
                action_kind: existing_kind,
                digest: existing_digest,
                finished,
                waiters,
                ..
            } => {
                if existing_kind != action_kind || existing_digest != digest {
                    return Err(
                        "action_id is already in use for a different remote action".to_string()
                    );
                }
                // Hand out a place to wait rather than an instruction to give up. The
                // asker is usually a RECONNECTED phone whose first attempt is still
                // running against a writer that died with the old session.
                *waiters += 1;
                Ok(RemoteActionReplayDecision::InFlight(RemoteActionWait {
                    finished: std::sync::Arc::clone(finished),
                    ticket: *waiters,
                    source: RemoteActionWaitSource::ResultCache,
                }))
            }
            CachedRemoteActionState::Completed {
                result,
                digest: existing_digest,
                ..
            } => {
                if result.action_kind != action_kind || existing_digest != digest {
                    return Err(
                        "action_id has already been used for a different remote action".to_string(),
                    );
                }
                Ok(RemoteActionReplayDecision::Replay(result.clone()))
            }
        }
    }

    pub fn store_remote_action_result(
        &mut self,
        device_id: &str,
        action_id: &str,
        result: CachedRemoteActionResult,
        now: u64,
    ) {
        self.prune_remote_action_replays(now);
        let key = remote_action_cache_key(device_id, action_id);
        let (finished, waiters, digest) = match self.recent_remote_actions.get(&key) {
            Some(CachedRemoteActionState::InFlight {
                finished,
                waiters,
                digest,
                ..
            }) => (
                Some(std::sync::Arc::clone(finished)),
                *waiters,
                digest.clone(),
            ),
            Some(CachedRemoteActionState::Completed {
                waiters, digest, ..
            }) => (None, *waiters, digest.clone()),
            None => (None, 0, String::new()),
        };
        self.recent_remote_actions.insert(
            key,
            CachedRemoteActionState::Completed {
                result,
                digest,
                seen_at: now,
                waiters,
            },
        );
        self.trim_remote_action_replays();
        if let Some(finished) = finished {
            finished.notify_waiters();
        }
    }

    /// The stored result for an action, if it has one. Read by a waiter that has just
    /// been woken, and on the way in to close the gap between reserving and subscribing.
    pub fn completed_remote_action(
        &self,
        device_id: &str,
        action_id: &str,
    ) -> Option<CachedRemoteActionResult> {
        match self
            .recent_remote_actions
            .get(&remote_action_cache_key(device_id, action_id))
        {
            Some(CachedRemoteActionState::Completed { result, .. }) => Some(result.clone()),
            _ => None,
        }
    }

    /// Whether this ticket is still the most recent asker. An earlier one holds the
    /// writer of a session that has since been replaced, so it must not answer.
    #[cfg(test)]
    pub fn remote_action_waiter_is_current(
        &self,
        device_id: &str,
        action_id: &str,
        ticket: u64,
    ) -> bool {
        match self
            .recent_remote_actions
            .get(&remote_action_cache_key(device_id, action_id))
        {
            Some(
                CachedRemoteActionState::InFlight { waiters, .. }
                | CachedRemoteActionState::Completed { waiters, .. },
            ) => *waiters == ticket,
            None => false,
        }
    }

    /// What a waiter on the result cache learns once woken, read in one look.
    pub(crate) fn remote_action_wait_outcome(
        &self,
        device_id: &str,
        action_id: &str,
        ticket: u64,
    ) -> remote_requests::WaitOutcome {
        match self
            .recent_remote_actions
            .get(&remote_action_cache_key(device_id, action_id))
        {
            None => remote_requests::WaitOutcome::Superseded,
            Some(CachedRemoteActionState::Completed {
                result, waiters, ..
            }) if *waiters == ticket => remote_requests::WaitOutcome::Result(result.clone()),
            Some(_) => remote_requests::WaitOutcome::Superseded,
        }
    }

    /// What expiry or eviction does to the dedup cache, without waiting ten minutes.
    #[cfg(test)]
    pub fn forget_remote_action_replays_for_test(&mut self) {
        self.recent_remote_actions.clear();
    }

    fn prune_remote_action_replays(&mut self, now: u64) {
        let mut abandoned = Vec::new();
        self.recent_remote_actions.retain(|_, entry| {
            let keep = match entry {
                CachedRemoteActionState::InFlight { seen_at, .. }
                | CachedRemoteActionState::Completed { seen_at, .. } => {
                    seen_at.saturating_add(REMOTE_ACTION_REPLAY_TTL_SECS) > now
                }
            };
            // Dropping an in-flight entry is the relay giving up on an outcome it never
            // learned. Anyone waiting on it has to be told, or they wait out a deadline
            // for a wake that can no longer come.
            if !keep {
                if let CachedRemoteActionState::InFlight { finished, .. } = entry {
                    abandoned.push(std::sync::Arc::clone(finished));
                }
            }
            keep
        });
        for finished in abandoned {
            finished.notify_waiters();
        }
    }

    fn trim_remote_action_replays(&mut self) {
        if self.recent_remote_actions.len() <= MAX_REMOTE_ACTION_REPLAY_ENTRIES {
            return;
        }

        let mut overflow = self.recent_remote_actions.len() - MAX_REMOTE_ACTION_REPLAY_ENTRIES;
        let mut entries = self
            .recent_remote_actions
            .iter()
            .map(|(key, entry)| {
                let seen_at = match entry {
                    CachedRemoteActionState::InFlight { seen_at, .. }
                    | CachedRemoteActionState::Completed { seen_at, .. } => *seen_at,
                };
                (key.clone(), seen_at)
            })
            .collect::<Vec<_>>();
        entries.sort_by_key(|(_, seen_at)| *seen_at);
        for (key, _) in entries {
            if overflow == 0 {
                break;
            }
            if self.recent_remote_actions.remove(&key).is_some() {
                overflow -= 1;
            }
        }
    }
}

fn device_state_sort_key(state: crate::protocol::DeviceLifecycleState) -> u8 {
    match state {
        crate::protocol::DeviceLifecycleState::Pending => 0,
        crate::protocol::DeviceLifecycleState::Approved => 1,
        crate::protocol::DeviceLifecycleState::Rejected => 2,
        crate::protocol::DeviceLifecycleState::Revoked => 3,
    }
}

fn remote_action_cache_key(device_id: &str, action_id: &str) -> String {
    format!("{device_id}:{action_id}")
}

#[cfg(test)]
mod tests {
    use super::{
        BrokerPendingMessage, PendingPairingResult, PendingTranscriptDelta, PersistedRelayState,
        RelayState, ReviewJob, SecurityProfile, SessionBinding, TeamRun, TeamRunStatus,
        TeamThreadGate, TranscriptDeltaKind, WorkflowRun, MAX_PENDING_TRANSCRIPT_FRAMES,
        MAX_WORKFLOW_RUNS,
    };
    use crate::protocol::ThreadSummaryView;
    use crate::state::{ReviewMode, RunStatus};
    use std::collections::HashMap;
    use tokio::sync::watch;

    fn test_relay() -> RelayState {
        let (tx, _rx) = watch::channel(0_u64);
        RelayState::new("/tmp/project".to_string(), tx, SecurityProfile::private())
    }

    fn dummy_delta() -> BrokerPendingMessage {
        BrokerPendingMessage::TranscriptDelta(PendingTranscriptDelta {
            thread_id: "t1".to_string(),
            base_revision: 0,
            revision: 1,
            entry_seq: 0,
            order_seq: 0,
            server_time: 0,
            row_id: "i1".to_string(),
            transcript_generation: String::new(),
            turn_id: None,
            delta: "x".to_string(),
            kind: TranscriptDeltaKind::AgentText,
            text_offset: None,
        })
    }

    fn dummy_pairing() -> BrokerPendingMessage {
        BrokerPendingMessage::PairingResult(PendingPairingResult {
            pairing_id: "p1".to_string(),
            target_peer_id: "peer".to_string(),
            pairing_secret: "s".to_string(),
            device: None,
            payload_secret: None,
            relay_id: None,
            relay_label: None,
            client_claim_id: None,
            client_claim_nonce: None,
            client_claim_expires_at: None,
            device_refresh_token: None,
            device_join_ticket: None,
            device_join_ticket_expires_at: None,
            error: None,
        })
    }

    // A local-only relay (no broker) must not accumulate transcript deltas: nothing
    // ever drains them, so they are dropped at enqueue instead of leaking memory.
    #[test]
    fn local_only_relay_drops_transcript_deltas() {
        let mut relay = test_relay();
        assert!(
            !relay.broker_configured,
            "test relay defaults to local-only"
        );
        for _ in 0..1000 {
            relay.queue_broker_message(dummy_delta());
        }
        assert_eq!(
            relay.pending_broker_messages.len(),
            0,
            "no broker configured → transcript deltas must not accumulate"
        );
    }

    fn delta_for(thread_id: &str) -> BrokerPendingMessage {
        let BrokerPendingMessage::TranscriptDelta(mut delta) = dummy_delta() else {
            unreachable!()
        };
        delta.thread_id = thread_id.to_string();
        BrokerPendingMessage::TranscriptDelta(delta)
    }

    fn resync_for(
        thread_id: &str,
        revision: u64,
        reason: crate::protocol::TranscriptResyncReason,
    ) -> BrokerPendingMessage {
        BrokerPendingMessage::TranscriptResync(crate::protocol::TranscriptResyncEvent::new(
            thread_id, revision, reason,
        ))
    }

    fn queued(relay: &RelayState) -> Vec<String> {
        relay
            .pending_broker_messages
            .iter()
            .map(|message| match message {
                BrokerPendingMessage::PairingResult(_) => "pairing".to_string(),
                BrokerPendingMessage::TranscriptDelta(delta) => {
                    format!("delta {}", delta.thread_id)
                }
                BrokerPendingMessage::TranscriptResync(resync) => format!(
                    "resync {}@{} {:?}",
                    resync.thread_id, resync.revision, resync.reason
                ),
            })
            .collect()
    }

    fn broker_relay_with_threads(threads: &[(&str, u64)]) -> RelayState {
        let mut relay = test_relay();
        relay.broker_configured = true;
        for (thread_id, revision) in threads {
            relay
                .ensure_runtime_for_thread(thread_id)
                .transcript_revision = *revision;
        }
        relay.connect_paired_surface_for_test("phone", "peer-phone", "");
        relay.set_watched_threads(
            "peer-phone",
            "phone",
            threads.iter().map(|(id, _)| id.to_string()).collect(),
        );
        relay.pending_broker_messages.clear();
        relay
    }

    // Pairing results have their own retention semantics and are never dropped,
    // even with no broker configured.
    #[test]
    fn pairing_results_are_never_dropped() {
        let mut relay = test_relay();
        assert!(!relay.broker_configured);
        relay.queue_broker_message(dummy_pairing());
        assert_eq!(
            relay.pending_broker_messages.len(),
            1,
            "pairing results are kept regardless of broker configuration"
        );
    }

    // Resyncs are queued frames too: a long outage with busy background threads must not
    // grow the backlog past the cap through them.
    #[test]
    fn resyncs_count_toward_the_transcript_backlog_cap() {
        use crate::protocol::TranscriptResyncReason::RowsNotStreamed;
        let mut relay = broker_relay_with_threads(&[("t1", 1)]);
        for revision in 0..3000 {
            relay.queue_broker_message(delta_for("t1"));
            relay.queue_broker_message(resync_for("t1", revision, RowsNotStreamed));
            assert!(
                relay.pending_broker_messages.len() <= MAX_PENDING_TRANSCRIPT_FRAMES,
                "{} frames queued",
                relay.pending_broker_messages.len()
            );
        }
    }

    // Frames a watcher never got leave its copy behind by an unknown amount; one resync at
    // the thread's current revision makes it re-read the tail those frames would have built.
    #[test]
    fn an_overflowing_backlog_collapses_to_one_resync_per_thread() {
        let mut relay = broker_relay_with_threads(&[("t1", 7), ("t2", 9)]);
        relay.queue_broker_message(dummy_pairing());
        for index in 0..=MAX_PENDING_TRANSCRIPT_FRAMES {
            relay.queue_broker_message(delta_for(if index % 2 == 0 { "t1" } else { "t2" }));
        }
        assert_eq!(
            queued(&relay),
            vec![
                "pairing",
                "resync t1@7 FramesDropped",
                "resync t2@9 FramesDropped"
            ]
        );
        for message in &relay.pending_broker_messages {
            if let BrokerPendingMessage::TranscriptResync(resync) = message {
                assert_eq!(resync.transcript_generation, relay.transcript_generation);
            }
        }

        relay.queue_broker_message(delta_for("t1"));
        assert_eq!(queued(&relay).last().map(String::as_str), Some("delta t1"));
    }

    // Two notices with nothing for their thread between them say one thing: re-read up to
    // the newer revision. With a delta between them each still guards its own position.
    #[test]
    fn a_resync_merges_only_into_its_threads_latest_frame() {
        use crate::protocol::TranscriptResyncReason::{RowsNotStreamed, WatchStarted};
        let mut relay = broker_relay_with_threads(&[("t1", 1), ("t2", 1)]);
        relay.queue_broker_message(resync_for("t1", 3, WatchStarted));
        relay.queue_broker_message(delta_for("t2"));
        relay.queue_broker_message(resync_for("t1", 5, RowsNotStreamed));
        assert_eq!(
            queued(&relay),
            vec!["resync t1@5 RowsNotStreamed", "delta t2"]
        );

        relay.queue_broker_message(delta_for("t1"));
        relay.queue_broker_message(resync_for("t1", 6, RowsNotStreamed));
        assert_eq!(
            queued(&relay),
            vec![
                "resync t1@5 RowsNotStreamed",
                "delta t2",
                "delta t1",
                "resync t1@6 RowsNotStreamed"
            ]
        );
    }

    #[test]
    fn stale_turn_liveness_enqueues_error_push() {
        let (push_tx, mut push_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut relay = test_relay();
        relay.set_push_runtime(push_tx, "test-key".to_string());
        relay.active_thread_id = Some("t1".to_string());
        relay.set_thread_status("t1", "active".to_string(), Vec::new());
        relay.set_active_turn(Some("turn-1".to_string()));
        // Advance well past the no-progress timeout so the watchdog trips.
        let now = super::unix_now() + super::STALE_TURN_PROGRESS_TIMEOUT_SECS + 60;
        let expired = relay.expire_stale_turn_liveness(now);
        assert_eq!(expired, vec!["t1".to_string()]);
        let job = push_rx
            .try_recv()
            .expect("a stalled turn must enqueue a push");
        assert_eq!(job.kind, super::PushKind::Error);
        assert_eq!(job.thread_id, "t1");
    }

    #[test]
    fn unregister_push_subscription_is_scoped_to_the_device() {
        let mut relay = test_relay();
        let sub = |endpoint: &str, device: &str| super::PushSubscription {
            endpoint: endpoint.to_string(),
            p256dh: "p".to_string(),
            auth: "a".to_string(),
            device_id: device.to_string(),
            created_at: 0,
        };
        relay.push_subscriptions.insert(
            "deviceA".to_string(),
            vec![sub("https://push/A", "deviceA")],
        );
        relay.push_subscriptions.insert(
            "deviceB".to_string(),
            vec![sub("https://push/B", "deviceB")],
        );
        // deviceB must not be able to unregister deviceA's endpoint.
        relay.unregister_push_subscription("deviceB", "https://push/A");
        assert!(
            relay.push_subscriptions.contains_key("deviceA"),
            "A's subscription must survive B's cross-device unregister"
        );
        // deviceA can unregister its own.
        relay.unregister_push_subscription("deviceA", "https://push/A");
        assert!(!relay.push_subscriptions.contains_key("deviceA"));
    }

    fn run_with_status(id: &str, status: RunStatus) -> WorkflowRun {
        let mut run = WorkflowRun::new(
            id.to_string(),
            "wf".to_string(),
            "parent".to_string(),
            "anchor".to_string(),
            "/tmp/project".to_string(),
            "device".to_string(),
        );
        run.set_status(status);
        run
    }

    fn test_thread(id: &str, cwd: &str) -> ThreadSummaryView {
        ThreadSummaryView {
            workspace_trusted: false,
            id: id.to_string(),
            name: None,
            preview: id.to_string(),
            cwd: cwd.to_string(),
            updated_at: 0,
            source: "fake".to_string(),
            status: "idle".to_string(),
            model_provider: "fake".to_string(),
            provider: "fake".to_string(),
            forked_from: None,
            renamed: false,
            flagged: false,
            terminal: false,
        }
    }

    #[test]
    fn workflow_run_view_exposes_same_cwd_locked_threads() {
        let mut relay = test_relay();
        relay.threads = vec![
            test_thread("parent", "/tmp/project"),
            test_thread("same-cwd", "/tmp/project"),
            test_thread("other-cwd", "/tmp/other"),
        ];
        relay.insert_workflow_run(run_with_status("running", RunStatus::Running));

        let view = relay
            .active_workflow_runs_view()
            .into_iter()
            .find(|run| run.id == "running")
            .expect("running workflow view");
        assert!(view.locked_thread_ids.contains(&"parent".to_string()));
        assert!(view.locked_thread_ids.contains(&"same-cwd".to_string()));
        assert!(!view.locked_thread_ids.contains(&"other-cwd".to_string()));
        let activity = relay.workflow_activity_view();
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0].id, "running");
        assert!(activity[0]
            .locked_thread_ids
            .contains(&"same-cwd".to_string()));

        relay.insert_workflow_run(run_with_status("done", RunStatus::Done));
        let done = relay
            .active_workflow_runs_view()
            .into_iter()
            .find(|run| run.id == "done")
            .expect("terminal workflow view");
        assert!(
            done.locked_thread_ids.is_empty(),
            "terminal runs should not publish live lock metadata"
        );
        assert!(
            relay
                .workflow_activity_view()
                .iter()
                .all(|run| run.id != "done"),
            "terminal workflow cards stay on the dedicated channel, not the gating projection"
        );
    }

    #[test]
    fn workflow_activity_bounds_same_cwd_locks_and_prioritizes_active_thread() {
        let mut relay = test_relay();
        relay.threads = (0..500)
            .map(|index| test_thread(&format!("same-cwd-{index:03}"), "/tmp/project"))
            .chain(std::iter::once(test_thread("parent", "/tmp/project")))
            .collect();
        relay.active_thread_id = Some("same-cwd-499".to_string());
        relay.insert_workflow_run(run_with_status("running", RunStatus::Running));

        let full = relay
            .active_workflow_runs_view()
            .into_iter()
            .find(|run| run.id == "running")
            .expect("full workflow view");
        assert!(
            full.locked_thread_ids.len() > 500,
            "the dedicated workflow channel retains the complete lock set"
        );

        let activity = relay.workflow_activity_view();
        assert_eq!(activity.len(), 1);
        assert!(
            activity[0].locked_thread_ids.len()
                <= crate::protocol::MAX_WORKFLOW_ACTIVITY_LOCKED_THREAD_IDS
        );
        assert!(activity[0]
            .locked_thread_ids
            .contains(&"parent".to_string()));
        assert!(
            activity[0]
                .locked_thread_ids
                .contains(&"same-cwd-499".to_string()),
            "the currently rendered thread must survive the bounded live projection"
        );
    }

    #[test]
    fn review_activity_bounds_concurrent_jobs_and_prioritizes_active_thread() {
        let mut relay = test_relay();
        relay.active_thread_id = Some("parent-63".to_string());
        for index in 0..64 {
            let mut job = ReviewJob::new(
                format!("review-{index:02}"),
                format!("parent-{index:02}"),
                "codex".to_string(),
                "codex".to_string(),
                None,
                ReviewMode::CleanThread,
                "/tmp/project".to_string(),
                "device".to_string(),
                relay_api::delegation::StartedBy::Person,
                None,
                1,
            );
            job.reviewer_thread_id = Some(format!("reviewer-{index:02}"));
            relay.insert_review_job(job);
        }

        let activity = relay.review_activity_view();
        let (total, blocked) = relay.review_activity_summary();
        assert_eq!(total, 64);
        assert!(!blocked);
        assert!(
            activity.len() <= crate::protocol::MAX_REVIEW_ACTIVITY_JOBS,
            "the full concurrent set belongs on the Reviews channel"
        );
        assert!(
            activity
                .iter()
                .any(|job| job.parent_thread_id == "parent-63"),
            "the active thread's exact lock identity must survive the bounded projection"
        );
    }

    #[test]
    fn restore_reconciles_non_terminal_workflow_runs() {
        // A run persisted while non-terminal must come back terminal `Interrupted`
        // (no orchestrator survives a restart); a terminal run restores unchanged.
        // This is the persistence-boundary half of restart recovery.
        let mut running = WorkflowRun::new(
            "r1".to_string(),
            "wf".to_string(),
            "parent".to_string(),
            "anchor".to_string(),
            "/tmp".to_string(),
            "device".to_string(),
        );
        running.set_status(RunStatus::Running);
        let mut done = WorkflowRun::new(
            "r2".to_string(),
            "wf".to_string(),
            "parent".to_string(),
            "anchor".to_string(),
            "/tmp".to_string(),
            "device".to_string(),
        );
        done.set_status(RunStatus::Done);

        let mut persisted = HashMap::new();
        persisted.insert("r1".to_string(), running);
        persisted.insert("r2".to_string(), done);

        // Round-trip through JSON to mirror the persistence layer, then restore.
        let json = serde_json::to_string(&persisted).expect("serialize runs");
        let decoded: HashMap<String, WorkflowRun> =
            serde_json::from_str(&json).expect("deserialize runs");
        let restored = RelayState::restored_workflow_jobs(&decoded);

        assert_eq!(restored["r1"].status, RunStatus::Interrupted);
        assert!(restored["r1"].error.is_some());
        assert_eq!(restored["r2"].status, RunStatus::Done);
        assert!(restored["r2"].error.is_none());
    }

    #[test]
    fn a_live_delegation_comes_back_settled_rather_than_running() {
        // The rule changed deliberately: it used to be dropped, which lost an accepted
        // request silently. Now it is kept and settled on the way back in — what must
        // never happen is it returning LIVE, with nothing driving it.
        // Through real JSON, because an in-memory round trip would not notice the status
        // encoding breaking.
        use crate::state::Ask;
        use relay_api::delegation::AskStatus;

        fn ask(id: &str, status: AskStatus) -> Ask {
            let mut ask = Ask::new(
                id.to_string(),
                "asker".to_string(),
                "peer".to_string(),
                "codex".to_string(),
                None,
                None,
                "do the thing".to_string(),
                "/tmp".to_string(),
                None,
                relay_api::delegation::StartedBy::Agent,
            );
            // Handed to its peer, which is what makes a live one worth keeping.
            ask.sent_at = Some(1);
            ask.set_status(status);
            ask
        }

        let mut relay = test_relay();
        relay.insert_ask(ask("live", AskStatus::Working));
        relay.insert_ask(ask("done", AskStatus::Done));

        let persisted = PersistedRelayState::from_relay(&relay);
        let mut written: Vec<&str> = persisted.asks.keys().map(String::as_str).collect();
        written.sort_unstable();
        assert_eq!(written, ["done", "live"], "both are written now");

        let json = serde_json::to_string(&persisted).expect("state encodes");
        let mut reloaded: PersistedRelayState = serde_json::from_str(&json).expect("state decodes");
        assert_eq!(
            reloaded.asks.get("done").map(|ask| ask.status),
            Some(AskStatus::Done),
            "the status survives the disk format",
        );

        reloaded
            .asks
            .insert("smuggled".to_string(), ask("smuggled", AskStatus::Working));
        let mut restored = test_relay();
        restored.apply_persisted(&reloaded);

        // Both were handed to a peer, so both stay reachable by the sweep rather than
        // being failed on the way in. What the restore side must not do is invent a peer for one that
        // never had one — that case is covered by the peerless test above.
        for id in ["live", "smuggled"] {
            assert!(
                !restored.asks.get(id).expect("kept").status.is_terminal(),
                "{id} has a peer whose transcript may hold the answer; settling it here loses that"
            );
        }
        assert_eq!(
            restored.asks.get("done").map(|ask| ask.status),
            Some(AskStatus::Done),
            "a settled one is untouched"
        );
    }

    /// An answer not yet handed back is the one thing the cap may never drop.
    #[test]
    fn making_room_never_drops_an_answer_the_asker_has_not_been_given() {
        use super::MAX_ASKS;
        use crate::state::Ask;
        let ask = |id: String, by: relay_api::delegation::StartedBy| {
            Ask::new(
                id,
                "asker".to_string(),
                "peer".to_string(),
                "codex".to_string(),
                None,
                None,
                "do the thing".to_string(),
                "/tmp".to_string(),
                None,
                by,
            )
        };
        let mut relay = test_relay();
        for index in 0..MAX_ASKS - 1 {
            relay.insert_ask(ask(
                format!("live-{index:03}"),
                relay_api::delegation::StartedBy::Agent,
            ));
        }
        let mut answered = ask(
            "answered".to_string(),
            relay_api::delegation::StartedBy::Agent,
        );
        answered.finish("the answer");
        assert!(answered.owed_to_asker());
        relay.insert_ask(answered);

        relay.insert_ask(ask(
            "next".to_string(),
            relay_api::delegation::StartedBy::Agent,
        ));

        assert!(
            relay.asks.contains_key("answered"),
            "better past the cap than an answer lost"
        );
    }

    /// The Agents panel only refetches when this key moves, so a decision that
    /// changes nothing else must still move it or the card stays "pending".
    #[test]
    fn deciding_a_model_request_moves_the_reviews_revision() {
        use crate::state::delegation::{ModelDecision, ModelRequest};
        use crate::state::Ask;

        let mut relay = test_relay();
        let mut ask = Ask::new(
            "ask-1".to_string(),
            "asker".to_string(),
            "peer".to_string(),
            "fake".to_string(),
            None,
            None,
            "have a look".to_string(),
            "/tmp".to_string(),
            None,
            relay_api::delegation::StartedBy::Agent,
        );
        ask.model_request = Some(ModelRequest {
            model: "claude-fable-5-1[1m]".to_string(),
            ..ModelRequest::default()
        });
        relay.insert_ask(ask);
        let before = relay.reviews_revision();
        relay.update_ask("ask-1", |ask| {
            if let Some(request) = ask.model_request.as_mut() {
                request.decision = ModelDecision::Allowed;
            }
        });
        assert_ne!(relay.reviews_revision(), before);

        // Reusing a peer keeps its id; starting within the same second must
        // still refresh "Starting…" into the actual model shown on the card.
        relay.update_ask("ask-1", |ask| {
            ask.peer_model = Some("fake-echo".to_string());
        });
        let before_start = relay.reviews_revision();
        let timestamp = relay.ask("ask-1").unwrap().updated_at;
        relay.update_ask("ask-1", |ask| {
            ask.sent_at = Some(timestamp);
            ask.updated_at = timestamp;
        });
        assert_ne!(relay.reviews_revision(), before_start);
    }

    #[test]
    fn asks_view_stamps_the_asker_provider_from_the_thread_list() {
        // Inbound cards on the peer's Agents panel need the asker's logo. peer_provider
        // names the viewed thread (us), so the view has to carry asker_provider itself.
        use crate::state::Ask;
        use relay_api::delegation::AskStatus;

        let mut relay = test_relay();
        let mut asker = test_thread("asker", "/tmp");
        asker.provider = "claude_code".to_string();
        relay.threads = vec![asker, test_thread("peer", "/tmp")];

        let mut ask = Ask::new(
            "ask-1".to_string(),
            "asker".to_string(),
            "peer".to_string(),
            "codex".to_string(),
            None,
            None,
            "have a look".to_string(),
            "/tmp".to_string(),
            None,
            relay_api::delegation::StartedBy::Agent,
        );
        ask.set_status(AskStatus::Done);
        relay.insert_ask(ask);

        let views = relay.asks_view();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].peer_provider, "codex");
        assert_eq!(
            views[0].asker_provider.as_deref(),
            Some("claude_code"),
            "the asker's provider is stamped for the inbound logo"
        );
    }

    #[test]
    fn removed_ask_sessions_are_unavailable_without_losing_the_answer() {
        let mut relay = test_relay();
        relay.threads = vec![test_thread("asker", "/tmp"), test_thread("peer", "/tmp")];
        let mut ask = crate::state::Ask::new(
            "ask-removed".to_string(),
            "asker".to_string(),
            "peer".to_string(),
            "codex".to_string(),
            None,
            None,
            "check the parser".to_string(),
            "/tmp".to_string(),
            None,
            relay_api::delegation::StartedBy::Agent,
        );
        ask.finish("The parser is correct.");
        relay.insert_ask(ask);
        let before = relay.reviews_revision();
        let live = relay.reviews_response(None).asks.remove(0);
        assert!(live.asker_available && live.peer_available);

        relay.remove_thread("peer");
        let removed = relay.reviews_response(None).asks.remove(0);
        assert!(removed.asker_available);
        assert!(!removed.peer_available);
        assert_eq!(removed.peer_thread_id, "peer");
        assert_eq!(removed.result.as_deref(), Some("The parser is correct."));
        assert_ne!(relay.reviews_revision(), before);

        relay.remove_thread("asker");
        assert!(!relay.reviews_response(None).asks[0].asker_available);
        assert_eq!(
            relay.ask("ask-removed").unwrap().answer.as_deref(),
            Some("The parser is correct.")
        );
    }

    #[test]
    fn ask_availability_requires_a_loaded_session_and_tracks_list_changes() {
        let mut relay = test_relay();
        relay
            .register_identity_session_binding("codex", "asker")
            .unwrap();
        relay
            .register_identity_session_binding("codex", "peer")
            .unwrap();
        relay.insert_ask(crate::state::Ask::new(
            "ask-paged".to_string(),
            "asker".to_string(),
            "peer".to_string(),
            "codex".to_string(),
            None,
            None,
            "check the parser".to_string(),
            "/tmp".to_string(),
            None,
            relay_api::delegation::StartedBy::Agent,
        ));
        assert!(relay.threads.is_empty());
        let before = relay.reviews_revision();
        assert!(!relay.asks_view()[0].peer_available);
        relay
            .thread_workspace
            .entry("peer".to_string())
            .or_default()
            .history = Some(crate::state::workspace_scope::ThreadHistoryWorkspace::capture("/tmp"));
        assert!(relay.thread_history_cwd("peer").is_some());
        assert!(!relay.asks_view()[0].peer_available);

        relay.threads.push(test_thread("peer", "/tmp"));
        assert!(relay.asks_view()[0].peer_available);
        assert_ne!(relay.reviews_revision(), before);
        let loaded = relay.reviews_revision();
        relay.threads.clear();
        assert!(!relay.asks_view()[0].peer_available);
        assert_ne!(relay.reviews_revision(), loaded);

        relay.ensure_runtime_for_thread("peer").current_cwd = "/tmp".to_string();
        assert!(relay.asks_view()[0].peer_available);
        let running = relay.reviews_revision();
        relay.remove_thread("peer");
        assert!(!relay.asks_view()[0].peer_available);
        assert_ne!(relay.reviews_revision(), running);
    }

    #[test]
    fn asks_view_fills_an_empty_peer_provider_from_the_thread_list() {
        // Reusing an existing peer can leave peer_provider "" when the runtime has no
        // summary yet. Outbound Agents cards group on that field → "another agent".
        use crate::state::Ask;
        use relay_api::delegation::AskStatus;

        let mut relay = test_relay();
        let mut peer = test_thread("peer", "/tmp");
        peer.provider = "codex".to_string();
        relay.threads = vec![test_thread("asker", "/tmp"), peer];

        let mut ask = Ask::new(
            "ask-1".to_string(),
            "asker".to_string(),
            "peer".to_string(),
            String::new(),
            None,
            None,
            "have a look".to_string(),
            "/tmp".to_string(),
            None,
            relay_api::delegation::StartedBy::Agent,
        );
        ask.set_status(AskStatus::Done);
        relay.insert_ask(ask);

        let views = relay.asks_view();
        assert_eq!(
            views[0].peer_provider, "codex",
            "empty peer_provider must be filled from the peer thread"
        );
    }

    #[test]
    fn provider_hint_for_thread_reads_search_routing_hints() {
        // Creation and asks_view both stamp via this helper; a searched peer that is
        // off the normal page still has to yield a durable provider.
        let mut relay = test_relay();
        relay.threads = vec![];
        let mut hint = test_thread("searched-peer", "/tmp");
        hint.provider = "codex".to_string();
        relay.remember_search_routing_hint(&hint);
        assert_eq!(
            relay.provider_hint_for_thread("searched-peer").as_deref(),
            Some("codex")
        );

        let mut ask = crate::state::Ask::new(
            "ask-1".to_string(),
            "asker".to_string(),
            "searched-peer".to_string(),
            String::new(),
            None,
            None,
            "have a look".to_string(),
            "/tmp".to_string(),
            None,
            relay_api::delegation::StartedBy::Agent,
        );
        ask.set_status(relay_api::delegation::AskStatus::Done);
        relay.insert_ask(ask);
        assert_eq!(relay.asks_view()[0].peer_provider, "codex");
    }

    #[test]
    fn asks_view_prefers_the_provider_persisted_on_the_ask() {
        // The client's sidebar only keeps ~120 rows; the asker of an old inbound
        // card is often gone from that page. The Ask record has to carry its own
        // stamp or the panel invents a fake logo.
        use crate::state::Ask;
        use relay_api::delegation::AskStatus;

        let mut relay = test_relay();
        // Deliberately empty — the live list cannot help.
        relay.threads = vec![];

        let mut ask = Ask::new(
            "ask-1".to_string(),
            "asker-gone-from-sidebar".to_string(),
            "peer".to_string(),
            "codex".to_string(),
            None,
            None,
            "have a look".to_string(),
            "/tmp".to_string(),
            None,
            relay_api::delegation::StartedBy::Agent,
        );
        ask.asker_provider = Some("claude_code".to_string());
        ask.set_status(AskStatus::Done);
        relay.insert_ask(ask);

        let views = relay.asks_view();
        assert_eq!(views[0].asker_provider.as_deref(), Some("claude_code"));
    }

    #[test]
    fn reviews_response_lists_only_ask_previews() {
        // The Reviews channel backs a compact ledger. The full exchange already lives in
        // the two session transcripts, so cloning it here made opening Agents wait on a
        // payload that grew with every agent-written prompt and answer.
        use crate::state::Ask;

        let mut relay = test_relay();
        relay.threads = vec![test_thread("asker", "/tmp"), test_thread("peer", "/tmp")];

        let full_message = format!(
            "## Investigate the retry loop\n\n{}QUESTION_BODY_MUST_NOT_BE_LISTED",
            "question context ".repeat(2_000)
        );
        let full_answer = format!(
            "- Fixed the backoff and verified the focused tests. {}ANSWER_BODY_MUST_NOT_BE_LISTED",
            "implementation detail ".repeat(2_000)
        );
        let mut ask = Ask::new(
            "ask-large".to_string(),
            "asker".to_string(),
            "peer".to_string(),
            "codex".to_string(),
            None,
            None,
            full_message.clone(),
            "/tmp".to_string(),
            None,
            relay_api::delegation::StartedBy::Agent,
        );
        ask.finish(full_answer.clone());
        relay.insert_ask(ask);

        let response = relay.reviews_response(None);
        let listed = response.asks.first().expect("listed ask");
        assert_eq!(listed.title, "Investigate the retry loop");
        assert_eq!(
            listed.message, listed.title,
            "legacy alias stays in lockstep"
        );
        assert!(
            listed.result.as_ref().is_some_and(|result| {
                result.starts_with("Fixed the backoff and verified the focused tests.")
                    && result.ends_with('…')
                    && result.chars().count() <= 161
            }),
            "the result is the same bounded, one-line preview shown by the ledger"
        );
        assert_eq!(listed.answer, listed.result);

        let json = serde_json::to_string(&response).expect("reviews response serializes");
        assert!(
            json.len() < 1_024,
            "one huge ask should still produce a sub-KiB list payload; got {} bytes",
            json.len()
        );
        assert!(!json.contains("QUESTION_BODY_MUST_NOT_BE_LISTED"));
        assert!(!json.contains("ANSWER_BODY_MUST_NOT_BE_LISTED"));
        assert_eq!(
            relay.ask("ask-large").map(|ask| ask.message.as_str()),
            Some(full_message.as_str()),
            "previewing the list must not truncate the durable ask record"
        );
        assert_eq!(
            relay.ask("ask-large").and_then(|ask| ask.answer.as_deref()),
            Some(full_answer.as_str()),
            "the peer transcript handoff still needs the complete stored answer"
        );
    }

    #[test]
    fn the_panel_is_sent_the_newest_handovers_only() {
        // A handover's record lasts as long as its transcript rows do, and every panel
        // refresh carries the list, so it is bounded the way asks are.
        let mut relay = test_relay();
        for n in 1..=(super::MAX_HANDOVER_LINKS as u64 + 6) {
            relay.injections.put_handover(super::HandoverMark {
                id: format!("handover-{n}"),
                source_thread_id: format!("source-{n}"),
                target_thread_id: format!("target-{n}"),
                status: "done".to_string(),
                created_at: n,
                ..super::HandoverMark::default()
            });
        }

        let links = relay.reviews_response(None).handover_links;
        assert_eq!(links.len(), super::MAX_HANDOVER_LINKS);
        let listed = |id: &str| links.iter().any(|link| link.id == id);
        assert!(listed(&format!(
            "handover-{}",
            super::MAX_HANDOVER_LINKS + 6
        )));
        assert!(listed("handover-7"));
        assert!(!listed("handover-6"), "the oldest go first");
    }

    #[test]
    fn session_and_relationship_titles_resolve_previews_without_a_client_page() {
        use crate::state::Ask;

        let mut relay = test_relay();
        let mut asker = test_thread("asker", "/tmp");
        asker.preview = "## Context\n\n检查中文路由".into();
        let mut peer = test_thread("peer", "/tmp");
        peer.preview = "```rust\nfn example() {}\n```\n\n## 修复 retry-loop\n\nDo not display these instructions.".into();
        relay.upsert_thread(asker);
        relay.upsert_thread(peer);
        assert_eq!(
            relay
                .threads
                .iter()
                .find(|t| t.id == "peer")
                .unwrap()
                .name
                .as_deref(),
            Some("修复 retry-loop")
        );
        assert_eq!(
            relay.custom_thread_name_count(),
            0,
            "automatic titles are not persisted renames"
        );
        relay.insert_ask(Ask::new(
            "ask-preview".into(),
            "asker".into(),
            "peer".into(),
            "codex".into(),
            None,
            None,
            "A different follow-up task".into(),
            "/tmp".into(),
            None,
            relay_api::delegation::StartedBy::Agent,
        ));
        relay.injections.put_handover(super::HandoverMark {
            id: "handover-preview".into(),
            source_thread_id: "asker".into(),
            target_thread_id: "peer".into(),
            source_cwd: "/tmp".into(),
            target_cwd: "/tmp".into(),
            status: "done".into(),
            ..super::HandoverMark::default()
        });
        let response = relay.reviews_response(None);
        assert_eq!(
            response.asks[0].peer_title.as_deref(),
            Some("修复 retry-loop")
        );
        let ask = serde_json::to_value(&response.asks[0]).unwrap();
        assert_eq!(ask["asker_title"], "检查中文路由");
        assert_eq!(
            response.handover_links[0].source_title.as_deref(),
            Some("检查中文路由")
        );
        assert_eq!(
            response.handover_links[0].target_title.as_deref(),
            Some("修复 retry-loop")
        );
        let before = relay.reviews_revision();
        relay.set_thread_custom_name("asker", Some("用户改过的名称".into()));
        assert_ne!(relay.reviews_revision(), before);
        let before = relay.reviews_revision();
        let peer = relay.threads.iter_mut().find(|t| t.id == "peer").unwrap();
        peer.name = None;
        peer.preview = "---\n\n更新后的标题".into();
        assert_ne!(relay.reviews_revision(), before);
        assert_eq!(
            relay.reviews_response(None).asks[0].peer_title.as_deref(),
            Some("更新后的标题")
        );
        let full_title = format!("中文 {} 尾部搜索词 🦭", "长标题".repeat(40));
        let mut peer = relay
            .threads
            .iter()
            .find(|t| t.id == "peer")
            .unwrap()
            .clone();
        peer.name = None;
        peer.preview = format!("## Context\n\n## {full_title}\n\nDo not display this body.");
        relay.upsert_thread(peer);
        assert_eq!(
            relay
                .threads
                .iter()
                .find(|t| t.id == "peer")
                .unwrap()
                .name
                .as_deref(),
            Some(full_title.as_str()),
            "only the displayed label is shortened; search retains the full title"
        );
        assert_eq!(
            relay.reviews_response(None).asks[0].peer_title.as_deref(),
            Some(full_title.as_str())
        );
        let remote_threads = crate::protocol::ThreadsResponse {
            threads: relay.threads.clone(),
            unavailable_providers: Vec::new(),
        }
        .compact_for(crate::protocol::ThreadsResponseCompactProfile::RemoteSurface);
        let compacted = remote_threads
            .threads
            .iter()
            .find(|t| t.id == "peer")
            .unwrap();
        assert_eq!(
            compacted.name.as_deref(),
            Some(format!("{}...", full_title.chars().take(93).collect::<String>()).as_str())
        );
        assert!(!compacted.renamed);
        assert_eq!(
            relay.reviews_response(None).asks[0].peer_title.as_deref(),
            Some(full_title.as_str()),
            "the remote list is compacted, but relationship titles retain the tail"
        );
    }

    #[test]
    fn a_listed_ask_is_titled_by_the_session_it_went_to() {
        // Every round with one peer is one group in the panel, and a group reads by the
        // session's name, as a handover card does — not by whichever brief came last.
        use crate::state::Ask;

        let mut relay = test_relay();
        let mut peer = test_thread("peer", "/tmp");
        peer.name = Some("Held failure → remove feature".to_string());
        relay.threads = vec![
            test_thread("asker", "/tmp"),
            peer,
            test_thread("unnamed", "/tmp"),
        ];
        for (id, peer) in [("ask-named", "peer"), ("ask-unnamed", "unnamed")] {
            relay.insert_ask(Ask::new(
                id.to_string(),
                "asker".to_string(),
                peer.to_string(),
                "codex".to_string(),
                None,
                None,
                "Fixed the MAXASKS finding; please look again".to_string(),
                "/tmp".to_string(),
                None,
                relay_api::delegation::StartedBy::Agent,
            ));
        }

        let asks = relay.reviews_response(None).asks;
        let title = |id: &str| {
            asks.iter()
                .find(|ask| ask.id == id)
                .and_then(|ask| ask.peer_title.clone())
        };
        assert_eq!(
            title("ask-named").as_deref(),
            Some("Held failure → remove feature")
        );
        assert_eq!(title("ask-unnamed").as_deref(), Some("unnamed"));

        // A session is named after it starts, so the name has to move the key the panel
        // refetches on, or a delegation keeps its brief's first line until it settles.
        let before = relay.reviews_revision();
        relay
            .threads
            .iter_mut()
            .find(|thread| thread.id == "unnamed")
            .expect("peer")
            .name = Some("Audit round 6".to_string());
        assert_ne!(relay.reviews_revision(), before);
        let before = relay.reviews_revision();
        relay
            .threads
            .iter_mut()
            .find(|thread| thread.id == "asker")
            .expect("asker")
            .name = Some("Not a peer".to_string());
        assert_ne!(
            relay.reviews_revision(),
            before,
            "the incoming picker also names the asking session"
        );
    }

    #[test]
    fn a_rounds_findings_move_the_reviews_revision_on_their_own() {
        let mut relay = test_relay();
        let mut job = ReviewJob::new(
            "review-1".to_string(),
            "parent".to_string(),
            "codex".to_string(),
            "codex".to_string(),
            None,
            ReviewMode::CleanThread,
            "/tmp/project".to_string(),
            "device".to_string(),
            relay_api::delegation::StartedBy::Person,
            None,
            1,
        );
        job.set_status(crate::state::ReviewJobStatus::Complete);
        relay.insert_review_job(job);
        let round = crate::protocol::ReviewRoundView {
            round: 1,
            started_at: 5,
            ..crate::protocol::ReviewRoundView::default()
        };
        relay.injections.put_review(super::ReviewMark {
            id: "review-1".to_string(),
            parent_thread_id: "parent".to_string(),
            rounds: vec![round.clone()],
            ..super::ReviewMark::default()
        });
        let before = relay.reviews_revision();

        relay.injections.put_review(super::ReviewMark {
            id: "review-1".to_string(),
            parent_thread_id: "parent".to_string(),
            rounds: vec![crate::protocol::ReviewRoundView {
                verdict: Some("needs_changes".to_string()),
                finished_at: Some(9),
                ..round
            }],
            ..super::ReviewMark::default()
        });
        assert_ne!(
            before,
            relay.reviews_revision(),
            "the panel lists what the round found, so it has to refetch"
        );
    }

    #[test]
    fn a_goals_plan_moves_the_reviews_revision_within_the_same_second() {
        let mut relay = test_relay();
        let mut goal = crate::state::Goal::new("g".into(), "t".into(), "ship it".into());
        goal.plan(&["Design".into(), "Build".into()]).unwrap();
        relay.set_goal(goal);
        let pinned = |relay: &mut RelayState| {
            relay.update_goal("t", |goal| goal.updated_at = 7);
            relay.reviews_revision()
        };
        let before = pinned(&mut relay);

        relay.update_goal("t", |goal| {
            goal.move_step(1, crate::state::GoalStepStatus::Done, Some("ok"))
                .unwrap()
        });
        let moved = pinned(&mut relay);
        assert_ne!(before, moved, "the panel draws each step's state");

        relay.update_goal("t", |goal| goal.options = vec!["Use high".into()]);
        assert_ne!(moved, pinned(&mut relay), "and the answers it offers");
    }

    #[test]
    fn a_restart_does_not_throw_away_an_answer_the_peer_already_wrote() {
        // The sweep settles a live ask by reading its peer's transcript — that is what
        // drives one. Failing every live ask on the way in takes the ask out of the
        // sweep's reach, so an answer written just before the restart is lost AND a
        // failure that did not happen is written back over it.
        use crate::state::Ask;
        use relay_api::delegation::AskStatus;

        let mut started = Ask::new(
            "started".to_string(),
            "asker".to_string(),
            "peer-thread".to_string(),
            "codex".to_string(),
            None,
            None,
            "do the thing".to_string(),
            "/tmp".to_string(),
            None,
            relay_api::delegation::StartedBy::Agent,
        );
        started.set_status(AskStatus::Working);
        started.sent_at = Some(1);

        let mut never_started = started.clone();
        never_started.id = "never-started".to_string();
        never_started.peer_thread_id = String::new();
        never_started.sent_at = None;

        let mut relay = test_relay();
        relay.insert_ask(started);
        relay.insert_ask(never_started);

        let persisted = PersistedRelayState::from_relay(&relay);
        let mut restored = test_relay();
        restored.apply_persisted(&persisted);

        assert!(
            !restored
                .asks
                .get("started")
                .expect("kept")
                .status
                .is_terminal(),
            "its peer exists and may have answered; the sweep must still be able to settle it"
        );
        assert!(
            restored
                .asks
                .get("never-started")
                .expect("kept")
                .status
                .is_terminal(),
            "no peer was ever started, so nothing can recover it and it must not sit live"
        );
    }

    #[test]
    fn a_delegate_that_was_under_way_comes_back_as_interrupted_not_as_nothing() {
        // Dropping a live delegation on restart loses an accepted request silently: the
        // person was told it was under way and then finds no trace of it. Kept, and
        // reconciled the way a workflow run is, so it comes back saying what happened
        // instead of coming back running with nothing behind it.
        use crate::state::Ask;
        use relay_api::delegation::AskStatus;

        fn ask(id: &str, status: AskStatus) -> Ask {
            let mut ask = Ask::new(
                id.to_string(),
                "asker".to_string(),
                "peer".to_string(),
                "codex".to_string(),
                None,
                None,
                "do the thing".to_string(),
                "/tmp".to_string(),
                None,
                relay_api::delegation::StartedBy::Agent,
            );
            ask.set_status(status);
            ask
        }

        let mut relay = test_relay();
        let mut under_way = ask("under-way", AskStatus::Working);
        // Never got a peer, so nothing can recover it — the case that must come back settled.
        under_way.peer_thread_id = String::new();
        relay.insert_ask(under_way);
        relay.insert_ask(ask("done", AskStatus::Done));

        let persisted = PersistedRelayState::from_relay(&relay);
        let json = serde_json::to_string(&persisted).expect("state encodes");
        let reloaded: PersistedRelayState = serde_json::from_str(&json).expect("state decodes");

        let mut restored = test_relay();
        restored.apply_persisted(&reloaded);

        let back = restored.asks.get("under-way").expect("the record survives");
        assert!(
            back.status.is_terminal(),
            "nothing is driving it after a restart, so it must not come back live"
        );
        assert!(
            back.error.as_deref().unwrap_or("").contains("restart"),
            "and it must say why it stopped: {:?}",
            back.error
        );
        assert_eq!(
            restored.asks.get("done").map(|a| a.status),
            Some(AskStatus::Done),
            "a settled one is untouched"
        );
    }

    #[test]
    fn workflow_runs_persist_and_reconcile_end_to_end() {
        // The fuller round-trip the reviewers asked for: through
        // PersistedRelayState::from_relay (writer) and apply_persisted (restore),
        // not just the inner map. A non-terminal run survives persistence and comes
        // back Interrupted; a terminal run round-trips unchanged.
        let mut relay = test_relay();
        relay.insert_workflow_run(run_with_status("r1", RunStatus::Running));
        relay.insert_workflow_run(run_with_status("r2", RunStatus::Done));

        let persisted = PersistedRelayState::from_relay(&relay);
        assert_eq!(
            persisted.workflow_jobs.len(),
            2,
            "the writer persists non-terminal runs too (unlike review jobs)",
        );

        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        assert_eq!(
            restored.workflow_run("r1").unwrap().status,
            RunStatus::Interrupted,
        );
        assert!(restored.workflow_run("r1").unwrap().error.is_some());
        assert_eq!(restored.workflow_run("r2").unwrap().status, RunStatus::Done);
    }

    #[test]
    fn orchestrator_pin_persists_device_and_persona() {
        let mut relay = test_relay();
        relay.orchestrator_thread_id = Some("orch-thread".to_string());
        relay.orchestrator_device_id = Some("device-1".to_string());
        relay.orchestrator_system_prompt = Some("You are the Orchestrator.".to_string());
        relay.orchestrator_system_prompt_version = Some(2);

        let persisted = PersistedRelayState::from_relay(&relay);
        assert_eq!(
            persisted.orchestrator_device_id.as_deref(),
            Some("device-1")
        );
        assert_eq!(
            persisted.orchestrator_system_prompt.as_deref(),
            Some("You are the Orchestrator.")
        );
        assert_eq!(persisted.orchestrator_system_prompt_version, Some(2));

        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        assert_eq!(
            restored.orchestrator_thread_id.as_deref(),
            Some("orch-thread")
        );
        assert_eq!(restored.orchestrator_device_id.as_deref(), Some("device-1"));
        assert_eq!(
            restored.orchestrator_system_prompt.as_deref(),
            Some("You are the Orchestrator.")
        );
        assert_eq!(restored.orchestrator_system_prompt_version, Some(2));
        assert_eq!(
            restored.orchestrator_tools_device("orch-thread").as_deref(),
            Some("device-1")
        );
    }

    fn team_run_with_status(id: &str, status: TeamRunStatus) -> TeamRun {
        let mut run = TeamRun::new(
            id.to_string(),
            crate::state::TaskSpec::default(),
            "/tmp/wt".to_string(),
            "device".to_string(),
        );
        run.tl_thread_id = "tl-1".to_string();
        run.status = status;
        run
    }

    #[test]
    fn materializing_a_deferred_binding_rekeys_no_relay_domain_reference() {
        use crate::state::{ApprovalKind, Ask, Goal, PendingApproval, PendingAskUserQuestion};

        let mut relay = test_relay();
        let pending_handle = "claude-pending-domain-1";
        let real_handle = "claude-sdk-domain-1";
        let mut summary = test_thread(pending_handle, "/tmp/project");
        summary.provider = "claude_code".to_string();
        summary.source = "claude_code".to_string();
        let stable_id = relay
            .adopt_deferred_provider_summary("claude_code", &mut summary)
            .expect("deferred adoption")
            .session_id;
        relay.activate_thread(
            summary,
            "/tmp/project",
            "sonnet",
            "never",
            "workspace-write",
            "medium",
            "device-1",
        );

        relay.create_project("project-1".to_string(), "Project".to_string());
        relay
            .assign_thread_to_project(&stable_id, "project-1")
            .expect("project assignment");
        relay.set_thread_custom_name(&stable_id, Some("Stable title".to_string()));
        relay.set_thread_flag(&stable_id, true);
        relay.set_thread_workspace(&stable_id, Some("/tmp/project"));
        relay.set_goal(Goal::new(
            "goal-1".to_string(),
            stable_id.clone(),
            "keep the id".to_string(),
        ));
        relay.insert_ask(Ask::new(
            "ask-1".to_string(),
            stable_id.clone(),
            stable_id.clone(),
            "claude_code".to_string(),
            None,
            None,
            "check identity".to_string(),
            "/tmp/project".to_string(),
            None,
            relay_api::delegation::StartedBy::Agent,
        ));
        let ask_token = relay.ask_token_for_thread(&stable_id);

        let mut review = ReviewJob::new(
            "review-1".to_string(),
            stable_id.clone(),
            "claude_code".to_string(),
            "claude_code".to_string(),
            None,
            ReviewMode::CleanThread,
            "/tmp/project".to_string(),
            "device-1".to_string(),
            relay_api::delegation::StartedBy::Person,
            None,
            1,
        );
        review.reviewer_thread_id = Some(stable_id.clone());
        relay.insert_review_job(review);
        relay.register_reviewer_thread(stable_id.clone(), stable_id.clone());

        let mut workflow = WorkflowRun::new(
            "workflow-1".to_string(),
            "code-flow".to_string(),
            stable_id.clone(),
            "anchor-1".to_string(),
            "/tmp/project".to_string(),
            "device-1".to_string(),
        );
        workflow
            .step_threads
            .insert("review".to_string(), stable_id.clone());
        relay.insert_workflow_run(workflow);
        let mut team = team_run_with_status("team-1", TeamRunStatus::Running);
        team.tl_thread_id = stable_id.clone();
        relay.insert_team_run(team);
        relay.orchestrator_thread_id = Some(stable_id.clone());

        relay.add_pending_approval(PendingApproval {
            request_id: "approval-1".to_string(),
            raw_request_id: serde_json::json!("approval-1"),
            kind: ApprovalKind::Command,
            thread_id: stable_id.clone(),
            summary: "true".to_string(),
            detail: None,
            command: Some("true".to_string()),
            cwd: Some("/tmp/project".to_string()),
            context_preview: None,
            requested_permissions: None,
            available_decisions: vec!["approve".to_string(), "deny".to_string()],
            supports_session_scope: false,
        });
        relay.add_pending_ask_user_question(PendingAskUserQuestion {
            request_id: "question-1".to_string(),
            tool_use_id: "tool-1".to_string(),
            thread_id: stable_id.clone(),
            requested_at: 1,
            arrival_seq: 0,
            questions: Vec::new(),
        });
        relay.set_watched_threads("surface-1", "device-1", vec![stable_id.clone()]);
        relay.focus_thread_runtime(&stable_id, "device-1");

        assert_eq!(
            relay
                .materialize_deferred_session_binding("claude_code", pending_handle, real_handle,)
                .expect("binding update"),
            Some(stable_id.clone()),
        );

        assert_eq!(relay.active_thread_id.as_deref(), Some(stable_id.as_str()));
        assert!(relay.runtime_for_thread(&stable_id).is_some());
        assert!(relay.runtime_for_thread(pending_handle).is_none());
        assert!(relay.runtime_for_thread(real_handle).is_none());
        assert!(relay.threads.iter().any(|thread| thread.id == stable_id));
        assert_eq!(
            relay
                .project_for_thread(&stable_id)
                .map(|project| project.id.as_str()),
            Some("project-1"),
        );
        assert_eq!(
            relay.thread_custom_name(&stable_id).as_deref(),
            Some("Stable title")
        );
        assert!(relay.thread_flagged(&stable_id));
        assert_eq!(
            relay.thread_workspace(&stable_id).pinned.as_deref(),
            Some("/tmp/project"),
        );
        assert_eq!(
            relay
                .goal_for_thread(&stable_id)
                .map(|goal| goal.thread_id.as_str()),
            Some(stable_id.as_str()),
        );
        assert_eq!(relay.asks_of_asker(&stable_id).len(), 1);
        assert_eq!(
            relay.thread_for_ask_token(&ask_token).as_deref(),
            Some(stable_id.as_str())
        );
        let review = relay.review_job("review-1").expect("review");
        assert_eq!(review.parent_thread_id, stable_id);
        assert_eq!(
            review.reviewer_thread_id.as_deref(),
            Some(stable_id.as_str())
        );
        assert_eq!(
            relay
                .reviewer_threads
                .get(&stable_id)
                .map(|record| record.parent_thread_id.as_str()),
            Some(stable_id.as_str()),
        );
        let workflow = relay.workflow_run("workflow-1").expect("workflow");
        assert_eq!(workflow.parent_thread_id, stable_id);
        assert_eq!(workflow.step_threads.get("review"), Some(&stable_id));
        assert_eq!(relay.team_run("team-1").unwrap().tl_thread_id, stable_id);
        assert_eq!(
            relay.orchestrator_thread_id.as_deref(),
            Some(stable_id.as_str())
        );
        assert_eq!(relay.pending_approvals["approval-1"].thread_id, stable_id,);
        assert_eq!(
            relay.pending_ask_user_questions["question-1"].thread_id,
            stable_id,
        );
        assert!(relay.device_watches_thread("device-1", &stable_id));
        assert_eq!(
            relay
                .resolve_session_target(&stable_id)
                .expect("materialized target")
                .provider_handle,
            real_handle,
        );
    }

    fn cloud_backend() -> relay_api::orchestration::OrchestrationBackendRef {
        relay_api::orchestration::OrchestrationBackendRef::Cloud {
            protocol_version: relay_api::orchestration::SupportedProtocolVersion::current(),
            driver_version: relay_api::orchestration::DriverVersion::new("driver.1").unwrap(),
            cloud_run_id: relay_api::orchestration::DriverRunId::new("cloud-run-1").unwrap(),
        }
    }

    #[test]
    fn unstamped_pair_lead_thread_attributes_to_pair_role() {
        let mut relay = test_relay();
        let mut run = team_run_with_status("pair-run", TeamRunStatus::Running);
        run.team_id = Some(relay_api::team::BUILTIN_PAIR_TEAM_ID.to_string());
        run.team_structure = relay_api::team::TeamStructure::pair();
        relay.insert_team_run(run);

        let attribution = relay.thread_attribution("tl-1");
        assert_eq!(attribution.role.as_deref(), Some("pair"));
        assert_eq!(
            attribution.team_id.as_deref(),
            Some(relay_api::team::BUILTIN_PAIR_TEAM_ID)
        );
    }

    fn inert_team_run_with_status(id: &str, status: TeamRunStatus) -> TeamRun {
        let mut run = team_run_with_status(id, status);
        run.orchestration_backend = cloud_backend();
        run
    }

    #[test]
    fn inert_team_runs_do_not_lock_threads_or_worktrees() {
        let mut relay = test_relay();
        let mut inert = inert_team_run_with_status("future", TeamRunStatus::Paused);
        inert.cwd = "/tmp/task-future".to_string();
        inert.tl_thread_id = "tl-future".to_string();
        relay.insert_team_run(inert);

        assert!(
            !relay.is_thread_team_locked("tl-future"),
            "an inert owned thread must not be treated as locally locked"
        );
        assert_eq!(
            relay.team_thread_gate("tl-future"),
            TeamThreadGate::Free,
            "an inert paused TL is visible history, not a conversable local seat"
        );
        assert_eq!(relay.seat_run_id_for_thread("tl-future"), None);
        assert!(
            relay.thread_is_retained_team_seat("tl-future"),
            "inert retained ownership is still durable seat identity"
        );
        assert_eq!(
            relay
                .retained_seat_run_id_for_thread("tl-future")
                .as_deref(),
            Some("future")
        );
        assert_eq!(
            relay.team_run_cwd_for_thread("tl-future").as_deref(),
            Some("/tmp/task-future"),
            "authorization still needs the owning run's path scope"
        );
        assert!(
            !relay.is_cwd_team_locked("/tmp/task-future/src"),
            "an inert run must not retain workspace authority"
        );

        let mut terminal = team_run_with_status("terminal", TeamRunStatus::Done);
        terminal.cwd = "/tmp/task-terminal".to_string();
        terminal.tl_thread_id = "tl-terminal".to_string();
        relay.insert_team_run(terminal);
        assert_eq!(
            relay.team_run_cwd_for_thread("tl-terminal"),
            None,
            "terminal lingering questions must fall back to foreground-session authorization"
        );
        assert!(
            relay.thread_is_retained_team_seat("tl-terminal"),
            "a finished Task still owns its member seats"
        );
        assert_eq!(
            relay
                .retained_seat_run_id_for_thread("tl-terminal")
                .as_deref(),
            Some("terminal")
        );
        assert!(
            !relay.thread_is_standalone("tl-terminal"),
            "terminal seats must not become ordinary standalone sessions"
        );
    }

    #[test]
    fn durable_seat_identity_survives_running_to_terminal_to_reopen() {
        let mut relay = test_relay();
        let mut run = team_run_with_status("cycle", TeamRunStatus::Running);
        run.tl_thread_id = "seat-1".to_string();
        relay.insert_team_run(run);

        assert_eq!(
            relay.seat_run_id_for_thread("seat-1").as_deref(),
            Some("cycle")
        );
        assert_eq!(
            relay.retained_seat_run_id_for_thread("seat-1").as_deref(),
            Some("cycle")
        );
        assert!(!relay.thread_is_standalone("seat-1"));

        relay.update_team_run("cycle", |run| {
            run.status = TeamRunStatus::Done;
        });
        assert_eq!(
            relay.seat_run_id_for_thread("seat-1"),
            None,
            "live scheduling must clear when the run is terminal"
        );
        assert_eq!(
            relay.retained_seat_run_id_for_thread("seat-1").as_deref(),
            Some("cycle"),
            "durable seat identity must keep the same run across terminal"
        );
        assert!(!relay.thread_is_standalone("seat-1"));

        relay.update_team_run("cycle", |run| {
            run.status = TeamRunStatus::Running;
        });
        assert_eq!(
            relay.seat_run_id_for_thread("seat-1").as_deref(),
            Some("cycle")
        );
        assert_eq!(
            relay.retained_seat_run_id_for_thread("seat-1").as_deref(),
            Some("cycle")
        );
        assert!(!relay.thread_is_standalone("seat-1"));
    }

    #[test]
    fn ambiguous_retained_seat_ownership_refuses_an_arbitrary_run_id() {
        let mut relay = test_relay();
        let mut older = team_run_with_status("older", TeamRunStatus::Done);
        older.tl_thread_id = "shared-seat".to_string();
        let mut newer = team_run_with_status("newer", TeamRunStatus::Done);
        newer.tl_thread_id = "shared-seat".to_string();
        relay.insert_team_run(older);
        relay.insert_team_run(newer);

        assert!(relay.thread_is_retained_team_seat("shared-seat"));
        assert_eq!(
            relay.retained_seat_run_id_for_thread("shared-seat"),
            None,
            "two terminal owners must not yield a HashMap-iteration pick"
        );
        assert!(
            !relay.thread_is_standalone("shared-seat"),
            "ambiguous retained ownership still blocks ordinary Peer identity"
        );

        relay.update_team_run("newer", |run| {
            run.status = TeamRunStatus::Running;
        });
        assert_eq!(
            relay
                .retained_seat_run_id_for_thread("shared-seat")
                .as_deref(),
            Some("newer"),
            "a unique live owner wins over other retained claimants"
        );
    }

    #[test]
    fn live_seat_lookup_refuses_an_arbitrary_run_when_two_live_owners_claim_a_thread() {
        let mut relay = test_relay();
        let mut a = team_run_with_status("live-a", TeamRunStatus::Running);
        a.tl_thread_id = "shared-live".to_string();
        let mut b = team_run_with_status("live-b", TeamRunStatus::Running);
        b.tl_thread_id = "shared-live".to_string();
        relay.insert_team_run(a);
        relay.insert_team_run(b);

        assert_eq!(
            relay.seat_run_id_for_thread("shared-live"),
            None,
            "two live owners must not yield a HashMap-iteration pick"
        );
        assert_eq!(
            relay.retained_seat_run_id_for_thread("shared-live"),
            None,
            "durable lookup also fails closed when live ownership is ambiguous"
        );
        assert!(!relay.thread_is_standalone("shared-live"));
    }

    #[test]
    fn retention_pressure_cannot_promote_a_terminal_owned_seat_to_ordinary() {
        let mut relay = test_relay();
        let mut kept = team_run_with_status("kept-terminal", TeamRunStatus::Done);
        kept.tl_thread_id = "kept-seat".to_string();
        kept.spec.agreed_scope = "Keep this TaskSpec under retention pressure.".to_string();
        kept.requested_at = 1;
        kept.updated_at = 1;
        relay.insert_team_run(kept);

        for i in 0..MAX_WORKFLOW_RUNS {
            let mut run = team_run_with_status(&format!("filler-{i}"), TeamRunStatus::Done);
            // Empty owned set: these are the only terminal records prune may drop.
            run.tl_thread_id.clear();
            run.requested_at = 10 + i as u64;
            run.updated_at = 10 + i as u64;
            relay.insert_team_run(run);
        }

        assert!(
            relay.team_runs.contains_key("kept-terminal"),
            "a terminal Task that still owns seat ids must survive the soft cap"
        );
        assert_eq!(
            relay
                .retained_seat_run_id_for_thread("kept-seat")
                .as_deref(),
            Some("kept-terminal")
        );
        assert!(!relay.thread_is_standalone("kept-seat"));
        assert_eq!(
            relay
                .team_run("kept-terminal")
                .map(|run| run.spec.agreed_scope.as_str()),
            Some("Keep this TaskSpec under retention pressure.")
        );
        assert!(
            !relay.team_runs.contains_key("filler-0"),
            "empty-owned terminal history remains prunable at the cap"
        );
    }

    #[test]
    fn releasing_every_owned_seat_lets_terminal_history_be_pruned() {
        let mut relay = test_relay();
        let mut run = team_run_with_status("releasable", TeamRunStatus::Done);
        run.tl_thread_id = "to-release".to_string();
        run.requested_at = 1;
        run.updated_at = 1;
        relay.insert_team_run(run);
        assert!(relay.thread_is_retained_team_seat("to-release"));

        relay.update_team_run("releasable", |run| {
            run.release_owned_thread("to-release");
        });
        assert!(
            !relay.thread_is_retained_team_seat("to-release"),
            "explicit seat release is what ends durable ownership"
        );
        assert!(relay.thread_is_standalone("to-release"));

        for i in 0..MAX_WORKFLOW_RUNS {
            let mut filler = team_run_with_status(&format!("live-{i}"), TeamRunStatus::Paused);
            filler.tl_thread_id = format!("live-seat-{i}");
            filler.requested_at = 100 + i as u64;
            filler.updated_at = 100 + i as u64;
            relay.insert_team_run(filler);
        }
        assert!(
            !relay.team_runs.contains_key("releasable"),
            "once seats are released, empty terminal history may be pruned"
        );
    }

    #[test]
    fn implicit_active_team_resolution_ignores_inert_runs() {
        let mut relay = test_relay();
        let mut live = team_run_with_status("legacy", TeamRunStatus::Running);
        live.cwd = "/tmp/task-legacy".to_string();
        relay.insert_team_run(live);

        let mut inert = inert_team_run_with_status("future", TeamRunStatus::Paused);
        inert.cwd = "/tmp/task-future".to_string();
        relay.insert_team_run(inert);

        assert_eq!(relay.active_team_run_id(None).unwrap(), "legacy");

        relay.remove_team_run("legacy");
        assert_eq!(
            relay.active_team_run_id(None).unwrap_err(),
            "there is no active task"
        );
        assert_eq!(
            relay.active_team_run_id(Some("future")).unwrap(),
            "future",
            "explicit callers may still name the inert record and get a backend-level refusal"
        );
    }

    #[test]
    fn inert_blocked_runs_do_not_enter_blocked_recovery() {
        let mut relay = test_relay();
        relay.insert_team_run(inert_team_run_with_status("future", TeamRunStatus::Blocked));

        assert_eq!(
            relay.blocked_team_run_id(None).unwrap_err(),
            "there is no blocked task to resolve"
        );
        let error = relay
            .blocked_team_run_id(Some("future"))
            .expect_err("explicit inert blocked recovery must refuse before Resolving");
        assert!(error.contains("Cloud orchestration"), "{error}");
    }

    #[test]
    fn implicit_reopen_resolution_ignores_inert_finished_runs() {
        let mut relay = test_relay();
        relay.insert_team_run(team_run_with_status("legacy", TeamRunStatus::Done));
        relay.insert_team_run(inert_team_run_with_status("future", TeamRunStatus::Failed));

        assert_eq!(relay.reopenable_team_run_id(None).unwrap(), "legacy");

        relay.remove_team_run("legacy");
        assert_eq!(
            relay.reopenable_team_run_id(None).unwrap_err(),
            "no task has finished, so there is nothing to reopen"
        );
        assert_eq!(
            relay.reopenable_team_run_id(Some("future")).unwrap(),
            "future",
            "explicit callers still reach backend-specific refusal in the action layer"
        );
    }

    #[test]
    fn team_run_retention_never_prunes_non_terminal_runs_from_any_backend() {
        let mut relay = test_relay();
        for i in 0..=MAX_WORKFLOW_RUNS {
            let mut run = inert_team_run_with_status(&format!("future-{i}"), TeamRunStatus::Paused);
            run.requested_at = i as u64;
            run.updated_at = i as u64;
            relay.insert_team_run(run);
        }
        assert_eq!(
            relay.team_runs.len(),
            MAX_WORKFLOW_RUNS + 1,
            "a newer backend's non-terminal records must survive this older build"
        );
        assert!(
            relay.team_runs.contains_key("future-0"),
            "an active run cannot be treated as disposable terminal history"
        );

        let mut relay = test_relay();
        for i in 0..=MAX_WORKFLOW_RUNS {
            let mut run = team_run_with_status(&format!("legacy-{i}"), TeamRunStatus::Paused);
            run.requested_at = i as u64;
            run.updated_at = i as u64;
            relay.insert_team_run(run);
        }
        assert_eq!(
            relay.team_runs.len(),
            MAX_WORKFLOW_RUNS + 1,
            "locally live records must not be evicted to satisfy the cap"
        );

        let mut relay = test_relay();
        let mut finished = team_run_with_status("finished", TeamRunStatus::Done);
        finished.tl_thread_id.clear();
        finished.requested_at = 100;
        finished.updated_at = 1;
        relay.insert_team_run(finished);
        for i in 0..MAX_WORKFLOW_RUNS - 1 {
            let mut run = team_run_with_status(&format!("live-{i}"), TeamRunStatus::Paused);
            run.requested_at = 200 + i as u64;
            run.updated_at = 200 + i as u64;
            relay.insert_team_run(run);
        }
        let mut restored_inert =
            inert_team_run_with_status("restored-inert", TeamRunStatus::Paused);
        restored_inert.requested_at = 0;
        restored_inert.updated_at = 10_000;
        relay.insert_team_run(restored_inert);
        assert!(
            relay.team_runs.contains_key("restored-inert"),
            "the newly inserted inert record must not evict itself"
        );
        assert!(
            !relay.team_runs.contains_key("finished"),
            "empty-owned terminal history should be pruned before the new insert when already at cap"
        );
    }

    fn pending_proposal(id: &str) -> crate::protocol::OrchestratorProposalView {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "kind": "start_task",
            "title": format!("Proposal {id}"),
            "context": "Background the card carries for the user to read. ".repeat(50),
            "acceptance_criteria": "1. A regression test reproduces the bug. ".repeat(30),
            "team_id": "builtin",
            "team_version_id": "builtin-v1",
            "team_name": "Default",
            "why": "Why this team and these agents fit the task. ".repeat(6),
            "created_at": 1_788_542_733_u64,
        }))
        .expect("proposal fixture")
    }

    #[test]
    fn pending_proposal_cards_do_not_shell_the_live_transcript() {
        // Cards can sit pending for weeks, each with a multi-KB brief. Riding every
        // LocalWeb frame, they left no room for the active thread's messages, so every
        // live row arrived as an omitted shell the page then had to fetch back.
        let mut relay = test_relay();
        relay.activate_thread(
            test_thread("t1", "/tmp/project"),
            "/tmp/project",
            "model",
            "never",
            "workspace-write",
            "medium",
            "device-1",
        );
        for index in 0..4 {
            relay.upsert_transcript_item(
                format!("msg-{index}"),
                crate::protocol::TranscriptEntryKind::AgentText,
                Some(format!(
                    "Live assistant message {index} must stay readable."
                )),
                "completed".to_string(),
                Some("turn-1".to_string()),
                None,
            );
        }
        for index in 0..4 {
            relay
                .orchestrator_proposals
                .push(pending_proposal(&format!("orch_prop_{index}")));
        }

        let compacted = relay
            .snapshot()
            .compact_for(crate::protocol::SessionSnapshotCompactProfile::LocalWeb);

        let states = compacted
            .transcript
            .iter()
            .map(|entry| entry.content_state)
            .collect::<Vec<_>>();
        assert_eq!(compacted.transcript.len(), 4);
        assert!(
            states
                .iter()
                .all(|state| *state == crate::protocol::TranscriptContentState::Full),
            "pending proposal cards must not push live messages into shells: {states:?}"
        );
    }

    fn tool_view(
        name: &str,
        file_changes: Vec<crate::protocol::FileChangeDiffView>,
    ) -> crate::protocol::ToolCallView {
        crate::protocol::ToolCallView {
            item_type: "toolCall".to_string(),
            name: name.to_string(),
            title: name.to_string(),
            kind: None,
            detail: Some(format!("{name} detail")),
            query: None,
            path: None,
            url: None,
            command: None,
            input_preview: Some("{\"input\":1}".to_string()),
            result_preview: Some(format!("{name} result")),
            diff: None,
            file_changes,
            apply_state: None,
            file_changes_omitted: false,
            can_apply: None,
        }
    }

    fn relay_with_rows(
        rows: &[(
            &str,
            crate::protocol::TranscriptEntryKind,
            Option<String>,
            Option<crate::protocol::ToolCallView>,
        )],
    ) -> RelayState {
        let mut relay = test_relay();
        relay.activate_thread(
            test_thread("t1", "/tmp/project"),
            "/tmp/project",
            "model",
            "never",
            "workspace-write",
            "medium",
            "device-1",
        );
        for (id, kind, text, tool) in rows {
            relay.upsert_transcript_item(
                id.to_string(),
                *kind,
                text.clone(),
                "completed".to_string(),
                Some("turn-1".to_string()),
                tool.clone(),
            );
        }
        relay
    }

    fn row_key(entry: &crate::protocol::TranscriptEntryView) -> String {
        entry
            .row_id
            .clone()
            .or_else(|| entry.item_id.clone())
            .expect("row key")
    }

    #[test]
    fn a_withdrawal_takes_its_own_revision_from_the_shared_clock() {
        // Clients judge a late answer by comparing revisions, so two different
        // transcript states must never share one.
        use crate::protocol::TranscriptEntryKind;
        let mut relay = relay_with_rows(&[]);
        relay.upsert_relay_named_item(
            "turn-diff:turn-1".to_string(),
            TranscriptEntryKind::ToolCall,
            None,
            "completed".to_string(),
            Some("turn-1".to_string()),
            Some(tool_view("turnDiff", Vec::new())),
        );
        let upserted = relay
            .runtime_for_thread("t1")
            .expect("runtime")
            .transcript_revision;

        assert!(relay.withdraw_relay_named_item_for_thread("t1", "turn-diff:turn-1"));
        let withdrawn = relay
            .runtime_for_thread("t1")
            .expect("runtime")
            .transcript_revision;

        relay.upsert_transcript_item(
            "msg-after".to_string(),
            TranscriptEntryKind::AgentText,
            Some("next".to_string()),
            "completed".to_string(),
            Some("turn-1".to_string()),
            None,
        );
        let next = relay
            .runtime_for_thread("t1")
            .expect("runtime")
            .transcript_revision;

        assert!(upserted < withdrawn, "{upserted} < {withdrawn}");
        assert!(
            withdrawn < next,
            "the next write must not reuse the withdrawal's revision: {withdrawn} < {next}"
        );
    }

    #[test]
    fn transcript_rows_are_the_rows_a_page_would_serve() {
        // Recovery by row id must hand back exactly what hydration treats as
        // authoritative, for every kind — including a tool call with no diff, which
        // the UI detail read sends off to the provider instead.
        use crate::protocol::{FileChangeDiffView, TranscriptEntryKind};
        let relay = relay_with_rows(&[
            (
                "msg-1",
                TranscriptEntryKind::AgentText,
                Some("hello".to_string()),
                None,
            ),
            (
                "cmd-1",
                TranscriptEntryKind::Command,
                Some("ls\nout".to_string()),
                None,
            ),
            (
                "tool-1",
                TranscriptEntryKind::ToolCall,
                None,
                Some(tool_view("Read", Vec::new())),
            ),
            (
                "tool-2",
                TranscriptEntryKind::ToolCall,
                None,
                Some(tool_view(
                    "Edit",
                    vec![FileChangeDiffView {
                        path: "src/a.rs".to_string(),
                        change_type: "update".to_string(),
                        diff: "@@ -1 +1 @@\n-a\n+b\n".to_string(),
                    }],
                )),
            ),
        ]);
        let runtime = relay.runtime_for_thread("t1").expect("runtime");
        let page = runtime.transcript_page("t1", None, &Default::default());
        assert_eq!(page.entries.len(), 4);
        let mut wanted = page.entries.iter().map(row_key).collect::<Vec<_>>();
        wanted.reverse();
        wanted.push("gone".to_string());

        let rows = runtime.transcript_rows("t1", &wanted, &Default::default());

        let mut expected = page.entries.clone();
        expected.reverse();
        assert_eq!(
            serde_json::to_value(&rows.entries).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "same projection as the page, in request order"
        );
        assert_eq!(rows.missing_rows, vec!["gone".to_string()]);
        assert!(rows.deferred_rows.is_empty());
        assert_eq!(rows.revision, page.revision);
        assert_eq!(rows.prev_cursor, None);
    }

    #[test]
    fn transcript_rows_defer_what_does_not_fit_one_page() {
        use crate::protocol::TranscriptEntryKind;
        let big = |c: char| Some(c.to_string().repeat(15_000));
        let relay = relay_with_rows(&[
            ("a", TranscriptEntryKind::AgentText, big('a'), None),
            ("b", TranscriptEntryKind::AgentText, big('b'), None),
            (
                "huge",
                TranscriptEntryKind::AgentText,
                Some("h".repeat(60_000)),
                None,
            ),
        ]);
        let runtime = relay.runtime_for_thread("t1").expect("runtime");
        let ids = |names: &[&str]| {
            names
                .iter()
                .map(|name| {
                    runtime
                        .transcript
                        .get_row(name)
                        .unwrap_or_else(|| panic!("row {name}"))
                        .row_id
                        .clone()
                })
                .collect::<Vec<_>>()
        };
        let both = ids(&["a", "b"]);

        let rows = runtime.transcript_rows("t1", &both, &Default::default());
        assert_eq!(rows.entries.len(), 1, "two 15KB rows do not share one page");
        assert_eq!(rows.deferred_rows, vec![both[1].clone()]);

        let alone = runtime.transcript_rows("t1", &ids(&["huge"]), &Default::default());
        assert_eq!(
            alone.entries.len(),
            1,
            "an oversized row still comes back, alone"
        );
        assert!(alone.deferred_rows.is_empty());
    }

    #[test]
    fn orchestrator_proposals_revision_moves_for_any_change_a_client_can_see() {
        // Content hash, like `teams_revision`: cards are edited from several places
        // (revise, auto-start toggle, the schedule watchdog) and a hash cannot be forgotten.
        let mut relay = test_relay();
        assert_eq!(relay.orchestrator_proposals_revision(), 0);

        relay.orchestrator_proposals.push(pending_proposal("a"));
        let one = relay.orchestrator_proposals_revision();
        assert_ne!(one, 0);
        assert!(
            one <= (1_u64 << 53) - 1,
            "the page compares revisions as JS numbers, exact only up to 2^53: {one}"
        );
        assert_eq!(
            one,
            relay.orchestrator_proposals_revision(),
            "stable while unchanged"
        );

        relay.orchestrator_proposals[0].auto_start = true;
        let toggled = relay.orchestrator_proposals_revision();
        assert_ne!(toggled, one, "an auto-start toggle is visible on the card");

        relay.orchestrator_proposals[0].schedule_error = Some("no device".to_string());
        assert_ne!(relay.orchestrator_proposals_revision(), toggled);

        relay.orchestrator_proposals.push(pending_proposal("b"));
        let two = relay.orchestrator_proposals_revision();
        relay.orchestrator_proposals.retain(|card| card.id != "b");
        assert_ne!(two, relay.orchestrator_proposals_revision());

        relay.orchestrator_proposals.clear();
        assert_eq!(relay.orchestrator_proposals_revision(), 0);
    }

    #[test]
    fn teams_revision_moves_for_any_change_a_client_can_see() {
        // The cache key for the Teams channel. A content hash rather than a bumped
        // counter for the same reason `workflows_revision` is one: team runs mutate
        // from a dozen places in the driver, and a hash cannot be forgotten.
        let mut relay = test_relay();
        assert_eq!(relay.teams_revision(), 0, "no runs, nothing to key on");

        relay.insert_team_run(team_run_with_status("t1", TeamRunStatus::Running));
        let running = relay.teams_revision();
        assert_ne!(running, 0);
        assert_eq!(
            running,
            relay.teams_revision(),
            "an unchanged run set must not force a refetch"
        );

        relay.update_team_run("t1", |run| run.status = TeamRunStatus::Paused);
        let paused = relay.teams_revision();
        assert_ne!(running, paused, "a status change is the whole point");

        // The discriminating case: sub-task progress with the run's own fields
        // untouched. A hash over only the top-level fields passes every assertion
        // above and still leaves the sub-task list stale on screen.
        relay.update_team_run("t1", |run| {
            run.sub_tasks = vec![crate::state::SubTask {
                id: "s1".to_string(),
                title: "Write the parser".to_string(),
                ..Default::default()
            }];
        });
        let with_sub_task = relay.teams_revision();
        assert_ne!(
            paused, with_sub_task,
            "a sub-task appearing must move the key, or the list never refreshes"
        );

        relay.update_team_run("t1", |run| {
            run.sub_tasks[0].status = crate::state::SubTaskStatus::Done;
        });
        assert_ne!(
            with_sub_task,
            relay.teams_revision(),
            "nor may a sub-task's own status change go unnoticed"
        );
    }

    #[test]
    fn teams_revision_does_not_depend_on_map_iteration_order() {
        // `team_runs_snapshot` yields `HashMap::values()`, whose order is arbitrary
        // and varies per process. Accumulating with XOR is what makes the key
        // stable; a single hasher fed in iteration order would flap between
        // snapshots and refetch forever.
        let mut forwards = test_relay();
        forwards.insert_team_run(team_run_with_status("t1", TeamRunStatus::Running));
        forwards.insert_team_run(team_run_with_status("t2", TeamRunStatus::Paused));

        let mut backwards = test_relay();
        backwards.insert_team_run(team_run_with_status("t2", TeamRunStatus::Paused));
        backwards.insert_team_run(team_run_with_status("t1", TeamRunStatus::Running));

        assert_eq!(forwards.teams_revision(), backwards.teams_revision());
    }

    #[test]
    fn a_paused_team_run_survives_a_restore_without_being_interrupted() {
        // The one non-terminal status in this codebase that must NOT be reconciled.
        // A paused run has no driver on purpose; interrupting it would turn "come
        // back to this later" into "your work is gone, re-run it".
        let mut relay = test_relay();
        let mut paused = team_run_with_status("t1", TeamRunStatus::Paused);
        paused.phase = crate::state::TeamPhase::SubTasks;
        paused.pause_reason = Some("you paused it".to_string());
        relay.insert_team_run(paused);

        let persisted = PersistedRelayState::from_relay(&relay);
        let mut restored = test_relay();
        restored.apply_persisted(&persisted);

        let run = restored
            .team_run("t1")
            .expect("the paused run must survive");
        assert_eq!(run.status, TeamRunStatus::Paused);
        assert_eq!(run.phase, crate::state::TeamPhase::SubTasks);
        assert_eq!(run.pause_reason.as_deref(), Some("you paused it"));
        assert!(run.status.is_resumable());
    }

    #[test]
    fn a_stranded_running_team_run_is_reconciled_to_interrupted() {
        let mut relay = test_relay();
        relay.insert_team_run(team_run_with_status("t1", TeamRunStatus::Running));
        relay.insert_team_run(team_run_with_status("t2", TeamRunStatus::Done));

        let persisted = PersistedRelayState::from_relay(&relay);
        assert_eq!(
            persisted.team_runs.len(),
            2,
            "non-terminal runs persist too"
        );

        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        assert_eq!(
            restored.team_run("t1").unwrap().status,
            TeamRunStatus::Interrupted,
            "a run whose driver died must not come back Running",
        );
        assert!(restored.team_run("t1").unwrap().error.is_some());
        assert_eq!(restored.team_run("t2").unwrap().status, TeamRunStatus::Done);
    }

    #[test]
    fn a_pausing_or_parked_team_run_degrades_to_paused_on_restore() {
        let mut relay = test_relay();
        relay.insert_team_run(team_run_with_status("t1", TeamRunStatus::PausePending));

        // A run parked on a question: the question itself lived only in memory, so
        // after a restart nobody can answer it and its round must be re-run.
        let mut parked = team_run_with_status("t2", TeamRunStatus::AwaitingUser);
        parked.phase = crate::state::TeamPhase::SubTasks;
        parked.sub_tasks = vec![crate::state::SubTask {
            id: "s1".to_string(),
            status: crate::state::SubTaskStatus::Implementing,
            rounds_used: 1,
            ..crate::state::SubTask::default()
        }];
        parked.awaiting = Some(crate::state::AwaitingUser {
            thread_id: "dev-1".to_string(),
            request_id: "ask:1".to_string(),
            role: "dev".to_string(),
            asked_at: 0,
        });
        relay.insert_team_run(parked);

        let persisted = PersistedRelayState::from_relay(&relay);
        let mut restored = test_relay();
        restored.apply_persisted(&persisted);

        assert_eq!(
            restored.team_run("t1").unwrap().status,
            TeamRunStatus::Paused,
            "a pause that was already in flight lands as a pause, not an interrupt",
        );

        let parked = restored.team_run("t2").unwrap();
        assert_eq!(parked.status, TeamRunStatus::Paused);
        assert!(
            parked.awaiting.is_none(),
            "the unanswerable question is dropped"
        );
        assert_eq!(
            parked.sub_tasks[0].status,
            crate::state::SubTaskStatus::Pending,
            "the round rolls back so resuming re-runs it",
        );
        assert_eq!(
            parked.sub_tasks[0].rounds_used, 1,
            "an incomplete round must not be charged against the budget",
        );
    }

    #[test]
    fn a_team_run_whose_tl_thread_never_materialized_restores_interrupted_not_missing() {
        // A Claude TL seat has no SDK session until its first turn creates one. Such a
        // run cannot be resumed — that session will not exist after a restart — but
        // dropping it would also erase the record of a worktree and branch still
        // sitting on disk with nothing pointing at them.
        let mut relay = test_relay();
        relay.bind_session_to_pending_handle("session-tl", "claude_code", "claude-pending-7");
        let mut pending = team_run_with_status("t1", TeamRunStatus::Paused);
        pending.tl_thread_id = "session-tl".to_string();
        pending.branch = "task/orphan".to_string();
        pending.cwd = "/repo/.sealwire/worktrees/orphan".to_string();
        relay.insert_team_run(pending);

        let persisted = PersistedRelayState::from_relay(&relay);
        let mut restored = test_relay();
        restored.apply_persisted(&persisted);

        let run = restored
            .team_run("t1")
            .expect("the run must survive so its worktree is still accounted for");
        assert_eq!(run.status, TeamRunStatus::Interrupted);
        assert!(
            !run.status.is_resumable(),
            "Resume would drive a dead thread"
        );
        assert!(run.tl_thread_id.is_empty());
        assert_eq!(run.branch, "task/orphan");
        assert_eq!(run.cwd, "/repo/.sealwire/worktrees/orphan");

        // The live run is untouched: in memory its seat is still waiting for the
        // session its first turn will create.
        assert_eq!(relay.team_run("t1").unwrap().tl_thread_id, "session-tl");
    }

    #[test]
    fn an_unknown_team_phase_does_not_destroy_the_state_file() {
        // `TeamRunStatus` was not the only strict enum in this record; a phase or
        // sub-task status from a newer build has the same blast radius.
        let mut relay = test_relay();
        let mut run = team_run_with_status("t1", TeamRunStatus::Paused);
        run.sub_tasks = vec![crate::state::SubTask {
            id: "s1".to_string(),
            ..crate::state::SubTask::default()
        }];
        relay.insert_team_run(run);
        let persisted = PersistedRelayState::from_relay(&relay);

        let mut encoded: serde_json::Value =
            serde_json::to_value(&persisted).expect("serialize state");
        encoded["team_runs"]["t1"]["phase"] = serde_json::Value::String("warp_drive".to_string());
        encoded["team_runs"]["t1"]["sub_tasks"][0]["status"] =
            serde_json::Value::String("quantum".to_string());

        let decoded: PersistedRelayState = serde_json::from_value(encoded)
            .expect("an unknown phase must not fail the whole state file");
        assert_eq!(
            decoded.team_runs["t1"].phase,
            crate::state::TeamPhase::Finished
        );
        assert_eq!(
            decoded.team_runs["t1"].sub_tasks[0].status,
            crate::state::SubTaskStatus::Failed
        );
    }

    #[test]
    fn a_team_run_with_an_unknown_persisted_status_does_not_destroy_the_state_file() {
        // The whole reason `TeamRunStatus` is its own enum: `PersistenceStore::load`
        // turns any decode error into `Err`, and `AppState::new` answers that by
        // throwing away the ENTIRE session file — devices, projects, allowed roots.
        let mut relay = test_relay();
        relay.insert_team_run(team_run_with_status("t1", TeamRunStatus::Running));
        let persisted = PersistedRelayState::from_relay(&relay);

        let mut encoded: serde_json::Value =
            serde_json::to_value(&persisted).expect("serialize state");
        encoded["team_runs"]["t1"]["status"] =
            serde_json::Value::String("invented_by_a_newer_build".to_string());

        let decoded: PersistedRelayState = serde_json::from_value(encoded)
            .expect("an unknown status must not fail the whole file");
        assert_eq!(decoded.team_runs["t1"].status, TeamRunStatus::Failed);
    }

    #[test]
    fn legacy_team_run_session_fixture_preserves_all_canaries_and_run_fields() {
        let fixture = include_str!("fixtures/team_run_legacy_session.json");
        let persisted: PersistedRelayState =
            serde_json::from_str(fixture).expect("legacy persisted session fixture must load");
        let encoded = serde_json::to_string(&persisted).expect("legacy fixture must re-serialize");

        let mut missing = Vec::new();
        for canary in [
            "CANARY_ACCEPTANCE",
            "CANARY_CONTEXT_PROSE",
            "CANARY_FINDING_TEXT",
            "CANARY_PAUSE_REASON",
            "CANARY_RESEED_REASON",
            "CANARY_RESULT_SUMMARY",
            "CANARY_RULES",
            "CANARY_RUN_ERROR",
            "CANARY_SCOPE",
            "CANARY_SUBTASK_BRIEF",
            "CANARY_SUBTASK_ERROR",
            "CANARY_SUBTASK_TITLE",
            "CANARY_TASK_TITLE",
            "CANARY_UNRESOLVED_FINDING",
            "CANARY_USER_NOTE",
            "CANARY_VERDICT_SUMMARY",
        ] {
            if !encoded.contains(canary) {
                missing.push(canary);
            }
        }
        assert!(
            missing.is_empty(),
            "legacy local-only canaries must survive decode/encode: {missing:?}"
        );

        let original: serde_json::Value =
            serde_json::from_str(fixture).expect("legacy fixture must parse");
        let round_tripped: serde_json::Value =
            serde_json::from_str(&encoded).expect("re-encoded fixture must parse");
        let round_tripped_run = &round_tripped["team_runs"]["team_legacy"];

        fn assert_json_subset(
            expected: &serde_json::Value,
            actual: &serde_json::Value,
            path: &str,
        ) {
            match (expected, actual) {
                (serde_json::Value::Object(expected), serde_json::Value::Object(actual)) => {
                    for (key, expected_value) in expected {
                        let child_path = format!("{path}.{key}");
                        let actual_value = actual
                            .get(key)
                            .unwrap_or_else(|| panic!("missing legacy field {child_path}"));
                        assert_json_subset(expected_value, actual_value, &child_path);
                    }
                }
                (serde_json::Value::Array(expected), serde_json::Value::Array(actual)) => {
                    assert_eq!(
                        actual.len(),
                        expected.len(),
                        "array length changed at {path}"
                    );
                    for (index, expected_value) in expected.iter().enumerate() {
                        assert_json_subset(
                            expected_value,
                            &actual[index],
                            &format!("{path}[{index}]"),
                        );
                    }
                }
                _ => assert_eq!(actual, expected, "legacy value changed at {path}"),
            }
        }

        assert_json_subset(
            &original["team_runs"]["team_legacy"],
            round_tripped_run,
            "team_runs.team_legacy",
        );
    }

    #[test]
    fn legacy_team_run_session_fixture_loads_as_legacy_embedded_without_losing_fields() {
        let fixture = include_str!("fixtures/team_run_legacy_session.json");
        let persisted: PersistedRelayState =
            serde_json::from_str(fixture).expect("legacy persisted session fixture must load");
        let run = persisted
            .team_runs
            .get("team_legacy")
            .expect("fixture names a team run");

        assert_eq!(
            run.orchestration_backend,
            relay_api::orchestration::OrchestrationBackendRef::LegacyEmbedded
        );
        assert_eq!(run.driver_progress, Default::default());
        assert_eq!(run.status, TeamRunStatus::Paused);
        assert_eq!(run.phase, crate::state::TeamPhase::SubTasks);
        assert_eq!(run.spec.title, "CANARY_TASK_TITLE");
        assert_eq!(run.spec.context, "CANARY_CONTEXT_PROSE");
        assert_eq!(run.sub_tasks[0].brief, "CANARY_SUBTASK_BRIEF");
        assert_eq!(
            run.sub_tasks[0].last_verdict.as_ref().unwrap().findings[0],
            "CANARY_FINDING_TEXT"
        );
        assert_eq!(run.pending_user_notes[0], "CANARY_USER_NOTE");
        assert_eq!(run.unresolved[0], "CANARY_UNRESOLVED_FINDING");
        assert_eq!(run.error.as_deref(), Some("CANARY_RUN_ERROR"));

        let encoded = serde_json::to_string(&persisted).expect("re-serialize fixture");
        for canary in [
            "CANARY_TASK_TITLE",
            "CANARY_CONTEXT_PROSE",
            "CANARY_SUBTASK_BRIEF",
            "CANARY_FINDING_TEXT",
            "CANARY_USER_NOTE",
            "CANARY_UNRESOLVED_FINDING",
            "CANARY_RUN_ERROR",
        ] {
            assert!(
                encoded.contains(canary),
                "legacy local-only field {canary} must survive decode/encode"
            );
        }

        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        let restored_run = restored.team_run("team_legacy").unwrap();
        assert_eq!(restored_run.status, TeamRunStatus::Paused);
        assert!(restored_run.status.is_resumable());
        assert_eq!(
            restored_run.orchestration_backend,
            relay_api::orchestration::OrchestrationBackendRef::LegacyEmbedded
        );
    }

    #[test]
    fn unknown_backend_session_fixture_loads_but_restores_non_executing() {
        let fixture = include_str!("fixtures/team_run_unknown_backend_session.json");
        let persisted: PersistedRelayState =
            serde_json::from_str(fixture).expect("future backend session fixture must load");
        let run = persisted
            .team_runs
            .get("team_future")
            .expect("fixture names a team run");

        assert_eq!(
            run.orchestration_backend.kind(),
            relay_api::orchestration::OrchestrationBackendKind::UnknownNonExecuting
        );
        assert_eq!(
            run.orchestration_backend.original_unknown_kind(),
            Some("cloud_v99")
        );
        assert_eq!(run.driver_progress.state_revision, 42);
        assert_eq!(run.driver_progress.last_command_seq, 7);
        assert_eq!(run.driver_progress.last_event_seq, 6);
        assert_eq!(
            run.driver_progress
                .in_flight_command_id
                .as_ref()
                .map(|id| id.as_str()),
            Some("cmd-future")
        );
        assert_eq!(run.spec.title, "CANARY_FUTURE_TITLE");

        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        let restored_run = restored
            .team_run("team_future")
            .expect("unknown backend run must survive restore");
        assert_eq!(restored_run.status, TeamRunStatus::Paused);
        assert!(restored_run.status.is_resumable());
        assert!(!restored_run.is_live_in_current_build());
        assert!(
            restored_run
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("does not understand"),
            "the restored run should explain why it cannot execute"
        );
        assert_eq!(
            restored_run.orchestration_backend.kind(),
            relay_api::orchestration::OrchestrationBackendKind::UnknownNonExecuting
        );
        assert_eq!(
            restored_run.orchestration_backend.original_unknown_kind(),
            Some("cloud_v99")
        );
    }

    #[test]
    fn unknown_backend_fixture_with_malformed_progress_still_loads_the_session() {
        let fixture = include_str!("fixtures/team_run_unknown_backend_session.json");
        let mut raw: serde_json::Value =
            serde_json::from_str(fixture).expect("fixture must parse as json");
        raw["team_runs"]["team_future"]["driver_progress"]["in_flight_command_id"] =
            serde_json::Value::String("https://example.test/cmd".to_string());
        raw["team_runs"]["team_future"]["driver_progress"]["last_event_seq"] =
            serde_json::json!({"future": true});

        let persisted: PersistedRelayState =
            serde_json::from_value(raw).expect("malformed future progress must not drop session");
        let run = persisted
            .team_runs
            .get("team_future")
            .expect("fixture names a team run");
        assert_eq!(
            run.orchestration_backend.kind(),
            relay_api::orchestration::OrchestrationBackendKind::UnknownNonExecuting
        );
        assert_eq!(
            run.orchestration_backend.original_unknown_kind(),
            Some("cloud_v99")
        );
        assert_eq!(run.driver_progress.state_revision, 42);
        assert_eq!(run.driver_progress.last_command_seq, 7);
        assert_eq!(run.driver_progress.last_event_seq, 0);
        assert!(run.driver_progress.in_flight_command_id.is_none());
        assert!(run.driver_progress.is_malformed());

        let rewritten = serde_json::to_value(&persisted).expect("rewrite persisted state");
        assert_eq!(
            rewritten["team_runs"]["team_future"]["driver_progress"]["malformed"],
            serde_json::Value::Bool(true),
            "a load/save cycle must retain the fail-closed progress marker"
        );

        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        let restored_run = restored.team_run("team_future").unwrap();
        assert_eq!(restored_run.status, TeamRunStatus::Paused);
        assert!(restored_run.status.is_resumable());
        assert!(!restored_run.is_live_in_current_build());
        assert!(restored_run.driver_progress.is_malformed());
        assert!(
            restored_run
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("does not understand"),
            "the restored run should explain why it cannot execute"
        );
    }

    #[test]
    fn relay_update_run_preserves_backend_after_execution_starts() {
        let mut relay = test_relay();
        relay.insert_team_run(team_run_with_status("t1", TeamRunStatus::Running));

        let cloud = relay_api::orchestration::OrchestrationBackendRef::Cloud {
            protocol_version: relay_api::orchestration::SupportedProtocolVersion::current(),
            driver_version: relay_api::orchestration::DriverVersion::new("driver.1").unwrap(),
            cloud_run_id: relay_api::orchestration::DriverRunId::new("cloud-run-1").unwrap(),
        };
        assert!(
            !relay.update_team_run("t1", |run| {
                run.orchestration_backend = cloud;
                run.phase = crate::state::TeamPhase::MrGate;
            }),
            "backend retargeting after execution begins must be rejected"
        );

        let run = relay.team_run("t1").unwrap();
        assert_eq!(
            run.orchestration_backend,
            relay_api::orchestration::OrchestrationBackendRef::LegacyEmbedded,
            "the closure seam must not retarget a run after execution begins"
        );
        assert_eq!(
            run.phase,
            crate::state::TeamPhase::MrGate,
            "only the illegal backend retarget is rolled back"
        );
    }

    #[test]
    fn relay_update_run_allows_backend_selection_before_starting_execution() {
        let mut relay = test_relay();
        relay.insert_team_run(TeamRun::new(
            "t1".to_string(),
            crate::state::TaskSpec::default(),
            "/tmp/wt".to_string(),
            "device".to_string(),
        ));

        let cloud = relay_api::orchestration::OrchestrationBackendRef::Cloud {
            protocol_version: relay_api::orchestration::SupportedProtocolVersion::current(),
            driver_version: relay_api::orchestration::DriverVersion::new("driver.1").unwrap(),
            cloud_run_id: relay_api::orchestration::DriverRunId::new("cloud-run-1").unwrap(),
        };
        assert!(
            relay.update_team_run("t1", |run| {
                run.set_orchestration_backend(cloud.clone())
                    .expect("backend selection before execution starts should be legal");
                run.status = TeamRunStatus::Running;
            }),
            "backend selection and the first execution marker may be committed atomically"
        );

        let run = relay.team_run("t1").unwrap();
        assert_eq!(run.orchestration_backend, cloud);
        assert_eq!(run.status, TeamRunStatus::Running);
        assert!(
            run.orchestration_execution_started(),
            "the closure should have started execution after selecting the backend"
        );
    }

    #[test]
    fn projects_persist_round_trip_and_pre_projects_files_still_load() {
        use crate::protocol::ProjectView;

        let mut relay = test_relay();
        relay.projects.insert(
            "proj_a".to_string(),
            ProjectView {
                id: "proj_a".to_string(),
                name: "Sealwire".to_string(),
                instructions: None,
            },
        );
        relay
            .thread_project_id
            .insert("thread-1".to_string(), "proj_a".to_string());

        // Writer carries the new fields.
        let persisted = PersistedRelayState::from_relay(&relay);
        assert_eq!(persisted.projects.len(), 1);

        // Restore preserves projects + membership, and the accessors work.
        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        let project = restored
            .project_for_thread("thread-1")
            .expect("thread-1 maps to its project");
        assert_eq!(project.name, "Sealwire");
        assert!(restored.project_for_thread("unknown-thread").is_none());

        // Back-compat: a state file written before Projects (no keys) still loads,
        // with empty maps.
        let mut value = serde_json::to_value(&persisted).expect("serialize");
        let obj = value.as_object_mut().unwrap();
        obj.remove("projects");
        obj.remove("thread_project_id");
        let legacy: PersistedRelayState =
            serde_json::from_value(value).expect("pre-Projects state files must still load");
        assert!(legacy.projects.is_empty());
        assert!(legacy.thread_project_id.is_empty());
    }

    /// `ProjectView::workspace_bindings` was removed (a project is not bound to a
    /// cwd). State files written before that removal still carry the key, so this
    /// pins the one real risk of the deletion: they must load, not fail.
    #[test]
    fn state_files_carrying_the_removed_workspace_bindings_key_still_load() {
        let mut relay = test_relay();
        relay.projects.insert(
            "proj_a".to_string(),
            crate::protocol::ProjectView {
                id: "proj_a".to_string(),
                name: "Sealwire".to_string(),
                instructions: None,
            },
        );
        let persisted = PersistedRelayState::from_relay(&relay);

        // Re-insert the legacy key exactly as an older build wrote it.
        let mut value = serde_json::to_value(&persisted).expect("serialize");
        value
            .pointer_mut("/projects/proj_a")
            .and_then(serde_json::Value::as_object_mut)
            .expect("the persisted project is an object")
            .insert(
                "workspace_bindings".to_string(),
                serde_json::json!([{ "host_id": "LOCAL", "cwd": "/srv/sealwire" }]),
            );

        let legacy: PersistedRelayState = serde_json::from_value(value)
            .expect("state files with the removed workspace_bindings key must still load");
        assert_eq!(
            legacy
                .projects
                .get("proj_a")
                .map(|project| project.name.as_str()),
            Some("Sealwire"),
        );
    }

    #[test]
    fn persisted_projects_restore_a_nonzero_revision_for_fresh_clients() {
        use crate::protocol::ProjectView;
        let mut relay = test_relay();
        relay.projects.insert(
            "proj_a".to_string(),
            ProjectView {
                id: "proj_a".to_string(),
                name: "P".to_string(),
                instructions: None,
            },
        );
        relay.bump_projects_revision(); // as a real mutation does
        assert!(relay.projects_revision > 0);

        let persisted = PersistedRelayState::from_relay(&relay);
        let mut restored = test_relay();
        restored.apply_persisted(&persisted);

        // Restored nonzero, and the snapshot advertises it — so a fresh client (which
        // starts at revision 0) sees a mismatch and fetches the persisted projects,
        // instead of matching 0 and leaving them invisible until the next mutation.
        assert_eq!(restored.projects_revision, relay.projects_revision);
        assert!(restored.projects_revision > 0);
        assert_eq!(
            restored.snapshot().projects_revision,
            restored.projects_revision
        );
    }

    /// The deferred-thread lineage map is gone from the persisted state, but every
    /// state file written before its removal still HAS the key, and a decode that
    /// choked on it would lose the user's whole session — projects, names, goals,
    /// bindings — on first launch after the upgrade.
    ///
    /// The key is spelled in two halves for one reason: `legacy_promotion_audit`
    /// scans these sources for the removed names, and a literal here would be
    /// indistinguishable from the code coming back.
    #[test]
    fn a_state_file_written_before_phase_4_still_loads() {
        let removed_key = format!("thread_promoted{}", "_from");
        let mut source = test_relay();
        source.set_thread_custom_name("real-1", Some("Auth work".to_string()));

        let persisted = PersistedRelayState::from_relay(&source);
        let mut value = serde_json::to_value(&persisted).expect("serialize");
        assert!(
            value.get(&removed_key).is_none(),
            "the removed field must not be written back out"
        );
        value.as_object_mut().unwrap().insert(
            removed_key,
            serde_json::json!({ "real-1": "claude-pending-1" }),
        );

        let legacy: PersistedRelayState =
            serde_json::from_value(value).expect("a pre-Phase-4 state file must still load");
        let mut restored = test_relay();
        restored.apply_persisted(&legacy);
        assert_eq!(
            restored.thread_custom_name("real-1"),
            Some("Auth work".to_string()),
            "and everything alongside the dropped key must survive the load"
        );
    }

    /// A rename that did not survive a relay restart would be worse than no rename:
    /// the tab would silently snap back to whatever the agent last called the thread,
    /// which is the exact complaint the feature exists to fix. Also pins backward
    /// compatibility — a state file written before this map existed must still load.
    #[test]
    fn custom_thread_names_round_trip_through_persistence() {
        let mut source = test_relay();
        source.set_thread_custom_name("t1", Some("Auth work".to_string()));

        let persisted = PersistedRelayState::from_relay(&source);
        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        assert_eq!(
            restored.thread_custom_name("t1"),
            Some("Auth work".to_string()),
            "a rename must survive a relay restart"
        );

        // A pre-feature state file (field absent) loads with no overrides rather than
        // failing to parse — every other per-thread map takes the same `serde(default)`.
        let mut value = serde_json::to_value(&persisted).expect("serialize");
        value
            .as_object_mut()
            .unwrap()
            .remove("thread_custom_name")
            .expect("field should have been serialized");
        let legacy: PersistedRelayState =
            serde_json::from_value(value).expect("pre-rename state file must still load");
        assert!(legacy.thread_custom_name.is_empty());
    }

    /// The cached rows are what `relay.threads` readers see between provider refreshes,
    /// so they have to track a rename immediately — and, on a RESET, must not keep
    /// showing the title the user just removed. The overlay is destructive (no shadow
    /// copy of the provider's title survives it), so clearing leaves `None` rather than
    /// a stale name; the provider refills it on the next list/event.
    #[test]
    fn renaming_updates_the_cached_row_and_clearing_does_not_leave_it_stale() {
        let mut relay = test_relay();
        relay.upsert_thread(ThreadSummaryView {
            workspace_trusted: false,
            id: "t1".to_string(),
            name: Some("Agent Title".to_string()),
            preview: "hello".to_string(),
            cwd: "/tmp/project".to_string(),
            updated_at: 1,
            source: "fake".to_string(),
            status: "idle".to_string(),
            model_provider: "fake".to_string(),
            provider: "fake".to_string(),
            forked_from: None,
            renamed: false,
            flagged: false,
            terminal: false,
        });

        relay.set_thread_custom_name("t1", Some("Auth work".to_string()));
        let cached = relay
            .threads
            .iter()
            .find(|thread| thread.id == "t1")
            .expect("cached row");
        assert_eq!(cached.name, Some("Auth work".to_string()));
        assert!(cached.renamed);

        relay.set_thread_custom_name("t1", None);
        let cached = relay
            .threads
            .iter()
            .find(|thread| thread.id == "t1")
            .expect("cached row");
        assert_eq!(
            cached.renamed, false,
            "a stale `renamed` would keep advertising the session as renamed"
        );
        assert_eq!(
            cached.name, None,
            "the removed title must not linger; the provider refills this"
        );
    }

    /// Removing a session — archived OR permanently deleted — must drop its override.
    ///
    /// The relay has no un-archive path, so a title left behind by archive could never be
    /// reached again: it would occupy a slot under the persisted cap forever and wait to
    /// be inherited by a reused id. Clearing on both is also what the other persisted
    /// per-thread maps in `remove_thread` (`thread_settings`, `thread_last_activity_at`)
    /// already do, so the title is not a special case.
    #[test]
    fn removing_a_session_clears_its_custom_name_on_archive_and_on_delete() {
        let mut relay = test_relay();
        relay.set_thread_custom_name("t1", Some("Auth work".to_string()));
        relay.set_thread_custom_name("t2", Some("Archived work".to_string()));

        relay.mark_thread_deleted("t1");
        assert!(relay.thread_custom_name("t1").is_none());

        // `remove_thread` is the shared archive path.
        relay.remove_thread("t2");
        assert!(
            relay.thread_custom_name("t2").is_none(),
            "an archived session's title has no way back, so it must not linger"
        );
    }

    /// Same reasoning as the custom-name test above: the relay has no un-archive, so
    /// a flag left behind here could never be reached again.
    #[test]
    fn removing_a_session_clears_its_flag_on_archive_and_on_delete() {
        let mut relay = test_relay();
        relay.set_thread_flag("t1", true);
        relay.set_thread_flag("t2", true);

        relay.mark_thread_deleted("t1");
        assert!(!relay.thread_flagged("t1"));

        // `remove_thread` is the shared archive path.
        relay.remove_thread("t2");
        assert!(
            !relay.thread_flagged("t2"),
            "an archived session's flag has no way back, so it must not linger"
        );
    }

    #[test]
    fn permanent_deletion_bumps_revision_only_when_membership_changed() {
        let mut relay = test_relay();
        relay.create_project("proj_x".to_string(), "P".to_string());
        relay.assign_thread_to_project("t1", "proj_x").unwrap();

        // Deleting an ASSIGNED thread bumps the revision (membership changed) so
        // passive clients drop the stale mapping.
        let rev = relay.projects_revision;
        relay.mark_thread_deleted("t1");
        assert!(relay.projects_revision > rev);

        // Deleting an UNASSIGNED thread does not (no membership change).
        let rev = relay.projects_revision;
        relay.mark_thread_deleted("t-unassigned");
        assert_eq!(relay.projects_revision, rev);
    }

    #[test]
    fn restoring_pre_revision_projects_state_advertises_a_nonzero_revision() {
        use crate::protocol::ProjectView;
        let mut source = test_relay();
        source.projects.insert(
            "proj_a".to_string(),
            ProjectView {
                id: "proj_a".to_string(),
                name: "P".to_string(),
                instructions: None,
            },
        );
        source
            .thread_project_id
            .insert("t1".to_string(), "proj_a".to_string());

        // Simulate a state file written before `projects_revision` existed: it carries
        // projects but the field is absent (loads as 0).
        let persisted = PersistedRelayState::from_relay(&source);
        let mut value = serde_json::to_value(&persisted).expect("serialize");
        value.as_object_mut().unwrap().remove("projects_revision");
        let pre_revision: PersistedRelayState =
            serde_json::from_value(value).expect("pre-revision file loads");
        assert_eq!(pre_revision.projects_revision, 0);

        let mut restored = test_relay();
        restored.apply_persisted(&pre_revision);
        assert!(
            restored.projects_revision > 0,
            "restored projects must advertise a nonzero revision so fresh clients fetch"
        );
        assert_eq!(
            restored.snapshot().projects_revision,
            restored.projects_revision
        );
    }

    #[test]
    fn project_crud_mutators() {
        let mut relay = test_relay();

        // Create.
        let project = relay.create_project("proj_x".to_string(), "Sealwire".to_string());
        assert_eq!(project.name, "Sealwire");
        assert_eq!(relay.projects_view().len(), 1);

        // Assign a session; membership resolves via the accessor.
        relay.assign_thread_to_project("t1", "proj_x").unwrap();
        assert_eq!(relay.project_for_thread("t1").unwrap().id, "proj_x");

        // Assigning to a missing project errors and leaves membership untouched.
        assert!(relay.assign_thread_to_project("t2", "ghost").is_err());
        assert!(relay.project_for_thread("t2").is_none());

        // Rename.
        relay
            .rename_project("proj_x", "Renamed".to_string())
            .unwrap();
        assert_eq!(relay.projects.get("proj_x").unwrap().name, "Renamed");
        assert!(relay.rename_project("ghost", "x".to_string()).is_err());

        // Unassign → Unassigned; idempotent.
        assert!(relay.unassign_thread_from_project("t1"));
        assert!(relay.project_for_thread("t1").is_none());
        assert!(!relay.unassign_thread_from_project("t1"));

        // Delete drops the project AND unassigns its remaining members.
        relay.assign_thread_to_project("t3", "proj_x").unwrap();
        relay.delete_project("proj_x").unwrap();
        assert!(relay.projects_view().is_empty());
        assert!(
            relay.project_for_thread("t3").is_none(),
            "deleting a project falls its members back to Unassigned"
        );
        assert!(relay.delete_project("proj_x").is_err());
    }

    #[test]
    fn permanent_thread_deletion_clears_project_membership() {
        let mut relay = test_relay();
        relay.create_project("proj_x".to_string(), "P".to_string());
        relay.assign_thread_to_project("t1", "proj_x").unwrap();
        assert!(relay.project_for_thread("t1").is_some());

        // Permanent deletion clears the membership...
        relay.mark_thread_deleted("t1");
        assert!(
            relay.thread_project_id.get("t1").is_none(),
            "a permanently deleted session must not leave an orphan project membership"
        );

        // ...and the cleared state survives a persistence round-trip (no durable orphan).
        let persisted = PersistedRelayState::from_relay(&relay);
        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        assert!(restored.thread_project_id.get("t1").is_none());
    }

    #[test]
    fn hidden_reviewers_have_distinct_persistent_names_and_respect_renames() {
        let mut relay = test_relay();
        for id in ["parent", "reviewer-a", "reviewer-b", "task-reviewer"] {
            relay
                .register_identity_session_binding("codex", id)
                .unwrap();
            relay.threads.push(test_thread(id, "/tmp/project"));
        }
        relay.set_thread_custom_name("parent", Some("中文工作".to_string()));
        relay.register_reviewer_thread("reviewer-a".to_string(), "parent".to_string());
        relay.register_reviewer_thread("reviewer-b".to_string(), "parent".to_string());
        relay.register_task_reviewer_thread("task-reviewer".to_string(), "parent".to_string());
        let names: Vec<_> = relay
            .reviewer_thread_views()
            .into_iter()
            .map(|view| view.name.unwrap())
            .collect();
        assert_eq!(names, ["Reviewer 1 · 中文工作", "Reviewer 2 · 中文工作"]);
        assert!(relay.thread_custom_name("task-reviewer").is_none());
        let (_, hidden) = relay.reviewer_thread_ids_and_navigation_hidden();
        assert!(hidden.contains("reviewer-a") && hidden.contains("reviewer-b"));
        assert!(!hidden.contains("task-reviewer"));

        let persisted = PersistedRelayState::from_relay(&relay);
        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        assert!(restored.threads.is_empty());
        assert_eq!(
            restored.reviewer_thread_views()[0].name.as_deref(),
            Some("Reviewer 1 · 中文工作")
        );
        let before = restored.reviews_revision();
        restored.set_thread_custom_name("reviewer-a", Some("错误路径审查员".to_string()));
        assert_eq!(
            restored.reviewer_thread_views()[0].name.as_deref(),
            Some("错误路径审查员")
        );
        assert_ne!(restored.reviews_revision(), before);
    }

    #[test]
    fn unnamed_reviewers_get_readable_names_and_generated_names_fit_the_title_limit() {
        let mut relay = test_relay();
        relay.register_reviewer_thread("reviewer".to_string(), "parent".to_string());
        relay.set_thread_custom_name("reviewer", None);
        assert_eq!(
            relay.reviewer_thread_views()[0].name.as_deref(),
            Some("Reviewer 1")
        );
        relay.set_thread_custom_name("parent", Some("中".repeat(96)));
        relay.register_reviewer_thread("second".to_string(), "parent".to_string());
        assert_eq!(
            relay.thread_custom_name("second").unwrap().chars().count(),
            96
        );
    }

    /// A nav-hidden reviewer has no row to file. A task reviewer does — it sits in
    /// the sidebar offering the same Project menu as its TL and Dev siblings, so
    /// refusing it here would be a menu item that always fails.
    #[test]
    fn assign_rejects_hidden_reviewers_but_files_visible_task_ones() {
        let mut relay = test_relay();
        relay.create_project("proj_x".to_string(), "P".to_string());
        relay.register_reviewer_thread("reviewer-1".to_string(), "parent-1".to_string());
        assert!(relay
            .assign_thread_to_project("reviewer-1", "proj_x")
            .is_err());
        assert!(relay.project_for_thread("reviewer-1").is_none());

        relay.register_task_reviewer_thread("task-reviewer-1".to_string(), "task-tl".to_string());
        relay
            .assign_thread_to_project("task-reviewer-1", "proj_x")
            .expect("a visible task reviewer is filed like any other session");
        assert_eq!(
            relay.project_for_thread("task-reviewer-1").unwrap().id,
            "proj_x"
        );
    }

    #[test]
    fn unloaded_ordinary_session_is_assignable() {
        // Intended leniency: membership is metadata, so an ordinary session id that
        // isn't in the in-memory thread list can still be assigned.
        let mut relay = test_relay();
        relay.create_project("proj_x".to_string(), "P".to_string());
        assert!(relay.threads.is_empty());
        assert!(relay
            .assign_thread_to_project("not-loaded", "proj_x")
            .is_ok());
        assert_eq!(relay.project_for_thread("not-loaded").unwrap().id, "proj_x");
    }

    #[test]
    fn project_action_input_deserializes_local_http_body() {
        use crate::protocol::{ProjectAction, ProjectActionInput};
        // The POST /api/projects body is a bare ProjectActionInput (internally-tagged
        // action, no wrapper). This locks the endpoint's wire contract.
        let create: ProjectActionInput = serde_json::from_value(serde_json::json!({
            "action": "create",
            "name": "Sealwire"
        }))
        .expect("create body parses");
        assert!(create.device_id.is_none());
        assert_eq!(
            create.action,
            ProjectAction::Create {
                name: "Sealwire".to_string()
            }
        );

        let assign: ProjectActionInput = serde_json::from_value(serde_json::json!({
            "action": "assign",
            "thread_id": "t1",
            "project_id": "proj_x"
        }))
        .expect("assign body parses");
        assert_eq!(
            assign.action,
            ProjectAction::Assign {
                thread_id: "t1".to_string(),
                project_id: "proj_x".to_string()
            }
        );
    }

    /// A state file written before the trust split: identical content, minus the
    /// migration marker — which is what `#[serde(default)]` is there to supply.
    fn legacy_state_file(relay: &RelayState) -> PersistedRelayState {
        let mut value = serde_json::to_value(PersistedRelayState::from_relay(relay))
            .expect("persisted state serializes");
        value
            .as_object_mut()
            .expect("persisted state is a JSON object")
            .remove("allowed_roots_trust_migrated");
        serde_json::from_value(value).expect("a pre-migration state file must still decode")
    }

    // `allowed_roots` used to double as permission to RUN git in a directory (by exact
    // match). It is now only a fence, so the split would silently restrict every root a
    // user already had: the relay stops reading git in directories that worked the day
    // before, with nothing on screen to explain it. So the old roots are granted — once,
    // on the first load that finds no marker.
    #[test]
    fn upgrading_grants_the_roots_that_used_to_be_executable() {
        let mut relay = test_relay();
        relay.allowed_roots = vec!["/work/alpha".to_string(), "/work/beta".to_string()];
        let legacy = legacy_state_file(&relay);
        assert!(
            legacy.trusted_workspaces.is_empty(),
            "a pre-migration state file carries no grants at all — that is the whole point",
        );

        let mut restored = test_relay();
        restored.apply_persisted(&legacy);

        assert_eq!(
            restored.trusted_workspaces,
            vec!["/work/alpha".to_string(), "/work/beta".to_string()],
            "a root that was executable before the split must stay executable across it",
        );
    }

    // Why the marker is persisted rather than inferred from an empty grant list: a user
    // who deliberately withdraws trust from a migrated root would have it handed back on
    // the next restart, and trust you cannot take away is not trust.
    #[test]
    fn withdrawing_trust_from_a_migrated_root_survives_the_next_load() {
        let mut relay = test_relay();
        relay.allowed_roots = vec!["/work/alpha".to_string()];

        let mut first_boot = test_relay();
        first_boot.apply_persisted(&legacy_state_file(&relay));
        assert_eq!(
            first_boot.trusted_workspaces,
            vec!["/work/alpha".to_string()],
            "precondition: the upgrade grants the legacy root, which is then withdrawn",
        );

        // Exactly what `set_workspace_trust` does with `trusted: false`.
        first_boot
            .trusted_workspaces
            .retain(|granted| granted != "/work/alpha");

        // Saved, then loaded again — the restart the withdrawal has to survive.
        let after_withdrawal = PersistedRelayState::from_relay(&first_boot);
        let mut second_boot = test_relay();
        second_boot.apply_persisted(&after_withdrawal);

        assert!(
            second_boot.trusted_workspaces.is_empty(),
            "the migration must be RECORDED, not inferred from an empty grant list: a \
             withdrawn root came back on restart",
        );
    }

    // The second load path. It re-reads the same persisted snapshot to restore the
    // active thread, so a migration applied only in `apply_persisted` would be undone
    // moments later, in the same boot.
    #[test]
    fn restoring_the_active_thread_does_not_undo_the_migration() {
        let mut relay = test_relay();
        relay.allowed_roots = vec!["/work/alpha".to_string()];
        let legacy = legacy_state_file(&relay);

        let mut booted = test_relay();
        booted.apply_persisted(&legacy);
        // `restore_persisted_session` hands `apply_persisted`'s own snapshot back to
        // `restore_thread_data` — still pre-migration, because it was read from disk.
        booted.restore_thread_data(
            crate::provider::ThreadSyncData {
                transcript_complete: true,
                thread: test_thread("thread-1", "/work/alpha"),
                status: "idle".to_string(),
                active_flags: Vec::new(),
                transcript: Vec::new(),
            },
            &legacy,
        );

        assert_eq!(
            booted.trusted_workspaces,
            vec!["/work/alpha".to_string()],
            "restoring the active thread must not strip the grants the boot just migrated",
        );
    }

    #[test]
    fn prune_caps_terminal_runs_but_never_evicts_non_terminal() {
        // Terminal runs are capped at MAX_WORKFLOW_RUNS (oldest evicted first).
        let mut relay = test_relay();
        for i in 0..=MAX_WORKFLOW_RUNS {
            relay.insert_workflow_run(run_with_status(&format!("t{i}"), RunStatus::Done));
        }
        assert_eq!(
            relay.workflow_jobs.len(),
            MAX_WORKFLOW_RUNS,
            "terminal runs are capped",
        );

        // When every retained run is non-terminal there is nothing evictable, so the
        // map exceeds the cap rather than dropping a still-recoverable run.
        let mut relay = test_relay();
        for i in 0..=MAX_WORKFLOW_RUNS {
            relay.insert_workflow_run(run_with_status(&format!("n{i}"), RunStatus::Running));
        }
        assert_eq!(
            relay.workflow_jobs.len(),
            MAX_WORKFLOW_RUNS + 1,
            "non-terminal runs are never auto-evicted",
        );
    }

    #[test]
    fn team_run_id_for_mark_prefers_the_one_active_run() {
        let mut relay = test_relay();
        relay.insert_team_run(team_run_with_status("done-1", TeamRunStatus::Done));
        relay.insert_team_run(team_run_with_status("live-1", TeamRunStatus::Running));
        assert_eq!(
            relay.team_run_id_for_mark(None).expect("active run"),
            "live-1"
        );
        assert_eq!(
            relay
                .team_run_id_for_mark(Some("done-1"))
                .expect("explicit"),
            "done-1"
        );
    }

    fn provider_row(id: &str, provider: &str) -> ThreadSummaryView {
        ThreadSummaryView {
            workspace_trusted: false,
            id: id.to_string(),
            name: None,
            preview: String::new(),
            cwd: "/tmp/project".to_string(),
            updated_at: 1,
            source: provider.to_string(),
            status: "idle".to_string(),
            model_provider: provider.to_string(),
            provider: provider.to_string(),
            forked_from: None,
            renamed: false,
            flagged: false,
            terminal: false,
        }
    }

    /// Re-encode through JSON, the way a restart actually reads state back.
    fn reload(persisted: &PersistedRelayState) -> PersistedRelayState {
        let json = serde_json::to_string(persisted).expect("state encodes");
        serde_json::from_str(&json).expect("state decodes")
    }

    // Every state file on disk today predates `session_bindings`, so restore has to
    // work with the field simply absent — and still know which provider owns the
    // session it is about to resume.
    #[test]
    fn a_state_file_without_session_bindings_restores_and_seeds_the_active_session() {
        let mut relay = test_relay();
        relay.active_thread_id = Some("thread-1".to_string());
        relay.provider_name = "codex".to_string();

        let mut value = serde_json::to_value(PersistedRelayState::from_relay(&relay))
            .expect("state serializes");
        let removed = value
            .as_object_mut()
            .expect("state is a JSON object")
            .remove("session_bindings");
        assert!(
            removed.is_some(),
            "precondition: the writer must emit the field this test then strips"
        );
        let legacy: PersistedRelayState =
            serde_json::from_value(value).expect("a state file without bindings must still decode");

        let mut restored = test_relay();
        restored.apply_persisted(&legacy);

        assert_eq!(
            restored.resolve_session_target("thread-1"),
            Some(super::ResolvedProviderTarget {
                session_id: "thread-1".to_string(),
                provider: "codex".to_string(),
                provider_handle: "thread-1".to_string(),
            }),
            "the persisted provider is the only thing that says who owns the restored session",
        );
        assert_eq!(
            restored.session_for_provider_handle("codex", "thread-1"),
            Some("thread-1".to_string()),
            "the derived reverse index must be seeded too, not just the forward map",
        );
    }

    // An identity binding can be re-derived from the provider's own list; a session
    // whose id is NOT its provider handle cannot, so losing it across a restart would
    // strand the session.
    #[test]
    fn a_binding_whose_handle_differs_survives_the_state_file() {
        let mut relay = test_relay();
        relay.active_thread_id = Some("session-a".to_string());
        relay.provider_name = "claude_code".to_string();
        relay
            .session_bindings
            .bind(
                "session-a",
                SessionBinding {
                    provider: "claude_code".to_string(),
                    provider_handle: "real-sdk-id".to_string(),
                    provider_thread_id: Some("real-sdk-id".to_string()),
                },
            )
            .expect("bind");

        let persisted = reload(&PersistedRelayState::from_relay(&relay));
        assert_eq!(
            persisted.session_bindings.len(),
            1,
            "a non-identity binding is exactly what has to be written"
        );

        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        assert_eq!(
            restored.resolve_session_target("session-a"),
            Some(super::ResolvedProviderTarget {
                session_id: "session-a".to_string(),
                provider: "claude_code".to_string(),
                provider_handle: "real-sdk-id".to_string(),
            }),
        );
        assert_eq!(
            restored.session_for_provider_handle("claude_code", "real-sdk-id"),
            Some("session-a".to_string()),
            "the reverse index is rebuilt from the bindings, never read from disk",
        );
        assert!(
            restored
                .session_for_provider_handle("claude_code", "session-a")
                .is_none(),
            "the session id is not a provider handle and must not route as one",
        );
    }

    /// Materialization is a fact about the BINDING, never about how an id is spelled.
    ///
    /// The prefix test this replaced had both failure modes at once: it called a live
    /// session unmaterialized because its id happened to start like a bridge handle —
    /// dropping that session's settings, name, project and flags on the next restart —
    /// and it could only ever recognize one provider's handle shape.
    #[test]
    fn materialization_is_read_off_the_binding_and_never_off_the_id() {
        let mut relay = test_relay();

        // No binding: historical identity state, where the id IS the provider thread.
        // Spelling is irrelevant, including the `claude-pending-` shape no longer used
        // for public ids.
        assert!(relay.session_is_materialized("codex-thread-1"));
        assert!(
            relay.session_is_materialized("claude-pending-not-a-relay-session"),
            "an unbound id must not be judged by its spelling",
        );

        relay.bind_session_to_pending_handle("session-a", "claude_code", "claude-pending-1");
        assert!(
            !relay.session_is_materialized("session-a"),
            "a deferred binding is the one thing that makes a session unmaterialized",
        );
        assert!(
            relay.session_is_materialized("claude-pending-1"),
            "the bridge handle is not a session and has no binding of its own",
        );

        relay
            .materialize_deferred_session_binding("claude_code", "claude-pending-1", "real-sdk-id")
            .expect("materialize")
            .expect("the deferred binding was there to materialize");
        assert!(relay.session_is_materialized("session-a"));
    }

    #[test]
    fn an_unmaterialized_stable_session_is_cleanly_dropped_on_restart() {
        let mut relay = test_relay();
        let mut summary = provider_row("claude-pending-unsent", "claude_code");
        let stable_id = relay
            .adopt_deferred_provider_summary("claude_code", &mut summary)
            .expect("deferred adoption")
            .session_id;
        relay.activate_thread(
            summary,
            "/tmp/project",
            "sonnet",
            "never",
            "workspace-write",
            "medium",
            "device-1",
        );
        relay.create_project("project-1".to_string(), "Project".to_string());
        relay
            .assign_thread_to_project(&stable_id, "project-1")
            .expect("project assignment");
        relay.set_thread_custom_name(&stable_id, Some("Unsent".to_string()));
        relay.set_thread_flag(&stable_id, true);
        relay.set_thread_workspace(&stable_id, Some("/tmp/project"));
        relay.orchestrator_thread_id = Some(stable_id.clone());

        let persisted = reload(&PersistedRelayState::from_relay(&relay));
        assert!(persisted.active_thread_id.is_none());
        assert!(persisted.session_bindings.is_empty());
        assert!(!persisted.thread_settings.contains_key(&stable_id));
        assert!(!persisted.thread_project_id.contains_key(&stable_id));
        assert!(!persisted.thread_custom_name.contains_key(&stable_id));
        assert!(!persisted.thread_flagged.contains(&stable_id));
        assert!(!persisted.thread_workspace.contains_key(&stable_id));
        assert!(persisted.orchestrator_thread_id.is_none());

        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        assert!(restored.active_thread_id.is_none());
        assert!(restored.resolve_session_target(&stable_id).is_none());
        assert!(restored
            .session_for_provider_handle("claude_code", "claude-pending-unsent")
            .is_none());
        assert!(restored.thread_custom_name(&stable_id).is_none());
        assert!(!restored.thread_flagged(&stable_id));
    }

    // A deep search scans a thousand rows per provider. Writing a binding for each
    // one would grow session.json without changing any decision — the next list
    // re-adopts them.
    #[test]
    fn identity_bindings_are_not_written_and_are_re_adopted_from_the_provider_list() {
        let mut relay = test_relay();
        relay.provider_name = "codex".to_string();
        for index in 0..3 {
            relay
                .register_identity_session_binding("codex", &format!("thread-{index}"))
                .expect("identity bind");
        }

        let persisted = reload(&PersistedRelayState::from_relay(&relay));
        assert!(
            persisted.session_bindings.is_empty(),
            "identity bindings must not accumulate on disk: {:?}",
            persisted.session_bindings,
        );

        let mut restored = test_relay();
        restored.apply_persisted(&persisted);
        assert!(restored.resolve_session_target("thread-2").is_none());
        let mut row = provider_row("thread-2", "codex");
        restored
            .adopt_provider_summary("codex", &mut row)
            .expect("adopt");
        assert_eq!(row.id, "thread-2", "adoption must not move a public id");
        assert_eq!(
            restored
                .resolve_session_target("thread-2")
                .map(|t| t.provider),
            Some("codex".to_string()),
            "one provider list refresh is what brings an identity binding back",
        );
    }

    // Archive and permanent delete both reach `remove_thread` only AFTER the provider
    // call succeeded, so this is where a binding may be dropped — leaving it would
    // keep routing a session that no longer exists, and hand its provider to whatever
    // reuses the id.
    #[test]
    fn removing_a_thread_drops_its_binding() {
        let mut relay = test_relay();
        relay.upsert_thread(provider_row("thread-1", "codex"));
        relay
            .register_identity_session_binding("codex", "thread-1")
            .expect("bind");

        assert!(relay.remove_thread("thread-1"));
        assert!(relay.resolve_session_target("thread-1").is_none());
        assert!(relay
            .session_for_provider_handle("codex", "thread-1")
            .is_none());
    }

    // Two providers can hand back the same native id string. Adoption mints no
    // replacement id, so the second row is refused rather than allowed to steal the
    // first session's provider.
    #[test]
    fn adopting_a_native_id_another_provider_owns_leaves_the_row_alone() {
        let mut relay = test_relay();
        relay
            .register_identity_session_binding("codex", "abc")
            .expect("bind");

        let mut row = provider_row("abc", "fake");
        let error = relay
            .adopt_provider_summary("fake", &mut row)
            .expect_err("identity-only collision must refuse");

        assert_eq!(row.id, "abc", "the row keeps the id the provider gave it");
        assert!(matches!(
            error,
            super::SessionBindingError::SessionIdClaimed { .. }
        ));
        assert_eq!(
            relay.resolve_session_target("abc").map(|t| t.provider),
            Some("codex".to_string()),
            "the first owner keeps the session id",
        );
        assert!(
            relay.session_for_provider_handle("fake", "abc").is_none(),
            "no binding may be invented for the losing row",
        );
    }

    #[test]
    fn an_unqualified_provider_alias_with_two_owners_is_refused_at_ingress() {
        let mut relay = test_relay();
        relay.bind_session_to_foreign_handle("session-a", "codex", "shared-handle");
        relay.bind_session_to_foreign_handle("session-b", "claude_code", "shared-handle");

        let error = relay
            .canonical_session_id("shared-handle")
            .expect_err("an unqualified alias cannot choose a provider owner");
        assert!(error.contains("session-a"));
        assert!(error.contains("session-b"));
    }

    // `list_threads` re-adopts every row on every poll (every 12s per client), so
    // adoption has to be a no-op the second time — and never move an id.
    #[test]
    fn re_adopting_a_row_is_idempotent() {
        let mut relay = test_relay();
        for _ in 0..3 {
            let mut row = provider_row("thread-1", "codex");
            relay
                .adopt_provider_summary("codex", &mut row)
                .expect("adopt");
            assert_eq!(row.id, "thread-1");
        }
        assert_eq!(relay.session_bindings.len(), 1);
        assert_eq!(relay.session_bindings.reverse_len(), 1);
    }
}

/// Where a ledger row's spend belongs, resolved at write time.
///
/// Every field is only knowable while the run exists, which is why they are
/// captured on the row rather than joined at report time.
#[derive(Debug, Default)]
pub(crate) struct TeamAttribution {
    pub(crate) team_run_id: Option<String>,
    pub(crate) role: Option<String>,
    /// Which phase the turn ran in — with `role`, this names the prompt.
    pub(crate) phase: Option<String>,
    pub(crate) sub_task_id: Option<String>,
    pub(crate) team_id: Option<String>,
}
