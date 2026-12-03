// The Editor screen: a file panel on the left, one tab strip, the code, a status line.
//
// Everything it shows comes from the editor store; `host` carries the few things only
// app.js can do (navigate back, trust a folder). Both are created once, so the memo below
// keeps the relay's snapshot re-renders from reaching the tree and the code view.

import React from "react";
import { createStore } from "zustand/vanilla";
import { isTauri } from "@tauri-apps/api/core";

import { t } from "../../shared/i18n.js";
import { ContextMenu, MenuFilter, MenuHeading, MenuItem, MenuSeparator } from "../../shared/context-menu-react.js";
import { branchMenuModel } from "./branch-menu-model.js";
import { groupChanges } from "./changes-model.js";
import { CHEVRON_DOWN_SVG, CHEVRON_RIGHT_SVG } from "../../svg.js";
import { PinGlyph } from "../../shared/session-tab-strip.js";
import { providerLabel } from "../../shared/provider-labels.js";
import { providerMark } from "../../shared/provider-mark.js";
import { docKey } from "./editor-store.js";
import { baseName, dirName, svg, useStore } from "./editor-ui.js";
import { HistoryPanel, HistoryTab, HistoryView } from "./history-view.js";
import { NO_FILTERS } from "./history-store.js";
import { SwitchRefusal } from "./switch-refusal.js";

const h = React.createElement;
const { useEffect, useMemo, useRef, useState } = React;

const DISK_CHECK_MS = 3000;
// Git status for files that are not open (an agent working elsewhere in the tree).
const TREE_REFRESH_MS = 15000;

export { useStore };

/** A tab's label, with the folder added when two open files share a name. */
export function tabLabels(paths) {
  const counts = new Map();
  for (const path of paths) {
    const name = baseName(path);
    counts.set(name, (counts.get(name) || 0) + 1);
  }
  return paths.map((path) => {
    const name = baseName(path);
    const folder = baseName(dirName(path));
    return counts.get(name) > 1 && folder ? { name, folder } : { name, folder: "" };
  });
}

/** Which tabs a close action takes, given the tab it was opened on. Pinned ones stay. */
export function closeTargets(paths, path, action, pinned = []) {
  const index = paths.indexOf(path);
  const loose = (entry) => !pinned.includes(entry);
  if (action === "close") {
    return [path];
  }
  if (action === "others") {
    return paths.filter((entry) => entry !== path && loose(entry));
  }
  if (action === "right") {
    return index < 0 ? [] : paths.slice(index + 1).filter(loose);
  }
  return paths.filter(loose);
}

// The two reasons the relay gives for refusing a switch (editor_switch_blocker), in the UI's language.
function busyReason(reason) {
  if (reason === "a task team is working in this folder") {
    return t("A task team is working in this folder.");
  }
  if (reason === "an agent is working in this folder right now; switching would change files under it") {
    return t("An agent is working in this folder right now, and switching would change files under it.");
  }
  return reason;
}

function BranchRow({ row, acting, onSwitch, onNewWorktree, onOpen }) {
  return h(
    "div",
    { className: row.group ? "editor-branch-row is-in-group" : "editor-branch-row", "data-branch": row.name },
    h("span", { className: "editor-branch-name", title: row.name }, row.label || row.name),
    row.action === "current"
      ? h("span", { className: "editor-branch-note" }, t("Current"))
      : row.action === "open"
        ? h(
            React.Fragment,
            null,
            h("span", { className: "editor-branch-note", title: row.worktree }, t("in {name}", { name: baseName(row.worktree) })),
            h("button", { type: "button", className: "editor-branch-button", disabled: acting, onClick: onOpen }, t("Open"))
          )
        : h(
            React.Fragment,
            null,
            h(
              "button",
              {
                type: "button",
                className: "editor-branch-button",
                disabled: acting || Boolean(row.switchBlocked),
                title: row.switchBlocked ? busyReason(row.switchBlocked) : t("Check this branch out in this folder"),
                onClick: onSwitch,
              },
              t("Switch")
            ),
            h(
              "button",
              {
                type: "button",
                className: "editor-branch-button",
                disabled: acting,
                title: t("Check this branch out in a new folder; this one is left as it is"),
                onClick: onNewWorktree,
              },
              t("New worktree")
            )
          )
  );
}

/** A branch group's row: the shared prefix and how many branches it holds. */
function BranchGroupRow({ row, onToggle }) {
  return h(
    "button",
    {
      type: "button",
      className: "editor-branch-group",
      "aria-expanded": row.open,
      "data-group": row.prefix,
      onClick: onToggle,
    },
    svg(row.open ? CHEVRON_DOWN_SVG : CHEVRON_RIGHT_SVG, "editor-tree-chevron"),
    h("span", { className: "editor-branch-name" }, row.prefix),
    h("span", { className: "editor-branch-note" }, String(row.count))
  );
}

function LocationMenu({ store, anchor, buttonRef, onClose }) {
  const root = useStore(store, (state) => state.root);
  const branches = useStore(store, (state) => state.branches);
  const [query, setQuery] = useState("");
  const [showAll, setShowAll] = useState(false);
  const [showAllTrees, setShowAllTrees] = useState(false);
  const [openGroups, setOpenGroups] = useState([]);
  const [newName, setNewName] = useState("");
  useEffect(() => {
    void store.loadBranches();
  }, [store, root]);
  const data = branches.data;
  const model = branchMenuModel({ data, query, showAll, openGroups, root, showAllWorktrees: showAllTrees });
  const toggleGroup = (prefix) =>
    setOpenGroups((open) => (open.includes(prefix) ? open.filter((entry) => entry !== prefix) : [...open, prefix]));
  const acting = branches.acting === true;
  const finish = (ok) => {
    if (ok) {
      onClose();
    }
  };
  const switchTo = (choice) => void store.switchBranch({ ...choice, root }).then(finish);
  const newTree = (choice) => void store.addWorktree({ ...choice, root }).then((path) => finish(Boolean(path)));
  const openTree = (path) => {
    onClose();
    void store.setRoot(path);
  };
  const branchRow = (row, remote) =>
    row.kind === "group"
      ? h(BranchGroupRow, { key: `group:${row.prefix}`, row, onToggle: () => toggleGroup(row.prefix) })
      : h(BranchRow, {
          key: row.name,
          row,
          acting,
          onSwitch: () => switchTo({ branch: row.name, remote }),
          onNewWorktree: () => newTree({ branch: row.name, remote }),
          onOpen: () => openTree(row.worktree),
        });

  return h(
    ContextMenu,
    { anchor, ariaLabel: t("Worktrees and branches"), ignoreRef: buttonRef, onClose, className: "editor-location-menu" },
    h(MenuFilter, { value: query, onChange: setQuery, placeholder: t("Search worktrees and branches") }),
    branches.loading && !data ? h("div", { className: "editor-menu-note" }, t("Loading…")) : null,
    branches.error
      ? h(SwitchRefusal, {
          branches,
          onNewWorktree: () => branches.failed && newTree({ branch: branches.failed.branch, remote: branches.failed.remote }),
        })
      : null,
    h(MenuHeading, null, t("Worktrees")),
    ...model.worktrees.map((tree) =>
      h(MenuItem, {
        key: tree.path,
        checked: tree.path === root,
        title: tree.path,
        label: tree.branch && tree.branch !== tree.label ? `${tree.label} · ${tree.branch}` : tree.label,
        onSelect: () => openTree(tree.path),
      })
    ),
    model.hiddenWorktrees > 0
      ? h(
          "button",
          { type: "button", className: "editor-menu-more", onClick: () => setShowAllTrees(true) },
          t("Show {count} more worktrees", { count: model.hiddenWorktrees })
        )
      : null,
    data ? h(MenuHeading, null, t("Branches")) : null,
    data?.busy ? h("div", { className: "editor-menu-note is-warn" }, t("Switching is off here. {reason}", { reason: busyReason(data.busy) })) : null,
    ...model.local.map((row) => branchRow(row, false)),
    model.hidden > 0
      ? h(
          "button",
          { type: "button", className: "editor-menu-more", onClick: () => setShowAll(true) },
          t("Show {count} more", { count: model.hidden })
        )
      : null,
    model.remote.length ? h(MenuHeading, null, t("Remote branches")) : null,
    ...model.remote.map((row) => branchRow(row, true)),
    data
      ? h(
          "form",
          {
            className: "editor-new-branch",
            onSubmit: (event) => {
              event.preventDefault();
              if (newName.trim() && !data.busy) {
                switchTo({ branch: newName.trim(), create: true });
              }
            },
          },
          h("input", {
            type: "text",
            value: newName,
            spellCheck: false,
            autoComplete: "off",
            placeholder: data.current
              ? t("New branch from {branch}", { branch: data.current })
              : t("New branch from here"),
            "aria-label": t("New branch name"),
            onChange: (event) => setNewName(event.target.value),
          }),
          h(
            "button",
            { type: "submit", className: "editor-branch-button", disabled: acting || !newName.trim() || Boolean(data.busy), title: data.busy || "" },
            t("Create here")
          ),
          h(
            "button",
            {
              type: "button",
              className: "editor-branch-button",
              disabled: acting || !newName.trim(),
              onClick: () => newTree({ branch: newName.trim(), create: true }),
            },
            t("In new worktree")
          )
        )
      : null
  );
}

