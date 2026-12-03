import { SessionPresentation, useTerminalMode } from "../shared/native-terminal.js";
import React, { useLayoutEffect, useRef } from "react";

import { ConversationEmptyState } from "../shared/conversation.js";
import { TranscriptPane } from "../shared/transcript-pane.js";
import { attachTranscriptHistoryLoader } from "../shared/transcript-history-loader.js";
import { stableTranscriptOptions } from "../shared/transcript-options-identity.js";
import { useLocalTranscriptScrollBookkeeping } from "./use-local-transcript-scroll-bookkeeping.js";
import { visibleTranscriptEntries } from "../shared/withdrawn-transcript.js";
import { t } from "../shared/i18n.js";

const h = React.createElement;
const NO_ENTRIES = [];

// Owns the six branches render-session.js's renderTranscript used to pick
// imperatively, the transcript history loader's attach/sync/detach lifecycle,
// and (via the hook) the transcript scroll bookkeeping.
export function LocalTranscriptPanel({
  activeThreadId,
  activeThreadLabel,
  terminalTransport = null,
  approval,
  buildTranscriptOptions,
  entries: rawEntries,
  getStandbyEmptyContent,
  hydrationLoading,
  onLoadOlderTranscript,
  readyCopy,
  requestedSessionLabel,
  resetEpoch,
  scrollElement,
  session,
  shortId,
  viewOnly,
  viewOnlyLoaded = false,
  viewOnlyLoadError = null,
  viewOnlyReviewView,
  viewedThreadLocked,
  viewedThreadWorkflowLocked,
  viewingConversation,
  viewingDifferentThread,
}) {
  // Filtered HERE, before the scroll bookkeeping below — a withdrawn row must
  // not anchor "latest user message" scrolling any more than it may render.
  const [terminalMode, waitForInitialReply] = useTerminalMode(activeThreadId, "local", session?.native_terminal_providers?.includes(session?.provider) === true, session?.active_turn_id);
  // The terminal shows the whole conversation, workflow briefs included, so nothing repeats under it.
  const entries = terminalMode ? NO_ENTRIES : visibleTranscriptEntries(rawEntries);
  const loaderRef = useRef(null);
  // Ref-latched so a changing onLoadOlderTranscript identity never forces the
  // attach effect (deps: [scrollElement]) to re-run and re-attach.
  const onLoadOlderTranscriptRef = useRef(onLoadOlderTranscript);
  onLoadOlderTranscriptRef.current = onLoadOlderTranscript;
  // Written only inside the entries branch below — building/caching
  // transcriptOptions must stay lazy, unlike RemoteTranscriptPanel's
  // unconditional build: no other branch reads it, so building it there is waste.
  const transcriptOptionsRef = useRef(null);

  // Effect 1 (attach): bound to scrollElement's lifetime, not the render
  // cycle — the sentinel it watches comes and goes with the branch below.
  useLayoutEffect(() => {
    if (!scrollElement) {
      return undefined;
    }
    const loader = attachTranscriptHistoryLoader({
      onLoad: () => onLoadOlderTranscriptRef.current?.(),
      scrollElement,
    });
    loaderRef.current = loader;
    return () => {
      loaderRef.current = null;
      loader.detach();
    };
  }, [scrollElement]);

  let content = null;

  if (!viewingConversation && viewedThreadLocked) {
    content = h(ConversationEmptyState, {
      badge: viewedThreadWorkflowLocked ? "Code Flow" : t("Review"),
      className: "thread-empty-ready",
      copy: viewedThreadWorkflowLocked
        ? t("Code Flow owns this conversation. Its progress and result show up in the Reviewer panel.")
        : t("Another agent is reviewing this conversation. Its progress and result show up in the Reviewer panel, and the review is posted back here when it finishes."),
      title: viewedThreadWorkflowLocked ? t("Code Flow in progress") : t("Review in progress"),
    });
  } else if (!viewingConversation && viewingDifferentThread) {
    content = h(ConversationEmptyState, {
      actions: [
        {
          attrs: { "data-go-console-home": "true" },
          label: t("Back to console"),
        },
      ],
      copy: t("This saved session is loading."),
      clampDetails: true,
      details: [t("Requested session: {name}", { name: requestedSessionLabel })],
      title: t("Loading session"),
    });
  } else if (!viewingConversation && activeThreadId) {
    content = h(ConversationEmptyState, {
      actions: [
        {
          attrs: { "data-open-thread-id": activeThreadId },
          label: t("Open live conversation"),
        },
      ],
      badge: t("Live"),
      className: "thread-empty-ready",
      copy: t("A live session is running, but the conversation stays behind its own session page so the local home does not default into chat."),
      clampDetails: true,
      details: [t("Current session: {name}", { name: activeThreadLabel })],
      title: t("Relay console home"),
    });
  } else if (!entries.length && viewOnly && viewOnlyLoadError) {
    content = h(ConversationEmptyState, {
      badge: viewOnlyReviewView ? t("Review") : t("Read-only"),
      className: "thread-empty-ready thread-empty-error",
      copy: viewOnlyLoadError,
      details: [t("Retrying automatically.")],
      title: t("Couldn't load this conversation"),
    });
  } else if (terminalMode && !entries.length && !approval) {
    // Chat rows live in the terminal, so an empty list here is normal, not "no messages".
    content = h(React.Fragment);
  } else if (!entries.length && viewOnly && viewOnlyLoaded) {
    content = h(ConversationEmptyState, {
      badge: viewOnlyReviewView ? t("Review") : t("Read-only"),
      className: "thread-empty-ready",
      copy: t("This session has no messages yet."),
      title: t("No messages yet"),
    });
  } else if (!entries.length && viewOnly) {
    // A view-only thread whose transcript hasn't loaded yet — calm placeholder
    // instead of the live "send the first prompt" ready-state. The review flavor
    // keeps its reviewer-panel wording; a plain saved thread must not be mislabeled
    // "Review in progress".
    content = h(ConversationEmptyState, {
      badge: viewOnlyReviewView ? t("Review") : t("Read-only"),
      className: "thread-empty-ready",
      copy: viewOnlyReviewView
        ? t("Loading this session's conversation. Another agent is reviewing it — its progress shows in the Reviewer panel.")
        : t("Loading this saved session's conversation…"),
      title: viewOnlyReviewView ? t("Review in progress") : t("Read-only view"),
    });
  }

  // Branches 1-4 above never touch scroll bookkeeping; the two below are the
  // only ones the hook runs for (see mode below).
  const inScrollBranch = content === null;
  const emptyReady = inScrollBranch && !entries.length && !approval;

  if (content === null && emptyReady) {
    content = h(TranscriptPane, {
      emptyContent: activeThreadId ? null : getStandbyEmptyContent(),
      readyState: activeThreadId
        ? {
            readyCopy,
            session,
            shortId,
          }
        : null,
    });
  } else if (content === null) {
    transcriptOptionsRef.current = stableTranscriptOptions(
      transcriptOptionsRef.current,
      buildTranscriptOptions({ activeThreadId, entries, session })
    );
    content = h(TranscriptPane, {
      approval,
      entries,
      hydrationLoading,
      transcriptOptions: transcriptOptionsRef.current,
    });
  }

  // Effect 2 (scroll): the hook owns both halves of the bookkeeping — its own
  // render-body capture plus a dep-less layout effect for the commit half.
  useLocalTranscriptScrollBookkeeping({
    activeThreadId,
    entries,
    mode: inScrollBranch && !terminalMode ? (emptyReady ? "empty-ready" : "entries") : null,
    resetEpoch,
    scrollElement,
    session,
  });

  // Effect 3 (sync): re-attach to whichever sentinel is live. The entries
  // branch is the only one with a sentinel, and branches can swap on any
  // commit, so this also runs unconditionally, after every commit. Not keyed by
  // live/read-only: a new session re-renders this thread read-only for a beat.
  const historyKey = [
    activeThreadId || "",
    session?.transcript_generation || "",
    resetEpoch ?? 0,
  ].join("|");
  useLayoutEffect(() => {
    loaderRef.current?.sync(historyKey);
  });

  return h(SessionPresentation, { threadId: viewingConversation ? activeThreadId : null, provider: session?.provider, nativeTerminalProviders: session?.native_terminal_providers,
    activeTurnId: session?.active_turn_id, waitForInitialReply, transport: terminalTransport, terminalMode }, content);
}
