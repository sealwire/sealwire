use super::*;

use crate::protocol::{
    ForkBranchPointView, ForkCarriedView, InjectionKind, TranscriptEntryKind, TranscriptEntryView,
};
use crate::state::relay::relay_thread_is_busy;
use crate::state::{ForkMark, InjectedMessage, InjectionTag, MessageAnchor};

const FORK_BUSY_SOURCE_MSG: &str = "cannot fork a thread while a turn is in progress";
/// Nothing can locate the requested row AND it is not the thread tip, so widening to
/// a whole-thread fork would hand the branch content the user chose to cut. Refusing
/// by name beats branching at a guessed message. A row the READ can locate is
/// replayed instead of refused; one that is the tip drops nothing and widens.
const FORK_POINT_NOT_PROVIDER_ADDRESSABLE_MSG: &str =
    "this message cannot be used as a fork point: the provider never assigned it an id";
// Only the replay path needs a first message (the transcript IS the prompt).
// A native fork already carries the real context, so an empty fork prompt
// leaves the branch idle instead of burning a turn nobody asked for.
const REPLAY_FORK_FALLBACK_PROMPT: &str =
    "Review the inherited context above. Do not take any action yet — summarize where the session left off and wait for instructions.";
const MAX_FORK_REPLAY_PROMPT_CHARS: usize = 45_000;
const RECENT_RAW_ENTRY_COUNT: usize = 16;
const MAX_SUMMARY_ENTRY_CHARS: usize = 360;
const MAX_RAW_ENTRY_CHARS: usize = 2_000;
const MAX_TOOL_FIELD_CHARS: usize = 700;
/// The card folds its quote to two lines; this is what opening it shows.
const BRANCH_POINT_CHARS: usize = 600;

impl AppState {
    pub async fn fork_session(&self, input: ForkSessionInput) -> Result<SessionSnapshot, String> {
        self.fork_session_with_images(input, Vec::new()).await
    }