function LocationChip({ store }) {
  const root = useStore(store, (state) => state.root);
  const roots = useStore(store, (state) => state.roots);
  const branchData = useStore(store, (state) => state.branches.data);
  const [menu, setMenu] = useState(null);
  const buttonRef = useRef(null);
  if (!root) {
    return null;
  }
  const known = branchData?.root === root && branchData.current
    ? branchData.current
    : roots.find((entry) => entry.path === root)?.branch;
  // A worktree made for a branch is usually named after it; saying it twice says nothing.
  const branch = known && known !== baseName(root) ? known : null;
  const open = () => {
    const box = buttonRef.current?.getBoundingClientRect();
    setMenu(box ? { x: box.left, y: box.bottom + 4 } : { x: 0, y: 0 });
  };
  return h(
    React.Fragment,
    null,
    h(
      "button",
      {
        className: "editor-location",
        type: "button",
        ref: buttonRef,
        title: root,
        "aria-haspopup": "menu",
        onClick: () => (menu ? setMenu(null) : open()),
      },
      h("span", { className: "editor-location-name" }, baseName(root)),
      branch ? h("span", { className: "editor-location-branch" }, branch) : null,
      svg(CHEVRON_DOWN_SVG, "editor-location-chevron")
    ),
    menu ? h(LocationMenu, { store, anchor: menu, buttonRef, onClose: () => setMenu(null) }) : null
  );
}

function TreeRows({ store, dir, depth, activePath }) {
  const listing = useStore(store, (state) => state.dirs[dir]);
  const expanded = useStore(store, (state) => state.expanded);
  if (!listing) {
    return null;
  }
  if (listing.error && dir !== "") {
    return h("div", { className: "editor-tree-note", style: { paddingLeft: `${12 + depth * 14}px` } }, listing.error);
  }
  return h(
    React.Fragment,
    null,
    ...(listing.entries || []).map((entry) => {
      const isDir = entry.kind === "dir";
      const open = isDir && expanded[entry.path];
      const status = entry.status || (entry.changed ? "•" : "");
      return h(
        React.Fragment,
        { key: entry.path },
        h(
          "button",
          {
            className: [
              "editor-tree-row",
              isDir ? "is-dir" : "is-file",
              entry.status ? `is-status-${statusClass(entry.status)}` : "",
              entry.path === activePath ? "is-active" : "",
            ].filter(Boolean).join(" "),
            type: "button",
            style: { paddingLeft: `${8 + depth * 14}px` },
            title: entry.path,
            "data-path": entry.path,
            "aria-expanded": isDir ? Boolean(open) : undefined,
            onClick: () => (isDir ? store.toggleDir(entry.path) : store.openFile(entry.path)),
          },
          h(
            "span",
            { className: "editor-tree-twisty" },
            isDir ? svg(open ? CHEVRON_DOWN_SVG : CHEVRON_RIGHT_SVG, "editor-tree-chevron") : null
          ),
          h("span", { className: "editor-tree-name" }, entry.name),
          status ? h("span", { className: "editor-tree-status" }, status === "?" ? "?" : status) : null
        ),
        open ? h(TreeRows, { store, dir: entry.path, depth: depth + 1, activePath }) : null
      );
    }),
    listing.truncated
      ? h("div", { className: "editor-tree-note" }, t("Only the first 5,000 entries are shown."))
      : null
  );
}

function statusClass(status) {
  return { M: "modified", A: "added", D: "deleted", R: "renamed", U: "conflicted", "?": "untracked" }[status] || "modified";
}

function ChangedList({ store, activePath }) {
  const changes = useStore(store, (state) => state.changes);
  if (changes.loading && !changes.entries.length) {
    return h("div", { className: "editor-tree-note" }, t("Loading…"));
  }
  if (!changes.complete) {
    return h("div", { className: "editor-tree-note" }, t("Too many changes to list here."));
  }
  if (!changes.entries.length) {
    return h("div", { className: "editor-tree-note" }, t("No changed files."));
  }
  return h(
    React.Fragment,
    null,
    ...changes.entries.map((entry) =>
      h(
        "button",
        {
          key: entry.path,
          className: [
            "editor-tree-row",
            "is-file",
            `is-status-${statusClass(entry.status)}`,
            entry.path === activePath ? "is-active" : "",
          ].filter(Boolean).join(" "),
          type: "button",
          title: entry.path,
          onClick: () => (entry.status === "D" ? store.openDeleted(entry.path) : store.openFile(entry.path)),
        },
        h("span", { className: "editor-tree-twisty" }),
        h("span", { className: "editor-tree-name" }, baseName(entry.path)),
        dirName(entry.path) ? h("span", { className: "editor-tree-dir" }, dirName(entry.path)) : null,
        h("span", { className: "editor-tree-status" }, entry.status)
      )
    )
  );
}

/**
 * What a diff against the last commit can show for this base: drawn only from an answer
 * that read it, or that it is not in the commit; a failed or unreadable read says so.
 */
