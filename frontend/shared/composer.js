import React from "react";

import { CHEVRON_DOWN_SVG, SEND_SVG } from "../svg.js";
import {
  createComposerKeydownHandler,
  defaultEnterSubmits,
  defaultRemapHomeEnd,
} from "./composer-keys.js";
import { t } from "./i18n.js";
import { ModelPicker } from "./model-picker.js";
import { modelPickerProps } from "./model-picker-model.js";

const h = React.createElement;

// Build the model picker's option list, guaranteeing the current model stays
// visible even when it isn't in the catalog — an empty/stale catalog, or an id
// the catalog only exposes via an alias (e.g. the "default" entry while the
// session reports the concrete "claude-opus-4-8"). The backend is responsible
// for keeping session.model matchable; this is the UI-side safety net so the
// selection is never unrepresented.
// Build the model-picker option list. Hidden models (Codex marks internal /
// deprecated entries hidden) are always dropped, but the current selection is
// kept representable: with `allowForeign` (the composer) the real current entry
// is re-surfaced even if it's hidden/stale; without it (the launch dialog) a
// value that isn't in THIS provider's catalog is snapped to the provider default
// instead of leaking a foreign id (e.g. gpt-5.5 under Claude). Returns the
// filtered `options` plus the possibly-snapped `value`.
export function buildModelSelectOptions(
  models = [],
  currentModelValue = "",
  { allowForeign = true, fallbackModels = [] } = {}
) {
  // A session snapshot can briefly carry no catalogue while the provider is
  // reconnecting or a viewed-thread refresh is being rebuilt. Both surfaces
  // already hold the same provider's fetched catalogue; use it for that gap so
  // the selected row keeps its real display name instead of flashing the raw
  // wire id ("ChatGPT" -> "chatgpt", "Auto" -> "default[]", Claude's
  // friendly alias -> "default"). A non-empty session catalogue remains
  // authoritative because it also carries the live effort/default metadata.
  const primaryModels = Array.isArray(models) ? models : [];
  const fallbackCatalog = Array.isArray(fallbackModels) ? fallbackModels : [];
  const catalog = primaryModels.length ? primaryModels : fallbackCatalog;
  const options = catalog.filter((model) => !model.hidden);
  let value = currentModelValue;
  if (value && !options.some((model) => model.model === value)) {
    // An empty primary catalogue still means "not authoritative", even when
    // the fallback contains other models. Preserve an unknown viewed-thread
    // selection until its own catalogue arrives; snapping it to the cached
    // provider default would change the model merely by opening the thread.
    if (allowForeign || primaryModels.length === 0 || options.length === 0) {
      const current = catalog.find((model) => model.model === value);
      options.unshift(current || { display_name: value, model: value });
    } else {
      value = options.find((model) => model.is_default)?.model || options[0]?.model || value;
    }
  }
  return { options, value };
}

export function buildModelOptions(models = [], currentModelValue = "") {
  return buildModelSelectOptions(models, currentModelValue, { allowForeign: true }).options;
}

/** A thread's model control: its provider's catalogue, chosen in place. */
export function ComposerModelPicker({ id, models = [], onSelect = null, provider = "", value = "" }) {
  return h(ModelPicker, {
    ...modelPickerProps({
      providerModels: { [provider]: models },
      providers: [provider],
      selectedModel: value,
      selectedProvider: provider,
    }),
    className: "composer-model-picker",
    id,
    onSelect,
  });
}

/** Hides the message box while the session runs in its terminal; the buttons row stays. */
export function ComposerCollapseToggle({ collapsed, onChange }) {
  const label = collapsed ? t("Expand message box") : t("Collapse message box");
  return h(
    "button",
    {
      "aria-expanded": collapsed ? "false" : "true",
      "aria-label": label,
      className: "composer-collapse-toggle",
      title: label,
      type: "button",
      onClick: (event) => {
        const input = event.currentTarget.form?.querySelector("textarea");
        onChange(!collapsed);
        if (collapsed) input?.focus();
      },
    },
    h("span", {
      "aria-hidden": "true",
      className: "composer-collapse-icon",
      dangerouslySetInnerHTML: { __html: CHEVRON_DOWN_SVG },
    }),
    h("span", { className: "composer-collapse-label" }, label)
  );
}

