import React from "react";

import { t } from "./i18n.js";
import { SegmentedControl } from "./session-settings-panel.js";
import { GOAL_STATES_NEEDING_USER, ReviewerPanel } from "./reviewer-panel.js";
import { isTerminalReviewStatus } from "./review-state.js";
import { CODE_FLOW_ENABLED, isTerminalWorkflowStatus } from "./workflow-state.js";
import { isPendingModelRequest } from "./model-request-card.js";

const h = React.createElement;

function useStoreState(store) {
  return React.useSyncExternalStore(
    React.useCallback((listener) => store.subscribe(() => listener()), [store]),
    () => store.getState(),
    () => store.getState()
  );
}

const EMPTY_REVIEW = {
  reviewJobs: [],
  workflowRuns: [],
  reviewModel: {},
  workflowModel: {},
  canRequest: false,
  canStartWorkflow: false,
  blocked: false,
};

// Composes the existing "Changes" body (passed in as `changes`, since the rail
// and the mobile sheet render it differently) with a "Reviewer" tab. Tab state
// + review data live on the shared workspace-diff store, so the rail and the
// mobile sheet of one surface stay in sync. `reviewer` carries the injected
// action callbacks + transcript fetch; `panelId` namespaces the request modal so
// multiple mounts (rail + sheet) don't collide on a dialog id.
// `files` (local only): `{ strip, body, showing, onLeaveFile }` — open files as tabs after
// Changes / Agents. While one is showing, neither segment is selected.
export function RightPanelTabs({ store, changes, reviewer = {}, panelId = "review-panel", files = null }) {
  const state = useStoreState(store);
  const showingFile = Boolean(files?.showing);
  const review = state.review || EMPTY_REVIEW;
  const activeTab = state.activeTab === "reviewer" ? "reviewer" : "changes";
  const blocked = Boolean(review.blocked);

  const inProgress = (review.reviewJobs || []).filter(
    (job) => !isTerminalReviewStatus(job.status)
  ).length;
  // Hidden Code Flow must not badge the tab either — a dot on "Reviewer" that leads to a
  // panel showing no running anything is worse than no dot at all.
  const workflowInProgress = CODE_FLOW_ENABLED
    ? (review.workflowRuns || []).filter((run) => !isTerminalWorkflowStatus(run.status)).length
    : 0;
  // An agent brought in by this session counts the same as a review: this tab is
  // now "who else is working on this", and a reviewer is one of those.
  const asksInProgress = (review.asks || []).filter((ask) => ask.status === "working").length;
  // A goal being worked on belongs in the tab's dot too: it is the longest-lived
  // thing this panel shows.
  const goalWorking = review.goal?.status === "active" ? 1 : 0;
  // And a goal that has STOPPED for the user outranks it. Marking only the running
  // case left the relay waiting on an answer behind an idle-looking tab, which is
  // how a question sat unseen: the state needing them most was the one shown least.
  const goalNeedsUser = GOAL_STATES_NEEDING_USER.has(review.goal?.status);
  // An agent's flagship request starts nothing until the user answers it here.
  const modelRequestNeedsUser = (review.asks || []).some(isPendingModelRequest);

  // NEVER auto-switch the tab — the review must not yank the user's view around.
  // A running/blocked review only surfaces PASSIVELY here: the tab label gets a dot
  // or a warning ("Agents ⚠"), and the user switches when they want.
  // "Agents", not "Reviewer": a reviewer is just one of the agents this session
  // can bring in, and the panel now lists the others beside it.
  // Running uses the sidebar's working-session dot, so "busy" looks the same everywhere.
  const reviewerLabel = blocked || goalNeedsUser || modelRequestNeedsUser
    ? t("Agents ⚠")
    : inProgress > 0 || workflowInProgress > 0 || asksInProgress > 0 || goalWorking > 0
    ? h(
        "span",
        { className: "right-panel-tab-label" },
        t("Agents"),
        h("span", { className: "conversation-activity-dot", "aria-label": t("Working") })
      )
    : t("Agents");

  return h(
    "div",
    { className: "right-panel-tabs" },
    h(
      "div",
      { className: files ? "right-panel-tabs-header has-files" : "right-panel-tabs-header" },
      files
        ? // Beside file tabs these are tabs too, drawn the same way; they stay put while files scroll.
          h(
            "div",
            { id: `${panelId}-tabs`, className: "right-panel-fixed-tabs", role: "tablist" },
            ...[
              ["changes", t("Changes")],
              ["reviewer", reviewerLabel],
            ].map(([value, label]) => {
              const selected = !showingFile && activeTab === value;
              return h(
                "button",
                {
                  key: value,
                  type: "button",
                  role: "tab",
                  "aria-selected": selected ? "true" : "false",
                  className: selected ? "editor-tab right-panel-fixed-tab is-active" : "editor-tab right-panel-fixed-tab",
                  onClick: () => {
                    files.onLeaveFile?.();
                    store.setActiveTab?.(value);
                  },
                },
                h("span", { className: "editor-tab-label" }, label)
              );
            })
          )
        : h(SegmentedControl, {
            id: `${panelId}-tabs`,
            value: activeTab,
            onChange: (value) => store.setActiveTab?.(value),
            options: [
              { value: "changes", label: t("Changes") },
              { value: "reviewer", label: reviewerLabel },
            ],
          }),
      files ? files.strip : null
    ),
    showingFile
      ? files.body
      : activeTab === "reviewer"
      ? h(ReviewerPanel, {
          panelId,
          reviewJobs: review.reviewJobs || [],
          reviewedSession: review.reviewedSession || null,
          asks: review.asks || [],
          handovers: review.handovers || [],
          goal: review.goal || null,
          goalError: review.goalError || "",
          onDismissGoalError: reviewer.onDismissGoalError || null,
          onStopGoal: reviewer.onStopGoal || null,
          onResumeGoal: reviewer.onResumeGoal || null,
          onEditGoal: reviewer.onEditGoal || null,
          onReplyGoal: reviewer.onReplyGoal || null,
          onSendGoalOption: reviewer.onSendGoalOption || null,
          onOpenThread: reviewer.onOpenThread || null,
          workflowRuns: review.workflowRuns || [],
          reviewModel: review.reviewModel || {},
          workflowModel: review.workflowModel || {},
          reusableReviewers: review.reusableReviewers || [],
          reviewerThreads: review.reviewerThreads || [],
          parentThreadId: review.parentThreadId || null,
          // The working tree comes off the store, not the review slice: it is the SAME
          // resolved workspace the Changes tab is diffing, so the two tabs can never
          // disagree about which tree the panel is about.
          workspace: state.workspace || null,
          workspaceBusy: Boolean(state.workspacePinning),
          workspaceError: state.workspaceError || null,
          onPinWorkspace: (path) => store.pinWorkspace?.(path),
          onOpenWorkspace: (owner) => store.measureRoots?.(owner),
          onCloseWorkspace: (owner) => store.stopMeasuringRoots?.(owner),
          // Null on a paired device: granting is local-only, so the review dialog there
          // explains the ungranted tree instead of offering to fix it.
          onTrustWorkspace: store.canTrustWorkspace
            ? (path) => void store.trustWorkspace?.(path)
            : null,
          canRequest: Boolean(review.canRequest),
          canStartWorkflow: Boolean(review.canStartWorkflow),
          requesting: Boolean(review.requesting),
          onRequestReview: reviewer.onRequestReview,
          onStartWorkflow: reviewer.onStartWorkflow,
          onResolveReview: reviewer.onResolveReview,
          onResolveWorkflow: reviewer.onResolveWorkflow,
          onDeleteReview: reviewer.onDeleteReview,
          fetchReviewerTranscript: reviewer.fetchReviewerTranscript,
          fetchAskDetail: reviewer.fetchAskDetail,
          onDecideModelRequest: reviewer.onDecideModelRequest || null,
        })
      : changes
  );
}