function baseState(base) {
  if (!base || base.loading) {
    return { note: t("Loading…"), original: null };
  }
  if (base.error) {
    return { note: base.error, original: null };
  }
  if (base.binary) {
    return { note: t("The last commit's version is not text, so there is no line diff."), original: null };
  }
  if (base.tooLarge) {
    return { note: t("The last commit's version is too large to compare here."), original: null };
  }
  if (!base.tracked) {
    return { note: t("New file — not in the last commit"), original: "" };
  }
  return { note: t("Compared with the last commit"), original: base.content ?? "" };
}

/** Read-only, one column: the text now, with what changed since the last commit marked. */
export function DiffView({ doc, base, path, onEdit = null }) {
  const hostRef = useRef(null);
  let { note, original } = baseState(base);
  if (doc.deleted && original !== null) {
    note = t("Deleted. This is how it was in the last commit.");
  }
  const same = original !== null && !doc.deleted && base?.tracked && original === doc.text;
  if (same) {
    original = null;
  }
  useEffect(() => {
    if (original === null) {
      return undefined;
    }
    let cancelled = false;
    let view = null;
    void import("./code-editor.js").then((mod) => {
      if (!cancelled && hostRef.current) {
        view = mod.createDiffView(hostRef.current, { original, text: doc.text, path });
      }
    });
    return () => {
      cancelled = true;
      view?.destroy();
    };
  }, [original, doc.text, path]);
  if (same) {
    return h(
      "div",
      { className: "editor-diff-same" },
      h("p", null, t("No changes since the last commit.")),
      onEdit ? button(t("Edit"), onEdit) : null
    );
  }
  return h(
    React.Fragment,
    null,
    h("div", { className: "editor-panel-diff-note" }, note),
    original === null ? null : h("div", { className: "editor-panel-diff", ref: hostRef })
  );
}

/** Diff / Edit for one document. */
export function ViewModeSwitch({ mode, onChange }) {
  return h(
    "span",
    { className: "editor-mode", role: "radiogroup", "aria-label": t("View") },
    ...[
      ["diff", t("editor-view\u0004Diff")],
      ["edit", t("Edit")],
    ].map(([value, label]) =>
      h(
        "button",
        {
          key: value,
          type: "button",
          role: "radio",
          "aria-checked": mode === value,
          className: mode === value ? "editor-mode-option is-selected" : "editor-mode-option",
          onClick: () => onChange(value),
        },
        label
      )
    )
  );
}

function Checkbox({ checked, mixed = false, label, onChange }) {
  const ref = useRef(null);
  useEffect(() => {
    if (ref.current) {
      ref.current.indeterminate = mixed;
    }
  }, [mixed]);
  return h("input", {
    ref,
    type: "checkbox",
    className: "editor-check",
    checked,
    "aria-label": label,
    onChange: (event) => onChange(event.target.checked),
  });
}

/** "Codex · Fix reconnect": the session's whole name with its agent, for hover. */
function sessionFullName(session) {
  const agent = providerLabel(session.provider);
  const title = session.title || t("Session");
  return agent ? `${agent} · ${title}` : title;
}

function ChangesPanel({ store, activePath, host }) {
  const root = useStore(store, (state) => state.root);
  const changes = useStore(store, (state) => state.changes);
  const commitState = useStore(store, (state) => state.commit);
  const selection = useStore(store, (state) => state.selection);
  const message = commitState.message || "";
  useEffect(() => {
    void store.refreshTree();
  }, [store, root]);
  // The list on screen is only this folder's once it has been read for it.
  const current = changes.root === root;
  const selected = new Set(current && selection.root === root ? selection.ticked : []);

  const groups = groupChanges(changes.entries, changes.sessions);
  const toggle = (paths, on) => store.setTicked(paths, on);
  const chosen = current ? changes.entries.filter((entry) => selected.has(entry.path)).map((entry) => entry.path) : [];
  const open = (entry) => {
    if (entry.status === "D") {
      store.openDeleted(entry.path);
      return;
    }
    const key = store.openFile(entry.path, { preview: true });
    if (key) {
      store.setViewMode(key, "diff");
    }
  };
  const showCommit = async (commit) => {
    store.setPanelView("history");
    const history = host?.history;
    if (!history) {
      return;
    }
    // A filter left on from before could hide the commit the user asked to see.
    await history.setFilters(NO_FILTERS, root);
    // The History tab reads the log again as it opens, and a load drops a pick it cannot
    // find in it; so the pick waits for the log that lists the new commit.
    const find = () => history.getState().log.commits.find((entry) => entry.id.startsWith(commit))?.id || null;
    const full = find() || (await new Promise((resolve) => {
      const stop = history.subscribe(() => {
        const id = find();
        if (id && !history.getState().log.loading) {
          stop();
          clearTimeout(timer);
          resolve(id);
        }
      });
      const timer = setTimeout(() => {
        stop();
        resolve(null);
      }, 5000);
    }));
    if (full) {
      void history.select(full);
    }
  };

  let body;
  if (!current || (changes.loading && !changes.entries.length)) {
    body = h("div", { className: "editor-tree-note" }, t("Loading…"));
  } else if (!changes.complete) {
    body = h("div", { className: "editor-tree-note" }, t("Too many changes to list here."));
  } else if (!changes.entries.length) {
    body = h("div", { className: "editor-tree-note" }, t("No changed files."));
  } else {
    body = groups.map((group) => {
      const paths = group.entries.map((entry) => entry.path);
      const ticked = paths.filter((path) => selected.has(path)).length;
      const title = group.id ? group.title || t("Session") : t("Not from a session");
      return h(
        "div",
        { key: group.id || "none", className: "editor-change-group" },
        h(
          "div",
          { className: "editor-change-group-head" },
          h(Checkbox, {
            checked: ticked === paths.length,
            mixed: ticked > 0 && ticked < paths.length,
            label: title,
            onChange: (on) => toggle(paths, on),
          }),
          group.id ? providerMark(group.provider, "provider-mark") : null,
          group.id && host?.openThread
            ? h(
                "button",
                {
                  type: "button",
                  className: "editor-change-group-title is-link",
                  title: sessionFullName(group),
                  onClick: () => host.openThread(group.id),
                },
                title
              )
            : h("span", { className: "editor-change-group-title", title: group.id ? sessionFullName(group) : title }, title),
          h("span", { className: "editor-change-group-count" }, String(paths.length))
        ),
        ...group.entries.map((entry) =>
          h(
            "div",
            {
              key: entry.path,
              className: [
                "editor-change-row",
                `is-status-${statusClass(entry.status)}`,
                entry.path === activePath ? "is-active" : "",
              ].filter(Boolean).join(" "),
              title: entry.path,
              "data-path": entry.path,
            },
            h(Checkbox, {
              checked: selected.has(entry.path),
              label: entry.path,
              onChange: (on) => toggle([entry.path], on),
            }),
            h(
              "button",
              {
                type: "button",
                className: "editor-change-open",
                onClick: () => open(entry),
              },
              h("span", { className: "editor-tree-name" }, baseName(entry.path)),
              dirName(entry.path) ? h("span", { className: "editor-tree-dir" }, dirName(entry.path)) : null
            ),
            h("span", { className: "editor-tree-status" }, entry.status)
          )
        )
      );
    });
  }

  let failure = null;
  if (commitState.error) {
    failure = commitState.unsaved?.length
      ? h(
          "div",
          { className: "editor-commit-error", role: "alert" },
          h(
            "div",
            { className: "editor-commit-error-title" },
            t("Nothing was committed: {paths} could not be saved.", { paths: commitState.unsaved.join(", ") })
          )
        )
      : h(
          "div",
          { className: "editor-commit-error", role: "alert" },
          h("div", { className: "editor-commit-error-title" }, t("Nothing was committed: a hook or git refused it.")),
          h("pre", { className: "editor-commit-error-text" }, commitState.error)
        );
  }

  return h(
    React.Fragment,
    null,
    h("div", { className: "editor-tree editor-changes" }, body),
    h(
      "form",
      {
        className: "editor-commit",
        onSubmit: (event) => {
          event.preventDefault();
          void store.commit({ paths: chosen, message });
        },
      },
      h("textarea", {
        className: "editor-commit-message",
        value: message,
        rows: 3,
        placeholder: t("Commit message"),
        "aria-label": t("Commit message"),
        onChange: (event) => store.setCommitMessage(event.target.value),
      }),
      failure,
      commitState.last && !commitState.error
        ? h(
            "div",
            { className: "editor-commit-done is-ok", role: "status" },
            h(
              "span",
              { className: "editor-commit-done-text" },
              t("Committed {commit}: {subject}", { commit: commitState.last.commit, subject: commitState.last.subject })
            ),
            h(
              "button",
              { type: "button", className: "editor-link-button", onClick: () => void showCommit(commitState.last.commit) },
              t("Show in History")
            )
          )
        : null,
      chosen.length && !message.trim() && !commitState.committing
        ? h("div", { className: "editor-commit-hint" }, t("Write a commit message to commit."))
        : null,
      h(
        "button",
        {
          type: "submit",
          className: "editor-button is-primary editor-commit-button",
          disabled: commitState.committing || !chosen.length || !message.trim(),
          title: !chosen.length ? t("Tick the files to commit, or a group to take all of its files.") : "",
        },
        commitState.committing
          ? t("Committing…")
          : !chosen.length
            ? t("Tick the files to commit")
            : chosen.length === 1
              ? t("Commit 1 file")
              : t("Commit {count} files", { count: chosen.length })
      )
    )
  );
}

