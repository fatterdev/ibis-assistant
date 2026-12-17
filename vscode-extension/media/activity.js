// WQ-15 — Activity webview renderer. Plain browser JS, no modules, no fetch.
(function () {
  const vscode = acquireVsCodeApi();
  const app = document.getElementById("app");
  const captureRoot = document.getElementById("capture");
  const searchRoot = document.getElementById("search");
  let current = null;
  let captureBusy = false;
  let searchState = { query: "", results: null, loading: false, error: "" };
  let editingMemory = null;
  let openDetails = new Set();
  let searchTimer = null;
  let supersedeTarget = null;
  const opsFilters = {
    status: "",
    kind: "",
    actor: "",
    client: "",
    project: "",
    query: "",
    recent: false,
  };
  let opsFilterSignature = "";
  let selectedOpsId = "";
  let clientSort = "activity";

  const KIND_OPTIONS = [
    ["decision", "Decision"],
    ["fix", "Fix"],
    ["rule", "Rule"],
    ["constraint", "Constraint"],
    ["gotcha", "Gotcha"],
    ["design", "Design"],
    ["fact", "Fact"],
  ];

  const TOOL_LABELS = {
    set_working_state: "Working state",
    get_working_state: "Working state",
    memory_add: "Memory",
    memory_update: "Memory update",
    memory_consolidate: "Memory consolidation",
    memory_reflect: "Memory reflection",
    memory_review: "Memory review",
    memory_promote: "Memory promotion",
    memory_share: "Memory shared",
    memory_delete: "Memory deletion",
    capture_observation: "Observation captured",
    capture_session_delta: "Session captured",
    analyze_logs: "Log analysis",
    ingest_code: "Code indexing",
    init_project: "Project indexing",
    agent_run: "Agent run",
    optimize_knowledge: "Knowledge optimization",
    store_rule: "Rule saved",
    ingest_design_note: "Design note saved",
    save_reasoning_outcome: "Reasoning saved",
    provide_collaborative_memory: "Memory saved",
    sync_local_patch: "Local patch synced",
    update_project_status: "Project status updated",
    memory_import: "Memory import",
    memory_bootstrap_git_store: "Git memory store",
    memory_rebuild_git_notes: "Git notes rebuild",
    git_configure_credentials: "Git credentials",
    settings_apply: "Settings applied",
    decay_sweep: "Memory maintenance",
  };

  const KIND_LABELS = {
    decision: "Decision",
    fix: "Fix",
    rule: "Rule",
    constraint: "Constraint",
    gotcha: "Gotcha",
    design: "Design",
    fact: "Fact",
    observation: "Observation",
    working_state: "Working state",
    reasoning: "Reasoning",
    ask: "Question",
    memory: "Memory",
  };

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function relative(ts) {
    const time = Date.parse(ts || "");
    if (!Number.isFinite(time)) return "";
    const seconds = Math.max(0, Math.round((Date.now() - time) / 1000));
    if (seconds < 60) return `${seconds}s ago`;
    const minutes = Math.round(seconds / 60);
    if (minutes < 60) return `${minutes}m ago`;
    const hours = Math.round(minutes / 60);
    if (hours < 48) return `${hours}h ago`;
    return `${Math.round(hours / 24)}d ago`;
  }

  function prettify(value) {
    return String(value || "")
      .replace(/^memory_/, "")
      .replace(/_/g, " ")
      .replace(/\b\w/g, (char) => char.toUpperCase());
  }

  function toolLabel(event) {
    const tool = event.tool || event.kind || "activity";
    return TOOL_LABELS[tool] || prettify(tool);
  }

  function kindLabel(kind) {
    return KIND_LABELS[kind] || prettify(kind);
  }

  function statusLabel(status) {
    switch (status) {
      case "ok":
        return "done";
      case "error":
        return "failed";
      case "cancelled":
        return "cancelled";
      case "running":
        return "running";
      case "queued":
        return "queued";
      default:
        return status || "";
    }
  }

  function projectLabel(project, workspaceName) {
    const raw = String(project || "").trim();
    if (!raw) return "";
    if (raw.startsWith("repo:")) return workspaceName || "this project";
    if (raw.startsWith("scope:")) return "scope";
    if (raw.includes("/") || raw.includes("\\")) {
      const parts = raw.split(/[\\/]/).filter(Boolean);
      return parts[parts.length - 1] || "";
    }
    return raw;
  }

  function actorLabel(actor, me) {
    const raw = String(actor || "").trim();
    if (!raw) return "";
    if (raw === "unknown") return "you";
    if (me && raw === me) return "you";
    if (raw.startsWith("agent:")) {
      const name = raw.slice("agent:".length);
      return name ? name.charAt(0).toUpperCase() + name.slice(1) : "agent";
    }
    return raw;
  }

  function humanError(error) {
    const raw = String(error || "");
    if (/trusted actor identity/i.test(raw)) {
      return {
        text: "Ibis needs your actor identity before it can save this.",
        action: "setActor",
        actionLabel: "Set actor identity",
      };
    }
    if (/database not connected/i.test(raw)) {
      return {
        text: "The runtime database is not connected.",
        action: "status",
        actionLabel: "Open status",
      };
    }
    if (/embedding/i.test(raw)) {
      return {
        text: "The embedding service is unavailable, so the memory was not saved.",
        action: "settings",
        actionLabel: "Check settings",
      };
    }
    if (/project_name is required/i.test(raw)) {
      return {
        text: "Choose a project before saving.",
        action: "settings",
        actionLabel: "Check settings",
      };
    }
    if (/not found/i.test(raw)) {
      return {
        text: "The item no longer exists.",
        action: "refresh",
        actionLabel: "Refresh",
      };
    }
    return {
      text: "The action failed.",
      action: "details",
      actionLabel: "Details",
    };
  }

  function actionButton(label, action, data, className) {
    const button = el("button", className || "", label);
    button.dataset.action = action;
    for (const [key, value] of Object.entries(data || {})) {
      if (value !== undefined && value !== null && value !== "") {
        button.dataset[key] = String(value);
      }
    }
    return button;
  }

  function tag(text, className) {
    return el("span", `tag ${className || ""}`.trim(), text);
  }

  function section(title, count, children, emptyText) {
    const wrapper = el("div", "section");
    const head = el("div", "section-head");
    head.appendChild(el("span", "", title));
    if (count !== undefined && count !== null) {
      head.appendChild(el("span", "count", count));
    }
    wrapper.appendChild(head);
    if (!children || children.length === 0) {
      wrapper.appendChild(el("div", "hint", emptyText || "Nothing here."));
      return wrapper;
    }
    for (const child of children) wrapper.appendChild(child);
    return wrapper;
  }

  function progressBar(event) {
    const progress = event.progress;
    if (!progress || !Number.isFinite(Number(progress.total)) || Number(progress.total) <= 0) {
      return null;
    }
    const done = Math.max(0, Number(progress.done) || 0);
    const total = Math.max(1, Number(progress.total) || 1);
    const percent = Math.min(100, Math.round((done / total) * 100));
    const bar = el("div", "bar");
    bar.setAttribute("role", "progressbar");
    bar.setAttribute("aria-valuemin", "0");
    bar.setAttribute("aria-valuemax", "100");
    bar.setAttribute("aria-valuenow", String(percent));
    const fill = el("span");
    fill.style.width = `${percent}%`;
    bar.appendChild(fill);
    return bar;
  }

  function sameId(a, b) {
    const normalize = (value) =>
      String(value || "")
        .replace(/^memory:/, "")
        .replace(/[⟨⟩]/g, "");
    return normalize(a) === normalize(b);
  }

  function shortId(value) {
    const raw = String(value || "")
      .replace(/^memory:/, "")
      .replace(/[⟨⟩?]/g, "");
    return raw.length > 6 ? raw.slice(-6) : raw;
  }

  function memoryLabel(memory) {
    const title = String(memory && memory.title ? memory.title : "").trim();
    if (title) return title;
    const kind = kindLabel((memory && memory.kind) || "memory");
    const suffix = shortId(memory && memory.id);
    return suffix ? `${kind} · ${suffix}` : `${kind} memory`;
  }

  /**
   * Mirrors the runtime's ownership gate so the UI never offers an Edit that
   * the backend will reject (team memories are owner-only; derived
   * observations are regenerated from their evidence).
   */
  function editability(memory, state) {
    if (!memory) return { ok: false, reason: "Memory unavailable." };
    if (String(memory.store || "") === "derived" && memory.kind === "observation") {
      return {
        ok: false,
        reason:
          "Derived observation: edit the source memories; this row is regenerated automatically.",
      };
    }
    const owner = String(memory.owner || "").trim();
    const actor = String((state && state.actor) || "").trim();
    if (owner && actor && owner !== actor) {
      return {
        ok: false,
        reason: `Read-only: owned by ${owner}. Create a new memory to supersede it.`,
      };
    }
    return { ok: true, reason: "" };
  }

  function snippetAround(text, query, max = 180) {
    const value = String(text || "")
      .replace(/\s+/g, " ")
      .trim();
    if (value.length <= max) return value;
    const needle = String(query || "").trim().toLowerCase();
    let start = 0;
    if (needle) {
      const at = value.toLowerCase().indexOf(needle);
      if (at > 60) start = Math.max(0, at - 60);
    }
    let out = value.slice(start, start + max);
    if (start > 0) out = `…${out}`;
    if (start + max < value.length) out = `${out}…`;
    return out;
  }

  function highlight(text, query) {
    const fragment = document.createDocumentFragment();
    const value = String(text || "");
    const needle = String(query || "").trim();
    if (!needle) {
      fragment.appendChild(document.createTextNode(value));
      return fragment;
    }
    const lower = value.toLowerCase();
    const target = needle.toLowerCase();
    let cursor = 0;
    while (cursor < value.length) {
      const at = lower.indexOf(target, cursor);
      if (at === -1) {
        fragment.appendChild(document.createTextNode(value.slice(cursor)));
        break;
      }
      if (at > cursor) {
        fragment.appendChild(document.createTextNode(value.slice(cursor, at)));
      }
      const mark = document.createElement("mark");
      mark.textContent = value.slice(at, at + target.length);
      fragment.appendChild(mark);
      cursor = at + target.length;
    }
    return fragment;
  }

  function absoluteTime(ts) {
    const time = Date.parse(ts || "");
    if (!Number.isFinite(time)) return String(ts || "");
    return new Date(time).toLocaleString();
  }

  function appendMemoryActions(actions, event) {
    const memoryId = event.refs && event.refs.memory_id;
    if (memoryId) {
      actions.appendChild(actionButton("Open", "openMemory", { memory: memoryId }));
      actions.appendChild(actionButton("Edit", "editInline", { memory: memoryId }));
      actions.appendChild(actionButton("Archive", "archiveMemory", { memory: memoryId }, "danger"));
    }
    return actions;
  }

  function eventActions(event, options = {}) {
    const actions = el("div", "actions");
    appendMemoryActions(actions, event);
    if (event.kind === "task" && event.tool === "memory_consolidate") {
      actions.appendChild(actionButton("View memories", "openMemoryView", {}));
    }
    if (event.tool === "analyze_logs") {
      actions.appendChild(actionButton("Open logs", "openLogs", {}));
    }
    if (
      event.tool === "set_working_state" &&
      event.status === "ok" &&
      !(event.refs && event.refs.memory_id)
    ) {
      actions.appendChild(actionButton("Open working state", "openWorkingState", {}));
    }
    if (event.status === "error") {
      const human = humanError(event.error);
      if (human.action !== "details") {
        actions.appendChild(actionButton(human.actionLabel, human.action, {}, "primary"));
      }
    }
    if (event.cancel && event.kind === "task") {
      actions.appendChild(actionButton("Cancel", "cancel", { id: event.id }, "danger"));
    }
    if (options.details !== false) {
      actions.appendChild(
        actionButton(
          openDetails.has(event.id) ? "Hide details" : "Details",
          "toggleDetails",
          { id: event.id },
        ),
      );
    }
    return actions;
  }

  function appendEventActions(card, event, options) {
    card.appendChild(eventActions(event, options));
    if (openDetails.has(event.id)) {
      card.appendChild(detailsPanel(event));
    }
  }

  function detailsPanel(event) {
    const box = el("div", "details-panel");
    const state = current || {};
    const rows = [
      ["Status", statusLabel(event.status)],
      ["Project", event.project ? projectLabel(event.project, state.workspaceName) : ""],
      ["Actor", event.actor ? actorLabel(event.actor, state.actor) : ""],
      ["Started", absoluteTime(event.ts)],
      ["Finished", event.finished_at ? absoluteTime(event.finished_at) : ""],
    ];
    if (event.progress && Number(event.progress.total) > 0) {
      rows.push([
        "Progress",
        `${Number(event.progress.done) || 0}/${Number(event.progress.total)}`,
      ]);
    }
    if (event.message) rows.push(["Message", event.message]);
    if (event.error) rows.push(["Error", event.error]);
    if (event.refs && event.refs.task_id) rows.push(["Task", shortId(event.refs.task_id)]);
    if (event.refs && event.refs.memory_id) {
      rows.push(["Memory", shortId(event.refs.memory_id)]);
    }
    for (const [label, value] of rows) {
      if (value === undefined || value === null || value === "") continue;
      const row = el("div", "detail-row");
      row.appendChild(el("span", "detail-key", label));
      row.appendChild(el("span", "detail-value", String(value)));
      box.appendChild(row);
    }
    if (!box.childNodes.length) {
      box.appendChild(el("div", "hint", "No additional details."));
    }
    return box;
  }

  function editCard(state) {
    const access = editability(editingMemory, state);
    const card = el("div", "card edit");
    const row = el("div", "row");
    row.appendChild(tag(kindLabel(editingMemory.kind), "kind"));
    row.appendChild(el("span", "name", "Edit memory"));
    card.appendChild(row);
    if (!access.ok) {
      card.appendChild(el("div", "message", access.reason));
      const actions = el("div", "actions");
      actions.appendChild(
        actionButton("Supersede", "supersedeEditing", {}, "primary"),
      );
      actions.appendChild(actionButton("Close", "cancelInline", {}));
      card.appendChild(actions);
      return card;
    }

    const form = el("div", "edit-form");
    const title = document.createElement("input");
    title.type = "text";
    title.placeholder = "Title (optional)";
    title.value = editingMemory.title || "";
    title.setAttribute("aria-label", "Memory title");
    title.dataset.focus = "edit-title";
    title.addEventListener("input", () => {
      editingMemory.title = title.value;
    });

    const content = document.createElement("textarea");
    content.rows = 4;
    content.placeholder = "Memory content";
    content.value = editingMemory.content || "";
    content.setAttribute("aria-label", "Memory content");
    content.dataset.focus = "edit-content";
    content.addEventListener("input", () => {
      editingMemory.content = content.value;
    });

    const note = document.createElement("input");
    note.type = "text";
    note.placeholder = "What was wrong, and why?";
    note.value = editingMemory.note || "";
    note.setAttribute("aria-label", "Correction note");
    note.dataset.focus = "edit-note";
    note.addEventListener("input", () => {
      editingMemory.note = note.value;
    });

    const titleField = el("div", "field");
    titleField.appendChild(el("span", "field-label", "Title"));
    titleField.appendChild(title);

    const contentField = el("div", "field");
    contentField.appendChild(el("span", "field-label", "Content"));
    contentField.appendChild(content);

    const noteField = el("div", "field");
    noteField.appendChild(el("span", "field-label", "Why this correction? (optional)"));
    noteField.appendChild(note);
    noteField.appendChild(
      el("span", "field-hint", "Recorded in details.correction for the consolidation loop."),
    );

    const actions = el("div", "actions");
    const save = actionButton("Save", "saveInline", {}, "primary");
    const cancel = actionButton("Cancel", "cancelInline", {});
    const status = el("span", "capture-status", editingMemory.status || "");
    if (editingMemory.status === "Saving…") {
      save.disabled = true;
    }
    actions.appendChild(save);
    actions.appendChild(cancel);
    actions.appendChild(status);

    form.appendChild(titleField);
    form.appendChild(contentField);
    form.appendChild(noteField);
    form.appendChild(actions);
    card.appendChild(form);
    return card;
  }

  function searchResultCard(memory, state) {
    if (
      editingMemory &&
      editingMemory.source === "search" &&
      sameId(editingMemory.id, memory.id)
    ) {
      return editCard(state);
    }
    const access = editability(memory, state);
    const row = el("div", "result");
    if (!access.ok) row.title = access.reason;
    const main = el("div", "result-main");
    main.tabIndex = 0;
    main.setAttribute("role", "button");
    main.setAttribute("aria-label", `Open ${memoryLabel(memory)}`);
    const open = () => {
      vscode.postMessage({
        type: "action",
        action: "openMemory",
        memory: memory.id,
      });
    };
    main.addEventListener("click", open);
    main.addEventListener("keydown", (event) => {
      if (event.key === "Enter" || event.key === " ") {
        event.preventDefault();
        open();
      }
    });

    const top = el("div", "result-top");
    top.appendChild(tag(kindLabel(memory.kind), "kind"));
    const title = el("span", "result-title");
    title.appendChild(highlight(memoryLabel(memory), searchState.query));
    top.appendChild(title);
    if (!access.ok) top.appendChild(tag("read-only", "muted"));
    top.appendChild(el("span", "result-time", relative(memory.updated_at)));
    main.appendChild(top);

    const snippet = snippetAround(memory.content, searchState.query);
    if (snippet) {
      const line = el("div", "result-snippet");
      line.appendChild(highlight(snippet, searchState.query));
      main.appendChild(line);
    }
    if (!access.ok) main.appendChild(el("div", "result-note", access.reason));
    row.appendChild(main);

    const actions = el("div", "result-actions");
    actions.appendChild(actionButton("Open", "openMemory", { memory: memory.id }));
    if (access.ok) {
      actions.appendChild(actionButton("Edit", "editInline", { memory: memory.id }));
      actions.appendChild(actionButton("Archive", "archiveMemory", { memory: memory.id }, "danger"));
    } else {
      actions.appendChild(
        actionButton("Supersede", "supersedeMemory", { memory: memory.id }, "primary"),
      );
    }
    row.appendChild(actions);
    return row;
  }

  function searchSection(state) {
    const wrapper = el("div", "section search-results-section");
    const head = el("div", "section-head");
    head.appendChild(el("span", "", "Search results"));
    if (searchState.results) {
      head.appendChild(el("span", "count", String(searchState.results.length)));
    }
    if (searchState.query) head.appendChild(tag(`"${searchState.query}"`, "muted"));
    wrapper.appendChild(head);
    if (searchState.loading) {
      wrapper.appendChild(el("div", "hint", "Searching…"));
      return wrapper;
    }
    if (searchState.error) {
      wrapper.appendChild(el("div", "message", searchState.error));
      const actions = el("div", "actions");
      actions.appendChild(actionButton("Check settings", "settings", {}));
      wrapper.appendChild(actions);
      return wrapper;
    }
    if (!searchState.results || searchState.results.length === 0) {
      wrapper.appendChild(
        el("div", "hint", `No memories match "${searchState.query}".`),
      );
      return wrapper;
    }
    const list = el("div", "search-results");
    for (const memory of searchState.results) {
      list.appendChild(searchResultCard(memory, state));
    }
    wrapper.appendChild(list);
    return wrapper;
  }

  function runningCard(event, state) {
    const card = el("div", `card ${event.status === "running" ? "running" : ""}`);
    const row = el("div", "row");
    const icon = el(
      "span",
      event.status === "running" ? "spin" : "",
      event.status === "running" ? "⟳" : "◷",
    );
    row.appendChild(icon);
    row.appendChild(el("span", "name", toolLabel(event)));
    const project = projectLabel(event.project, state.workspaceName);
    if (project) row.appendChild(tag(project));
    const actor = actorLabel(event.actor, state.actor);
    if (actor) row.appendChild(tag(actor, "muted"));
    card.appendChild(row);
    const message = (event.progress && event.progress.message) || event.message;
    if (message) card.appendChild(el("div", "message", message));
    const bar = progressBar(event);
    if (bar) card.appendChild(bar);
    appendEventActions(card, event, { details: true });
    return card;
  }

  function attentionCard(event, state) {
    const human = humanError(event.error);
    const card = el("div", "card error");
    const row = el("div", "row");
    row.appendChild(el("span", "name", toolLabel(event)));
    const project = projectLabel(event.project, state.workspaceName);
    if (project) row.appendChild(tag(project));
    row.appendChild(tag(relative(event.ts), "muted"));
    card.appendChild(row);
    card.appendChild(el("div", "message", human.text));
    appendEventActions(card, event, { details: true });
    return card;
  }

  function recentCard(event, state) {
    if (
      editingMemory &&
      editingMemory.source !== "search" &&
      event.refs &&
      sameId(editingMemory.id, event.refs.memory_id)
    ) {
      return editCard(state);
    }
    const card = el("div", `card ${event.status === "error" ? "error" : "ok"}`);
    const row = el("div", "row");
    row.appendChild(el("span", "name", toolLabel(event)));
    const project = projectLabel(event.project, state.workspaceName);
    if (project) row.appendChild(tag(project));
    row.appendChild(tag(statusLabel(event.status), event.status === "error" ? "bad" : ""));
    row.appendChild(tag(relative(event.ts), "muted"));
    card.appendChild(row);
    if (event.error) {
      card.appendChild(el("div", "message", humanError(event.error).text));
    }
    appendEventActions(card, event, { details: true });
    return card;
  }

  function memoryCard(event, state) {
    if (
      editingMemory &&
      editingMemory.source !== "search" &&
      event.refs &&
      sameId(editingMemory.id, event.refs.memory_id)
    ) {
      return editCard(state);
    }
    const card = el("div", "card ok");
    const row = el("div", "row");
    const title = String(event.title || "Memory");
    const separator = title.indexOf(" · ");
    const kind = separator === -1 ? "memory" : title.slice(0, separator);
    const rawLabel = separator === -1 ? title : title.slice(separator + 3);
    const label = /^(memory:)?mem_[a-f0-9]+$/i.test(rawLabel.trim())
      ? `${kindLabel(kind)} · ${shortId(event.refs && event.refs.memory_id)}`
      : rawLabel;
    row.appendChild(tag(kindLabel(kind), "kind"));
    row.appendChild(el("span", "name", label));
    row.appendChild(tag(relative(event.ts), "muted"));
    card.appendChild(row);
    const actions = el("div", "actions");
    appendMemoryActions(actions, event);
    card.appendChild(actions);
    return card;
  }

  function reviewCard(memory) {
    const card = el("div", "card");
    const row = el("div", "row");
    row.appendChild(tag(kindLabel(memory.kind), "kind"));
    row.appendChild(el("span", "name", memoryLabel(memory)));
    row.appendChild(tag(relative(memory.updated_at), "muted"));
    card.appendChild(row);
    const actions = el("div", "actions");
    actions.appendChild(actionButton("Open", "openMemory", { memory: memory.id }));
    actions.appendChild(actionButton("Accept", "reviewAccept", { memory: memory.id }, "primary"));
    actions.appendChild(actionButton("Reject", "reviewArchive", { memory: memory.id }, "danger"));
    card.appendChild(actions);
    return card;
  }

  function logSourceCard(source) {
    const card = el("div", "card");
    const row = el("div", "row");
    const name = source.source_id || source.pattern || source.id || "log source";
    row.appendChild(el("span", "name", name));
    row.appendChild(tag(source.state || "unknown", "muted"));
    if (Number(source.anomalies) > 0) {
      row.appendChild(tag(`${source.anomalies} anomalies`, "bad"));
    }
    card.appendChild(row);
    const details = [];
    if (source.files) details.push(`${source.files} file(s)`);
    if (source.last_seen_at) details.push(`last seen ${relative(source.last_seen_at)}`);
    if (details.length) card.appendChild(el("div", "message", details.join(" · ")));
    const actions = el("div", "actions");
    actions.appendChild(actionButton("Open", "logSourceOpen", { id: source.id }));
    actions.appendChild(actionButton("Confirm", "logSourceAction", { id: source.id, op: "confirm" }));
    actions.appendChild(actionButton("Mute", "logSourceAction", { id: source.id, op: "mute" }));
    actions.appendChild(actionButton("Re-infer", "logSourceAction", { id: source.id, op: "reinfer" }));
    card.appendChild(actions);
    return card;
  }

  function logEventCard(event) {
    const card = el("div", `card ${event.status === "error" ? "error" : "ok"}`);
    const row = el("div", "row");
    row.appendChild(el("span", "name", "Log analysis"));
    row.appendChild(tag(statusLabel(event.status), event.status === "error" ? "bad" : ""));
    row.appendChild(tag(relative(event.ts), "muted"));
    card.appendChild(row);
    const message = (event.progress && event.progress.message) || event.message;
    if (message) card.appendChild(el("div", "message", message));
    if (event.error) card.appendChild(el("div", "message", humanError(event.error).text));
    appendEventActions(card, event, { details: true });
    return card;
  }

  function header(state) {
    const head = el("div", "header");
    const health = state.health && state.health.status;
    const offline = !state.connected || state.mode === "off";
    const warn = health === "degraded" || health === "disabled";
    const dot = el("span", `dot${offline ? " offline" : warn ? " warn" : ""}`);
    head.appendChild(dot);
    head.appendChild(el("span", "title", "Ibis"));
    const running = state.summary ? state.summary.running + state.summary.queued : 0;
    const bits = [];
    bits.push(state.mode === "off" ? "disabled" : state.connected ? "live" : "reconnecting");
    if (running > 0) bits.push(`${running} running`);
    if (state.summary && state.summary.failed > 0) {
      bits.push(`${state.summary.failed} needs attention`);
    }
    if (health === "ok") bits.push("runtime ok");
    else if (health && health !== "disabled") bits.push(`runtime ${health}`);
    head.appendChild(el("span", "meta", bits.join(" · ")));

    const actions = el("div", "header-actions");
    actions.appendChild(actionButton("Operations", "openOperations", {}));
    actions.appendChild(actionButton("Refresh", "refresh", {}));
    const menu = el("details", "menu");
    const summary = el("summary", "", "?");
    summary.setAttribute("aria-label", "Ibis status and usage");
    menu.appendChild(summary);
    const body = el("div", "menu-body");
    body.appendChild(actionButton("Status", "status", {}));
    body.appendChild(actionButton("Usage", "openRuntime", {}));
    body.appendChild(actionButton("Sync Copilot memory", "syncCopilot", {}));
    body.appendChild(actionButton("Settings", "settings", {}));
    menu.appendChild(body);
    actions.appendChild(menu);
    head.appendChild(actions);
    return head;
  }

  function emptyState(state) {
    const wrapper = el("div", "section empty-section");
    if (state.mode === "off") {
      wrapper.appendChild(
        el("div", "empty", "Live activity is disabled (ibis.activity.enabled=false)."),
      );
      return wrapper;
    }
    if (!state.connected && state.lastError) {
      wrapper.appendChild(el("div", "empty", `Reconnecting… ${state.lastError}`));
    }
    wrapper.appendChild(el("div", "empty", "Nothing running right now."));
    wrapper.appendChild(
      el(
        "div",
        "hint",
        "Ask your agent to use Ibis; new memories and automatic tasks appear here as they happen.",
      ),
    );
    const actions = el("div", "actions");
    actions.appendChild(actionButton("Open operations", "openOperations", {}, "primary"));
    actions.appendChild(actionButton("Write a memory", "remember", {}));
    actions.appendChild(actionButton("Search memory", "searchMemory", {}));
    wrapper.appendChild(actions);
    return wrapper;
  }

  function formatBytes(value) {
    const n = Number(value);
    if (!Number.isFinite(n) || n < 0) return "n/a";
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let size = n;
    let index = 0;
    while (size >= 1024 && index < units.length - 1) {
      size /= 1024;
      index += 1;
    }
    return `${size.toFixed(index === 0 ? 0 : 1)} ${units[index]}`;
  }

  function formatUptime(seconds) {
    const total = Math.max(0, Number(seconds) || 0);
    if (total < 60) return `${Math.round(total)}s`;
    const minutes = Math.floor(total / 60);
    if (minutes < 60) return `${minutes}m`;
    const hours = Math.floor(minutes / 60);
    const rest = minutes % 60;
    if (hours < 48) return `${hours}h ${rest}m`;
    return `${Math.floor(hours / 24)}d ${hours % 24}h`;
  }

  function formatMs(value) {
    const n = Number(value);
    return Number.isFinite(n) ? `${n.toFixed(1)} ms` : "n/a";
  }

  function kv(label, value) {
    const row = el("div", "kv");
    row.appendChild(el("span", "k", label));
    row.appendChild(el("span", "v", value === undefined || value === null || value === "" ? "n/a" : value));
    return row;
  }

  function topologyCard(title, children) {
    const card = el("div", "topology-card");
    card.appendChild(el("div", "topology-title", title));
    for (const child of children) {
      if (child) card.appendChild(child);
    }
    return card;
  }

  // ---- humanization -----------------------------------------------------

  function humanProtocol(value) {
    const raw = String(value || "").trim();
    if (!raw) return "";
    const map = {
      streamable_http: "HTTP",
      streamablehttp: "HTTP",
      http: "HTTP",
      stdio: "stdio",
      sse: "SSE",
    };
    return map[raw.toLowerCase()] || prettify(raw);
  }

  function humanTransport(value) {
    const raw = String(value || "").trim();
    if (!raw) return "";
    const map = {
      streamable_http: "HTTP",
      http: "HTTP",
      stdio: "stdio",
      sse: "SSE",
      process: "process",
    };
    return map[raw.toLowerCase()] || prettify(raw);
  }

  function humanDuty(value) {
    const raw = String(value || "").trim();
    if (!raw) return "";
    const map = {
      primary: "Primary",
      secondary: "Standby",
      standby: "Standby",
      writer: "Writer",
      reader: "Reader",
      worker: "Worker",
      coordinator: "Coordinator",
    };
    return map[raw.toLowerCase()] || prettify(raw);
  }

  function humanRole(value) {
    const raw = String(value || "").trim();
    if (!raw) return "";
    const map = {
      standalone: "Standalone",
      personal: "Personal",
      server: "Team server",
      plugin: "Plugin",
      leader: "Leader",
      follower: "Follower",
    };
    return map[raw.toLowerCase()] || prettify(raw);
  }

  function humanMode(value) {
    const raw = String(value || "").trim();
    if (!raw) return "";
    const map = {
      standalone: "standalone",
      embedded: "embedded",
      remote: "remote",
      server: "team server",
      personal: "personal",
      plugin: "plugin",
    };
    return map[raw.toLowerCase()] || prettify(raw);
  }

  /** `"3 calls"` or `""` when the counter is zero (no useless zeros). */
  function countBit(value, suffix) {
    const n = Number(value) || 0;
    return n > 0 ? `${n} ${suffix}` : "";
  }

  function pairBit(a, b) {
    const left = Number(a) || 0;
    const right = Number(b) || 0;
    if (!left && !right) return "";
    return `${left} / ${right}`;
  }

  function statusTone(status) {
    if (status === "error") return "error";
    if (status === "running" || status === "queued") return "warn";
    if (status === "cancelled") return "muted";
    return "ok";
  }

  function statusGlyph(event) {
    switch (event.status) {
      case "running":
        return "⟳";
      case "queued":
        return "◷";
      case "error":
        return "!";
      case "cancelled":
        return "×";
      default:
        return "●";
    }
  }

  // ---- product status strip --------------------------------------------

  function statusStrip(state) {
    const topology = state.topology || {};
    const server = topology.server || {};
    const database = topology.database || {};
    const ai = topology.ai || {};
    const health = topology.health || state.health || {};
    const clients = Array.isArray(topology.clients) ? topology.clients : [];
    const healthStatus = String(health.status || "").toLowerCase();
    const degraded = healthStatus === "degraded" || healthStatus === "error";
    const chips = [];
    const add = (label, value, tone) => {
      if (value) chips.push({ label, value, tone });
    };
    add("runtime", state.connected ? "live" : "offline", state.connected ? "ok" : "error");
    if (database.mode) {
      add("db", database.connected ? "ok" : "down", database.connected ? "ok" : "error");
    }
    if (ai.reasoning || ai.embedding) {
      const ready = Boolean(ai.reasoning && ai.reasoning.functional);
      add("ai", ready ? "ready" : "not ready", ready ? "ok" : "warn");
    }
    if (healthStatus) {
      add(
        "health",
        healthStatus,
        healthStatus === "ok" ? "ok" : healthStatus === "disabled" ? "muted" : "warn",
      );
    }
    if (clients.length) {
      add(
        "clients",
        String(clients.length),
        clients.some((client) => client.status === "stale") ? "warn" : "ok",
      );
    }
    if (!chips.length) return null;
    const wrap = el("div", "status-strip");
    wrap.id = "section-status";
    const line = el("div", "strip-line");
    for (const chip of chips) {
      const item = el("span", `chip ${chip.tone || ""}`.trim());
      item.appendChild(el("span", "chip-label", chip.label));
      item.appendChild(el("span", "chip-value", chip.value));
      line.appendChild(item);
    }
    line.appendChild(actionButton(degraded ? "Runtime" : "Details", "openRuntime", {}, degraded ? "primary" : ""));
    wrap.appendChild(line);
    if (degraded) {
      const warnings = Array.isArray(health.warnings)
        ? health.warnings
        : Array.isArray(state.health && state.health.warnings)
          ? state.health.warnings
          : [];
      if (warnings.length) wrap.appendChild(el("div", "strip-warning", warnings[0]));
      if (server.role) {
        wrap.appendChild(
          el(
            "div",
            "strip-meta",
            [humanRole(server.role), server.version, formatUptime(server.uptime_secs)]
              .filter(Boolean)
              .join(" · "),
          ),
        );
      }
    }
    return wrap;
  }

  // ---- workspace onboarding --------------------------------------------

  function workspaceRepoLabel(repo) {
    if (!repo || !repo.in_ibis) return "not in Ibis";
    const memories = Number(repo.memories) || 0;
    if (memories === 0) return "in Ibis · no memories";
    return `${memories} memories`;
  }

  function workspaceSection(state) {
    const workspace = state.workspace;
    if (!workspace || !workspace.needed) return null;
    const wrap = el("div", "section workspace");
    wrap.id = "section-workspace";
    const head = el("div", "section-head");
    head.appendChild(el("span", "", "Workspace"));
    head.appendChild(actionButton("Refresh", "workspaceRefresh", {}));
    wrap.appendChild(head);
    if (workspace.error) {
      wrap.appendChild(el("div", "message", workspace.error));
    }
    const repos = Array.isArray(workspace.repos) ? workspace.repos : [];
    if (!repos.length) {
      wrap.appendChild(
        el("div", "hint", "Open a folder so Ibis can index this project."),
      );
      return wrap;
    }
    for (const repo of repos.slice(0, 4)) {
      const row = el("div", "line");
      const main = el("div", "line-main");
      const ok = repo.in_ibis && Number(repo.memories || 0) > 0;
      main.appendChild(el("span", `dot ${ok ? "ok" : "warn"}`));
      main.appendChild(el("span", "line-title", repo.name));
      main.appendChild(tag(workspaceRepoLabel(repo), "muted"));
      main.appendChild(actionButton("Scan", "workspaceScan", { repo: repo.name }));
      main.appendChild(actionButton("Import", "workspaceImport", { repo: repo.name }));
      row.appendChild(main);
      wrap.appendChild(row);
    }
    return wrap;
  }

  // ---- runtime view -----------------------------------------------------

  function runtimeServer(topology) {
    const server = topology.server || {};
    const duties = Array.isArray(server.duties)
      ? server.duties.map(humanDuty).filter(Boolean)
      : [];
    return topologyCard("Server", [
      kv("Role", humanRole(server.role)),
      kv("Version", server.version),
      kv("Uptime", formatUptime(server.uptime_secs)),
      kv(
        "Mode",
        [humanMode(server.mode), server.port ? `:${server.port}` : ""]
          .filter(Boolean)
          .join(" "),
      ),
      kv("Duties", duties.join(", ")),
      kv("Leases / peers", pairBit(server.leases, server.peers)),
      kv("Updated", relative(topology.generated_at)),
    ]);
  }

  function clientDiagnostics(client) {
    return JSON.stringify(
      {
        id: client.id,
        name: client.name,
        version: client.version,
        protocol: client.protocol,
        transport: client.transport,
        actor: client.actor || null,
        status: client.status,
        connected_at: client.connected_at,
        last_seen: client.last_seen,
        tool_calls: client.tool_calls,
        errors: client.errors,
        last_tool: client.last_tool || null,
      },
      null,
      2,
    );
  }

  function clientSessionRow(client) {
    const row = el("div", "client-row");
    row.appendChild(el("span", `dot ${client.status === "stale" ? "warn" : "ok"}`));
    row.appendChild(el("span", "client-session", shortId(client.id)));
    row.appendChild(tag(humanProtocol(client.protocol) || "?", "muted"));
    row.appendChild(tag(humanTransport(client.transport) || "?", "muted"));
    const bits = [
      countBit(client.tool_calls, "calls"),
      countBit(client.errors, "errors"),
      `last ${relative(client.last_seen) || "n/a"}`,
    ].filter(Boolean);
    row.appendChild(el("span", "client-stats", bits.join(" · ")));
    row.title = [
      `${client.name || "MCP client"} ${client.version || ""}`.trim(),
      `protocol ${humanProtocol(client.protocol) || "?"} · ${humanTransport(client.transport) || "?"}`,
      `connected ${relative(client.connected_at) || "n/a"}`,
      `last tool ${client.last_tool || "n/a"}`,
    ].join("\n");
    const actions = el("div", "client-actions");
    actions.appendChild(
      actionButton("Copy diagnostics", "copyDiagnostics", {
        text: clientDiagnostics(client),
      }),
    );
    actions.appendChild(
      actionButton("Filter operations", "filterOperations", {
        actor: client.actor || "",
        client: client.name || "",
      }),
    );
    if (client.status === "stale") {
      actions.appendChild(actionButton("Forget", "forgetStale", { id: client.id }, "danger"));
    }
    row.appendChild(actions);
    return row;
  }

  function runtimeClients(state) {
    const topology = state.topology || {};
    const clients = Array.isArray(topology.clients) ? topology.clients : [];
    const hiddenStale = Boolean(state.operations && state.operations.hiddenStale);
    const visible = hiddenStale
      ? clients.filter((client) => client.status !== "stale")
      : clients;
    const sorted = [...visible].sort((a, b) => {
      const lastSeen = (b.last_seen || "").localeCompare(a.last_seen || "");
      if (clientSort === "status") {
        const rank = (client) => (client.status === "stale" ? 0 : 1);
        return rank(a) - rank(b) || lastSeen;
      }
      if (clientSort === "errors") {
        return (Number(b.errors) || 0) - (Number(a.errors) || 0) || lastSeen;
      }
      return lastSeen;
    });
    const wrap = el("div", "topology-card clients-card");
    const head = el("div", "topology-title");
    head.appendChild(el("span", "", "MCP clients"));
    head.appendChild(el("span", "count", String(visible.length)));
    const sortSelect = document.createElement("select");
    sortSelect.className = "client-sort";
    sortSelect.dataset.focus = "client-sort";
    sortSelect.setAttribute("aria-label", "Sort MCP clients");
    for (const [value, label] of [
      ["activity", "Sort: activity"],
      ["status", "Sort: status"],
      ["errors", "Sort: errors"],
    ]) {
      const option = document.createElement("option");
      option.value = value;
      option.textContent = label;
      sortSelect.appendChild(option);
    }
    sortSelect.value = clientSort;
    sortSelect.addEventListener("change", () => {
      clientSort = sortSelect.value;
      render(current);
    });
    head.appendChild(sortSelect);
    const toggle = el("label", "inline-toggle");
    const check = document.createElement("input");
    check.type = "checkbox";
    check.checked = hiddenStale;
    check.dataset.focus = "hide-stale";
    check.addEventListener("change", () => {
      vscode.postMessage({ type: "action", action: "hideStale", hidden: check.checked });
    });
    toggle.appendChild(check);
    toggle.appendChild(document.createTextNode("Hide stale"));
    head.appendChild(toggle);
    wrap.appendChild(head);
    if (!visible.length) {
      wrap.appendChild(
        el(
          "div",
          "hint",
          clients.length
            ? "No live client sessions (stale hidden)."
            : "No MCP client sessions connected.",
        ),
      );
      return wrap;
    }
    const byActor = new Map();
    for (const client of sorted) {
      const actor = actorLabel(client.actor, state.actor) || "unknown";
      if (!byActor.has(actor)) byActor.set(actor, new Map());
      const key = `${client.name || "unknown client"} ${client.version || ""}`.trim();
      const groups = byActor.get(actor);
      if (!groups.has(key)) groups.set(key, []);
      groups.get(key).push(client);
    }
    for (const [actor, groups] of byActor) {
      const actorEl = document.createElement("details");
      actorEl.className = "client-actor";
      actorEl.open = true;
      const summary = el("summary", "client-actor-head");
      summary.appendChild(el("span", "client-actor-name", actor));
      summary.appendChild(el("span", "count", `${groups.size} client(s)`));
      actorEl.appendChild(summary);
      for (const [key, rows] of groups) {
        const stale = rows.filter((row) => row.status === "stale").length;
        const errors = rows.reduce((sum, row) => sum + (Number(row.errors) || 0), 0);
        const group = document.createElement("details");
        group.className = "client-group";
        group.open = rows.length <= 3;
        const groupHead = el("summary", "client-group-head");
        groupHead.appendChild(el("span", "client-group-name", key));
        groupHead.appendChild(el("span", "count", `${rows.length} session(s)`));
        if (stale) groupHead.appendChild(tag(`${stale} stale`, "warn"));
        if (errors) groupHead.appendChild(tag(`${errors} errors`, "bad"));
        group.appendChild(groupHead);
        for (const row of rows) group.appendChild(clientSessionRow(row));
        actorEl.appendChild(group);
      }
      wrap.appendChild(actorEl);
    }
    return wrap;
  }

  function runtimeDatabase(topology) {
    const database = topology.database || {};
    const tableRows = Array.isArray(database.tables) ? database.tables : [];
    const tableSummary = tableRows
      .slice(0, 6)
      .map((row) => `${row.table} ${row.rows}`)
      .join(" · ");
    return topologyCard("Database", [
      kv("Mode", humanMode(database.mode)),
      kv("Connected", database.connected ? "yes" : "no"),
      kv("Sidecar", database.sidecar ? "up" : "down"),
      kv("Latency", formatMs(database.latency_ms)),
      kv("Size", formatBytes(database.size_bytes)),
      kv("Journal", formatBytes(database.journal_bytes)),
      tableSummary ? kv("Tables", tableSummary) : null,
    ]);
  }

  function runtimeAi(topology) {
    const ai = topology.ai || {};
    const providerRows = Array.isArray(ai.providers) ? ai.providers : [];
    const endpointRows = Array.isArray(ai.endpoints) ? ai.endpoints : [];
    const children = [
      kv(
        "Reasoning",
        `${ai.reasoning ? ai.reasoning.provider : "?"} · ${
          ai.reasoning ? ai.reasoning.model : "?"
        }${ai.reasoning && ai.reasoning.functional ? "" : " (not ready)"}`,
      ),
      kv(
        "Embedding",
        `${ai.embedding ? ai.embedding.provider : "?"} · ${
          ai.embedding ? ai.embedding.model : "?"
        }${ai.embedding && ai.embedding.functional ? "" : " (not ready)"}`,
      ),
      kv("Calls / errors", pairBit(ai.calls, ai.errors)),
      kv("Tokens", Number(ai.tokens) ? String(ai.tokens) : ""),
      kv("Latency p95", formatMs(ai.latency_p95_ms)),
    ];
    if (providerRows.length) {
      for (const row of providerRows.slice(0, 8)) {
        const bits = [
          countBit(row.calls, "calls"),
          countBit(row.errors, "errors"),
          countBit(row.tokens, "tokens"),
          Number.isFinite(Number(row.latency_p95_ms))
            ? formatMs(row.latency_p95_ms)
            : "",
        ].filter(Boolean);
        children.push(kv(row.id, bits.join(" · ")));
      }
    } else {
      children.push(el("div", "hint", "No AI calls recorded yet."));
    }
    if (endpointRows.length) {
      const endpoints = endpointRows
        .slice(0, 8)
        .map(
          (endpoint) =>
            `${endpoint.name} (${endpoint.kind}${endpoint.host ? ` · ${endpoint.host}` : ""})`,
        )
        .join(" · ");
      children.push(kv("Endpoints", endpoints));
    }
    return topologyCard("AI providers", children);
  }

  function runtimeHealth(topology) {
    const health = topology.health || {};
    const children = [kv("Status", health.status)];
    const advice = Array.isArray(health.advice) ? health.advice.length : 0;
    if (advice) children.push(kv("Advice", String(advice)));
    for (const warning of (health.warnings || []).slice(0, 4)) {
      children.push(el("div", "hint", warning));
    }
    return topologyCard("Health", children);
  }

  function runtimeUsage(state) {
    const rows = Array.isArray(state.usage) ? state.usage : [];
    const children = rows.map((row) => kv(row.title, row.description));
    const wrap = topologyCard("Usage", children);
    wrap.id = "section-usage";
    return wrap;
  }

  function renderRuntime(state) {
    if (captureRoot) captureRoot.remove();
    if (searchRoot) searchRoot.remove();
    app.appendChild(header(state));
    const topology = state.topology;
    if (!topology) {
      app.appendChild(
        el(
          "div",
          "empty",
          "Topology is unavailable. Start the runtime or check Settings.",
        ),
      );
      return;
    }
    const grid = el("div", "runtime-grid");
    grid.appendChild(runtimeServer(topology));
    grid.appendChild(runtimeClients(state));
    grid.appendChild(runtimeDatabase(topology));
    grid.appendChild(runtimeAi(topology));
    grid.appendChild(runtimeHealth(topology));
    grid.appendChild(runtimeUsage(state));
    app.appendChild(grid);
  }

  // ---- operations panel -------------------------------------------------

  function syncOpsFilters(state) {
    const incoming = (state.operations && state.operations.filter) || {
      actor: "",
      client: "",
    };
    const signature = `${incoming.actor || ""}|${incoming.client || ""}`;
    if (signature !== opsFilterSignature) {
      opsFilterSignature = signature;
      opsFilters.actor = incoming.actor || "";
      opsFilters.client = incoming.client || "";
    }
  }

  function collectOpsRows(state) {
    const dismissed = new Set(
      ((state.operations && state.operations.dismissed) || []).map((entry) => entry.id),
    );
    const events = (state.events || []).filter((event) => !dismissed.has(event.id));
    const actors = [...new Set(events.map((event) => event.actor).filter(Boolean))].sort();
    const clients = [
      ...new Set(events.map((event) => event.client_name).filter(Boolean)),
    ].sort();
    const rows = events
      .filter((event) => {
        if (opsFilters.status && event.status !== opsFilters.status) return false;
        if (opsFilters.kind && event.kind !== opsFilters.kind) return false;
        if (opsFilters.actor && event.actor !== opsFilters.actor) return false;
        if (
          opsFilters.client &&
          event.client_name !== opsFilters.client &&
          event.client_id !== opsFilters.client
        ) {
          return false;
        }
        if (opsFilters.project && event.project !== opsFilters.project) return false;
        if (
          state.showFinished === false &&
          event.status === "ok" &&
          event.kind !== "memory"
        ) {
          return false;
        }
        if (
          opsFilters.recent &&
          !["ok", "error", "cancelled"].includes(event.status)
        ) {
          return false;
        }
        if (opsFilters.query) {
          const haystack = [
            toolLabel(event),
            event.project || "",
            event.actor || "",
            event.client_name || "",
            event.message || "",
            event.error || "",
          ]
            .join(" ")
            .toLowerCase();
          if (!haystack.includes(opsFilters.query.toLowerCase())) return false;
        }
        return true;
      })
      .sort((a, b) => {
        const rank = (event) =>
          event.status === "running" ? 0 : event.status === "queued" ? 1 : 2;
        const byRank = rank(a) - rank(b);
        if (byRank !== 0) return byRank;
        return (Number(b.seq) || 0) - (Number(a.seq) || 0);
      });
    return { rows, events, actors, clients };
  }

  function filterSelect(label, value, options, onChange, focusKey) {
    const wrap = el("label", "filter-field");
    wrap.appendChild(el("span", "filter-label", label));
    const select = document.createElement("select");
    select.dataset.focus = focusKey;
    for (const option of options) {
      const node = document.createElement("option");
      node.value = option.value;
      node.textContent = option.label;
      select.appendChild(node);
    }
    select.value = value;
    select.addEventListener("change", () => onChange(select.value));
    wrap.appendChild(select);
    return wrap;
  }

  function filterInput(label, value, placeholder, onChange, focusKey) {
    const wrap = el("label", "filter-field");
    wrap.appendChild(el("span", "filter-label", label));
    const input = document.createElement("input");
    input.type = "text";
    input.value = value;
    input.placeholder = placeholder;
    input.dataset.focus = focusKey;
    input.addEventListener("input", () => onChange(input.value));
    wrap.appendChild(input);
    return wrap;
  }

  function operationsToolbar(state, data) {
    const bar = el("div", "ops-toolbar");
    const update = (key) => (value) => {
      opsFilters[key] = value;
      render(current);
    };
    bar.appendChild(
      filterSelect(
        "Status",
        opsFilters.status,
        [
          { value: "", label: "All statuses" },
          { value: "running", label: "Running" },
          { value: "queued", label: "Queued" },
          { value: "ok", label: "Done" },
          { value: "error", label: "Failed" },
          { value: "cancelled", label: "Cancelled" },
        ],
        update("status"),
        "ops-status",
      ),
    );
    bar.appendChild(
      filterSelect(
        "Kind",
        opsFilters.kind,
        [
          { value: "", label: "All kinds" },
          { value: "tool", label: "Tool" },
          { value: "task", label: "Task" },
          { value: "memory", label: "Memory" },
          { value: "log_analysis", label: "Log analysis" },
        ],
        update("kind"),
        "ops-kind",
      ),
    );
    const actorOptions = [{ value: "", label: "All actors" }].concat(
      data.actors.map((actor) => ({
        value: actor,
        label: actorLabel(actor, state.actor) || actor,
      })),
    );
    bar.appendChild(
      filterSelect("Actor", opsFilters.actor, actorOptions, update("actor"), "ops-actor"),
    );
    const clientOptions = [{ value: "", label: "All clients" }].concat(
      data.clients.map((client) => ({ value: client, label: client })),
    );
    bar.appendChild(
      filterSelect("Client", opsFilters.client, clientOptions, update("client"), "ops-client"),
    );
    bar.appendChild(
      filterInput("Project", opsFilters.project, "any", update("project"), "ops-project"),
    );
    bar.appendChild(
      filterInput("Search", opsFilters.query, "operation, client, message", update("query"), "ops-query"),
    );
    const recent = el("label", "inline-toggle");
    const check = document.createElement("input");
    check.type = "checkbox";
    check.checked = opsFilters.recent;
    check.dataset.focus = "ops-recent";
    check.addEventListener("change", () => {
      opsFilters.recent = check.checked;
      render(current);
    });
    recent.appendChild(check);
    recent.appendChild(document.createTextNode("Recent only"));
    bar.appendChild(recent);
    const dismissed = ((state.operations && state.operations.dismissed) || []).length;
    if (dismissed) {
      bar.appendChild(
        actionButton(`Clear hidden (${dismissed})`, "clearDismissed", {}),
      );
    }
    return bar;
  }

  function selectOpsRow(id) {
    selectedOpsId = id;
    render(current);
  }

  function opsRow(event, state) {
    const selected = selectedOpsId === event.id;
    const row = el("div", `ops-row${selected ? " selected" : ""}`);
    row.tabIndex = 0;
    row.setAttribute("role", "button");
    row.setAttribute("aria-pressed", selected ? "true" : "false");
    row.dataset.id = event.id;
    row.addEventListener("click", () => selectOpsRow(event.id));
    row.addEventListener("keydown", (keyEvent) => {
      if (keyEvent.key === "Enter" || keyEvent.key === " ") {
        keyEvent.preventDefault();
        selectOpsRow(event.id);
      }
    });
    const status = el(
      "span",
      `ops-status ${statusTone(event.status)}`,
      statusGlyph(event),
    );
    status.setAttribute("aria-label", statusLabel(event.status));
    row.appendChild(status);
    row.appendChild(el("span", "ops-title", toolLabel(event)));
    row.appendChild(
      el(
        "span",
        "ops-client",
        [actorLabel(event.actor, state.actor), event.client_name]
          .filter(Boolean)
          .join(" · ") || "—",
      ),
    );
    row.appendChild(
      el("span", "ops-project", projectLabel(event.project, state.workspaceName) || "—"),
    );
    row.appendChild(el("span", "ops-when", relative(event.ts)));
    return row;
  }

  function operationsList(state, data) {
    const list = el("div", "ops-list");
    if (!data.rows.length) {
      list.appendChild(el("div", "hint", "No operations match the filters."));
      return list;
    }
    const table = el("div", "ops-table");
    const head = el("div", "ops-head");
    for (const label of ["", "Operation", "Client", "Project", "When"]) {
      head.appendChild(el("span", "", label));
    }
    table.appendChild(head);
    for (const event of data.rows.slice(0, 200)) {
      table.appendChild(opsRow(event, state));
    }
    list.appendChild(table);
    if (data.rows.length > 200) {
      list.appendChild(
        el("div", "hint", `${data.rows.length - 200} older rows are outside the 200-row cap.`),
      );
    }
    return list;
  }

  function operationsDetail(state, data) {
    const detail = el("div", "ops-detail");
    const event = data.rows.find((row) => row.id === selectedOpsId);
    if (!event) {
      detail.appendChild(
        el("div", "hint", "Select an operation to see its details."),
      );
      return detail;
    }
    detail.appendChild(el("div", "ops-detail-head", toolLabel(event)));
    detail.appendChild(detailsPanel(event));
    const actions = eventActions(event, { details: false });
    if (event.kind === "task") {
      actions.appendChild(actionButton("Archive", "archiveRow", { id: event.id }, "danger"));
    }
    actions.appendChild(actionButton("Dismiss", "dismiss", { id: event.id }));
    detail.appendChild(actions);
    return detail;
  }

  function collapsible(title, node) {
    const details = document.createElement("details");
    details.className = "section collapsible";
    const summary = el("summary", "section-head");
    summary.appendChild(el("span", "", title));
    details.appendChild(summary);
    details.appendChild(node);
    return details;
  }

  function renderOperations(state) {
    syncOpsFilters(state);
    app.appendChild(header(state));
    const data = collectOpsRows(state);
    const ops = el("div", "ops");
    ops.appendChild(operationsToolbar(state, data));
    const body = el("div", "ops-body");
    body.appendChild(operationsList(state, data));
    body.appendChild(operationsDetail(state, data));
    ops.appendChild(body);
    app.appendChild(ops);
    if (captureRoot) app.appendChild(collapsible("New memory", captureRoot));
    if (searchRoot) app.appendChild(collapsible("Find memory", searchRoot));
    syncSearchBox();
    if (searchState.query) app.appendChild(searchSection(state));
  }

  // ---- sidebar ----------------------------------------------------------

  function discoveryRow(event, state) {
    const row = el("div", "line");
    const main = el("div", "line-main");
    main.appendChild(el("span", "dot ok"));
    main.appendChild(el("span", "line-title", toolLabel(event)));
    const project = projectLabel(event.project, state.workspaceName);
    if (project) main.appendChild(tag(project, "muted"));
    main.appendChild(el("span", "line-time", relative(event.ts)));
    const chevron = actionButton(
      openDetails.has(event.id) ? "▾" : "▸",
      "toggleDetails",
      { id: event.id },
      "chevron",
    );
    chevron.setAttribute("aria-expanded", openDetails.has(event.id) ? "true" : "false");
    main.appendChild(chevron);
    row.appendChild(main);
    if (openDetails.has(event.id)) row.appendChild(detailsPanel(event));
    return row;
  }

  function footerActions() {
    const wrap = el("div", "footer-actions");
    wrap.appendChild(actionButton("Open operations", "openOperations", {}));
    wrap.appendChild(actionButton("Memory view", "openMemoryView", {}));
    return wrap;
  }

  function renderSidebar(state) {
    if (captureRoot) captureRoot.remove();
    if (searchRoot) searchRoot.remove();
    app.appendChild(header(state));
    const workspace = workspaceSection(state);
    if (workspace) app.appendChild(workspace);

    const events = Array.isArray(state.events) ? state.events : [];
    const now = Date.now();
    const attention = events
      .filter((event) => {
        if (event.status !== "error") return false;
        const time = Date.parse(event.ts || "");
        return !Number.isFinite(time) || now - time < 10 * 60 * 1000;
      })
      .reverse();
    const pending = Array.isArray(state.pending) ? state.pending : [];
    const logAttention = (Array.isArray(state.logSources) ? state.logSources : [])
      .filter(
        (source) =>
          String(source.state || "").toLowerCase() === "review" ||
          Number(source.anomalies) > 0,
      )
      .slice(0, 2);
    const running = events
      .filter((event) => event.status === "running" || event.status === "queued")
      .sort(
        (a, b) =>
          (a.status === "running" ? -1 : 1) - (b.status === "running" ? -1 : 1),
      );
    const discoveries = events
      .filter((event) => event.kind === "memory" && event.status === "ok")
      .slice(-5)
      .reverse();

    const attentionTotal = attention.length + pending.length + logAttention.length;
    if (attentionTotal) {
      const children = [
        ...attention.slice(0, 3).map((event) => attentionCard(event, state)),
        ...pending.slice(0, 2).map(reviewCard),
        ...logAttention.map(logSourceCard),
      ];
      if (attentionTotal > children.length) {
        children.push(
          actionButton("Open all in operations", "openOperations", {}),
        );
      }
      app.appendChild(section("Needs attention", attentionTotal, children));
    }
    if (running.length) {
      const children = running.slice(0, 3).map((event) => runningCard(event, state));
      if (running.length > 3) {
        children.push(
          actionButton(
            `Open all ${running.length} in progress`,
            "openOperations",
            {},
          ),
        );
      }
      app.appendChild(section("In progress", running.length, children));
    }
    if (discoveries.length) {
      app.appendChild(
        section(
          "New discoveries",
          discoveries.length,
          discoveries.map((event) => discoveryRow(event, state)),
        ),
      );
    }

    const strip = statusStrip(state);
    if (strip) app.appendChild(strip);

    if (
      !attention.length &&
      !pending.length &&
      !logAttention.length &&
      !running.length &&
      !discoveries.length &&
      !strip
    ) {
      app.appendChild(emptyState(state));
    }
    app.appendChild(footerActions());
  }

  function render(state) {
    current = state;
    const active = document.activeElement;
    const focusKey = active && active.dataset ? active.dataset.focus : null;
    const selectionStart =
      active && typeof active.selectionStart === "number" ? active.selectionStart : null;
    const selectionEnd =
      active && typeof active.selectionEnd === "number" ? active.selectionEnd : null;
    app.textContent = "";
    const view = state.view || "sidebar";
    if (view === "operations") {
      renderOperations(state);
    } else if (view === "runtime") {
      renderRuntime(state);
    } else {
      renderSidebar(state);
    }
    if (captureRoot) {
      const select = captureRoot.querySelector("select");
      if (select && !captureBusy && !select.dataset.userPicked) {
        const preferred = state.defaultKind && state.defaultKind !== "ask" ? state.defaultKind : "fact";
        if ([...select.options].some((option) => option.value === preferred)) {
          select.value = preferred;
        }
      }
    }
    restoreFocus(focusKey, selectionStart, selectionEnd);
  }
  function restoreFocus(key, start, end) {
    if (!key) return;
    const target = app.querySelector(`[data-focus="${key}"]`);
    if (!target) return;
    target.focus({ preventScroll: true });
    if (start !== null && typeof target.setSelectionRange === "function") {
      try {
        target.setSelectionRange(start, end);
      } catch {
        /* input type without selection support */
      }
    }
  }

  function saveInline() {
    if (!editingMemory) return;
    const access = editability(editingMemory, current);
    if (!access.ok) {
      editingMemory.status = access.reason;
      render(current);
      return;
    }
    const content = String(editingMemory.content || "").trim();
    if (!content) {
      editingMemory.status = "Add some content first.";
      render(current);
      return;
    }
    editingMemory.status = "Saving…";
    render(current);
    vscode.postMessage({
      type: "action",
      action: "saveMemory",
      memory: editingMemory.id,
      title: String(editingMemory.title || "").trim(),
      content,
      note: String(editingMemory.note || "").trim(),
    });
  }

  function buildSearch() {
    if (!searchRoot) return;
    searchRoot.textContent = "";
    const section = el("div", "section search-section");
    const head = el("div", "section-head");
    head.appendChild(el("span", "", "Find memory"));
    section.appendChild(head);

    const box = el("div", "search-box");
    const icon = el("span", "search-icon", "⌕");
    const input = document.createElement("input");
    input.type = "search";
    input.placeholder = "Search memories";
    input.setAttribute("aria-label", "Search memories");
    input.dataset.focus = "search-query";
    const spinner = el("span", "search-spinner spin", "⟳");
    spinner.style.display = "none";
    const clear = el("button", "search-clear", "×");
    clear.type = "button";
    clear.title = "Clear search";
    clear.style.display = "none";

    const clearSearch = () => {
      if (searchTimer) {
        clearTimeout(searchTimer);
        searchTimer = null;
      }
      input.value = "";
      searchState = { query: "", results: null, loading: false, error: "" };
      render(current);
    };
    const run = () => {
      const query = input.value.trim();
      if (!query) {
        clearSearch();
        return;
      }
      if (searchTimer) {
        clearTimeout(searchTimer);
        searchTimer = null;
      }
      searchState = { query, results: null, loading: true, error: "" };
      render(current);
      vscode.postMessage({ type: "action", action: "search", query });
    };
    input.addEventListener("input", () => {
      const query = input.value.trim();
      if (clear) clear.style.display = query ? "" : "none";
      if (searchTimer) clearTimeout(searchTimer);
      if (!query) {
        searchState = { query: "", results: null, loading: false, error: "" };
        render(current);
        return;
      }
      if (query.length < 2) return;
      searchTimer = setTimeout(run, 300);
    });
    input.addEventListener("keydown", (event) => {
      if (event.key === "Enter") {
        event.preventDefault();
        run();
      } else if (event.key === "Escape") {
        event.preventDefault();
        clearSearch();
      }
    });
    clear.addEventListener("click", clearSearch);

    box.appendChild(icon);
    box.appendChild(input);
    box.appendChild(spinner);
    box.appendChild(clear);
    section.appendChild(box);
    searchRoot.appendChild(section);
    searchRoot._input = input;
    searchRoot._spinner = spinner;
    searchRoot._clear = clear;
  }

  function syncSearchBox() {
    if (!searchRoot) return;
    const input = searchRoot._input;
    const spinner = searchRoot._spinner;
    const clear = searchRoot._clear;
    if (spinner) spinner.style.display = searchState.loading ? "" : "none";
    if (clear) {
      clear.style.display = input && input.value.trim() ? "" : "none";
    }
  }

  function startSupersede(memory) {
    supersedeTarget = memory;
    if (!captureRoot) return;
    if (captureRoot._title) {
      captureRoot._title.value =
        memory.title || `Corrected ${kindLabel(memory.kind || "memory")}`;
    }
    if (captureRoot._content) captureRoot._content.value = memory.content || "";
    const select = captureRoot.querySelector("select");
    if (select && memory.kind) {
      const value = String(memory.kind);
      if (![...select.options].some((option) => option.value === value)) {
        const option = document.createElement("option");
        option.value = value;
        option.textContent = kindLabel(value);
        select.appendChild(option);
      }
      select.value = value;
      select.dataset.userPicked = "1";
      select.disabled = true;
    }
    if (captureRoot._banner) captureRoot._banner.style.display = "";
    if (captureRoot._bannerText) {
      captureRoot._bannerText.textContent = `Superseding ${memoryLabel(memory)}. Save a corrected memory; the original is kept.`;
    }
    if (captureRoot._content) captureRoot._content.focus();
    captureRoot.scrollIntoView({ block: "nearest", behavior: "smooth" });
  }

  function clearSupersede() {
    supersedeTarget = null;
    if (!captureRoot) return;
    const select = captureRoot.querySelector("select");
    if (select) select.disabled = false;
    if (captureRoot._banner) captureRoot._banner.style.display = "none";
    if (captureRoot._bannerText) captureRoot._bannerText.textContent = "";
  }

  function buildCapture() {
    if (!captureRoot) return;
    captureRoot.textContent = "";
    const section = el("div", "section capture");
    const head = el("div", "section-head");
    head.appendChild(el("span", "", "Quick capture"));
    section.appendChild(head);

    const banner = el("div", "capture-banner");
    banner.style.display = "none";
    const bannerText = el("span", "capture-banner-text");
    const bannerCancel = el("button", "", "Cancel");
    bannerCancel.type = "button";
    bannerCancel.addEventListener("click", () => {
      clearSupersede();
      if (captureRoot._title) captureRoot._title.value = "";
      if (captureRoot._content) captureRoot._content.value = "";
    });
    banner.appendChild(bannerText);
    banner.appendChild(bannerCancel);
    section.appendChild(banner);

    const form = el("div", "capture-form");

    const select = document.createElement("select");
    select.setAttribute("aria-label", "Memory kind");
    select.dataset.focus = "capture-kind";
    for (const [value, label] of KIND_OPTIONS) {
      const option = document.createElement("option");
      option.value = value;
      option.textContent = label;
      select.appendChild(option);
    }
    select.value = "fact";
    select.addEventListener("change", () => {
      select.dataset.userPicked = "1";
    });

    const title = document.createElement("input");
    title.type = "text";
    title.placeholder = "Title (optional)";
    title.setAttribute("aria-label", "Memory title");
    title.dataset.focus = "capture-title";

    const content = document.createElement("textarea");
    content.rows = 2;
    content.placeholder = "What should future sessions know?";
    content.setAttribute("aria-label", "Memory content");
    content.dataset.focus = "capture-content";

    const row = el("div", "capture-row");
    row.appendChild(select);
    row.appendChild(title);
    const save = el("button", "primary", "Save memory");
    save.type = "button";
    const status = el("span", "capture-status");

    const actions = el("div", "actions");
    actions.appendChild(save);
    actions.appendChild(status);

    save.addEventListener("click", () => {
      if (captureBusy) return;
      const value = content.value.trim();
      if (!value) {
        status.textContent = "Add some content first.";
        status.className = "capture-status error";
        content.focus();
        return;
      }
      captureBusy = true;
      save.disabled = true;
      status.textContent = "Saving…";
      status.className = "capture-status";
      vscode.postMessage({
        type: "action",
        action: "quickAdd",
        kind: select.value,
        title: title.value.trim(),
        content: value,
        supersedes: supersedeTarget ? supersedeTarget.id : undefined,
      });
    });

    form.appendChild(row);
    form.appendChild(content);
    form.appendChild(actions);
    section.appendChild(form);
    captureRoot.appendChild(section);
    captureRoot._status = status;
    captureRoot._save = save;
    captureRoot._content = content;
    captureRoot._title = title;
    captureRoot._banner = banner;
    captureRoot._bannerText = bannerText;
  }

  window.addEventListener("message", (event) => {
    const message = event.data;
    if (!message) return;
    if (message.type === "state") {
      render(message.state);
      return;
    }
    if (message.type === "focusSection") {
      const target =
        document.getElementById(`section-${message.section}`) ||
        document.getElementById("section-status");
      if (target) {
        target.scrollIntoView({ block: "start" });
        target.classList.add("flash");
        setTimeout(() => target.classList.remove("flash"), 1400);
      }
      return;
    }
    if (message.type === "searchResults") {
      if (!searchState.query) return;
      if (message.query && message.query !== searchState.query) return;
      searchState = {
        query: message.query || searchState.query,
        results: message.ok ? message.results || [] : null,
        loading: false,
        error: message.ok ? "" : message.error || "Search unavailable.",
      };
      render(current);
      return;
    }
    if (message.type === "memoryDetail") {
      if (message.memory) {
        editingMemory = {
          id: message.memory.id,
          title: message.memory.title || "",
          content: message.memory.content || "",
          kind: message.memory.kind || "memory",
          owner: message.memory.owner || "",
          store: message.memory.store || "",
          visibility: message.memory.visibility || "",
          source: message.source || "",
          note: "",
          status: "",
        };
        render(current);
      }
      return;
    }
    if (message.type === "actionResult" && message.action === "saveMemory") {
      if (message.ok) {
        editingMemory = null;
      } else if (editingMemory) {
        editingMemory.status = message.message || "Could not save.";
      }
      render(current);
      return;
    }
    if (message.type === "actionResult" && message.action === "quickAdd") {
      captureBusy = false;
      const status = captureRoot && captureRoot._status;
      const save = captureRoot && captureRoot._save;
      if (save) save.disabled = false;
      if (status) {
        status.textContent = message.message || (message.ok ? "Saved." : "Could not save.");
        status.className = `capture-status ${message.ok ? "ok" : "error"}`;
      }
      if (message.ok && captureRoot) {
        clearSupersede();
        if (captureRoot._content) captureRoot._content.value = "";
        if (captureRoot._title) captureRoot._title.value = "";
      }
    }
  });

  document.addEventListener("click", (event) => {
    const button = event.target.closest("button[data-action]");
    if (!button) return;
    const action = button.dataset.action;
    if (action === "focusCapture" && captureRoot && captureRoot._content) {
      captureRoot._content.focus();
      return;
    }
    if (action === "editInline" && button.dataset.memory) {
      vscode.postMessage({
        type: "action",
        action: "loadMemory",
        memory: button.dataset.memory,
        source: button.closest(".result") ? "search" : "activity",
      });
      return;
    }
    if (action === "supersedeMemory" && button.dataset.memory) {
      const memory = (searchState.results || []).find((item) =>
        sameId(item.id, button.dataset.memory),
      );
      if (memory) startSupersede(memory);
      return;
    }
    if (action === "supersedeEditing" && editingMemory) {
      const memory = { ...editingMemory };
      editingMemory = null;
      startSupersede(memory);
      render(current);
      return;
    }
    if (action === "cancelInline") {
      editingMemory = null;
      render(current);
      return;
    }
    if (action === "saveInline") {
      saveInline();
      return;
    }
    if (action === "toggleDetails" && button.dataset.id) {
      const id = button.dataset.id;
      if (openDetails.has(id)) openDetails.delete(id);
      else openDetails.add(id);
      render(current);
      return;
    }
    const payload = { type: "action", action };
    for (const key of ["id", "memory", "op", "repo", "text", "actor", "client", "hidden"]) {
      if (button.dataset[key]) payload[key] = button.dataset[key];
    }
    vscode.postMessage(payload);
  });

  buildCapture();
  buildSearch();
  if (current) render(current);
  vscode.postMessage({ type: "ready" });
})();