export function ConversationComposer({
  actionsBeforeSend = null,
  attachmentArea = null,
  // The collapse toggle's place in the buttons row. Local fills it by id, like the error line.
  collapseSlotId = null,
  collapseToggle = null,
  // What Ask put above the box; the caller owns which thread's it is.
  quoteArea = null,
  composerDisabled = false,
  currentDraft,
  currentModelValue,
  enterSubmits,
  errorId = null,
  errorMessage = "",
  messageId = "remote-message-input",
  messagePlaceholder = "",
  modelId = "remote-message-model",
  // A surface that keeps the model outside React (local) mounts its own control here.
  modelPicker = null,
  models = [],
  onDraftChange = null,
  onModelChange = null,
  // A collapsed box is only visually hidden, so focusing it (a prefill, Tab) can open it.
  onFocus = null,
  // Paste belongs to the caller: it owns the files, the limits and the
  // conversion, and answers whether it took the clipboard. Returning nothing
  // lets an ordinary text paste through untouched.
  onPaste = null,
  onStop = null,
  remapHomeEnd,
  rows = 1,
  sendDisabled = false,
  sendButtonId = "remote-send-button",
  sendLabel = t("Send"),
  sendPending = false,
  // The "not sent" slot, same two ways in as the error line above it.
  heldId = null,
  heldMessage = "",
  textareaRef = null,
  stopButtonId = null,
  stopLabel = t("Stop"),
  stopPending = false,
  stopVisible = false,
}) {
  const inputDisabled = composerDisabled || sendPending;
  const submitDisabled = inputDisabled || sendDisabled;
  const stopDisabled = composerDisabled || stopPending;
  const textareaProps = {
    disabled: inputDisabled,
    id: messageId,
    placeholder: messagePlaceholder,
    // Handed the node itself, not looked up by id: a surface that unmounts and
    // remounts gets a NEW textarea, and anything holding the old one goes quietly
    // dead rather than erroring.
    ref: textareaRef || undefined,
    rows,
  };
  if (onPaste) {
    textareaProps.onPaste = onPaste;
  }
  if (onFocus) {
    textareaProps.onFocus = onFocus;
  }

  // Desktop: Enter sends, Shift+Enter is a newline. Apple platforms: remap
  // Home/End to move the caret to the logical-line start/end (native macOS
  // moves it nowhere useful). Both policies resolve to the environment default
  // unless the surface passes an explicit prop. See composer-keys.js.
  const submitOnEnter = typeof enterSubmits === "boolean" ? enterSubmits : defaultEnterSubmits();
  const remapCaretKeys = typeof remapHomeEnd === "boolean" ? remapHomeEnd : defaultRemapHomeEnd();
  textareaProps.onKeyDown = createComposerKeydownHandler({
    enterSubmits: submitOnEnter,
    remapHomeEnd: remapCaretKeys,
  });
  const modelOptions = buildModelOptions(models, currentModelValue);
  // A thread's catalogue is one provider's; each row names it.
  const modelProvider =
    modelOptions.find((model) => model.model === currentModelValue)?.provider
    || modelOptions.find((model) => model.provider)?.provider
    || "";

  if (currentDraft !== undefined) {
    textareaProps.value = currentDraft;
  }
  if (onDraftChange) {
    textareaProps.onChange = (event) => onDraftChange(event.target.value);
  }

  // Why a send failed belongs HERE, not only in the client log: the log is a
  // collapsible panel, so a relay refusal ("thread not found: …", "that thread
  // is busy with a turn", a path-scope rejection) read as "Send does nothing".
  // Two ways in, because the surfaces drive this component differently: remote
  // re-renders with `errorMessage`, while the local shell renders once and
  // fills the node by id — so with `errorId` the region is always in the DOM,
  // empty and hidden until something goes wrong.
  const errorRegion =
    errorId || errorMessage
      ? h(
          "p",
          {
            className: "composer-error",
            id: errorId || undefined,
            role: "alert",
            hidden: !errorMessage,
          },
          errorMessage || null
        )
      : null;

  // Nothing went wrong here and nothing was sent: a command the composer itself
  // stopped before the relay ever heard about it. Separate from the error line on
  // purpose — red is for what broke, and this is a draft still waiting on you. The
  // shape is meant to carry a genuinely queued message later, when there is a queue.
  const heldRegion =
    heldId || heldMessage
      ? h(
          "div",
          {
            className: "composer-held",
            id: heldId || undefined,
            role: "status",
            hidden: !heldMessage,
          },
          h("span", { className: "composer-held-label" }, t("Not sent")),
          h("span", { className: "composer-held-text" }, heldMessage || null)
        )
      : null;

  return h(
    "div",
    // Frozen while a command runs. The local surface decides this imperatively on the
    // form (render-session.js); this is the same state for the surface that does not.
    { className: `composer-inner${sendPending ? " is-frozen" : ""}` },
    errorRegion,
    heldRegion,
    quoteArea,
    attachmentArea,
    h("textarea", textareaProps),
    h(
      "div",
      { className: "composer-actions" },
      actionsBeforeSend,
      modelPicker
        ?? (modelOptions.length
          ? h(ComposerModelPicker, {
              id: modelId,
              models,
              onSelect: onModelChange ? (value) => onModelChange(value) : null,
              provider: modelProvider,
              value: currentModelValue || "",
            })
          : null),
      collapseSlotId || collapseToggle
        ? h("span", { className: "composer-collapse-slot", id: collapseSlotId || undefined }, collapseToggle)
        : null,
      h(
        "button",
        {
          className: "send-button",
          disabled: submitDisabled,
          hidden: stopVisible,
          id: sendButtonId,
          type: "submit",
        },
        sendPending
          ? t("Sending...")
          : [
              h("span", {
                key: "icon",
                className: "send-button-icon",
                "aria-hidden": "true",
                dangerouslySetInnerHTML: { __html: SEND_SVG },
              }),
              h("span", { key: "label", className: "send-button-label" }, sendLabel),
            ]
      ),
      stopButtonId || onStop
        ? h(
            "button",
            {
              className: stopPending ? "stop-button is-stopping" : "stop-button",
              disabled: stopDisabled,
              hidden: !stopVisible,
              id: stopButtonId || undefined,
              "aria-busy": stopPending ? "true" : undefined,
              onClick: onStop && !stopPending ? () => onStop() : undefined,
              type: "button",
            },
            stopPending ? t("Stopping...") : stopLabel
          )
        : null
    )
  );
}