/** What the last switch or new worktree did, under the location, until the next action. */
function LocationNotice({ store }) {
  const notice = useStore(store, (state) => state.notice);
  const root = useStore(store, (state) => state.root);
  useEffect(() => {
    if (!notice) {
      return undefined;
    }
    const timer = setTimeout(() => store.clearNotice(), 6000);
    return () => clearTimeout(timer);
  }, [notice, store]);
  if (!notice || notice.root !== root) {
    return null;
  }
  const where = notice.from && notice.path?.startsWith(`${notice.from}/`) ? notice.path.slice(notice.from.length + 1) : notice.path;
  const text = notice.kind === "worktree"
    ? t("New worktree for {branch} at {path}", { branch: notice.branch, path: where })
    : t("Switched this folder to {branch}", { branch: notice.branch });
  return h("div", { className: "editor-notice", role: "status", title: notice.path || "" }, text);
}

function FilePanel({ store, activePath, history = null, host = null }) {
  const root = useStore(store, (state) => state.root);
  const rootError = useStore(store, (state) => state.rootError);
  const changedOnly = useStore(store, (state) => state.changedOnly);
  const panelView = useStore(store, (state) => state.panelView);
  const changeCount = useStore(store, (state) => state.changes.entries.length);
  const treeRef = useRef(null);
  // The file on screen is kept in sight in the tree, as it opens and as folders load above it.
  useEffect(() => {
    treeRef.current?.querySelector?.(".editor-tree-row.is-active")?.scrollIntoView?.({ block: "nearest" });
  });
  const untrusted = Boolean(rootError) && /not trusted/i.test(rootError);
  return h(
    "aside",
    { className: "editor-panel", "aria-label": t("Files") },
    h("div", { className: "editor-panel-top" }, h(LocationChip, { store }), h(LocationNotice, { store })),
    h(
      "div",
      { className: "editor-panel-views", role: "tablist" },
      ...[
        ["files", t("Files"), null],
        ["changes", t("Changes"), changeCount || null],
        ...(history ? [["history", t("History"), null]] : []),
      ].map(([view, label, count]) =>
        h(
          "button",
          {
            key: view,
            type: "button",
            role: "tab",
            "aria-selected": panelView === view,
            className: panelView === view ? "editor-panel-view is-selected" : "editor-panel-view",
            onClick: () => store.setPanelView(view),
          },
          label,
          count ? h("span", { className: "editor-panel-view-count" }, String(count)) : null
        )
      )
    ),
    rootError
      ? h("div", { className: "editor-tree-note editor-panel-blocked" }, untrusted ? t("This folder is not trusted yet.") : rootError)
      : null,
    !rootError && panelView === "changes"
      ? h(ChangesPanel, { store, activePath, host })
      : null,
    !rootError && panelView === "history" && history
      ? h(HistoryPanel, { store, history })
      : null,
    rootError || panelView === "changes" || (panelView === "history" && history) ? null : h(
      "div",
      { className: "editor-panel-head" },
      h("span", { className: "editor-panel-title", title: root || "" }, baseName(root)),
      h(
        "button",
        {
          className: "editor-switch",
          type: "button",
          role: "switch",
          "aria-checked": changedOnly,
          onClick: () => store.setChangedOnly(!changedOnly),
        },
        h("span", { className: "editor-switch-label" }, t("Changed only")),
        h("span", { className: "editor-switch-track", "aria-hidden": "true" })
      )
    ),
    rootError || panelView === "changes" || (panelView === "history" && history) ? null : h(
      "div",
      { className: "editor-tree", role: "tree", ref: treeRef },
      changedOnly
        ? h(ChangedList, { store, activePath })
        : h(TreeRows, { store, dir: "", depth: 0, activePath })
    )
  );
}

function docAttention(doc) {
  return Boolean(doc && (doc.conflict || doc.missing || doc.saveError || doc.overwritten));
}

/** Whether the strip runs past either edge, for the fade that says there are more tabs. */
function useOverflow(ref, deps) {
  const [edges, setEdges] = useState({ start: false, end: false, overflow: false });
  useEffect(() => {
    const strip = ref.current;
    if (!strip) {
      return undefined;
    }
    const measure = () => {
      const overflow = strip.scrollWidth > strip.clientWidth + 1;
      const next = {
        overflow,
        start: overflow && strip.scrollLeft > 1,
        end: overflow && strip.scrollLeft + strip.clientWidth < strip.scrollWidth - 1,
      };
      setEdges((current) =>
        current.start === next.start && current.end === next.end && current.overflow === next.overflow ? current : next
      );
    };
    measure();
    strip.addEventListener("scroll", measure, { passive: true });
    const observer = typeof ResizeObserver === "function" ? new ResizeObserver(measure) : null;
    observer?.observe(strip);
    return () => {
      strip.removeEventListener("scroll", measure);
      observer?.disconnect();
    };
  }, deps);
  return edges;
}