    /// Fork carrying images pasted into the local fork dialog. Only the local
    /// HTTP surface can supply these — the shared `ForkSessionInput` that the
    /// broker forwards has no image field, so a remote fork always lands here
    /// with an empty vec.
    pub async fn fork_session_with_images(
        &self,
        input: ForkSessionInput,
        images: Vec<ProviderImage>,
    ) -> Result<SessionSnapshot, String> {
        let device_id = require_device_id(input.device_id)?;
        let source_thread_id = non_empty(Some(input.source_thread_id))
            .ok_or_else(|| "source_thread_id is required".to_string())?;
        let source_thread_id = self.canonical_session_id(&source_thread_id).await?;
        let _slot = self.acquire_session_slot()?;
        self.expire_stale_controller_if_needed().await;

        let source = self.resolve_session_target(&source_thread_id).await?;
        let source_provider_name = source.provider.clone();
        // Reject from relay-local state BEFORE the expensive provider read: a
        // locked or busy source thread should not cost a full transcript
        // round-trip, and reading first left the busy check evaluating a
        // pre-lock snapshot.
        {
            let relay = self.relay.read().await;
            if relay.is_thread_review_locked(&source_thread_id) {
                return Err(REVIEW_LOCKED_THREAD_MSG.to_string());
            }
            if relay.is_thread_or_cwd_workflow_locked(&source_thread_id) {
                return Err(WORKFLOW_LOCKED_THREAD_MSG.to_string());
            }
            if relay_thread_is_busy(&relay, &source_thread_id) {
                return Err(FORK_BUSY_SOURCE_MSG.to_string());
            }
        }

        let source_data = source.read_thread().await?;
        let defaults = self.defaults().await;
        let source_cwd = non_empty(Some(source_data.thread.cwd.clone()))
            .unwrap_or_else(|| defaults.current_cwd.clone());
        let cwd = normalize_cwd(&non_empty(input.cwd).unwrap_or(source_cwd.clone()));
        let client_fork_point = non_empty(input.up_to_item_id);
        // A NATIVE fork is described to the provider, so it can only be expressed
        // with an id the provider issued. Resolve at the boundary, against both the
        // runtime (where a locally created send learns its provider name) and the
        // materialized read (which can answer for a thread with no runtime).
        let fork_point = match client_fork_point.as_deref() {
            Some(requested) => {
                let (resolved, covers_whole_read) = {
                    let relay = self.relay.read().await;
                    let transcript = relay
                        .runtime_for_thread(&source_thread_id)
                        .map(|runtime| &runtime.transcript);
                    (
                        resolve_fork_point(transcript, &source_data.transcript, requested),
                        unlocatable_point_covers_the_whole_read(
                            transcript,
                            &source_data.transcript,
                            source_data.transcript_complete,
                            requested,
                        ),
                    )
                };
                match resolved.cut() {
                    Some(cut) => Some(cut),
                    // Unlocatable, but the runtime and THIS read together prove the
                    // read holds nothing after the requested row — so a whole-thread
                    // fork names the same branch. Same tip-equivalence
                    // `native_fork_point_id` applies to a point the read can locate;
                    // here the read cannot name the row, only bound it.
                    None if covers_whole_read => None,
                    // Nothing can locate it and something may follow it, or the read
                    // is ambiguous about which entry was meant. Either way, guessing
                    // would cut the branch in a place the user did not choose.
                    None => return Err(FORK_POINT_NOT_PROVIDER_ADDRESSABLE_MSG.to_string()),
                }
            }
            None => None,
        };
        let source_views = source_data.to_views();
        // Cut BY POSITION. Re-matching the id against the views would pick the first
        // entry that happens to spell it the same way, which in a read containing
        // both a provider item `x` and a synthesized row `x` is a coin flip.
        let forked_transcript = forked_entries(&source_views, fork_point.as_ref())?;
        // A branch point the relay can locate but the provider cannot name is still a
        // real branch point — it just has to be REPLAYED rather than described. Going
        // native with no id would fork the whole thread, handing the branch
        // everything the user chose to cut.
        let native_fork_possible = fork_point
            .as_ref()
            .is_none_or(|point| point.provider_item_id.is_some());
        let up_to_item_id = native_fork_point_id(source_views.len(), fork_point.as_ref());

        let (source_settings, source_project_id) = {
            let relay = self.relay.read().await;
            // Re-check under the lock we will act on: the provider read above
            // is a multi-second await during which another paired device can
            // start a turn on the source thread.
            if relay_thread_is_busy(&relay, &source_thread_id)
                || thread_status_is_working(&source_data.status)
            {
                return Err(FORK_BUSY_SOURCE_MSG.to_string());
            }

            let scope = relay.workspace_scope(Some(&device_id));
            scope.ensure(&source_cwd)?;
            scope.ensure(&cwd)?;
            if relay.is_thread_workflow_locked(&source_thread_id)
                || relay.is_cwd_workflow_locked(&source_cwd)
                || relay.is_cwd_workflow_locked(&cwd)
            {
                return Err(WORKFLOW_LOCKED_THREAD_MSG.to_string());
            }
            (
                relay.remembered_thread_settings(&source_thread_id),
                // A dangling membership resolves to None, so the fork lands
                // Unassigned rather than re-creating a deleted project.
                relay
                    .project_for_thread(&source_thread_id)
                    .map(|project| project.id.clone()),
            )
        };

        // Three states (see ForkSessionInput). Deliberately NOT `non_empty`, which
        // collapses `Some("")` into `None` and would silently re-inherit.
        let target_project_id = match input.project_id {
            Some(explicit) if explicit.is_empty() => None,
            Some(explicit) => Some(explicit),
            None => source_project_id,
        };

        let target_provider_requested = non_empty(input.provider);
        let target_provider_lookup = target_provider_requested
            .as_deref()
            .unwrap_or(source_provider_name.as_str());
        let (target_provider_name, target_bridge) = {
            let (name, bridge) = self.resolve_provider(Some(target_provider_lookup))?;
            (name.to_string(), bridge.clone())
        };
        let defaults = defaults.for_provider(&target_provider_name);
        let provider_models = self
            .load_provider_model_catalog(&target_provider_name, &target_bridge)
            .await;

        let same_provider = target_provider_name == source_provider_name;
        let source_model = source_settings
            .as_ref()
            .map(|settings| settings.model.clone())
            .filter(|model| !model.is_empty());
        let source_effort = source_settings
            .as_ref()
            .map(|settings| settings.reasoning_effort.clone())
            .filter(|effort| !effort.is_empty());

        // A fork inherits only within the same provider. Keep that source
        // separate from a model explicitly named in the fork request.
        let model = self
            .select_model(
                ModelTarget {
                    provider: &target_provider_name,
                    bridge: &target_bridge,
                    catalog: &provider_models,
                    cwd: &cwd,
                },
                ModelSelection::new(input.model)
                    .with_inherited(same_provider.then(|| source_model.clone()).flatten()),
            )
            .await?
            .model;

        // Inherited effort applies only while the model is also the inherited
        // one — carrying an effort across a model switch can name a level the
        // new model does not support.
        let inherited_model_kept = same_provider && Some(&model) == source_model.as_ref();
        let effort = non_empty(input.effort)
            .or_else(|| {
                inherited_model_kept
                    .then(|| source_effort.clone())
                    .flatten()
            })
            .or_else(|| default_effort_for_model(&provider_models, &model))
            .unwrap_or_else(|| defaults.reasoning_effort.clone());
        let effort = clamp_effort_to_model(effort, &model, &provider_models);
        let approval_policy = non_empty(input.approval_policy)
            .or_else(|| {
                source_settings
                    .as_ref()
                    .map(|settings| settings.approval_policy.clone())
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_else(|| defaults.approval_policy.clone());
        let sandbox = non_empty(input.sandbox)
            .or_else(|| {
                source_settings
                    .as_ref()
                    .map(|settings| settings.sandbox.clone())
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_else(|| defaults.sandbox.clone());
        let user_prompt = non_empty(input.initial_prompt);
        let fork_mark = ForkMark {
            id: new_fork_id(),
            source_thread_id: source_thread_id.clone(),
            source_provider: source_provider_name.clone(),
            target_provider: target_provider_name.clone(),
            note: user_prompt.clone().unwrap_or_default(),
            branch_point: branch_point(&forked_transcript),
            created_at: unix_now(),
            ..ForkMark::default()
        };

        if source_provider_name == target_provider_name && native_fork_possible {
            // Through the SOURCE target: a native fork is described to the provider
            // by the thread it branches from, so that argument is a handle. Same
            // provider, therefore the same bridge as `target_bridge`.
            if let Some(start_result) = self
                .fork_provider_thread(
                    &source,
                    up_to_item_id.clone(),
                    &cwd,
                    &model,
                    &approval_policy,
                    &sandbox,
                )
                .await?
            {
                return self
                    .activate_native_fork_and_start(
                        &target_provider_name,
                        target_bridge,
                        provider_models,
                        start_result,
                        &model,
                        &approval_policy,
                        &sandbox,
                        &effort,
                        &device_id,
                        &source_thread_id,
                        target_project_id.as_deref(),
                        user_prompt,
                        images,
                        fork_mark,
                    )
                    .await;
            }
        }

        // The replay path always needs a first turn: the transcript only
        // reaches the target provider as the body of a message.
        let replay_task = user_prompt.unwrap_or_else(|| REPLAY_FORK_FALLBACK_PROMPT.to_string());
        let replay_source = ThreadSyncData {
            // Replay only renders text, so provenance is irrelevant past this point.
            transcript: crate::provider::ProviderTranscriptEntry::all_provider_named(
                forked_transcript,
            ),
            ..source_data
        };
        let (replay_prompt, carried) = build_fork_replay_prompt(
            &source_provider_name,
            &target_provider_name,
            &replay_source,
            &replay_task,
        );
        self.start_replay_fork(
            &target_provider_name,
            target_bridge,
            provider_models,
            &cwd,
            &source_thread_id,
            &model,
            &approval_policy,
            &sandbox,
            &effort,
            &device_id,
            target_project_id.as_deref(),
            replay_prompt,
            images,
            ForkMark {
                carried: Some(carried),
                ..fork_mark
            },
        )
        .await
    }

    async fn activate_native_fork_and_start(
        &self,
        target_provider_name: &str,
        target_bridge: Arc<dyn ProviderBridge>,
        provider_models: Option<Vec<ModelOptionView>>,
        start: AdoptedStartThreadResult,
        model: &str,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        device_id: &str,
        source_thread_id: &str,
        project_id: Option<&str>,
        user_prompt: Option<String>,
        images: Vec<ProviderImage>,
        fork_mark: ForkMark,
    ) -> Result<SessionSnapshot, String> {
        let forked_thread_id = start.identity.session_id.clone();
        let read_started_at_revision = {
            let relay = self.relay.read().await;
            relay.transcript_clock()
        };
        let thread_data = self
            .read_adopted_provider_thread(&start.identity, &target_bridge, &start.result.thread.cwd)
            .await?;
        // Named by the provider, so a re-read after a restart still finds it.
        let last_copied = thread_data.transcript.last().and_then(|entry| {
            entry
                .provider_item_id
                .clone()
                .or_else(|| entry.view.item_id.clone())
        });
        {
            let mut relay = self.relay.write().await;
            relay.set_provider_name(target_provider_name.to_string());
            if let Some(models) = provider_models {
                relay.set_available_models(models);
            }
            relay.load_thread_data_after_read_start(
                thread_data,
                approval_policy,
                sandbox,
                effort,
                model,
                device_id,
                read_started_at_revision,
            );
            relay.set_thread_forked_from(&forked_thread_id, source_thread_id);
            // A branch with nothing copied has no history to mark the end of.
            if let Some(item_id) = last_copied {
                let mark = ForkMark {
                    target_thread_id: forked_thread_id.clone(),
                    ..fork_mark
                };
                relay.usage_store.save_fork_mark(&mark);
                let message = InjectedMessage {
                    thread_id: forked_thread_id.clone(),
                    anchor: MessageAnchor::Item(item_id),
                    tag: InjectionTag::fork(InjectionKind::ForkStart, &mark.id),
                    created_at: mark.created_at,
                };
                relay.injections.put_fork(mark);
                relay.usage_store.record_injected_message(&message);
                relay.injections.anchor(message);
                relay.republish_thread_rows(&forked_thread_id);
            }
            if let Some(project_id) = project_id {
                if super::projects::attach_new_thread_to_project(
                    &mut relay,
                    &forked_thread_id,
                    project_id,
                ) {
                    relay.bump_projects_revision();
                }
            }
            relay.push_log(
                "info",
                format!(
                    "Forked thread {forked_thread_id} natively from {source_thread_id} with {target_provider_name}. Control is now on {}.",
                    short_device_id(device_id)
                ),
            );
            relay.notify();
        }

        // A native fork already carries the source context, so with no fork
        // prompt the branch stays idle and waits for the user rather than
        // auto-running a canned instruction under the inherited approval policy.
        // Pasted images ARE a prompt though: an image-only fork must still open
        // a turn, or the screenshot the user attached is silently discarded.
        if user_prompt.is_none() && images.is_empty() {
            let _ = self.list_threads(20, Some(device_id.to_string())).await;
            return Ok(self.snapshot().await);
        }

        self.send_message_inner_with_images(
            SendMessageInput {
                text: user_prompt.unwrap_or_default(),
                model: Some(model.to_string()),
                effort: Some(effort.to_string()),
                device_id: Some(device_id.to_string()),
                thread_id: forked_thread_id,
            },
            &images,
        )
        .await
    }

    async fn start_replay_fork(
        &self,
        target_provider_name: &str,
        target_bridge: Arc<dyn ProviderBridge>,
        provider_models: Option<Vec<ModelOptionView>>,
        cwd: &str,
        source_thread_id: &str,
        model: &str,
        approval_policy: &str,
        sandbox: &str,
        effort: &str,
        device_id: &str,
        project_id: Option<&str>,
        replay_prompt: String,
        images: Vec<ProviderImage>,
        fork_mark: ForkMark,
    ) -> Result<SessionSnapshot, String> {
        // Thread creation cannot carry images — `start_thread` only takes text.
        // So when the fork has attachments, withhold the prompt here and send
        // the whole first turn (replay context + images) through the turn path
        // instead, the same split `start_session_with_images` uses. Letting the
        // provider consume the prompt at creation would strand the images.
        let initial_prompt = images.is_empty().then_some(replay_prompt.as_str());
        let start = self
            .start_provider_thread(
                target_provider_name,
                &target_bridge,
                StartThreadRequest::new(cwd, model, approval_policy, sandbox)
                    .with_initial_prompt(initial_prompt),
            )
            .await?;
        let start_result = start.result;
        let consumed_initial_prompt = start_result.consumed_initial_prompt;
        let started_thread_id = start.identity.session_id;
        let initial_user_message = start_result.initial_user_message.clone();
        let started_turn_id = start_result.started_turn_id.clone();
        let fork_mark = ForkMark {
            target_thread_id: started_thread_id.clone(),
            ..fork_mark
        };
        let brief_tag = InjectionTag::fork(InjectionKind::ForkBrief, &fork_mark.id);

        {
            let mut relay = self.relay.write().await;
            relay.usage_store.save_fork_mark(&fork_mark);
            relay.injections.put_fork(fork_mark.clone());
            // Drawn as the card from the first snapshot, before its row can be named.
            relay
                .injections
                .expect(&started_thread_id, replay_prompt.trim(), brief_tag.clone());
            relay.set_provider_name(target_provider_name.to_string());
            if let Some(models) = provider_models {
                relay.set_available_models(models);
            }
            let turn_revision = relay.thread_turn_revision(&started_thread_id);
            relay.activate_started_thread(
                start_result.thread,
                cwd,
                model,
                approval_policy,
                sandbox,
                effort,
                device_id,
            );
            if consumed_initial_prompt {
                if let Some(entry) = initial_user_message {
                    if let (Some(item_id), Some(text)) = (entry.item_id, entry.text) {
                        relay.upsert_user_message(
                            item_id,
                            text,
                            entry.turn_id.unwrap_or_else(|| "initial".to_string()),
                        );
                    }
                }
            }
            if turn_revision == 0 {
                if let Some(turn_id) = started_turn_id.clone() {
                    relay.set_active_turn(Some(turn_id));
                    if let Some(active_thread_id) = relay.active_thread_id.clone() {
                        relay.set_thread_status(
                            &active_thread_id,
                            "active".to_string(),
                            Vec::new(),
                        );
                    }
                    relay.touch_progress(Some("thinking"), None);
                }
            }
            relay.set_thread_forked_from(&started_thread_id, source_thread_id);
            if let Some(project_id) = project_id {
                if super::projects::attach_new_thread_to_project(
                    &mut relay,
                    &started_thread_id,
                    project_id,
                ) {
                    relay.bump_projects_revision();
                }
            }
            relay.push_log(
                "info",
                format!(
                    "Forked thread {source_thread_id} via replay into {target_provider_name}. Control is now on {}.",
                    short_device_id(device_id)
                ),
            );
            relay.notify();
        }

        if !consumed_initial_prompt {
            let sent = self
                .send_message_dispatched(
                    SendMessageInput {
                        text: replay_prompt,
                        model: Some(model.to_string()),
                        effort: Some(effort.to_string()),
                        device_id: Some(device_id.to_string()),
                        thread_id: started_thread_id.clone(),
                    },
                    &images,
                )
                .await;
            return match sent {
                Ok((snapshot, turn_id)) => {
                    self.anchor_fork_brief(brief_tag, started_thread_id, turn_id);
                    Ok(snapshot)
                }
                Err(error) => {
                    // Lineage was recorded above so the branch is linked the moment
                    // it appears, but the fork never actually started. Keeping the
                    // row would persist a link to a thread that carries none of the
                    // source's context — and for a deferred Claude session no provider
                    // thread was ever created, so nothing later would clean it up.
                    let mut relay = self.relay.write().await;
                    relay.clear_thread_forked_from(&started_thread_id);
                    relay
                        .injections
                        .forget_pending(&started_thread_id, &brief_tag);
                    relay.injections.forget_mark(&fork_mark.id);
                    relay.usage_store.forget_mark(&fork_mark.id);
                    Err(error)
                }
            };
        }

        self.anchor_fork_brief(brief_tag, started_thread_id, started_turn_id);
        let _ = self.list_threads(20, Some(device_id.to_string())).await;
        Ok(self.snapshot().await)
    }

    /// In the background: a provider may write the row only after its turn starts.
    fn anchor_fork_brief(&self, tag: InjectionTag, thread_id: String, turn_id: Option<String>) {
        let app = self.clone();
        tokio::spawn(async move {
            app.anchor_injection(&tag, &thread_id, turn_id.as_deref())
                .await;
        });
    }
}

fn build_fork_replay_prompt(
    source_provider: &str,
    target_provider: &str,
    source: &ThreadSyncData,
    user_prompt: &str,
) -> (String, ForkCarriedView) {
    let transcript = source.to_views();
    let tail_start = transcript.len().saturating_sub(RECENT_RAW_ENTRY_COUNT);
    let summary_lines = transcript[..tail_start]
        .iter()
        .map(|entry| compact_entry_line(entry))
        .collect::<Vec<_>>();
    let tail_blocks = transcript[tail_start..]
        .iter()
        .map(|entry| raw_entry_block(entry))
        .collect::<Vec<_>>();

    let task_section = render_task_section(user_prompt);

    // Shrink oldest-first: the compacted head goes before any raw tail entry,
    // and within the tail the oldest block goes first. A fork continues from
    // the newest exchanges, so those must be the last thing dropped — trimming
    // the rendered string from the end (the previous behavior) silently cut
    // exactly the context the fork needed most.
    let mut summary_start = 0usize;
    let mut tail_drop = 0usize;
    loop {
        let context = render_fork_replay_context(
            source_provider,
            target_provider,
            source,
            summary_start,
            &summary_lines[summary_start..],
            tail_drop,
            &tail_blocks[tail_drop..],
        );
        let carried = ForkCarriedView {
            total: transcript.len() as u32,
            full: (tail_blocks.len() - tail_drop) as u32,
            condensed: (summary_lines.len() - summary_start) as u32,
            dropped: (summary_start + tail_drop) as u32,
        };
        if context.len() + task_section.len() <= MAX_FORK_REPLAY_PROMPT_CHARS {
            return (format!("{context}{task_section}"), carried);
        }
        if summary_start < summary_lines.len() {
            let remaining = summary_lines.len() - summary_start;
            summary_start += (remaining / 4).max(1);
            continue;
        }
        if tail_drop + 1 < tail_blocks.len() {
            tail_drop += 1;
            continue;
        }
        // Only the newest block is left and it still overflows: trim inside it
        // rather than dropping the one entry the fork branches from.
        return (fit_context_with_task(context, task_section), carried);
    }
}

fn new_fork_id() -> String {
    format!("fork-{}-{}", unix_now(), super::review::random_suffix())
}

/// The last thing said before the branch; tool rows are skipped as unreadable in a quote.
fn branch_point(carried: &[TranscriptEntryView]) -> Option<ForkBranchPointView> {
    carried.iter().rev().find_map(|entry| {
        let speaker = match entry.kind {
            TranscriptEntryKind::UserText => "user",
            TranscriptEntryKind::AgentText => "agent",
            _ => return None,
        };
        let text = entry.text.as_deref()?.trim();
        (!text.is_empty()).then(|| ForkBranchPointView {
            speaker: speaker.to_string(),
            text: crate::state::clip_chars(text, BRANCH_POINT_CHARS),
        })
    })
}

/// A fork point resolved to the EXACT entry of the materialized read.
struct ResolvedForkPoint {
    /// Position in the read. The branch is cut here BY POSITION — never by
    /// re-matching a spelling, because two entries in one read may share one and
    /// the wrong one would cut the branch in the wrong place.
    index: usize,
    /// Present only when the provider issued a name for this entry. The only thing
    /// a native fork can be described with.
    provider_item_id: Option<String>,
}

/// How a fork point the CLIENT named resolves against the read.
///
/// The three states are named rather than encoded as nested options. The caller has
/// to treat "the relay can locate it but the provider cannot name it" (replay,
/// truncated there) differently from "nothing can locate it" (refuse or widen), and
/// an `Option<ResolvedForkPoint>` whose `provider_item_id` is itself an `Option`
/// reads as either one by accident.
enum ForkPointResolution {
    /// Located in the read AND named by the provider — the only state a native fork
    /// at a message can be described with.
    Provider {
        index: usize,
        provider_item_id: String,
    },
    /// Located in the read, but only the relay ever named it. A real branch point;
    /// it just has to be replayed rather than described to the provider.
    RelayOnly { index: usize },
    /// Nothing can locate it in the read.
    Unlocatable,
}

impl ForkPointResolution {
    /// The cut this resolution describes, or `None` when it locates nothing.
    fn cut(self) -> Option<ResolvedForkPoint> {
        match self {
            Self::Provider {
                index,
                provider_item_id,
            } => Some(ResolvedForkPoint {
                index,
                provider_item_id: Some(provider_item_id),
            }),
            Self::RelayOnly { index } => Some(ResolvedForkPoint {
                index,
                provider_item_id: None,
            }),
            Self::Unlocatable => None,
        }
    }
}

/// Whether widening an `Unlocatable` fork point to a whole-thread fork provably
/// names the SAME branch the user chose.
///
/// The runtime alone cannot answer this, and an earlier version of this check that
/// asked it alone was wrong. "You picked the last row I know" is not "you picked the
/// last row of the thread": a turn completed through another client, a provider that
/// moved on, or a history the runtime holds only a page of all leave the fresh read
/// ahead of the runtime. Widening on the runtime's word then hands the branch every
/// read entry the runtime never saw — the content leak this widening exists to avoid,
/// driven by a stale runtime instead of a stale dialog.
///
/// So both sides are consulted, and the proof runs entirely through typed identities
/// — never a spelling, never text, never a count of one side against the other:
///
/// 0. The read admits no gaps. Steps 2 and 3 only bound the read from ABOVE; turning
///    that into "the read ends AT the requested row" needs the row's counterpart to be
///    present at all, and a bridge that silently dropped it produces a read that passes
///    every other step while its last entry is content the user cut. This premise was
///    implicit until it was written down, and it is the one no identity check can
///    recover: see `ThreadSyncData::transcript_complete`.
/// 1. No row follows the requested one in the runtime, so there is nothing the client
///    could have picked after it. A trailing WITHDRAWN row does not count: it is not
///    rendered, so it is neither a row the user could pick nor one a branch drops.
/// 2. Every read entry BUT THE LAST resolves to a runtime row strictly before the
///    requested one. So none of them is content the user cut away, and none is content
///    nothing here can account for.
/// 3. The last read entry resolves to no runtime row at all — the only shape the
///    requested row's own counterpart can have, since it is `Unlocatable` precisely
///    because the read renamed it.
///
/// Together those make the read exactly "everything at or before the requested row",
/// so taking all of it is the branch that was asked for. Anything else refuses.
///
/// Two cases this gets right by construction rather than by special-casing. A read
/// that DESCRIBES one row twice — a tool's request and its result share a provider id
/// — resolves both copies to the same early row and passes, correctly, since both
/// belong to the branch. A relay-OWNED runtime row (a send reservation) carries no
/// source name and so has no read counterpart, which means it neither anchors the
/// proof nor blocks it.
///
/// Paged history behaves correctly in both directions, which is worth stating because
/// only one of them is obvious. A page row whose `row_id` had to mint still carries
/// the provider/relay name it arrived under (`prepend_provider_history` passes both
/// through, and the store binds them independently of the key), so resolving a read
/// entry through those namespaces finds it — the proof is immune to minting by
/// construction, which a row-key comparison would not be. And the deliberate cost: a
/// runtime holding only PART of its history cannot resolve the older read entries at
/// all, so step 2 fails and the fork is refused. That is the intended direction —
/// before any of this, such a fork was refused unconditionally.
fn unlocatable_point_covers_the_whole_read(
    transcript: Option<&crate::state::relay::ThreadTranscript>,
    read: &[crate::provider::ProviderTranscriptEntry],
    read_is_complete: bool,
    requested: &str,
) -> bool {
    // Step 3 concludes "the last entry IS the requested row's counterpart" from "no
    // other entry can be it". That holds only if the counterpart is in the read at
    // all: drop it, and the last entry is some row AFTER the fork point, resolving to
    // nothing for the very same reason and passing the very same checks. No
    // arrangement of ids distinguishes the two — only the reader knows it dropped
    // something, so an admitted gap refuses here.
    if !read_is_complete {
        return false;
    }
    let Some(transcript) = transcript else {
        return false;
    };
    // Addressed in the ROW namespace: `requested` is the key the client holds, which
    // a collision may have minted away from the provider's spelling for it.
    let Some(requested_index) = transcript.index_of_row(requested) else {
        return false;
    };
    if !transcript.rows()[requested_index + 1..]
        .iter()
        .all(|row| row.withdrawn)
    {
        return false;
    }
    // An empty read demonstrates nothing, so it cannot demonstrate a tip either.
    let Some((last, earlier)) = read.split_last() else {
        return false;
    };
    if read_entry_row_index(transcript, last).is_some() {
        return false;
    }
    earlier.iter().all(|entry| {
        read_entry_row_index(transcript, entry).is_some_and(|index| index < requested_index)
    })
}

/// The runtime row a READ entry names, through whichever typed identity it carries.
///
/// Never the entry's own spelling: a read entry is named in the provider's namespace
/// or the adapter's, and matching one of those against row keys is what lands a
/// provider item on an unrelated relay row that merely shares a string.
fn read_entry_row_index(
    transcript: &crate::state::relay::ThreadTranscript,
    entry: &crate::provider::ProviderTranscriptEntry,
) -> Option<usize> {
    use crate::state::IdSpace;
    if let Some(provider_item_id) = entry.provider_item_id.as_deref() {
        return transcript.resolve_index_in(IdSpace::Provider, provider_item_id);
    }
    let relay_item_id = entry.relay_item_id.as_deref()?;
    transcript.resolve_index_in(IdSpace::Relay, relay_item_id)
}

/// Resolve a fork point the CLIENT named, to a position in the read.
///
/// The client can only send back the row id it rendered. Two sources can say what
/// that row is: the thread's runtime, which holds the row's typed identities, and
/// the read itself, whose entries carry their own. Matching is done through those
/// typed identities so a provider item and a synthesized row that share a spelling
/// never stand in for each other.
///
/// `Unlocatable` covers an unbound send reservation, a live-only provider name the
/// read renumbers, and a read where the requested spelling is ambiguous and guessing
/// would cut the wrong way. What the caller does about it is `fork_session`'s
/// decision, not this function's.
fn resolve_fork_point(
    transcript: Option<&crate::state::relay::ThreadTranscript>,
    read: &[crate::provider::ProviderTranscriptEntry],
    requested: &str,
) -> ForkPointResolution {
    // The runtime is authoritative when it holds the row: it is where a locally
    // created send learns the provider's name for it, and where a synthesized row
    // keeps its source name after `row_id` was minted away from it.
    if let Some(transcript) = transcript {
        if transcript.get_row(requested).is_some() {
            if let Some(provider_item_id) = transcript.provider_item_id(requested) {
                return match read
                    .iter()
                    .position(|entry| entry.provider_item_id.as_deref() == Some(provider_item_id))
                {
                    Some(index) => ForkPointResolution::Provider {
                        index,
                        provider_item_id: provider_item_id.to_string(),
                    },
                    // The provider named this row on a channel its own read does not
                    // reproduce — Codex's live `msg_*` against `thread/read`'s
                    // positional `item-N`. Nothing here can bridge the two.
                    None => ForkPointResolution::Unlocatable,
                };
            }
            if let Some(relay_item_id) = transcript.relay_item_id(requested) {
                return match read
                    .iter()
                    .position(|entry| entry.relay_item_id.as_deref() == Some(relay_item_id))
                {
                    Some(index) => ForkPointResolution::RelayOnly { index },
                    None => ForkPointResolution::Unlocatable,
                };
            }
            // A row the relay owns outright: no source name, so no read can carry it.
            return ForkPointResolution::Unlocatable;
        }
    }
    // No runtime row. The requested id can only have come from an earlier
    // materialization of this read, so match its own key — but refuse when more
    // than one entry answers to it, since nothing here says which was meant.
    let mut matches = read
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.view.item_id.as_deref() == Some(requested));
    let Some((index, entry)) = matches.next() else {
        return ForkPointResolution::Unlocatable;
    };
    if matches.next().is_some() {
        return ForkPointResolution::Unlocatable;
    }
    match entry.provider_item_id.clone() {
        Some(provider_item_id) => ForkPointResolution::Provider {
            index,
            provider_item_id,
        },
        None => ForkPointResolution::RelayOnly { index },
    }
}

/// The entries a branch inherits: everything up to and INCLUDING the fork point.
///
/// Indexed, never re-matched by id — a read may contain two entries spelling their
/// ids the same way, and picking the first would cut the branch somewhere the user
/// did not choose.
fn forked_entries(
    views: &[TranscriptEntryView],
    point: Option<&ResolvedForkPoint>,
) -> Result<Vec<TranscriptEntryView>, String> {
    match point {
        Some(point) => views
            .get(..=point.index)
            .map(<[TranscriptEntryView]>::to_vec)
            .ok_or_else(|| "fork point fell outside the source transcript".to_string()),
        None => Ok(views.to_vec()),
    }
}

/// The id a NATIVE fork is described with.
///
/// `None` for a point the provider cannot name — the branch is replayed instead —
/// and `None` for a point that IS the final entry, which drops nothing and so names
/// the same branch as forking the whole thread. Deliberately exact: if ANY entry
/// follows the point, including tool calls whose results are real context, the point
/// stays explicit rather than widening to the whole thread.
fn native_fork_point_id(total_entries: usize, point: Option<&ResolvedForkPoint>) -> Option<String> {
    let point = point?;
    if point.index + 1 == total_entries {
        return None;
    }
    point.provider_item_id.clone()
}

fn render_fork_replay_context(
    source_provider: &str,
    target_provider: &str,
    source: &ThreadSyncData,
    omitted_summary_entries: usize,
    summary_lines: &[String],
    omitted_tail_entries: usize,
    tail_blocks: &[String],
) -> String {
    let mut prompt = String::new();
    let target = crate::provider::provider_display_name(target_provider);
    prompt.push_str(&format!(
        "You are {target}, starting from a forked agent session.\n"
    ));
    prompt.push_str("Use the preserved context below as authoritative handoff context, then execute the task for this fork.\n\n");
    prompt.push_str("Fork metadata:\n");
    prompt.push_str(&format!("- Source provider: {source_provider}\n"));
    prompt.push_str(&format!("- Target provider: {target_provider}\n"));
    prompt.push_str(&format!("- Source thread id: {}\n", source.thread.id));
    prompt.push_str(&format!("- Workspace: {}\n", source.thread.cwd));
    prompt.push_str("\nStructured summary of earlier transcript:\n");
    if omitted_summary_entries > 0 {
        prompt.push_str(&format!(
            "- {omitted_summary_entries} earlier entries are compacted or omitted to fit the target context.\n"
        ));
    }
    if summary_lines.is_empty() {
        prompt.push_str("- No earlier entries before the recent tail.\n");
    } else {
        for line in summary_lines {
            prompt.push_str("- ");
            prompt.push_str(line);
            prompt.push('\n');
        }
    }
    prompt.push_str("\nRecent raw transcript tail:\n");
    if omitted_tail_entries > 0 {
        prompt.push_str(&format!(
            "({omitted_tail_entries} older tail entries dropped to fit the target context.)\n"
        ));
    }
    if tail_blocks.is_empty() {
        prompt.push_str("(No prior transcript entries.)\n");
    } else {
        for block in tail_blocks {
            prompt.push_str(block);
            prompt.push('\n');
        }
    }
    prompt
}

fn render_task_section(user_prompt: &str) -> String {
    let header = "\nTask for this fork:\n";
    let footer = "\n";
    let max_prompt_bytes = MAX_FORK_REPLAY_PROMPT_CHARS.saturating_sub(header.len() + footer.len());
    let task = trim_to_char_boundary(user_prompt.to_string(), max_prompt_bytes);
    format!("{header}{task}{footer}")
}

fn fit_context_with_task(context: String, task_section: String) -> String {
    let context_budget = MAX_FORK_REPLAY_PROMPT_CHARS.saturating_sub(task_section.len());
    format!(
        "{}{}",
        trim_to_char_boundary(context, context_budget),
        task_section
    )
}

fn compact_entry_line(entry: &TranscriptEntryView) -> String {
    let label = entry_label(entry);
    let body = entry_summary_text(entry);
    format!(
        "{label}: {}",
        truncate_chars(&body, MAX_SUMMARY_ENTRY_CHARS)
    )
}

fn raw_entry_block(entry: &TranscriptEntryView) -> String {
    let label = entry_label(entry);
    let mut block = format!("[{label}]");
    if let Some(turn_id) = entry.turn_id.as_deref() {
        block.push_str(&format!(" turn={turn_id}"));
    }
    if !entry.status.is_empty() {
        block.push_str(&format!(" status={}", entry.status));
    }
    block.push('\n');
    block.push_str(&truncate_chars(
        &entry_summary_text(entry),
        MAX_RAW_ENTRY_CHARS,
    ));
    block.push('\n');
    block
}

fn entry_label(entry: &TranscriptEntryView) -> &'static str {
    match entry.kind {
        TranscriptEntryKind::UserText => "user",
        TranscriptEntryKind::AgentText => "assistant",
        TranscriptEntryKind::ToolCall => "tool",
        TranscriptEntryKind::Command => "command",
        TranscriptEntryKind::Reasoning => "reasoning",
        TranscriptEntryKind::Error => "error",
    }
}

fn entry_summary_text(entry: &TranscriptEntryView) -> String {
    // A command row's text is command plus output; its tool only names the command.
    let tool = entry
        .tool
        .as_ref()
        .filter(|_| entry.kind != TranscriptEntryKind::Command);
    if let Some(tool) = tool {
        let mut parts = Vec::new();
        if !tool.title.is_empty() {
            parts.push(format!(
                "title={}",
                truncate_chars(&tool.title, MAX_TOOL_FIELD_CHARS)
            ));
        }
        if !tool.name.is_empty() {
            parts.push(format!("name={}", tool.name));
        }
        if let Some(command) = tool.command.as_ref().filter(|value| !value.is_empty()) {
            parts.push(format!(
                "command={}",
                truncate_chars(command, MAX_TOOL_FIELD_CHARS)
            ));
        }
        if let Some(path) = tool.path.as_ref().filter(|value| !value.is_empty()) {
            parts.push(format!("path={path}"));
        }
        if let Some(result) = tool
            .result_preview
            .as_ref()
            .filter(|value| !value.is_empty())
        {
            parts.push(format!(
                "result={}",
                truncate_chars(result, MAX_TOOL_FIELD_CHARS)
            ));
        }
        if !tool.file_changes.is_empty() {
            let paths = tool
                .file_changes
                .iter()
                .take(8)
                .map(|change| format!("{} {}", change.change_type, change.path))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("file_changes={paths}"));
        }
        if !parts.is_empty() {
            return parts.join("; ");
        }
    }

    entry
        .text
        .as_ref()
        .filter(|text| !text.is_empty())
        .cloned()
        .unwrap_or_else(|| "(no text)".to_string())
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut out = value
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    out.push_str("...");
    out
}

fn trim_to_char_boundary(value: String, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value;
    }
    if max_bytes == 0 {
        return String::new();
    }
    if max_bytes <= "...".len() {
        return ".".repeat(max_bytes);
    }
    let mut end = max_bytes.saturating_sub("...".len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &value[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source_with_transcript(transcript: Vec<TranscriptEntryView>) -> ThreadSyncData {
        ThreadSyncData {
            transcript_complete: true,
            thread: crate::protocol::ThreadSummaryView {
                workspace_trusted: false,
                id: "source-thread".to_string(),
                name: Some("Source".to_string()),
                preview: String::new(),
                cwd: "/tmp/project".to_string(),
                updated_at: 1,
                source: "local".to_string(),
                status: "idle".to_string(),
                model_provider: "openai".to_string(),
                provider: "codex".to_string(),
                forked_from: None,
                renamed: false,
                flagged: false,
                terminal: false,
            },
            status: "idle".to_string(),
            active_flags: Vec::new(),
            transcript: crate::provider::ProviderTranscriptEntry::all_provider_named(transcript),
        }
    }

    // A command row names its command in `tool`, but what it printed lives in
    // `text`; a replayed context without the output loses why the next step happened.
    #[test]
    fn a_command_summary_keeps_what_the_command_printed() {
        let entry = TranscriptEntryView {
            row_id: None,
            order_seq: None,
            withdrawn: false,
            item_id: Some("cmd-1".to_string()),
            kind: TranscriptEntryKind::Command,
            text: Some("npm test\n1 failing: expected 2".to_string()),
            status: "failed".to_string(),
            turn_id: None,
            tool: Some(crate::protocol::ToolCallView {
                item_type: "commandExecution".to_string(),
                name: "Shell".to_string(),
                title: "Shell".to_string(),
                kind: None,
                detail: None,
                query: None,
                path: None,
                url: None,
                command: Some("npm test".to_string()),
                input_preview: None,
                result_preview: None,
                diff: None,
                file_changes: Vec::new(),
                apply_state: None,
                file_changes_omitted: false,
                can_apply: None,
            }),
            content_state: crate::protocol::TranscriptContentState::Full,
            injection: None,
        };
        assert!(entry_summary_text(&entry).contains("1 failing: expected 2"));
    }

    #[test]
    fn replay_prompt_trims_context_before_the_fork_task() {
        let transcript = (0..80)
            .map(|index| TranscriptEntryView {
                row_id: None,
                order_seq: None,
                withdrawn: false,
                item_id: Some(format!("item-{index}")),
                kind: TranscriptEntryKind::AgentText,
                text: Some("context ".repeat(800)),
                status: "completed".to_string(),
                turn_id: Some(format!("turn-{index}")),
                tool: None,
                content_state: crate::protocol::TranscriptContentState::Full,
                injection: None,
            })
            .collect();
        let source = source_with_transcript(transcript);
        let (prompt, _) = build_fork_replay_prompt(
            "codex",
            "claude_code",
            &source,
            "preserve this exact fork task",
        );

        assert!(prompt.len() <= MAX_FORK_REPLAY_PROMPT_CHARS);
        assert!(prompt.contains("Task for this fork:\npreserve this exact fork task"));
    }

    // "Target provider: codex" in a metadata list does not tell Codex that a task
    // naming Codex means itself.
    #[test]
    fn replay_prompt_tells_the_fork_which_agent_it_is() {
        let source = source_with_transcript(vec![agent_entry("a", "earlier work")]);
        let (prompt, _) =
            build_fork_replay_prompt("claude_code", "codex", &source, "let codex carry on");
        let target = crate::provider::provider_display_name("codex");
        assert!(prompt.contains(&format!("You are {target}")), "{prompt}");
    }

    fn agent_entry(item_id: &str, text: &str) -> TranscriptEntryView {
        TranscriptEntryView {
            row_id: None,
            order_seq: None,
            withdrawn: false,
            item_id: Some(item_id.to_string()),
            kind: TranscriptEntryKind::AgentText,
            text: Some(text.to_string()),
            status: "completed".to_string(),
            turn_id: Some(format!("turn-{item_id}")),
            tool: None,
            content_state: crate::protocol::TranscriptContentState::Full,
            injection: None,
        }
    }

    fn point(index: usize, provider_item_id: Option<&str>) -> ResolvedForkPoint {
        ResolvedForkPoint {
            index,
            provider_item_id: provider_item_id.map(str::to_string),
        }
    }

    // Forking from a message means the fork must not see anything the user had
    // not yet read at that point — otherwise "branch from here" silently
    // carries the future of the original thread into the branch.
    #[test]
    fn transcript_is_truncated_at_the_requested_fork_point() {
        let transcript = vec![
            agent_entry("a1", "EARLY-MARKER decided on approach A"),
            agent_entry("a2", "MIDDLE-MARKER implemented approach A"),
            agent_entry("a3", "LATE-MARKER reverted everything"),
        ];

        let truncated =
            forked_entries(&transcript, Some(&point(1, Some("a2")))).expect("fork point exists");

        assert_eq!(truncated.len(), 2);
        assert_eq!(truncated[1].item_id.as_deref(), Some("a2"));
    }

    // A fork point that IS the last entry drops nothing, so it is the same
    // branch as forking the whole thread. Normalizing it lets a tip-only native
    // fork (Codex `thread/fork`) stay native instead of falling back to a lossy
    // replay just because the client named the message it clicked.
    #[test]
    fn a_fork_point_at_the_final_entry_normalizes_to_a_whole_thread_fork() {
        assert_eq!(native_fork_point_id(2, Some(&point(1, Some("a2")))), None);
    }

    #[test]
    fn a_fork_point_with_entries_after_it_is_preserved() {
        assert_eq!(
            native_fork_point_id(2, Some(&point(0, Some("a1")))),
            Some("a1".to_string())
        );
    }

    // Trailing tool calls are real context. Forking at the last AGENT message
    // when tool entries follow it must NOT be treated as a whole-thread fork —
    // that would silently hand the branch results the user branched before.
    #[test]
    fn trailing_tool_entries_keep_the_fork_point_explicit() {
        // Two entries: the agent message at 0, a tool call after it.
        assert_eq!(
            native_fork_point_id(2, Some(&point(0, Some("a1")))),
            Some("a1".to_string())
        );
    }

    #[test]
    fn an_absent_fork_point_stays_absent() {
        assert_eq!(native_fork_point_id(1, None), None);
    }

    /// A point the provider cannot name is never described to it, wherever it sits.
    #[test]
    fn a_point_the_provider_cannot_name_is_never_sent_natively() {
        assert_eq!(native_fork_point_id(3, Some(&point(0, None))), None);
        assert_eq!(native_fork_point_id(3, Some(&point(2, None))), None);
    }

    #[test]
    fn no_fork_point_keeps_the_whole_transcript() {
        let transcript = vec![agent_entry("a1", "one"), agent_entry("a2", "two")];
        let kept = forked_entries(&transcript, None).expect("no fork point");
        assert_eq!(kept.len(), 2);
    }

    /// The card states how much of the source the branch got, so the counts must
    /// describe the message that was actually built.
    #[test]
    fn the_replay_counts_what_it_sent_whole_cut_short_and_left_out() {
        let entries = |count: usize, chars: usize| {
            (0..count)
                .map(|index| agent_entry(&format!("item-{index}"), &"y".repeat(chars)))
                .collect::<Vec<_>>()
        };

        let (_, fits) = build_fork_replay_prompt(
            "codex",
            "codex",
            &source_with_transcript(entries(40, 50)),
            "go",
        );
        assert_eq!(
            fits,
            ForkCarriedView {
                total: 40,
                full: RECENT_RAW_ENTRY_COUNT as u32,
                condensed: 40 - RECENT_RAW_ENTRY_COUNT as u32,
                dropped: 0,
            }
        );

        let (prompt, crowded) = build_fork_replay_prompt(
            "codex",
            "codex",
            &source_with_transcript(entries(300, MAX_SUMMARY_ENTRY_CHARS)),
            "go",
        );
        assert!(prompt.len() <= MAX_FORK_REPLAY_PROMPT_CHARS);
        assert!(crowded.dropped > 0, "{crowded:?}");
        assert_eq!(crowded.full, RECENT_RAW_ENTRY_COUNT as u32);
        assert_eq!(
            crowded.full + crowded.condensed + crowded.dropped,
            crowded.total
        );
        assert_eq!(
            prompt.matches("\n- assistant: ").count() as u32,
            crowded.condensed,
            "the condensed count is the lines in the message"
        );
    }

    #[test]
    fn the_branch_point_is_the_last_thing_said_not_a_tool_row() {
        let mut tool = agent_entry("tool-1", "Read src/auth.ts");
        tool.kind = TranscriptEntryKind::ToolCall;
        let mut asked = agent_entry("user-1", "why the logout?");
        asked.kind = TranscriptEntryKind::UserText;
        let long = format!("the race {}", "z".repeat(BRANCH_POINT_CHARS));

        let point = branch_point(&[asked.clone(), agent_entry("a-1", &long), tool.clone()])
            .expect("a message to quote");
        assert_eq!(point.speaker, "agent");
        assert!(point.text.starts_with("the race"));
        assert_eq!(
            point.text.chars().count(),
            BRANCH_POINT_CHARS + 1,
            "clipped with an ellipsis"
        );

        let point = branch_point(&[asked, tool.clone()]).expect("the question");
        assert_eq!(
            (point.speaker.as_str(), point.text.as_str()),
            ("user", "why the logout?")
        );
        assert_eq!(branch_point(&[tool]), None);
    }

    // The budget loop can only shrink the summarized head. When the raw tail
    // alone blows the budget the old code trimmed the END of the render, which
    // dropped the newest exchanges — exactly the context a fork needs most.
    #[test]
    fn oversized_tail_drops_oldest_entries_not_newest() {
        let transcript = (0..RECENT_RAW_ENTRY_COUNT)
            .map(|index| {
                agent_entry(
                    &format!("item-{index}"),
                    &format!("ENTRY{index} {}", "x".repeat(MAX_RAW_ENTRY_CHARS * 2)),
                )
            })
            .collect::<Vec<_>>();
        let source = source_with_transcript(transcript);

        let (prompt, carried) =
            build_fork_replay_prompt("codex", "codex", &source, "the fork task");

        assert!(prompt.len() <= MAX_FORK_REPLAY_PROMPT_CHARS);
        assert!(
            prompt.contains("Task for this fork:\nthe fork task"),
            "fork task must always survive"
        );
        let newest = format!("ENTRY{}", RECENT_RAW_ENTRY_COUNT - 1);
        assert!(
            prompt.contains(&newest),
            "newest entry {newest} must survive truncation: {}",
            &prompt[prompt.len().saturating_sub(400)..]
        );
        assert_eq!(carried.total, RECENT_RAW_ENTRY_COUNT as u32);
        assert_eq!(carried.condensed, 0);
        assert_eq!(carried.full + carried.dropped, carried.total);
    }
}

#[cfg(test)]
mod fork_point_resolution_tests {
    use super::*;
    use crate::protocol::TranscriptEntryKind;
    use crate::provider::ProviderTranscriptEntry;
    use crate::state::relay::{ThreadTranscript, TranscriptRecord};

    fn row(row_id: &str) -> TranscriptRecord {
        TranscriptRecord {
            row_id: row_id.to_string(),
            provider_item_id: None,
            relay_item_id: None,
            kind: TranscriptEntryKind::AgentText,
            text: Some(row_id.to_string()),
            status: "completed".to_string(),
            turn_id: Some("turn-1".to_string()),
            tool: None,
            order_seq: 0,
            withdrawn: false,
            last_live_upsert_revision: None,
            cut: false,
        }
    }

    /// Names the variant in a panic message; `cut()` would flatten two of them.
    fn describe(resolution: &ForkPointResolution) -> &'static str {
        match resolution {
            ForkPointResolution::Provider { .. } => "Provider",
            ForkPointResolution::RelayOnly { .. } => "RelayOnly",
            ForkPointResolution::Unlocatable => "Unlocatable",
        }
    }

    fn view(item_id: &str) -> TranscriptEntryView {
        TranscriptEntryView {
            row_id: None,
            order_seq: None,
            withdrawn: false,
            item_id: Some(item_id.to_string()),
            kind: TranscriptEntryKind::AgentText,
            text: Some(item_id.to_string()),
            status: "completed".to_string(),
            turn_id: Some("turn-1".to_string()),
            tool: None,
            content_state: crate::protocol::TranscriptContentState::Full,
            injection: None,
        }
    }

    /// A read holding a provider item `x` AND a synthesized row `x`. Each published
    /// row must resolve to ITS OWN entry — matching the spelling would pick
    /// whichever came first.
    #[test]
    fn same_spelling_provider_and_synthetic_rows_resolve_to_their_own_entries() {
        // Synthetic first, so a spelling match would always find the wrong one for
        // the provider row.
        let read = vec![
            ProviderTranscriptEntry::relay_named(view("x")),
            ProviderTranscriptEntry::provider_named(view("x")),
            ProviderTranscriptEntry::provider_named(view("tail")),
        ];
        let mut store = ThreadTranscript::new();
        let synthetic = store.push(TranscriptRecord {
            relay_item_id: Some("x".to_string()),
            ..row("x")
        });
        let provider_row = store.push(TranscriptRecord {
            provider_item_id: Some("x".to_string()),
            ..row("x")
        });
        assert_ne!(synthetic, provider_row, "the second had to mint");

        match resolve_fork_point(Some(&store), &read, &provider_row) {
            ForkPointResolution::Provider {
                index,
                provider_item_id,
            } => {
                assert_eq!(index, 1, "the PROVIDER entry, not the synthetic one");
                assert_eq!(provider_item_id, "x");
            }
            other => panic!("expected Provider, got {}", describe(&other)),
        }

        // RelayOnly, not Provider: a synthesized row is never described to the
        // provider. The two used to differ only by an inner `Option` being `None`.
        match resolve_fork_point(Some(&store), &read, &synthetic) {
            ForkPointResolution::RelayOnly { index } => {
                assert_eq!(index, 0, "the SYNTHETIC entry")
            }
            other => panic!("expected RelayOnly, got {}", describe(&other)),
        }
    }

    /// The tip condition must be decided by position too. With the colliding
    /// spellings reversed, the provider row is the tip and the synthetic one is not.
    #[test]
    fn the_tip_test_uses_position_so_a_shared_spelling_cannot_widen_the_fork() {
        let read = vec![
            ProviderTranscriptEntry::relay_named(view("x")),
            ProviderTranscriptEntry::provider_named(view("x")),
        ];
        let mut store = ThreadTranscript::new();
        let synthetic = store.push(TranscriptRecord {
            relay_item_id: Some("x".to_string()),
            ..row("x")
        });
        let provider_row = store.push(TranscriptRecord {
            provider_item_id: Some("x".to_string()),
            ..row("x")
        });

        let at_tip = resolve_fork_point(Some(&store), &read, &provider_row)
            .cut()
            .expect("locatable");
        assert_eq!(
            native_fork_point_id(read.len(), Some(&at_tip)),
            None,
            "the provider row IS the tip, so it forks the whole thread natively"
        );

        let before_tip = resolve_fork_point(Some(&store), &read, &synthetic)
            .cut()
            .expect("locatable");
        assert_eq!(
            forked_entries(
                &read.iter().map(|e| e.view.clone()).collect::<Vec<_>>(),
                Some(&before_tip)
            )
            .expect("in range")
            .len(),
            1,
            "the synthetic row is NOT the tip and must cut the entry after it"
        );
    }

    /// A locally-created send resolves through the provider name it was later given.
    #[test]
    fn a_bound_send_resolves_to_the_provider_entry_it_names() {
        let read = vec![
            ProviderTranscriptEntry::provider_named(view("codex-item-1")),
            ProviderTranscriptEntry::provider_named(view("codex-item-2")),
        ];
        let mut store = ThreadTranscript::new();
        let row_id = store.push(row("codex:user-reserve:gen-1:t:1"));
        store.bind_provider_item_id(&row_id, "codex-item-1");

        match resolve_fork_point(Some(&store), &read, &row_id) {
            ForkPointResolution::Provider {
                index,
                provider_item_id,
            } => {
                assert_eq!(index, 0);
                assert_eq!(provider_item_id, "codex-item-1");
            }
            other => panic!("expected Provider, got {}", describe(&other)),
        }
    }

    /// A row the relay owns outright has no source name, so no read can carry it.
    #[test]
    fn an_unacknowledged_reservation_is_unlocatable() {
        let read = vec![ProviderTranscriptEntry::provider_named(view(
            "codex-item-1",
        ))];
        let mut store = ThreadTranscript::new();
        let row_id = store.push(row("codex:user-reserve:gen-1:t:1"));

        assert_eq!(
            describe(&resolve_fork_point(Some(&store), &read, &row_id)),
            "Unlocatable"
        );
        assert_eq!(
            describe(&resolve_fork_point(None, &read, "never-heard-of-it")),
            "Unlocatable"
        );
    }

    /// A runtime whose rows all account for the read, except the renamed tip.
    /// `[item-1, <requested>]` against a read of `[item-1, item-2]`.
    fn live_tip_store(requested_spelling: &str) -> (ThreadTranscript, String) {
        let mut store = ThreadTranscript::new();
        store.push(TranscriptRecord {
            provider_item_id: Some("item-1".to_string()),
            ..row("item-1")
        });
        let tip = store.push(TranscriptRecord {
            provider_item_id: Some(requested_spelling.to_string()),
            ..row(requested_spelling)
        });
        (store, tip)
    }

    /// The safe case, and WHY it is provable rather than assumed: `item-1` is the only
    /// read entry before the last, it resolves to a runtime row before the requested
    /// one, and the last entry resolves to nothing — so `item-2` is the only candidate
    /// for the requested row's counterpart and nothing sits after it. Taking the whole
    /// read is therefore the same branch as cutting at the requested row.
    #[test]
    fn a_read_bounded_entirely_by_the_runtime_proves_the_widening() {
        let (store, tip) = live_tip_store("msg_live");
        let read = vec![
            ProviderTranscriptEntry::provider_named(view("item-1")),
            ProviderTranscriptEntry::provider_named(view("item-2")),
        ];

        assert!(unlocatable_point_covers_the_whole_read(
            Some(&store),
            &read,
            true,
            &tip
        ));
    }

    /// THE REGRESSION, at unit scale: one more read entry nothing can place. The
    /// runtime still says the requested row is its tip, and that is exactly why the
    /// runtime cannot be asked alone.
    #[test]
    fn a_read_holding_an_entry_the_runtime_never_saw_refuses_to_widen() {
        let (store, tip) = live_tip_store("msg_live");
        let read = vec![
            ProviderTranscriptEntry::provider_named(view("item-1")),
            ProviderTranscriptEntry::provider_named(view("item-2")),
            ProviderTranscriptEntry::provider_named(view("item-3")),
        ];

        assert!(
            !unlocatable_point_covers_the_whole_read(Some(&store), &read, true, &tip),
            "`item-2` is now a non-last entry that resolves to nothing, so the read \
             is not bounded by the requested row and widening could leak `item-3`"
        );
    }

    /// A read that DROPPED the requested row's counterpart, and the reason the
    /// completeness flag has to exist at all: the two cases are INDISTINGUISHABLE by
    /// id. `[item-1, item-3]` with `item-2` missing resolves exactly as the safe
    /// `[item-1, item-2]` does — one early entry that places, one last entry that does
    /// not — so every step of the proof passes and the branch is widened onto
    /// `item-3`, the content the user cut.
    ///
    /// Both halves are asserted on purpose. The first pins that the identity checks
    /// CANNOT catch this, so a future reader does not try to replace the flag with a
    /// cleverer comparison; the second pins that the reader's own admission is what
    /// refuses.
    #[test]
    fn a_read_that_dropped_a_row_refuses_to_widen() {
        let (store, tip) = live_tip_store("msg_live");
        let read = vec![
            ProviderTranscriptEntry::provider_named(view("item-1")),
            ProviderTranscriptEntry::provider_named(view("item-3")),
        ];

        assert!(
            unlocatable_point_covers_the_whole_read(Some(&store), &read, true, &tip),
            "a gapped read is identical to a tip read under every identity check, \
             which is why completeness cannot be inferred here"
        );
        assert!(
            !unlocatable_point_covers_the_whole_read(Some(&store), &read, false, &tip),
            "and a read that admits the gap must refuse, or widening leaks `item-3` \
             into the branch"
        );
    }

    /// A read that describes ONE row twice — a tool's request and its result share a
    /// provider id — must still prove. Both copies resolve to the same early row, and
    /// both belong to the branch, so nothing about the count matters.
    #[test]
    fn a_read_that_describes_one_row_twice_still_proves_the_widening() {
        let (store, tip) = live_tip_store("msg_live");
        let read = vec![
            ProviderTranscriptEntry::provider_named(view("item-1")),
            ProviderTranscriptEntry::provider_named(view("item-1")),
            ProviderTranscriptEntry::provider_named(view("item-2")),
        ];

        assert!(unlocatable_point_covers_the_whole_read(
            Some(&store),
            &read,
            true,
            &tip
        ));
    }

    /// The last read entry resolving to a runtime row means it is somebody else's row,
    /// not the requested one's renamed counterpart — the requested row would not be
    /// `Unlocatable` if the read could name it.
    #[test]
    fn a_read_whose_last_entry_the_runtime_can_place_refuses_to_widen() {
        let (store, tip) = live_tip_store("msg_live");
        let read = vec![ProviderTranscriptEntry::provider_named(view("item-1"))];

        assert!(!unlocatable_point_covers_the_whole_read(
            Some(&store),
            &read,
            true,
            &tip
        ));
        assert!(
            !unlocatable_point_covers_the_whole_read(Some(&store), &[], true, &tip),
            "and an empty read demonstrates nothing at all"
        );
    }

    /// The runtime side is addressed in the ROW namespace, and the fixtures make that
    /// observable: the tip row's `row_id` is `msg_live#row1` while its provider name
    /// is `msg_live`. Asking by the provider spelling finds the unrelated row that
    /// owns it, which would pass if the two were equal.
    #[test]
    fn the_runtime_side_is_addressed_by_row_key_not_by_provider_name() {
        let mut store = ThreadTranscript::new();
        // Takes the spelling `msg_live` in the row namespace, so the row below mints.
        let decoy = store.push(TranscriptRecord {
            relay_item_id: Some("decoy".to_string()),
            ..row("msg_live")
        });
        let tip = store.push(TranscriptRecord {
            provider_item_id: Some("msg_live".to_string()),
            ..row("msg_live")
        });
        assert_ne!(tip, "msg_live", "the tip row had to mint its key");
        // The decoy is the only row before the tip, and no read entry names it, so
        // the read's single unplaceable entry is bounded by the tip alone.
        let read = vec![ProviderTranscriptEntry::provider_named(view("item-2"))];

        assert!(
            !unlocatable_point_covers_the_whole_read(Some(&store), &read, true, &decoy),
            "the decoy is not the tip, and it is what the provider's spelling names"
        );
        assert!(
            !unlocatable_point_covers_the_whole_read(Some(&store), &read, true, "msg_live"),
            "the PROVIDER name must not answer the row-namespace question"
        );
        assert!(
            !unlocatable_point_covers_the_whole_read(None, &read, true, &tip),
            "no runtime, no answer"
        );
    }

    /// A withdrawn row is never rendered, so it is not a row a branch drops. Counting
    /// it would refuse a fork at the last message the user can actually see.
    #[test]
    fn a_trailing_withdrawn_row_does_not_move_the_tip() {
        let (mut store, tip) = live_tip_store("msg_live");
        store.push(TranscriptRecord {
            withdrawn: true,
            ..row("rejected-send")
        });
        let read = vec![
            ProviderTranscriptEntry::provider_named(view("item-1")),
            ProviderTranscriptEntry::provider_named(view("item-2")),
        ];

        assert!(unlocatable_point_covers_the_whole_read(
            Some(&store),
            &read,
            true,
            &tip
        ));

        store.push(TranscriptRecord {
            provider_item_id: Some("msg_later".to_string()),
            ..row("msg_later")
        });
        assert!(
            !unlocatable_point_covers_the_whole_read(Some(&store), &read, true, &tip),
            "a VISIBLE row after it does move the tip"
        );
    }

    /// With no runtime to consult, a spelling that names two entries is ambiguous.
    /// Guessing would cut the branch somewhere the user did not choose.
    #[test]
    fn an_ambiguous_spelling_with_no_runtime_is_refused() {
        let read = vec![
            ProviderTranscriptEntry::relay_named(view("x")),
            ProviderTranscriptEntry::provider_named(view("x")),
        ];
        assert_eq!(
            describe(&resolve_fork_point(None, &read, "x")),
            "Unlocatable"
        );

        let unique = vec![ProviderTranscriptEntry::provider_named(view("x"))];
        let resolved = resolve_fork_point(None, &unique, "x")
            .cut()
            .expect("unambiguous");
        assert_eq!(resolved.index, 0);
    }
}
