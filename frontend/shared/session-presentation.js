import { useSyncExternalStore } from "react";

import { hasFinePrimaryPointer } from "./pointer-class.js";

const modes = new Map();
const composerChoices = new Map();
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