export function TabStrip({ store, root, paths, active, autosave, onBack = null, onCloseRequest, onFocus = null, className = "", lead = null }) {
  const docs = useStore(store, (state) => state.docs);
  const preview = useStore(store, (state) => state.tabsByRoot[root]?.preview || null);
  const pinnedList = useStore(store, (state) => state.tabsByRoot[root]?.pinned);
  const pinned = Array.isArray(pinnedList) ? pinnedList.filter((path) => paths.includes(path)) : [];
  const [menu, setMenu] = useState(null);
  const [listing, setListing] = useState(null);
  const stripRef = useRef(null);
  const labels = tabLabels(paths);
  const edges = useOverflow(stripRef, [paths.length, active]);
  const focus = (path) => (onFocus ? onFocus(path) : store.focusTab(path, root));
  // A browser keeps ⌘W for closing its own tab; only the desktop app can take it.
  const closeHint = isTauri() ? "⌘W" : null;

  useEffect(() => {
    const strip = stripRef.current;
    const tab = strip?.querySelector?.(".editor-tab.is-active");
    tab?.scrollIntoView?.({ block: "nearest", inline: "nearest" });
  }, [active, paths.length]);

  const onWheel = (event) => {
    const strip = stripRef.current;
    if (strip && Math.abs(event.deltaY) > Math.abs(event.deltaX)) {
      strip.scrollLeft += event.deltaY;
    }
  };

  return h(
    "div",
    { className: ["editor-tabbar", className].filter(Boolean).join(" ") },
    h(
      "div",
      {
        className: ["editor-tabs", edges.start ? "has-more-start" : "", edges.end ? "has-more-end" : ""].filter(Boolean).join(" "),
        role: "tablist",
        ref: stripRef,
        onWheel,
      },
      lead,
      ...paths.map((path, index) => {
        const doc = docs[docKey(root, path)];
        const attention = docAttention(doc);
        const unsaved = !autosave && doc?.dirty;
        const isPinned = pinned.includes(path);
        return h(
          "div",
          {
            key: path,
            className: [
              "editor-tab",
              path === active ? "is-active" : "",
              path === preview ? "is-preview" : "",
              isPinned ? "is-pinned" : "",
            ]
              .filter(Boolean)
              .join(" "),
            onDoubleClick: () => store.pinTab(path, root),
            role: "tab",
            "aria-selected": path === active,
            title: path,
            "data-path": path,
            onMouseDown: (event) => {
              if (event.button === 1) {
                event.preventDefault();
                onCloseRequest([path]);
              }
            },
            onClick: () => focus(path),
            onContextMenu: (event) => {
              event.preventDefault();
              setMenu({ path, x: event.clientX, y: event.clientY });
            },
          },
          isPinned ? h("span", { className: "editor-tab-pin", "aria-hidden": "true" }, h(PinGlyph, { filled: true })) : null,
          h(
            "span",
            { className: "editor-tab-label" },
            labels[index].name,
            labels[index].folder ? h("span", { className: "editor-tab-folder" }, ` · ${labels[index].folder}`) : null
          ),
          attention
            ? h("span", { className: "editor-tab-dot is-attention", title: t("Needs a look") })
            : unsaved
              ? h("span", { className: "editor-tab-dot", title: t("Unsaved") })
              : null,
          isPinned
            ? null
            : h(
                "button",
                {
                  className: "editor-tab-close",
                  type: "button",
                  "aria-label": t("Close {title}", { title: labels[index].name }),
                  onClick: (event) => {
                    event.stopPropagation();
                    onCloseRequest([path]);
                  },
                },
                "×"
              )
        );
      })
    ),
    edges.overflow
      ? h(
          "button",
          {
            type: "button",
            className: "editor-tabs-all",
            title: t("All open files"),
            "aria-label": t("All open files"),
            "aria-haspopup": "menu",
            onClick: (event) => {
              const box = event.currentTarget.getBoundingClientRect();
              setListing({ x: box.right, y: box.bottom + 2 });
            },
          },
          svg(CHEVRON_DOWN_SVG, "editor-tabs-all-chevron")
        )
      : null,
    onBack
      ? h(
          "button",
          { className: "editor-back", type: "button", onClick: onBack },
          svg(CHEVRON_RIGHT_SVG, "editor-back-chevron"),
          t("Back to session")
        )
      : null,
    listing
      ? h(
          ContextMenu,
          { anchor: listing, ariaLabel: t("All open files"), onClose: () => setListing(null), className: "editor-tabs-list" },
          ...paths.map((path, index) =>
            h(MenuItem, {
              key: path,
              checked: path === active,
              title: path,
              label: labels[index].folder ? `${labels[index].name} · ${labels[index].folder}` : labels[index].name,
              onSelect: () => {
                setListing(null);
                focus(path);
              },
            })
          )
        )
      : null,
    menu
      ? h(
          ContextMenu,
          { anchor: menu, ariaLabel: t("Tab {title}", { title: baseName(menu.path) }), onClose: () => setMenu(null) },
          h(MenuItem, {
            key: "pin",
            label: pinned.includes(menu.path) ? t("Unpin tab") : t("Pin tab"),
            onSelect: () => {
              setMenu(null);
              store.setTabPinned(menu.path, !pinned.includes(menu.path), root);
            },
          }),
          h(MenuSeparator, { key: "sep-pin" }),
          ...[
            ["close", t("Close"), closeHint],
            ["others", t("Close other tabs")],
            ["right", t("Close tabs to the right")],
            ["all", t("Close all tabs")],
          ].map(([action, label, hint]) => {
            const targets = closeTargets(paths, menu.path, action, pinned);
            return h(
              React.Fragment,
              { key: action },
              h(MenuItem, {
                hint,
                label,
                disabled: targets.length === 0,
                onSelect: () => {
                  setMenu(null);
                  onCloseRequest(targets);
                },
              })
            );
          }),
          h(MenuSeparator, { key: "sep" }),
          h(MenuItem, {
            key: "copy",
            label: t("Copy path"),
            onSelect: () => {
              setMenu(null);
              void globalThis.navigator?.clipboard?.writeText?.(menu.path);
            },
          })
        )
      : null
  );
}

function Banner({ tone = "warn", children, actions }) {
  return h(
    "div",
    { className: `editor-banner is-${tone}`, role: "status" },
    h("span", { className: "editor-banner-text" }, children),
    actions ? h("span", { className: "editor-banner-actions" }, actions) : null
  );
}

export function button(label, onClick, { primary = false } = {}) {
  return h(
    "button",
    { className: primary ? "editor-button is-primary" : "editor-button", type: "button", onClick },
    label
  );
}

