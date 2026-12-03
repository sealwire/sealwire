import { useSyncExternalStore } from "react";

import { hasFinePrimaryPointer } from "./pointer-class.js";

const modes = new Map();
const composerChoices = new Map();
const pendingChoices = new Map();
const waitingForInitialReply = new Set();
const listeners = new Set();

export function sessionTerminalMode(threadId, scope = "local") {
  return modes.get(`${scope}:${threadId}`) === true;
}

export function sessionTerminalWait(threadId, scope = "local") {
  return waitingForInitialReply.has(`${scope}:${threadId}`);
}

export function setSessionTerminalMode(threadId, enabled, scope = "local", waitForInitialReply = false) {
  const key = `${scope}:${threadId}`;
  // Entering terminal mode starts collapsed again; the finished-reply refresh re-sets
  // the same mode and must not undo what the user just chose.
  if (sessionTerminalMode(threadId, scope) !== enabled) composerChoices.delete(key);
  modes.set(key, enabled);
  if (waitForInitialReply) waitingForInitialReply.add(key);
  else waitingForInitialReply.delete(key);
  for (const listener of listeners) listener();
}

/** The user's pick: shown at once, saved through `persist`, put back if saving fails. */
export async function chooseSessionTerminalMode(threadId, enabled, { scope = "local", persist, waitForInitialReply = false } = {}) {
  const key = `${scope}:${threadId}`;
  const previous = sessionTerminalMode(threadId, scope);
  pendingChoices.set(key, enabled);
  setSessionTerminalMode(threadId, enabled, scope, waitForInitialReply);
  try {
    await persist(threadId, enabled);
  } catch (error) {
    if (pendingChoices.get(key) === enabled) {
      pendingChoices.delete(key);
      setSessionTerminalMode(threadId, previous, scope);
    }
    throw error;
  }
}

// The relay's saved views, read off its session list. A pick still being saved waits
// for a list that shows it, so a list fetched before the save cannot flip it back.
export function syncSessionTerminalModes(threads, scope = "local") {
  let changed = false;
  for (const thread of threads || []) {
    if (!thread?.id) continue;
    const key = `${scope}:${thread.id}`;
    const saved = thread.terminal === true;
    if (pendingChoices.has(key)) {
      if (pendingChoices.get(key) !== saved) continue;
      pendingChoices.delete(key);
    }
    if (sessionTerminalMode(thread.id, scope) === saved) continue;
    composerChoices.delete(key);
    waitingForInitialReply.delete(key);
    modes.set(key, saved);
    changed = true;
  }
  if (changed) for (const listener of listeners) listener();
}

export function subscribeSessionPresentation(listener) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useSessionTerminalMode(threadId, scope = "local") {
  return useSyncExternalStore(subscribeSessionPresentation, () => sessionTerminalMode(threadId, scope), () => false);
}

// Only a terminal-mode session collapses its composer. A touch device keeps it open,
// because typing into the terminal there is much harder than into the box.
export function composerCollapsed(threadId, scope = "local", collapseByDefault = hasFinePrimaryPointer()) {
  if (!sessionTerminalMode(threadId, scope)) return false;
  return composerChoices.get(`${scope}:${threadId}`) ?? collapseByDefault;
}

export function setComposerCollapsed(threadId, collapsed, scope = "local") {
  composerChoices.set(`${scope}:${threadId}`, collapsed);
  for (const listener of listeners) listener();
}

export function useComposerCollapsed(threadId, scope = "local", capable = true) {
  const collapsed = useSyncExternalStore(subscribeSessionPresentation, () => composerCollapsed(threadId, scope), () => false);
  return capable && collapsed;
}

export function terminalLaunchSelection(provider, presentation = "conversation") {
  return {
    presentation,
    ...(presentation === "terminal" && provider === "claude_code"
      ? { approvalPolicy: "bypass", sandbox: "danger-full-access" }
      : {}),
  };
}