export function DocBanners({ store, docKey: key, doc, onCompare, changedBy = null }) {
  // Asked in place rather than with window.confirm, which a desktop WebView may not show.
  const [confirmingMine, setConfirmingMine] = useState(false);
  useEffect(() => setConfirmingMine(false), [doc?.path, doc?.conflict?.diskRevision]);
  if (!doc) {
    return null;
  }
  if (doc.conflict && confirmingMine) {
    return h(
      Banner,
      {
        actions: [
          h(React.Fragment, { key: "a" }, button(t("Cancel"), () => setConfirmingMine(false))),
          h(React.Fragment, { key: "b" }, button(t("Replace it"), () => void store.resolveConflictKey(key, "mine"), { primary: true })),
        ],
      },
      t("Replace the version on disk with yours? The change made on disk will be lost.")
    );
  }
  if (doc.conflict) {
    return h(
      Banner,
      {
        actions: [
          h(React.Fragment, { key: "a" }, button(t("Compare"), onCompare, { primary: true })),
          h(React.Fragment, { key: "b" }, button(t("Use the version on disk"), () => void store.resolveConflictKey(key, "theirs"))),
          h(React.Fragment, { key: "c" }, button(t("Keep mine"), () => setConfirmingMine(true))),
        ],
      },
      h(
        "strong",
        null,
        changedBy
          ? t("This file changed on disk while you were editing; {session} last wrote it.", { session: changedBy })
          : t("This file changed on disk while you were editing.")
      ),
      " ",
      t("Your last edits are not saved yet.")
    );
  }
  if (doc.overwritten) {
    return h(
      Banner,
      {
        actions: [
          h(React.Fragment, { key: "a" }, button(t("Compare"), onCompare)),
          h(React.Fragment, { key: "b" }, button(t("Put my change back"), () => void store.restoreOverwrittenKey(key), { primary: true })),
          h(React.Fragment, { key: "c" }, button(t("Dismiss"), () => store.dismissOverwrittenKey(key))),
        ],
      },
      h("strong", null, t("This file was rewritten after you saved it.")),
      " ",
      t("Some of your lines are no longer in it.")
    );
  }
  if (doc.missing) {
    return h(Banner, null, t("This file was deleted on disk. Your text stays here until you close the tab."));
  }
  if (doc.saveError) {
    return h(
      Banner,
      { actions: button(t("Try again"), () => void store.saveKey(key)) },
      t("Could not save: {reason}", { reason: doc.saveError })
    );
  }
  if (doc.readonly && !doc.deleted) {
    return h(Banner, { tone: "info" }, t("This file is read-only."));
  }
  return null;
}

/** Side-by-side view of the user's text and the disk's, built only when asked for. */
export function CompareView({ doc, onUseMine, onUseTheirs, onClose }) {
  const hostRef = useRef(null);
  const viewRef = useRef(null);
  const theirs = doc.conflict ? doc.conflict.diskText : doc.overwritten?.theirs ?? doc.text;
  const mine = doc.conflict ? doc.text : doc.overwritten?.mine ?? doc.text;
  useEffect(() => {
    let cancelled = false;
    void import("./code-editor.js").then((mod) => {
      if (!cancelled && hostRef.current) {
        viewRef.current = mod.createConflictView(hostRef.current, { mine, theirs, path: doc.path });
      }
    });
    return () => {
      cancelled = true;
      viewRef.current?.destroy();
      viewRef.current = null;
    };
  }, [mine, theirs, doc.path]);
  return h(
    "div",
    { className: "editor-compare" },
    h(
      "div",
      { className: "editor-compare-bar" },
      h("span", { className: "editor-compare-hint" }, t("Edit your side to keep what you want, then save it.")),
      h(
        "span",
        { className: "editor-compare-actions" },
        button(t("Back"), onClose),
        button(t("Use the version on disk"), onUseTheirs),
        button(t("Save mine"), () => onUseMine(viewRef.current?.mineText() ?? mine), { primary: true })
      )
    ),
    // Two columns like the panes below, so each label sits over its own side.
    h(
      "div",
      { className: "editor-compare-head" },
      h("span", { className: "editor-compare-label" }, t("Yours")),
      h("span", { className: "editor-compare-label" }, t("On disk"))
    ),
    h("div", { className: "editor-compare-body", ref: hostRef })
  );
}

export function CodeHost({ store, docKey: activeKey, doc, cursor, hidden }) {
  const hostRef = useRef(null);
  const editorRef = useRef(null);
  const shown = useRef(new Set());
  const [ready, setReady] = useState(false);
  const docs = useStore(store, (state) => state.docs);

  useEffect(() => {
    let cancelled = false;
    void import("./code-editor.js").then((mod) => {
      if (cancelled || !hostRef.current) {
        return;
      }
      editorRef.current = mod.createCodeEditor(hostRef.current, {
        onChange: (key, text) => store.editKey(key, text),
        onSave: (key) => void store.saveKey(key),
        onCursor: (key, position) => {
          cursor?.setState(position);
          store.rememberCursor(key, position);
        },
        onComposition: (key, on) => store.setComposingKey(key, on),
      });
      setReady(true);
    });
    return () => {
      cancelled = true;
      editorRef.current?.destroy();
      editorRef.current = null;
    };
  }, [store, cursor]);

  const showable = doc && !doc.loading && !doc.error && !doc.binary && !doc.tooLarge;
  useEffect(() => {
    if (!ready || !showable) {
      return;
    }
    editorRef.current.show(activeKey, {
      path: doc.path,
      text: doc.text,
      readonly: doc.readonly,
      cursor: store.cursorOf(activeKey),
    });
    editorRef.current.replaceText(activeKey, doc.text);
    shown.current.add(activeKey);
  }, [ready, activeKey, showable]);

  // Every change to the text, not only reloads: the same file can be typed into in another
  // view, and this one must never hold an older buffer it could save back over it.
  useEffect(() => {
    if (ready && showable) {
      editorRef.current.replaceText(activeKey, doc.text);
    }
  }, [ready, activeKey, doc?.text, doc?.externalVersion]);

  useEffect(() => {
    if (ready && showable) {
      editorRef.current.setReadonly(activeKey, Boolean(doc.readonly));
    }
  }, [ready, activeKey, showable, doc?.readonly]);

  useEffect(() => {
    if (ready && showable && doc.revealLine) {
      editorRef.current.revealLine(activeKey, doc.revealLine.line);
    }
  }, [ready, activeKey, doc?.revealLine?.at]);

  // The last commit's text, for the marks beside lines changed since it.
  const baseText = doc?.base && !doc.base.loading && !doc.base.error && !doc.base.binary && !doc.base.tooLarge
    ? doc.base.tracked ? doc.base.content ?? "" : ""
    : null;
  useEffect(() => {
    if (ready && showable) {
      editorRef.current.setBase?.(activeKey, baseText);
    }
  }, [ready, activeKey, showable, baseText]);

  useEffect(() => {
    if (!ready) {
      return;
    }
    for (const key of [...shown.current]) {
      if (!docs[key]) {
        editorRef.current.forget(key);
        shown.current.delete(key);
      }
    }
  }, [ready, docs]);

  return h("div", { className: "editor-code", ref: hostRef, hidden: hidden || !showable });
}

/**
 * What the status line says about saving. Quiet while all is well; "Saved" only once the
 * editor has saved this file; a problem in words when the tab carries a yellow dot.
 */
export function saveStatus({ doc, autosave, mode = "edit" }) {
  const quiet = { text: "", tone: "" };
  if (!doc || doc.loading || doc.binary || doc.tooLarge || doc.deleted || mode === "diff") {
    return quiet;
  }
  if (doc.conflict) {
    return { text: t("Not saved: the file changed on disk. See the note above."), tone: "warn" };
  }
  if (doc.overwritten) {
    return { text: t("Some of your saved lines were replaced on disk. See the note above."), tone: "warn" };
  }
  if (doc.missing) {
    return { text: t("Not saved: the file was deleted on disk."), tone: "warn" };
  }
  if (doc.saveError) {
    return { text: t("Not saved: {reason}", { reason: doc.saveError }), tone: "warn" };
  }
  if (doc.saving) {
    return { text: t("Saving…"), tone: "" };
  }
  if (doc.dirty && !autosave) {
    return { text: t("Unsaved · ⌘S to save"), tone: "" };
  }
  if (!doc.dirty && autosave && doc.lastSavedAt) {
    return { text: t("Saved"), tone: "" };
  }
  return quiet;
}

export function StatusLine({ doc, cursor, autosave, language, mode = "edit" }) {
  const position = useStore(cursor);
  const save = saveStatus({ doc, autosave, mode });
  return h(
    "div",
    { className: "editor-status" },
    doc && !doc.loading
      ? h(
          React.Fragment,
          null,
          mode === "diff"
            ? null
            : h(
                "span",
                null,
                position.selected
                  ? t("Ln {line}, Col {column} · {count} selected", { line: position.line, column: position.column, count: position.selected })
                  : t("Ln {line}, Col {column}", { line: position.line, column: position.column })
              ),
          language ? h("span", null, language) : null
        )
      : null,
    h("span", { className: "editor-status-grow" }),
    save.text ? h("span", { className: save.tone ? `editor-status-save is-${save.tone}` : "editor-status-save" }, save.text) : null
  );
}

export function CloseConfirm({ paths, onCancel, onDiscard, onSave }) {
  return h(
    "div",
    { className: "editor-confirm", role: "alertdialog", "aria-label": t("Unsaved changes") },
    h(
      "div",
      { className: "editor-confirm-card" },
      h(
        "p",
        { className: "editor-confirm-title" },
        paths.length === 1
          ? t("{name} has unsaved changes", { name: baseName(paths[0]) })
          : t("{count} files have unsaved changes", { count: paths.length })
      ),
      paths.length > 1
        ? h("ul", { className: "editor-confirm-list" }, ...paths.map((path) => h("li", { key: path }, path)))
        : null,
      h(
        "div",
        { className: "editor-confirm-actions" },
        button(t("Cancel"), onCancel),
        button(t("Don't save"), onDiscard),
        button(t("Save and close"), onSave, { primary: true })
      )
    )
  );
}

/** "Last changed by [mark] Codex · session": the session is cut short; hover shows it whole. */
function ChangedBy({ session, onOpen }) {
  const agent = providerLabel(session.provider);
  const title = session.title || t("Session");
  const name = h("span", null, title);
  return h(
    "span",
    { className: "editor-path-by", title: sessionFullName(session) },
    h("span", { className: "editor-path-by-label" }, t("Last changed by")),
    providerMark(session.provider, "provider-mark"),
    agent ? h("span", { className: "editor-path-by-agent" }, agent) : null,
    agent ? h("span", { className: "editor-path-by-sep", "aria-hidden": "true" }, "·") : null,
    onOpen
      ? h("button", { type: "button", className: "editor-path-by-session", onClick: onOpen }, name)
      : h("span", { className: "editor-path-by-session" }, name)
  );
}

function Breadcrumb({ path, changedBy = null, onChangedBy = null, mode = null, onMode = null }) {
  if (!path) {
    return null;
  }
  const parts = path.split("/");
  return h(
    "div",
    { className: "editor-path" },
    h(
      "span",
      { className: "editor-path-text" },
      ...parts.map((part, index) =>
        h(
          React.Fragment,
          { key: index },
          index ? h("span", { className: "editor-path-sep" }, "/") : null,
          h("span", { className: index === parts.length - 1 ? "editor-path-leaf" : "editor-path-part" }, part)
        )
      )
    ),
    changedBy ? h(ChangedBy, { session: changedBy, onOpen: onChangedBy }) : null,
    mode && onMode ? h(ViewModeSwitch, { mode, onChange: onMode }) : null
  );
}

export function Placeholder({ children, action, detail = null }) {
  return h(
    "div",
    { className: "editor-placeholder" },
    h("p", null, children),
    detail ? h("p", { className: "editor-placeholder-detail" }, detail) : null,
    action || null
  );
}

function EditorScreenImpl({ host }) {
  const { store } = host;
  const root = useStore(store, (state) => state.root);
  const rootError = useStore(store, (state) => state.rootError);
  const tabs = useStore(store, (state) => state.tabsByRoot[state.root]);
  const docs = useStore(store, (state) => state.docs);
  const autosave = useStore(store, (state) => state.autosave);
  const returnThreadId = useStore(store, (state) => state.returnThreadId);
  const viewModes = useStore(store, (state) => state.viewModes);
  const changes = useStore(store, (state) => state.changes);
  const history = host.history || null;
  const historyOpen = useStore(store, (state) => Boolean(history) && state.historyOpen);
  const showingHistory = useStore(store, (state) => Boolean(history) && state.showingHistory);
  const cursor = useMemo(() => createStore(() => ({ line: 1, column: 1, selected: 0 })), []);
  const [comparing, setComparing] = useState(null);
  const [confirm, setConfirm] = useState(null);
  const [language, setLanguage] = useState("");
  const [trusting, setTrusting] = useState(false);

  const paths = Array.isArray(tabs?.paths) ? tabs.paths : [];
  const active = tabs?.active && paths.includes(tabs.active) ? tabs.active : null;
  const activeKey = root && active ? docKey(root, active) : null;
  const doc = activeKey ? docs[activeKey] : null;
  const mode = activeKey && viewModes[activeKey] === "diff" ? "diff" : "edit";
  const panelView = useStore(store, (state) => state.panelView);
  const change = active ? changes.entries.find((entry) => entry.path === active) : null;
  const changedSession = change?.session ? changes.sessions.find((session) => session.id === change.session) || null : null;
  const changedById = changedSession?.id || null;
  const changedBy = changedSession ? changedSession.title || t("Session") : null;
  // The last commit's text serves the diff and the change marks beside the lines alike.
  useEffect(() => {
    if (activeKey && doc && !doc.loading && !doc.binary && !doc.tooLarge && !doc.base) {
      void store.loadBase(activeKey);
    }
  }, [activeKey, doc?.loading, doc?.base]);

  useEffect(() => {
    host.ensureLoaded?.();
  }, [host]);

  useEffect(() => {
    let cancelled = false;
    if (!active) {
      setLanguage("");
      return undefined;
    }
    void import("./code-editor.js").then((mod) => {
      if (!cancelled) {
        setLanguage(mod.languageName(active));
      }
    });
    return () => {
      cancelled = true;
    };
  }, [active]);

  // Changes made on disk by an agent show up within a few seconds, and right away when the
  // window comes back to the front.
  useEffect(() => {
    const visible = () => host.isVisible?.() !== false;
    const timer = setInterval(() => {
      if (visible() && document.visibilityState !== "hidden") {
        void store.checkDisk();
      }
    }, DISK_CHECK_MS);
    const treeTimer = setInterval(() => {
      if (visible() && document.visibilityState !== "hidden") {
        store.refreshTree();
      }
    }, TREE_REFRESH_MS);
    const onFocus = () => {
      if (visible()) {
        void store.checkDisk();
        store.refreshTree();
      }
    };
    const onLeave = () => store.flushSaves();
    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        store.flushSaves();
      }
    };
    window.addEventListener("focus", onFocus);
    window.addEventListener("blur", onLeave);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      clearInterval(timer);
      clearInterval(treeTimer);
      window.removeEventListener("focus", onFocus);
      window.removeEventListener("blur", onLeave);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [host, store]);

  useEffect(() => {
    setComparing(null);
  }, [activeKey]);

  // The question belongs to the folder it was asked in; it is withdrawn if the folder
  // changes, and answering it only ever touches that folder's tabs.
  const requestClose = async (targets) => {
    const asked = root;
    const result = await store.closeTabs(targets, { root: asked });
    if (result?.needsConfirm && store.getState().root === asked) {
      setConfirm({ root: asked, targets, unsaved: result.needsConfirm });
    }
  };

  useEffect(() => {
    setConfirm((current) => (current && current.root !== root ? null : current));
  }, [root]);

  useEffect(() => {
    const onKey = (event) => {
      if (!host.isVisible?.()) {
        return;
      }
      // Inside the code the editor's own keymap has saved and claimed the key already.
      if ((event.metaKey || event.ctrlKey) && !event.shiftKey && event.key.toLowerCase() === "s" && !event.defaultPrevented) {
        event.preventDefault();
        if (activeKey && !showingHistory) {
          void store.saveKey(activeKey);
        }
        return;
      }
      if ((event.metaKey || event.ctrlKey) && !event.shiftKey && event.key.toLowerCase() === "w") {
        if (showingHistory) {
          event.preventDefault();
          store.closeHistory();
        } else if (active) {
          event.preventDefault();
          void requestClose([active]);
        }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  let body;
  if (!root) {
    body = h(Placeholder, null, t("No folder to show yet. Open a session first."));
  } else if (rootError) {
    const untrusted = /not trusted/i.test(rootError);
    body = h(
      Placeholder,
      {
        action: untrusted && host.trustFolder
          ? button(trusting ? t("Trusting…") : t("Trust this folder"), async () => {
              setTrusting(true);
              try {
                await host.trustFolder(root);
                store.refreshTree();
              } finally {
                setTrusting(false);
              }
            }, { primary: true })
          : null,
        detail: untrusted ? t("Once trusted, you and the agents can change files in this folder from here.") : null,
      },
      untrusted
        ? t("This folder is not trusted yet. Sealwire only opens files in folders you have trusted.")
        : rootError
    );
  } else if (showingHistory) {
    body = h(HistoryView, { store, history });
  } else if (!active) {
    body = panelView === "files"
      ? h(Placeholder, null, t("Pick a file on the left to open it."))
      : h(Placeholder, { action: button(t("Show files"), () => store.setPanelView("files")) }, t("No file is open."));
  } else if (doc?.loading) {
    body = h(Placeholder, null, t("Loading…"));
  } else if (doc?.error) {
    body = h(Placeholder, null, doc.error);
  } else if (doc?.binary) {
    body = h(Placeholder, null, t("This file is not text, so it cannot be edited here."));
  } else if (doc?.tooLarge) {
    body = h(Placeholder, null, t("This file is too large to open in the editor."));
  } else {
    body = null;
  }

  const compareDoc = !showingHistory && comparing && doc && (doc.conflict || doc.overwritten) ? doc : null;

  return h(
    "div",
    { className: "editor-screen" },
    h(FilePanel, { store, activePath: showingHistory ? null : active, history, host }),
    h(
      "section",
      { className: "editor-main" },
      h(TabStrip, {
        store,
        root,
        // Nothing in an untrusted folder can be shown, so none of its tabs are offered.
        paths: rootError ? [] : paths,
        autosave,
        onBack: returnThreadId && host.backToSession ? () => host.backToSession(returnThreadId) : null,
        onCloseRequest: (targets) => void requestClose(targets),
        active: showingHistory ? null : active,
        lead: historyOpen && !rootError
          ? h(HistoryTab, {
              key: "history",
              active: showingHistory,
              onFocus: () => store.showHistory(),
              onClose: () => store.closeHistory(),
            })
          : null,
      }),
      active && !rootError && !showingHistory
        ? h(Breadcrumb, {
            path: active,
            changedBy: changedSession,
            onChangedBy: changedById && host.openThread ? () => host.openThread(changedById) : null,
            mode: doc && !doc.loading && !doc.binary && !doc.tooLarge && !doc.error && !doc.deleted ? mode : null,
            onMode: (next) => store.setViewMode(activeKey, next),
          })
        : null,
      !rootError && !showingHistory && !(comparing && doc && (doc.conflict || doc.overwritten))
        ? h(DocBanners, { store, docKey: activeKey, doc, changedBy, onCompare: () => setComparing(activeKey) })
        : null,
      compareDoc
        ? h(CompareView, {
            doc: compareDoc,
            onClose: () => setComparing(null),
            onUseTheirs: () => {
              setComparing(null);
              if (compareDoc.conflict) {
                void store.resolveConflictKey(activeKey, "theirs");
              } else {
                store.dismissOverwrittenKey(activeKey);
              }
            },
            onUseMine: (text) => {
              setComparing(null);
              if (compareDoc.conflict) {
                void store.resolveConflictKey(activeKey, "merged", text);
              } else {
                void store.restoreOverwrittenKey(activeKey, text);
              }
            },
          })
        : null,
      body,
      !body && !compareDoc && mode === "diff" && doc
        ? h(DiffView, { doc, base: doc.base, path: doc.path, onEdit: () => store.setViewMode(activeKey, "edit") })
        : null,
      h(CodeHost, { store, docKey: activeKey, doc, cursor, hidden: Boolean(body || compareDoc || mode === "diff") }),
      showingHistory || rootError ? null : h(StatusLine, { doc, cursor, autosave, language, mode }),
      confirm
        ? h(CloseConfirm, {
            paths: confirm.unsaved,
            onCancel: () => setConfirm(null),
            onDiscard: () => {
              setConfirm(null);
              void store.closeTabs(confirm.targets, { discard: true, root: confirm.root });
            },
            onSave: async () => {
              setConfirm(null);
              await Promise.all(confirm.unsaved.map((path) => store.save(path, confirm.root)));
              await store.closeTabs(confirm.targets, { root: confirm.root });
            },
          })
        : null
    )
  );
}

export const EditorScreen = React.memo(EditorScreenImpl);
