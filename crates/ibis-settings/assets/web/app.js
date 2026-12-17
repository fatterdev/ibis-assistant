// Ibis Assistant Settings SPA (WQ-8). Plain JS, no build step.
//
// Screens: Overview, Providers, Agents, Embeddings, Defaults, Migration,
// Diagnostics, Approvals and the Memory browser. Secrets are write-only: the
// API only returns masks, and an empty key field keeps the stored value.

const state = {
  data: null,
  editingEndpoint: null,
  loginTimers: new Map(),
  approvalsTimer: null,
  onboardingPreset: null,
  onboardingEmbeddingMode: "keep",
  projects: null,
};

const EMBED_KINDS = new Set(["openai_embed", "gemini", "ollama"]);
const AGENT_KINDS = new Set([
  "claude_code",
  "codex",
  "opencode",
  "muse",
  "antigravity",
  "pi",
]);

function el(id) {
  return document.getElementById(id);
}

async function api(path, options = {}) {
  const response = await fetch(path, options);
  const text = await response.text();
  let data = null;
  if (text) {
    try {
      data = JSON.parse(text);
    } catch {
      data = text;
    }
  }
  if (!response.ok) {
    const detail = data && data.error ? data.error : null;
    const message = detail && detail.message
      ? `${detail.code}: ${detail.message}${detail.action ? ` — ${detail.action}` : ""}`
      : (typeof data === "string" && data ? data : `HTTP ${response.status}`);
    throw new Error(message);
  }
  return data;
}

function post(path, body) {
  return api(path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body || {}),
  });
}

function node(tag, props = {}, ...children) {
  const element = document.createElement(tag);
  Object.entries(props).forEach(([key, value]) => {
    if (key === "class") element.className = value;
    else if (key === "text") element.textContent = value;
    else if (key === "dataset") Object.assign(element.dataset, value);
    else if (value !== undefined && value !== null) element.setAttribute(key, value);
  });
  children.flat().forEach((child) => {
    if (child === null || child === undefined) return;
    element.append(child instanceof Node ? child : document.createTextNode(String(child)));
  });
  return element;
}

function badge(text, kind = "") {
  return node("span", { class: `badge ${kind}`.trim(), text });
}

function showStatus(id, message, isError = false) {
  const target = el(id);
  if (!target) return;
  target.textContent = message;
  target.classList.toggle("error-text", isError);
}

// ---------------------------------------------------------------------------
// Tabs
// ---------------------------------------------------------------------------

document.querySelectorAll(".tab").forEach((tab) => {
  tab.addEventListener("click", () => {
    document.querySelectorAll(".tab").forEach((other) => other.classList.remove("active"));
    document.querySelectorAll(".screen").forEach((screen) => screen.classList.remove("active"));
    tab.classList.add("active");
    const screen = el(tab.dataset.screen);
    if (screen) screen.classList.add("active");
    if (tab.dataset.screen === "memory-section") {
      loadMemories().catch((error) => {
        el("memory-status-message").textContent = String(error);
      });
    }
    if (tab.dataset.screen === "approvals") {
      startApprovalsPolling();
    } else {
      stopApprovalsPolling();
    }
    if (tab.dataset.screen === "runtime-section") {
      loadRuntimeStatus().catch((error) => {
        el("runtime-status-message").textContent = String(error);
      });
    }
    if (tab.dataset.screen === "logs-section") {
      loadLogSources().catch((error) => {
        el("logs-status-message").textContent = String(error);
      });
    }
    if (tab.dataset.screen === "health-section") {
      loadHealth().catch((error) => {
        el("health-status-message").textContent = String(error);
      });
    }
  });
});

// ---------------------------------------------------------------------------
// Load + render
// ---------------------------------------------------------------------------

async function load() {
  // A full refresh re-renders the agent cards; stop any parked login pollers
  // so they do not write into detached DOM.
  state.loginTimers.forEach((timer) => clearInterval(timer));
  state.loginTimers.clear();
  state.data = await api("/api/v1/settings");
  renderAll();
}

function renderAll() {
  const data = state.data;
  if (!data) return;
  el("probe").textContent = data.summary || JSON.stringify(data.probe, null, 2);
  renderOnboarding(data);
  renderOnboardingFlow(data);
  renderOverview(data);
  renderProviders(data);
  renderAgents(data);
  renderEmbeddings(data);
  renderDefaults(data);
  renderProjects(data);
  renderMigration(data);
  renderDiagnostics(data);
  renderLegacy(data);
}

function renderOnboarding(data) {
  const banner = el("onboarding");
  const text = el("onboarding-text");
  const hasEndpoints = (data.endpoints || []).length > 0;
  const anyAgent = (data.agent_backends || []).some((agent) => agent.enabled);
  const legacy = data.migration && data.migration.legacy_found;
  if (!hasEndpoints && !anyAgent && !legacy) {
    banner.hidden = false;
    text.textContent =
      "No provider is configured yet. Open the guided onboarding to detect Ollama and the agent CLIs, pick a preset, and apply it here. The `ibis config fast` wizard writes the same registry this page edits.";
    return;
  }
  if (legacy) {
    banner.hidden = false;
    text.textContent =
      "Legacy cloud/embedding configuration detected. Open Migration to preview the endpoint registry and apply it in one click, or use the guided onboarding to start from a preset.";
    return;
  }
  banner.hidden = true;
}

el("onboarding-open").addEventListener("click", () => {
  document.querySelectorAll(".tab").forEach((tab) => {
    const active = tab.dataset.screen === "onboarding-flow";
    tab.classList.toggle("active", active);
  });
  document.querySelectorAll(".screen").forEach((screen) => {
    screen.classList.toggle("active", screen.id === "onboarding-flow");
  });
  el("onboarding-flow").scrollIntoView({ behavior: "smooth", block: "start" });
});

function renderOverview(data) {
  const agents = data.agent_backends || [];
  const detected = agents.filter((agent) => agent.detection && agent.detection.found).length;
  const enabled = agents.filter((agent) => agent.enabled).length;
  const embedding = (data.onboarding && data.onboarding.embedding) || {};
  const summary = el("overview-summary");
  summary.replaceChildren(
    node("div", { class: "summary-card" },
      node("strong", { text: String((data.endpoints || []).length) }),
      node("span", { text: "endpoints" })),
    node("div", { class: "summary-card" },
      node("strong", { text: `${enabled}/${agents.length}` }),
      node("span", { text: "agent backends enabled" })),
    node("div", { class: "summary-card" },
      node("strong", { text: String(detected) }),
      node("span", { text: "agent CLIs detected" })),
    node("div", { class: "summary-card" },
      node("strong", { text: embedding.endpoint || embedding.provider || "legacy" }),
      node("span", { text: `embeddings · ${embedding.dimensions || 768} dims` })),
    node("div", { class: "summary-card" },
      node("strong", { text: String((data.diagnostics || []).length) }),
      node("span", { text: "diagnostics" })),
  );
}

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

function renderProviders(data) {
  const list = el("endpoint-list");
  list.replaceChildren();
  const endpoints = data.endpoints || [];
  if (!endpoints.length) {
    list.append(node("p", { class: "hint", text: "No providers yet. Add one, or migrate a legacy configuration." }));
    return;
  }
  endpoints.forEach((endpoint) => {
    const card = node("article", { class: "card" });
    const heading = node("div", { class: "card-heading" },
      node("div", { class: "card-title" },
        node("strong", { text: endpoint.name }),
        badge(endpoint.kind),
        badge(endpoint.cost || "paid", "muted"),
        badge(endpoint.origin || "cloud", "muted"),
        badge(endpoint.available ? "available" : "unavailable", endpoint.available ? "ok" : "warn")),
      node("div", { class: "card-actions" }));
    const actions = heading.querySelector(".card-actions");
    const testButton = node("button", { class: "secondary", type: "button", text: "Test" });
    const editButton = node("button", { class: "secondary", type: "button", text: "Edit" });
    const removeButton = node("button", { class: "danger", type: "button", text: "Remove" });
    actions.append(testButton, editButton, removeButton);

    const detail = node("div", { class: "card-detail" });
    if (endpoint.base_url) detail.append(node("div", { text: `Base URL: ${endpoint.base_url}` }));
    if (endpoint.models && endpoint.models.chat) detail.append(node("div", { text: `Chat model: ${endpoint.models.chat}` }));
    if (endpoint.models && endpoint.models.embed) detail.append(node("div", { text: `Embedding model: ${endpoint.models.embed}` }));
    if (endpoint.backend) detail.append(node("div", { text: `Agent backend: ${endpoint.backend}` }));
    if (endpoint.dimensions) detail.append(node("div", { text: `Dimensions: ${endpoint.dimensions}` }));
    if (endpoint.api_key_set) detail.append(node("div", { text: `API key: ${endpoint.api_key_masked} (stored)` }));
    if (endpoint.api_key_env) {
      detail.append(node("div", {
        text: `API key env: ${endpoint.api_key_env}${endpoint.api_key_env_set ? "" : " (not set in this process)"}`,
      }));
    }
    if (endpoint.usd_per_mtok_in || endpoint.usd_per_mtok_out) {
      detail.append(node("div", {
        text: `Cost: $${endpoint.usd_per_mtok_in || 0}/Mtok in · $${endpoint.usd_per_mtok_out || 0}/Mtok out`,
      }));
    }
    if (endpoint.diagnostic) {
      detail.append(node("p", { class: "warning", text: endpoint.diagnostic }));
    }
    const result = node("p", { class: "hint", role: "status" });

    testButton.addEventListener("click", async () => {
      testButton.disabled = true;
      result.textContent = "Testing…";
      try {
        const probe = await post("/api/v1/settings/endpoints/test", { name: endpoint.name });
        result.textContent = `${probe.ok ? "OK" : "FAILED"} · ${probe.latency_ms} ms${probe.dimensions ? ` · ${probe.dimensions} dims` : ""} · ${probe.diagnostic}`;
        result.classList.toggle("error-text", !probe.ok);
      } catch (error) {
        result.textContent = String(error);
        result.classList.add("error-text");
      } finally {
        testButton.disabled = false;
      }
    });
    editButton.addEventListener("click", () => openEndpointForm(endpoint));
    removeButton.addEventListener("click", async () => {
      if (!confirm(`Remove provider "${endpoint.name}"? Endpoints still referenced by defaults or embeddings are rejected.`)) return;
      removeButton.disabled = true;
      try {
        await post("/api/v1/settings", { endpoints: { upsert: {}, remove: [endpoint.name] } });
        await load();
      } catch (error) {
        result.textContent = String(error);
        result.classList.add("error-text");
        removeButton.disabled = false;
      }
    });

    card.append(heading, detail, result);
    list.append(card);
  });
}

function openEndpointForm(endpoint) {
  state.editingEndpoint = endpoint ? endpoint.name : null;
  el("endpoint-form").hidden = false;
  el("endpoint-form-title").textContent = endpoint ? `Edit ${endpoint.name}` : "New provider";
  el("endpoint-name").value = endpoint ? endpoint.name : "";
  el("endpoint-name").disabled = Boolean(endpoint);
  el("endpoint-kind").value = endpoint ? endpoint.kind : "openai_chat";
  el("endpoint-base-url").value = endpoint ? endpoint.base_url || "" : "";
  el("endpoint-auth").value = endpoint ? endpoint.auth || "" : "";
  el("endpoint-auth-name").value = endpoint ? endpoint.auth_name || "" : "";
  el("endpoint-api-key").value = "";
  el("endpoint-api-key").placeholder = endpoint && endpoint.api_key_set
    ? "•••• (stored) — leave blank to keep"
    : "Paste a key";
  el("endpoint-api-key-env").value = endpoint ? endpoint.api_key_env || "" : "";
  el("endpoint-model-chat").value = endpoint && endpoint.models ? endpoint.models.chat || "" : "";
  el("endpoint-model-embed").value = endpoint && endpoint.models ? endpoint.models.embed || "" : "";
  el("endpoint-dimensions").value = endpoint && endpoint.dimensions ? endpoint.dimensions : "";
  el("endpoint-cost").value = endpoint ? endpoint.cost || "" : "";
  el("endpoint-origin").value = endpoint ? endpoint.origin || "" : "";
  el("endpoint-usd-in").value = endpoint && endpoint.usd_per_mtok_in != null ? endpoint.usd_per_mtok_in : "";
  el("endpoint-usd-out").value = endpoint && endpoint.usd_per_mtok_out != null ? endpoint.usd_per_mtok_out : "";
  el("endpoint-backend").value = endpoint ? endpoint.backend || "" : "";
  el("endpoint-headers").value = endpoint && endpoint.headers
    ? Object.entries(endpoint.headers).map(([name, value]) => `${name}: ${value}`).join("\n")
    : "";
  el("endpoint-model-options").replaceChildren();
  el("endpoint-form-status").textContent = "";
  el("endpoint-name").focus();
}

function parseHeaders(text) {
  const headers = {};
  text.split(/\r?\n/).forEach((line) => {
    const trimmed = line.trim();
    if (!trimmed) return;
    const index = trimmed.indexOf(":");
    if (index <= 0) return;
    headers[trimmed.slice(0, index).trim()] = trimmed.slice(index + 1).trim();
  });
  return headers;
}

function numberOrNull(value) {
  const trimmed = String(value || "").trim();
  if (!trimmed) return null;
  const parsed = Number(trimmed);
  return Number.isFinite(parsed) ? parsed : null;
}

el("endpoint-new").addEventListener("click", () => openEndpointForm(null));
el("endpoint-cancel").addEventListener("click", () => {
  el("endpoint-form").hidden = true;
  state.editingEndpoint = null;
});
el("endpoint-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const status = el("endpoint-form-status");
  status.textContent = "Saving…";
  status.classList.remove("error-text");
  const name = el("endpoint-name").value.trim();
  const kind = el("endpoint-kind").value;
  const endpoint = {
    kind,
    base_url: el("endpoint-base-url").value.trim(),
    auth: el("endpoint-auth").value,
    auth_name: el("endpoint-auth-name").value.trim(),
    api_key_env: el("endpoint-api-key-env").value.trim(),
    models: {
      chat: el("endpoint-model-chat").value.trim(),
      embed: el("endpoint-model-embed").value.trim(),
    },
    dimensions: numberOrNull(el("endpoint-dimensions").value),
    cost: el("endpoint-cost").value,
    origin: el("endpoint-origin").value,
    usd_per_mtok_in: numberOrNull(el("endpoint-usd-in").value),
    usd_per_mtok_out: numberOrNull(el("endpoint-usd-out").value),
    backend: el("endpoint-backend").value.trim(),
  };
  const apiKey = el("endpoint-api-key").value.trim();
  if (apiKey) endpoint.api_key = apiKey;
  const headersText = el("endpoint-headers").value;
  const original = state.editingEndpoint
    ? (state.data.endpoints || []).find((item) => item.name === state.editingEndpoint)
    : null;
  const originalHeadersText = original && original.headers
    ? Object.entries(original.headers).map(([header, value]) => `${header}: ${value}`).join("\n")
    : "";
  // Masked header values are not round-trippable: only send headers when the
  // user actually edited the field. Empty keeps the stored headers.
  if (headersText !== originalHeadersText) {
    const headers = parseHeaders(headersText);
    if (Object.keys(headers).length) endpoint.headers = headers;
  }
  try {
    await post("/api/v1/settings", { endpoints: { upsert: { [name]: endpoint }, remove: [] } });
    el("endpoint-form").hidden = true;
    state.editingEndpoint = null;
    await load();
  } catch (error) {
    status.textContent = String(error);
    status.classList.add("error-text");
  }
});

el("endpoint-load-models").addEventListener("click", async () => {
  const status = el("endpoint-form-status");
  status.classList.remove("error-text");
  const name = el("endpoint-name").value.trim();
  if (!name) {
    status.textContent = "Give the provider a name (and save it) before loading models.";
    return;
  }
  status.textContent = "Loading models…";
  try {
    const result = await post("/api/v1/settings/endpoints/models", { name });
    const list = el("endpoint-model-options");
    list.replaceChildren(
      ...(result.models || []).map((model) => node("option", { value: model })),
    );
    status.textContent = result.diagnostic
      || `${(result.models || []).length} models loaded; pick one from the field.`;
  } catch (error) {
    status.textContent = String(error);
    status.classList.add("error-text");
  }
});

function renderAgents(data) {
  const list = el("agent-list");
  list.replaceChildren();
  (data.agent_backends || []).forEach((agent) => {
    list.append(renderAgentCard(agent));
  });
}

function renderAgentCard(agent) {
  const card = node("article", { class: "card agent-card" });
  const detection = agent.detection || {};
  const heading = node("div", { class: "card-heading" },
    node("div", { class: "card-title" },
      node("strong", { text: agent.key }),
      badge(agent.enabled ? "enabled" : "disabled", agent.enabled ? "ok" : "muted"),
      badge(detection.found ? `detected ${detection.version || ""}`.trim() : "not installed", detection.found ? (detection.drift ? "warn" : "ok") : "muted"),
      detection.drift ? badge("version drift", "warn") : null),
    node("div", { class: "card-actions" }));

  const detail = node("div", { class: "card-detail" });
  if (detection.detail) detail.append(node("div", { class: "hint", text: detection.detail }));
  if (detection.found) {
    detail.append(node("div", { text: `Binary: ${detection.path || agent.binary} · tested against ${detection.expected_version}` }));
  }
  if (agent.auth) {
    const auth = agent.auth;
    let text;
    if (!auth.exposed) {
      text = `Auth not exposed by the vendor SDK: ${auth.detail || "unknown"}`;
    } else if (auth.authenticated) {
      text = `Signed in${auth.identity ? ` as ${auth.identity}` : ""}${auth.plan ? ` · ${auth.plan}` : ""}`;
    } else {
      text = `Not signed in${auth.detail ? `: ${auth.detail}` : ""}`;
    }
    detail.append(node("div", { text }));
  } else if (detection.found) {
    detail.append(node("div", { class: "hint", text: "Auth status unavailable." }));
  }
  if (agent.usage) {
    detail.append(node("div", {
      text: `Usage: ${agent.usage.requests} requests · ${agent.usage.input_tokens} in / ${agent.usage.output_tokens} out${agent.usage.quota ? ` · ${agent.usage.quota}` : ""}${agent.usage.login_mode ? ` · login ${agent.usage.login_mode}` : ""}`,
    }));
  }

  const form = node("div", { class: "agent-form" });
  const enabledLabel = node("label", { class: "inline" });
  const enabled = node("input", { type: "checkbox" });
  enabled.checked = Boolean(agent.enabled);
  enabledLabel.append(enabled, " enabled");
  const binaryLabel = node("label", {}, "Binary");
  const binary = node("input", { type: "text", value: agent.binary || "" });
  binaryLabel.append(binary);
  const urlLabel = node("label", {}, "Server/harness URL");
  const url = node("input", { type: "text", value: agent.url || "" });
  urlLabel.append(url);
  const autoLabel = node("label", { class: "inline" });
  const autoStart = node("input", { type: "checkbox" });
  autoStart.checked = Boolean(agent.auto_start);
  autoLabel.append(autoStart, " auto-start");

  const reasoning = node("select", {});
  const delegation = node("select", {});
  ["deny_all", "read_only", "ask", "allow"].forEach((permission) => {
    reasoning.append(node("option", { value: permission, text: permission }));
    delegation.append(node("option", { value: permission, text: permission }));
  });
  reasoning.value = (agent.permissions && agent.permissions.reasoning) || "deny_all";
  delegation.value = (agent.permissions && agent.permissions.delegation) || "ask";

  const maxConcurrent = node("input", { type: "number", min: "1", value: agent.limits ? agent.limits.max_concurrent_sessions : 2 });
  const timeout = node("input", { type: "number", min: "1", value: agent.limits ? agent.limits.timeout_secs : 180 });
  const delegationEnabled = node("input", { type: "checkbox" });
  delegationEnabled.checked = Boolean(agent.delegation && agent.delegation.enabled);
  const maxTurns = node("input", { type: "number", min: "1", value: agent.delegation ? agent.delegation.max_turns : 40 });
  const delegationTimeout = node("input", { type: "number", min: "1", value: agent.delegation ? agent.delegation.timeout_secs : 3600 });

  const configuredModel = (state.data.config &&
    state.data.config.ai &&
    state.data.config.ai.agent_backends &&
    state.data.config.ai.agent_backends[agent.key] &&
    state.data.config.ai.agent_backends[agent.key].models &&
    state.data.config.ai.agent_backends[agent.key].models.chat) || "";
  const model = node("input", { type: "text", value: configuredModel, placeholder: "default chat model" });

  form.append(
    enabledLabel,
    binaryLabel,
    urlLabel,
    autoLabel,
    node("label", {}, "Reasoning permission", reasoning),
    node("label", {}, "Delegation permission", delegation),
    node("label", {}, "Max concurrent sessions", maxConcurrent),
    node("label", {}, "Session timeout (s)", timeout),
    node("label", { class: "inline" }, delegationEnabled, " delegation enabled"),
    node("label", {}, "Delegation max turns", maxTurns),
    node("label", {}, "Delegation timeout (s)", delegationTimeout),
    node("label", {}, "Default chat model", model),
  );

  const actions = heading.querySelector(".card-actions");
  const saveButton = node("button", { class: "primary", type: "button", text: "Save" });
  const detectButton = node("button", { class: "secondary", type: "button", text: "Detect" });
  const testButton = node("button", { class: "secondary", type: "button", text: "Test" });
  const usageButton = node("button", { class: "secondary", type: "button", text: "Usage" });
  const modelsButton = node("button", { class: "secondary", type: "button", text: "Models" });
  const loginButton = node("button", { class: "secondary", type: "button", text: "Login" });
  actions.append(saveButton, detectButton, testButton, usageButton, modelsButton, loginButton);

  const result = node("pre", { class: "result", hidden: true });
  const loginBox = node("div", { class: "login-box" });

  saveButton.addEventListener("click", async () => {
    saveButton.disabled = true;
    result.hidden = false;
    result.textContent = "Saving…";
    try {
      await post("/api/v1/settings", {
        agent_backends: {
          upsert: {
            [agent.key]: {
              enabled: enabled.checked,
              binary: binary.value.trim(),
              url: url.value.trim(),
              auto_start: autoStart.checked,
              permissions: { reasoning: reasoning.value, delegation: delegation.value },
              limits: {
                max_concurrent_sessions: Number(maxConcurrent.value || 2),
                timeout_secs: Number(timeout.value || 180),
              },
              delegation: {
                enabled: delegationEnabled.checked,
                max_turns: Number(maxTurns.value || 40),
                timeout_secs: Number(delegationTimeout.value || 3600),
              },
              models: { chat: model.value.trim() },
            },
          },
          remove: [],
        },
      });
      await load();
    } catch (error) {
      result.textContent = String(error);
    } finally {
      saveButton.disabled = false;
    }
  });

  detectButton.addEventListener("click", async () => {
    result.hidden = false;
    result.textContent = "Detecting…";
    try {
      const detectionResult = await post(`/api/v1/settings/agents/${agent.key}/detect`, {});
      result.textContent = JSON.stringify(detectionResult, null, 2);
    } catch (error) {
      result.textContent = String(error);
    }
  });
  testButton.addEventListener("click", async () => {
    result.hidden = false;
    result.textContent = "Testing…";
    try {
      result.textContent = JSON.stringify(await post(`/api/v1/settings/agents/${agent.key}/test`, {}), null, 2);
    } catch (error) {
      result.textContent = String(error);
    }
  });
  usageButton.addEventListener("click", async () => {
    result.hidden = false;
    result.textContent = "Reading usage…";
    try {
      result.textContent = JSON.stringify(await api(`/api/v1/settings/agents/${agent.key}/usage`), null, 2);
    } catch (error) {
      result.textContent = String(error);
    }
  });
  modelsButton.addEventListener("click", async () => {
    result.hidden = false;
    result.textContent = "Reading models…";
    try {
      result.textContent = JSON.stringify(await api(`/api/v1/settings/agents/${agent.key}/models`), null, 2);
    } catch (error) {
      result.textContent = String(error);
    }
  });
  loginButton.addEventListener("click", async () => {
    loginBox.replaceChildren(node("p", { class: "hint", text: "Starting login flow…" }));
    try {
      const flow = await post(`/api/v1/settings/agents/${agent.key}/login/start`, {});
      renderLoginFlow(loginBox, agent.key, flow);
    } catch (error) {
      loginBox.replaceChildren(node("p", { class: "error-text", text: String(error) }));
    }
  });

  card.append(heading, detail, form, result, loginBox);
  return card;
}

function stopLoginPoll(key) {
  const timer = state.loginTimers.get(key);
  if (timer) {
    clearInterval(timer);
    state.loginTimers.delete(key);
  }
}

function renderLoginFlow(container, key, flow) {
  container.replaceChildren();
  const heading = node("p", {}, node("strong", { text: `Login flow ${flow.id}` }), ` · ${flow.status}${flow.login_mode ? ` · ${flow.login_mode}` : ""}`);
  container.append(heading);
  if (flow.url) {
    container.append(node("p", {}, "Open: ", node("a", { href: flow.url, target: "_blank", rel: "noreferrer", text: flow.url })));
  }
  if (flow.code) {
    container.append(node("p", {}, "Code: ", node("code", { text: flow.code })));
  }
  if (flow.message) container.append(node("p", { class: "hint", text: flow.message }));

  const terminal = ["complete", "failed", "cancelled"].includes(flow.status);
  if (!terminal && flow.code_required) {
    const codeInput = node("input", { type: "text", placeholder: "Paste the code from the browser" });
    const completeButton = node("button", { class: "primary", type: "button", text: "Complete" });
    completeButton.addEventListener("click", async () => {
      completeButton.disabled = true;
      try {
        const completed = await post(`/api/v1/settings/agents/${key}/login/complete`, {
          id: flow.id,
          code: codeInput.value.trim(),
        });
        stopLoginPoll(key);
        renderLoginFlow(container, key, completed);
      } catch (error) {
        container.append(node("p", { class: "error-text", text: String(error) }));
        completeButton.disabled = false;
      }
    });
    container.append(node("div", { class: "login-row" }, codeInput, completeButton));
  }
  if (!terminal) {
    const cancelButton = node("button", { class: "secondary", type: "button", text: "Cancel" });
    cancelButton.addEventListener("click", async () => {
      try {
        await post(`/api/v1/settings/agents/${key}/login/cancel`, { id: flow.id });
      } catch (error) {
        container.append(node("p", { class: "error-text", text: String(error) }));
      } finally {
        stopLoginPoll(key);
      }
    });
    container.append(cancelButton);
    stopLoginPoll(key);
    const timer = setInterval(async () => {
      try {
        const current = await api(`/api/v1/settings/agents/${key}/login/status?id=${encodeURIComponent(flow.id)}`);
        renderLoginFlow(container, key, current);
      } catch (error) {
        stopLoginPoll(key);
        container.append(node("p", { class: "error-text", text: String(error) }));
      }
    }, 2000);
    state.loginTimers.set(key, timer);
  }
}

el("agents-refresh").addEventListener("click", () => {
  load().catch((error) => showStatus("status", String(error), true));
});

// ---------------------------------------------------------------------------
// Embeddings
// ---------------------------------------------------------------------------

function renderEmbeddings(data) {
  const probe = (data.onboarding && data.onboarding.embedding) || {};
  const select = el("embedding-endpoint");
  select.replaceChildren();
  select.append(node("option", { value: "", text: "(legacy provider: " + (probe.provider || "ollama") + ")" }));
  (data.endpoints || []).forEach((endpoint) => {
    if (!EMBED_KINDS.has(endpoint.kind)) return;
    select.append(node("option", { value: endpoint.name, text: `${endpoint.name} (${endpoint.kind})` }));
  });
  select.value = probe.endpoint || "";
  el("embedding-model").value = probe.model || "";
  el("embedding-dimensions").value = probe.dimensions || 768;
  el("embedding-store-dimension").value = probe.store_dimension == null ? "unknown (no DB bound)" : String(probe.store_dimension);
  el("embedding-warning").textContent = probe.warning || "";

  const config = data.config || {};
  const legacy = (config.ai && config.ai.embedding) || {};
  el("embedding-provider").value = legacy.provider || "";
  el("embedding-url").value = legacy.url || "";
  el("embedding-auto-start").checked = Boolean(legacy.auto_start);
  el("embedding-auto-update").checked = Boolean(legacy.auto_update);
  renderGeminiKeys(geminiKeyPool(data));
}

/// The effective Gemini pool: the root legacy list wins when populated (config
/// load mirrors it into `ai.reasoning.clouds.gemini.keys`).
function geminiKeyPool(data) {
  const config = data.config || {};
  if ((config.gemini_keys || []).length) return config.gemini_keys;
  const clouds = config.ai && config.ai.reasoning && config.ai.reasoning.clouds;
  return (clouds && clouds.gemini && clouds.gemini.keys) || [];
}

function renderGeminiKeys(keys) {
  const rows = el("gemini-key-rows");
  rows.replaceChildren();
  keys.forEach((entry) => addGeminiKeyRow(entry, true));
}

function addGeminiKeyRow(entry = {}, stored = false) {
  const rows = el("gemini-key-rows");
  const row = node("div", { class: "key-row" });
  const key = node("input", {
    type: "password",
    autocomplete: "off",
    placeholder: stored
      ? `•••• stored${entry.owner ? ` (${entry.owner})` : ""} — leave blank to keep`
      : "Paste the API key",
  });
  key.dataset.role = "key";
  key.dataset.stored = stored ? "true" : "false";
  const owner = node("input", { type: "text", value: entry.owner || "", placeholder: "owner" });
  owner.dataset.role = "owner";
  const rpm = node("input", { type: "number", min: "0", value: entry.rpm || 0, placeholder: "rpm" });
  rpm.dataset.role = "rpm";
  const tpm = node("input", { type: "number", min: "0", value: entry.tpm || 0, placeholder: "tpm" });
  tpm.dataset.role = "tpm";
  const rpd = node("input", { type: "number", min: "0", value: entry.rpd || 0, placeholder: "rpd" });
  rpd.dataset.role = "rpd";
  const overage = node("input", { type: "checkbox" });
  overage.checked = Boolean(entry.allow_overage);
  overage.dataset.role = "allow_overage";
  const remove = node("button", { class: "secondary", type: "button", text: "Remove" });
  remove.addEventListener("click", () => {
    row.remove();
  });
  row.append(
    node("label", {}, "Key", key),
    node("label", {}, "Owner", owner),
    node("label", {}, "RPM", rpm),
    node("label", {}, "TPM", tpm),
    node("label", {}, "RPD", rpd),
    node("label", { class: "inline" }, overage, " allow overage"),
    remove,
  );
  rows.append(row);
}

function geminiKeysFromForm() {
  return [...el("gemini-key-rows").querySelectorAll(".key-row")].map((row) => {
    const field = (role) => row.querySelector(`[data-role="${role}"]`);
    const key = field("key");
    return {
      key: key.value.trim(),
      owner: field("owner").value.trim(),
      rpm: Number(field("rpm").value || 0),
      tpm: Number(field("tpm").value || 0),
      rpd: Number(field("rpd").value || 0),
      allow_overage: field("allow_overage").checked,
      stored: key.dataset.stored === "true",
    };
  });
}

el("gemini-key-add").addEventListener("click", () => addGeminiKeyRow({}, false));

el("embedding-save").addEventListener("click", async () => {
  const status = el("embedding-status");
  status.textContent = "Saving…";
  status.classList.remove("error-text");
  const keys = geminiKeysFromForm();
  const missing = keys.find((entry) => !entry.key && !entry.stored);
  if (missing) {
    status.textContent = "Paste the API key for every new Gemini row (stored rows may stay blank).";
    status.classList.add("error-text");
    return;
  }
  try {
    await post("/api/v1/settings", {
      embedding: {
        endpoint: el("embedding-endpoint").value,
        model: el("embedding-model").value.trim(),
        dimensions: Number(el("embedding-dimensions").value || 768),
        provider: el("embedding-provider").value.trim(),
        url: el("embedding-url").value.trim(),
        auto_start: el("embedding-auto-start").checked,
        auto_update: el("embedding-auto-update").checked,
      },
      gemini_keys: {
        keys: keys.map(({ stored, ...entry }) => entry),
      },
    });
    await load();
    status.textContent = "Embeddings saved.";
  } catch (error) {
    status.textContent = String(error);
    status.classList.add("error-text");
  }
});

el("embedding-test").addEventListener("click", async () => {
  const status = el("embedding-status");
  const name = el("embedding-endpoint").value;
  if (!name) {
    status.textContent = "Select an embedding endpoint first.";
    return;
  }
  status.textContent = "Testing…";
  try {
    const probe = await post("/api/v1/settings/endpoints/test", { name });
    status.textContent = `${probe.ok ? "OK" : "FAILED"} · ${probe.latency_ms} ms${probe.dimensions ? ` · ${probe.dimensions} dims` : ""} · ${probe.diagnostic}`;
    status.classList.toggle("error-text", !probe.ok);
  } catch (error) {
    status.textContent = String(error);
    status.classList.add("error-text");
  }
});

// ---------------------------------------------------------------------------
// Defaults
// ---------------------------------------------------------------------------

const BUILTIN_PROVIDERS = [
  "hybrid",
  "ollama",
  "gemini",
  "openai_compat",
  "claude",
  "cursor",
  "ide_sampling",
  "mcp_sampling",
  "none",
];

function renderDefaults(data) {
  const select = el("default-provider");
  const current = (data.config && data.config.ai && data.config.ai.reasoning && data.config.ai.reasoning.provider) || "";
  select.replaceChildren();
  const builtins = node("optgroup", { label: "Built-in providers" });
  BUILTIN_PROVIDERS.forEach((provider) => builtins.append(node("option", { value: provider, text: provider })));
  select.append(builtins);
  const endpoints = node("optgroup", { label: "Endpoints" });
  (data.endpoints || []).forEach((endpoint) => {
    endpoints.append(node("option", { value: endpoint.name, text: `${endpoint.name} (${endpoint.kind})` }));
  });
  select.append(endpoints);
  if (current && !BUILTIN_PROVIDERS.includes(current) && !(data.endpoints || []).some((e) => e.name === current)) {
    select.append(node("option", { value: current, text: `${current} (missing)` }));
  }
  select.value = current || "hybrid";
  const order = (data.config && data.config.ai && data.config.ai.reasoning &&
    data.config.ai.reasoning.routing && data.config.ai.reasoning.routing.cloud_fallback_order) || [];
  el("fallback-order").value = order.join("\n");
}

document.querySelectorAll("[data-preset]").forEach((button) => {
  button.addEventListener("click", async () => {
    const preset = button.dataset.preset;
    if (preset === "custom") {
      el("fallback-order").focus();
      return;
    }
    try {
      // The preset mapping is server-side (engine::preset_patch): the SPA only
      // names the preset, so the CLI wizard and the UI cannot drift.
      await post("/api/v1/settings/preset", { preset });
      await load();
      showStatus("defaults-status", `Preset "${preset}" applied.`);
    } catch (error) {
      showStatus("defaults-status", String(error), true);
    }
  });
});

el("defaults-save").addEventListener("click", async () => {
  const status = el("defaults-status");
  status.textContent = "Saving…";
  status.classList.remove("error-text");
  const order = el("fallback-order").value
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  try {
    await post("/api/v1/settings", {
      defaults: {
        reasoning_provider: el("default-provider").value,
        cloud_fallback_order: order,
      },
    });
    await load();
    status.textContent = "Defaults saved.";
  } catch (error) {
    status.textContent = String(error);
    status.classList.add("error-text");
  }
});

// ---------------------------------------------------------------------------
// Legacy compatibility form
// ---------------------------------------------------------------------------

function renderLegacy(data) {
  const config = data.config || {};
  const reasoning = (config.ai && config.ai.reasoning) || {};
  const provider = reasoning.provider || "hybrid";
  const radio = document.querySelector(`input[name="ai_mode"][value="${provider}"]`);
  if (radio) radio.checked = true;
  el("discovery_root").value = config.discovery_root || "";
  el("logs_root").value = config.logs_root || "";
  if (reasoning.routing) {
    el("use_cloud_when_no_gpu").checked = Boolean(reasoning.routing.use_cloud_when_no_gpu);
  }
  el("use_ide_provided_models").checked = Boolean(reasoning.use_ide_provided_models);
  if (reasoning.always_smallest_local) {
    const smallest = document.querySelector('input[name="local_model"][value="granite4.1:3b"]');
    if (smallest) smallest.checked = true;
  }
  if (reasoning.clouds && reasoning.clouds.openai_compat) {
    el("openai_base").value = reasoning.clouds.openai_compat.base_url || "";
  }
  if (config.memory) {
    el("memory_projection_enabled").checked = Boolean(config.memory.projection_enabled);
    const gitStore = config.memory.git_store || {};
    el("memory_git_store_personal_claims").value = gitStore.personal_claims || "";
  }
}

el("save").addEventListener("click", async () => {
  const status = el("status");
  status.textContent = "Saving…";
  status.classList.remove("error-text");
  const ai_mode = document.querySelector('input[name="ai_mode"]:checked').value;
  const local_model = document.querySelector('input[name="local_model"]:checked').value;
  const body = {
    ai_mode,
    local_model,
    always_smallest_local: local_model === "granite4.1:3b",
    use_cloud_when_no_gpu: el("use_cloud_when_no_gpu").checked,
    use_ide_provided_models: el("use_ide_provided_models").checked,
    memory_projection_enabled: el("memory_projection_enabled").checked,
    memory_git_store_personal_claims: el("memory_git_store_personal_claims").value,
    gemini_key: el("gemini_key").value,
    openai_key: el("openai_key").value,
    openai_base_url: el("openai_base").value,
    claude_key: el("claude_key").value,
    discovery_root: el("discovery_root").value,
    logs_root: el("logs_root").value,
  };
  try {
    const result = await post("/api/v1/settings", body);
    status.textContent = result.restart_required
      ? `Saved to ${result.path}. Restart Ibis Assistant to apply the structural change.`
      : `Saved to ${result.path}. Providers hot-reloaded.`;
    el("gemini_key").value = "";
    el("openai_key").value = "";
    el("claude_key").value = "";
    await load();
  } catch (error) {
    status.textContent = String(error);
    status.classList.add("error-text");
  }
});

// ---------------------------------------------------------------------------
// Projects (repo paths + identity keys)
// ---------------------------------------------------------------------------

function renderProjects(data) {
  if (state.projects) return;
  const configured =
    data.config && Array.isArray(data.config.projects) ? data.config.projects : [];
  state.projects = configured.map((project) => ({
    name: project.name || "",
    key: project.key || "",
    working_repo_path: project.working_repo_path || "",
    url: project.url || "",
    branch: project.branch || "",
  }));
  renderProjectRows();
}

function renderProjectRows() {
  const list = el("projects-list");
  if (!list) return;
  list.innerHTML = "";
  const projects = state.projects || [];
  if (!projects.length) {
    list.append(
      node("p", {
        class: "hint",
        text: "No project configured yet. Add the repository path so Ibis can index it and bind captures to it.",
      }),
    );
    return;
  }
  projects.forEach((project, index) => {
    const grid = node("div", { class: "grid" });
    const fields = [
      ["name", "Name", "acme"],
      ["key", "Identity key (optional)", "github.com/acme/repo"],
      ["working_repo_path", "Working repo path", "C:\\dev\\repo"],
      ["branch", "Branch (optional)", "main"],
    ];
    fields.forEach(([field, label, placeholder]) => {
      const input = node("input", { type: "text", placeholder, value: project[field] || "" });
      input.addEventListener("input", () => {
        state.projects[index][field] = input.value;
      });
      grid.append(node("label", {}, label, input));
    });
    const remove = node("button", { class: "secondary", type: "button", text: "Remove" });
    remove.addEventListener("click", () => {
      state.projects.splice(index, 1);
      renderProjectRows();
    });
    list.append(node("div", { class: "card" }, grid, node("div", { class: "actions" }, remove)));
  });
}

el("projects-add").addEventListener("click", () => {
  if (!state.projects) state.projects = [];
  state.projects.push({ name: "", key: "", working_repo_path: "", url: "", branch: "" });
  renderProjectRows();
});

el("projects-refresh").addEventListener("click", () => {
  state.projects = null;
  load().catch((error) => showStatus("projects-status-message", String(error), true));
});

el("projects-save").addEventListener("click", async () => {
  const status = "projects-status-message";
  showStatus(status, "Saving…");
  const replace = (state.projects || [])
    .map((project) => ({
      name: project.name.trim(),
      key: project.key.trim(),
      working_repo_path: project.working_repo_path.trim(),
      url: project.url.trim(),
      branch: project.branch.trim(),
    }))
    .filter((project) => project.name || project.working_repo_path);
  try {
    const result = await post("/api/v1/settings", { projects: { replace } });
    showStatus(
      status,
      result.restart_required
        ? `Saved to ${result.path}. Restart Ibis Assistant to bind the new project list.`
        : `Saved to ${result.path}.`,
    );
    state.projects = null;
    await load();
  } catch (error) {
    showStatus(status, String(error), true);
  }
});

// ---------------------------------------------------------------------------
// Migration + diagnostics
// ---------------------------------------------------------------------------

function renderMigration(data) {
  const migration = data.migration || { legacy_found: false, endpoints: {}, warnings: [] };
  el("migration-banner").hidden = !migration.legacy_found;
  el("migration-preview").textContent = JSON.stringify(
    { legacy_found: migration.legacy_found, endpoints: migration.endpoints, warnings: migration.warnings },
    null,
    2,
  );
}

el("migration-apply").addEventListener("click", async () => {
  const status = el("migration-status");
  if (!confirm("Apply the legacy migration? This writes ai.endpoints and keeps the legacy fields readable.")) return;
  status.textContent = "Migrating…";
  status.classList.remove("error-text");
  try {
    const result = await post("/api/v1/settings/migrate", {});
    status.textContent = result.restart_required
      ? "Migrated; restart required."
      : "Migration applied and hot-reloaded.";
    await load();
  } catch (error) {
    status.textContent = String(error);
    status.classList.add("error-text");
  }
});

function renderDiagnostics(data) {
  const list = el("diagnostics-list");
  list.replaceChildren();
  const diagnostics = data.diagnostics || [];
  if (!diagnostics.length) {
    list.append(node("li", { class: "ok-text", text: "No diagnostics: the configuration looks consistent." }));
    return;
  }
  diagnostics.forEach((diagnostic) => list.append(node("li", { text: diagnostic })));
}

el("diagnostics-refresh").addEventListener("click", () => {
  load().catch((error) => {
    const list = el("diagnostics-list");
    list.replaceChildren(node("li", { class: "error-text", text: String(error) }));
  });
});

el("diagnostics-test-all").addEventListener("click", async () => {
  const results = el("diagnostics-results");
  results.replaceChildren();
  const endpoints = (state.data && state.data.endpoints) || [];
  if (!endpoints.length) {
    results.append(node("li", { class: "hint", text: "No endpoints to test." }));
    return;
  }
  for (const endpoint of endpoints) {
    const item = node("li", { text: `${endpoint.name}: testing…` });
    results.append(item);
    try {
      const probe = await post("/api/v1/settings/endpoints/test", { name: endpoint.name });
      item.textContent = `${endpoint.name}: ${probe.ok ? "OK" : "FAILED"} · ${probe.latency_ms} ms${probe.dimensions ? ` · ${probe.dimensions} dims` : ""} · ${probe.diagnostic}`;
      item.classList.toggle("error-text", !probe.ok);
    } catch (error) {
      item.textContent = `${endpoint.name}: ${error}`;
      item.classList.add("error-text");
    }
  }
});

// ---------------------------------------------------------------------------
// Approvals (delegated agent runs, WQ-8 S6)
// ---------------------------------------------------------------------------

const APPROVALS_POLL_MS = 3000;

function stopApprovalsPolling() {
  if (state.approvalsTimer) {
    clearInterval(state.approvalsTimer);
    state.approvalsTimer = null;
  }
}

function startApprovalsPolling() {
  stopApprovalsPolling();
  loadApprovals().catch((error) => showStatus("approvals-status", String(error), true));
  state.approvalsTimer = setInterval(() => {
    loadApprovals().catch((error) => showStatus("approvals-status", String(error), true));
  }, APPROVALS_POLL_MS);
}

async function loadApprovals() {
  const data = await api("/api/v1/settings/approvals");
  renderApprovals(data);
}

function approvalUsageText(request) {
  const input = request.usage_input_tokens || 0;
  const output = request.usage_output_tokens || 0;
  const total = request.usage_total_tokens || input + output;
  const cost = request.cost_usd == null ? "" : ` · $${Number(request.cost_usd).toFixed(4)}`;
  if (!input && !output && !total && request.cost_usd == null) {
    return "";
  }
  return `Run usage before this turn: ${input} in / ${output} out · ${total} total tokens${cost}`;
}

function renderApprovals(data) {
  const list = el("approvals-list");
  const empty = el("approvals-empty");
  if (!list || !empty) return;
  const pending = (data && data.pending) || [];
  list.replaceChildren();
  if (data && data.available === false) {
    empty.hidden = false;
    empty.textContent = "No delegated-run runtime is attached to this settings listener.";
    showStatus("approvals-status", "");
    return;
  }
  if (!pending.length) {
    empty.hidden = false;
    empty.textContent = "No pending approval requests.";
    showStatus("approvals-status", "Queue idle.");
    return;
  }
  empty.hidden = true;
  showStatus("approvals-status", `${pending.length} pending request${pending.length === 1 ? "" : "s"}.`);
  pending.forEach((request) => {
    const seconds = Math.max(0, Math.ceil((request.expires_in_ms || 0) / 1000));
    const allow = node("button", { class: "primary", type: "button", text: "Allow" });
    const deny = node("button", { class: "secondary", type: "button", text: "Deny" });
    const busy = (button) => {
      allow.disabled = true;
      deny.disabled = true;
      button.textContent = "Sending…";
    };
    allow.addEventListener("click", async () => {
      busy(allow);
      try {
        await respondApproval(request, true);
      } catch (error) {
        showStatus("approvals-status", String(error), true);
        allow.disabled = false;
        deny.disabled = false;
        allow.textContent = "Allow";
      }
    });
    deny.addEventListener("click", async () => {
      busy(deny);
      try {
        await respondApproval(request, false);
      } catch (error) {
        showStatus("approvals-status", String(error), true);
        allow.disabled = false;
        deny.disabled = false;
        deny.textContent = "Deny";
      }
    });
    list.append(
      node(
        "li",
        { class: "approval-row" },
        node(
          "div",
          { class: "approval-main" },
          node(
            "div",
            { class: "approval-title" },
            node("strong", { text: request.backend || "agent" }),
            node("span", { text: " · " }),
            node("code", { text: request.tool || "action" }),
            node("span", { class: "approval-deadline", text: ` · ${seconds}s left` })
          ),
          node("div", {
            class: "approval-meta",
            text: `task ${request.task_id} · request ${request.request_id}`,
          }),
          node("div", { class: "approval-args", text: request.args_summary || "(no arguments)" }),
          approvalUsageText(request)
            ? node("div", { class: "approval-usage", text: approvalUsageText(request) })
            : null
        ),
        node("div", { class: "approval-actions" }, allow, deny)
      )
    );
  });
}

async function respondApproval(request, allow) {
  await post("/api/v1/settings/approvals/respond", {
    task_id: request.task_id,
    request_id: request.request_id,
    allow,
  });
  await loadApprovals();
}

el("approvals-refresh").addEventListener("click", () => {
  loadApprovals().catch((error) => showStatus("approvals-status", String(error), true));
});

// ---------------------------------------------------------------------------
// First-run onboarding (guided)
// ---------------------------------------------------------------------------

const ONBOARDING_PRESET_TEXT = {
  "local-first": "Local first: Ollama on this PC, then free, subscription and paid endpoints.",
  "free-first": "Free first: opencode free tier, then local, subscription and paid endpoints.",
  "subscription-first": "Subscription first: Claude Code and Codex subscriptions, then free, local and paid.",
  byok: "Bring your own keys: the paid HTTP endpoints you configure, then local, free and subscription.",
  custom: "Custom: nothing is reordered; edit the fields below or use Providers/Defaults.",
};

function onboardingEmbeddingSelection() {
  const mode = el("onboarding-embedding-mode").value;
  if (mode === "keep") return null;
  const model = el("onboarding-embedding-model").value.trim();
  const dimensions = numberOrNull(el("onboarding-embedding-dimensions").value);
  if (mode === "ollama") {
    // The registry path is used so the choice does not depend on the legacy
    // `ai.embedding.provider` (which the patch API cannot change). An existing
    // Ollama endpoint is reused; otherwise `ollama-local` is created.
    const existing = ((state.data && state.data.endpoints) || []).find(
      (endpoint) => endpoint.kind === "ollama",
    );
    const name = existing ? existing.name : "ollama-local";
    const config = (state.data.config && state.data.config.ai) || {};
    const legacy = (config.embedding && config.embedding.url) || "http://127.0.0.1:11434";
    const configured = config.reasoning && config.reasoning.model;
    const chat = (state.data.probe && state.data.probe.recommended_model) ||
      (configured && configured !== "auto" ? configured : "") ||
      "qwen2.5-coder:7b";
    const embedModel =
      model || (existing && existing.models && existing.models.embed) || "nomic-embed-text";
    const embedDimensions =
      dimensions || (existing && existing.dimensions) || 768;
    const endpoints = existing
      ? null
      : {
          [name]: {
            kind: "ollama",
            base_url: legacy,
            models: { chat, embed: embedModel },
            dimensions: embedDimensions,
            cost: "free",
            origin: "local",
          },
        };
    return {
      embedding: {
        endpoint: name,
        model: embedModel,
        dimensions: embedDimensions,
      },
      endpoints,
    };
  }
  const endpoint = el("onboarding-embedding-endpoint").value;
  if (!endpoint) return null;
  const patch = { endpoint };
  if (model) patch.model = model;
  if (dimensions) patch.dimensions = dimensions;
  return { embedding: patch, endpoints: null };
}

function syncOnboardingEmbedding() {
  const mode = el("onboarding-embedding-mode").value;
  state.onboardingEmbeddingMode = mode;
  const endpointLabel = el("onboarding-embedding-endpoint-label");
  endpointLabel.hidden = mode !== "endpoint";
  const warning = el("onboarding-embedding-warning");
  const probe = (state.data && state.data.onboarding && state.data.onboarding.embedding) || {};
  if (mode !== "keep" && probe.warning) {
    warning.hidden = false;
    warning.textContent = probe.warning;
  } else {
    warning.hidden = true;
    warning.textContent = "";
  }
  if (mode === "endpoint") {
    const endpoint = (state.data && state.data.endpoints || []).find(
      (candidate) => candidate.name === el("onboarding-embedding-endpoint").value,
    );
    if (endpoint) {
      if (endpoint.models && endpoint.models.embed) {
        el("onboarding-embedding-model").value = endpoint.models.embed;
      }
      if (endpoint.dimensions) {
        el("onboarding-embedding-dimensions").value = endpoint.dimensions;
      }
    }
  }
  updateOnboardingSummary();
}

function updateOnboardingSummary() {
  const lines = [];
  if (state.onboardingPreset) {
    lines.push(`Preset: ${state.onboardingPreset} (${ONBOARDING_PRESET_TEXT[state.onboardingPreset]})`);
  }
  const mode = el("onboarding-embedding-mode").value;
  if (mode === "ollama") {
    lines.push(
      `Embeddings: Ollama endpoint · ${el("onboarding-embedding-model").value.trim() || "nomic-embed-text"} · ${el("onboarding-embedding-dimensions").value || 768} dims`,
    );
  } else if (mode === "endpoint") {
    lines.push(
      `Embeddings: ${el("onboarding-embedding-endpoint").value || "(choose an endpoint)"} · ${el("onboarding-embedding-model").value.trim() || "endpoint default"} · ${el("onboarding-embedding-dimensions").value || "endpoint default"} dims`,
    );
  } else {
    lines.push("Embeddings: keep current");
  }
  const login = el("onboarding-login-box").textContent.trim();
  if (login) lines.push(`Agent login: ${login.split("\n")[0]}`);
  el("onboarding-summary").textContent = lines.length
    ? lines.join("\n")
    : "Choose a preset, an embedding path, or both.";
}

function renderOnboardingFlow(data) {
  const onboarding = data.onboarding || {};
  const probe = data.probe || {};
  const embedding = onboarding.embedding || {};
  const agents = onboarding.agents || data.agent_backends || [];

  const detection = el("onboarding-detection");
  const rows = [];
  rows.push(node("div", { class: "detection-item" },
    node("strong", { text: "Ollama" }),
    badge(onboarding.ollama || probe.ollama_reachable ? "reachable" : "not reachable", onboarding.ollama ? "ok" : "muted"),
    node("span", { class: "hint", text: (probe.gpu_name || "unknown GPU") + " · tier " + (probe.tier || "?") })));
  const localEndpoints = (data.endpoints || [])
    .filter((endpoint) => endpoint.origin === "local")
    .map((endpoint) => endpoint.name);
  const detectedLocalEndpoints = onboarding.local_endpoints || [];
  const localParts = [];
  if (localEndpoints.length) localParts.push(localEndpoints.join(", "));
  if (detectedLocalEndpoints.length) localParts.push(`detected ${detectedLocalEndpoints.join(", ")}`);
  const localBadge = localEndpoints.length
    ? `${localEndpoints.length} configured`
    : detectedLocalEndpoints.length
      ? `${detectedLocalEndpoints.length} detected`
      : "none configured";
  rows.push(node("div", { class: "detection-item" },
    node("strong", { text: "Local endpoints" }),
    badge(localBadge, localEndpoints.length || detectedLocalEndpoints.length ? "ok" : "muted"),
    node("span", { class: "hint", text: localParts.length ? localParts.join(" · ") : "The wizard probes common local ports; add one in Providers." })));
  agents.forEach((agent) => {
    const detectionInfo = agent.detection || {};
    rows.push(node("div", { class: "detection-item" },
      node("strong", { text: agent.key }),
      badge(detectionInfo.found ? `detected ${detectionInfo.version || ""}`.trim() : "not installed", detectionInfo.found ? (detectionInfo.drift ? "warn" : "ok") : "muted"),
      node("span", { class: "hint", text: detectionInfo.found ? (detectionInfo.path || agent.binary) : "Install the CLI, then refresh." })));
  });
  rows.push(node("div", { class: "detection-item" },
    node("strong", { text: "Embeddings" }),
    badge(embedding.endpoint || embedding.provider || "legacy", "muted"),
    node("span", { class: "hint", text: `${embedding.model || "default"} · ${embedding.dimensions || 768} dims · store ${embedding.store_dimension == null ? "unknown" : embedding.store_dimension}` })));
  detection.replaceChildren(...rows);

  const agentSelect = el("onboarding-agent");
  const previousAgent = agentSelect.value;
  const detectedAgents = agents.filter((agent) => agent.detection && agent.detection.found);
  agentSelect.replaceChildren();
  if (!detectedAgents.length) {
    agentSelect.append(node("option", { value: "", text: "No agent CLI detected — skip this step" }));
    agentSelect.disabled = true;
    el("onboarding-login-start").disabled = true;
  } else {
    detectedAgents.forEach((agent) => {
      const version = agent.detection.version || "";
      const drift = agent.detection.drift ? " (version drift)" : "";
      agentSelect.append(node("option", { value: agent.key, text: `${agent.key} ${version}${drift}`.trim() }));
    });
    agentSelect.disabled = false;
    el("onboarding-login-start").disabled = false;
    if (detectedAgents.some((agent) => agent.key === previousAgent)) {
      agentSelect.value = previousAgent;
    }
  }

  const modeSelect = el("onboarding-embedding-mode");
  modeSelect.value = state.onboardingEmbeddingMode || "keep";
  const endpointSelect = el("onboarding-embedding-endpoint");
  const previousEndpoint = endpointSelect.value;
  endpointSelect.replaceChildren();
  (data.endpoints || [])
    .filter((endpoint) => EMBED_KINDS.has(endpoint.kind))
    .forEach((endpoint) => endpointSelect.append(node("option", { value: endpoint.name, text: `${endpoint.name} (${endpoint.kind})` })));
  if (previousEndpoint && (data.endpoints || []).some((endpoint) => endpoint.name === previousEndpoint)) {
    endpointSelect.value = previousEndpoint;
  } else if (embedding.endpoint) {
    endpointSelect.value = embedding.endpoint;
  }
  if (!endpointSelect.options.length) {
    endpointSelect.append(node("option", { value: "", text: "No embedding endpoint configured" }));
  }
  el("onboarding-embedding-model").value = embedding.model || "";
  el("onboarding-embedding-dimensions").value = embedding.dimensions || 768;
  syncOnboardingEmbedding();

  document.querySelectorAll("[data-onboarding-preset]").forEach((button) => {
    button.classList.toggle("active", button.dataset.onboardingPreset === state.onboardingPreset);
  });
  if (state.onboardingPreset) {
    showStatus("onboarding-preset-status", ONBOARDING_PRESET_TEXT[state.onboardingPreset]);
  } else {
    showStatus("onboarding-preset-status", "");
  }
}

document.querySelectorAll("[data-onboarding-preset]").forEach((button) => {
  button.addEventListener("click", () => {
    state.onboardingPreset = button.dataset.onboardingPreset;
    document.querySelectorAll("[data-onboarding-preset]").forEach((other) => {
      other.classList.toggle("active", other === button);
    });
    showStatus("onboarding-preset-status", ONBOARDING_PRESET_TEXT[state.onboardingPreset]);
    updateOnboardingSummary();
  });
});

el("onboarding-embedding-mode").addEventListener("change", syncOnboardingEmbedding);
el("onboarding-embedding-endpoint").addEventListener("change", syncOnboardingEmbedding);
el("onboarding-embedding-model").addEventListener("input", updateOnboardingSummary);
el("onboarding-embedding-dimensions").addEventListener("input", updateOnboardingSummary);
el("onboarding-refresh").addEventListener("click", () => {
  load().catch((error) => showStatus("onboarding-apply-status", String(error), true));
});

el("onboarding-login-start").addEventListener("click", async () => {
  const key = el("onboarding-agent").value;
  const box = el("onboarding-login-box");
  if (!key) {
    box.replaceChildren(node("p", { class: "hint", text: "No agent CLI detected; skip this step." }));
    return;
  }
  box.replaceChildren(node("p", { class: "hint", text: "Starting login flow…" }));
  try {
    const flow = await post(`/api/v1/settings/agents/${key}/login/start`, {});
    renderLoginFlow(box, key, flow);
    updateOnboardingSummary();
  } catch (error) {
    box.replaceChildren(node("p", { class: "error-text", text: String(error) }));
  }
});

el("onboarding-login-skip").addEventListener("click", () => {
  el("onboarding-login-box").replaceChildren(
    node("p", { class: "hint", text: "Skipped — you can sign in later from the Agents screen." }),
  );
  updateOnboardingSummary();
});

el("onboarding-apply").addEventListener("click", async () => {
  const status = el("onboarding-apply-status");
  const button = el("onboarding-apply");
  const body = { preset: state.onboardingPreset || "custom" };
  const embedding = onboardingEmbeddingSelection();
  if (embedding) {
    body.embedding = embedding.embedding;
    if (embedding.endpoints) {
      body.endpoints = { upsert: embedding.endpoints, remove: [] };
    }
  }
  if (!state.onboardingPreset && !embedding) {
    showStatus("onboarding-apply-status", "Choose a preset or an embedding path first.", true);
    return;
  }
  button.disabled = true;
  status.classList.remove("error-text");
  status.textContent = "Applying…";
  try {
    const result = await post("/api/v1/settings/preset", body);
    const parts = [];
    (result.diff || []).forEach((entry) => parts.push(`${entry.path}: ${entry.from} → ${entry.to}`));
    if (result.restart_required) parts.push("Restart Ibis Assistant to apply the structural change.");
    (result.warnings || []).forEach((warning) => parts.push(`warning: ${warning}`));
    status.textContent = parts.length ? parts.join(" · ") : "Onboarding applied.";
    state.onboardingPreset = null;
    await load();
  } catch (error) {
    status.textContent = String(error);
    status.classList.add("error-text");
  } finally {
    button.disabled = false;
  }
});


function memoryQuery() {
  const params = new URLSearchParams();
  const filters = {
    kind: el("memory-kind").value,
    status: el("memory-status").value,
    visibility: el("memory-visibility").value,
  };
  Object.entries(filters).forEach(([key, value]) => {
    if (value) params.set(key, value);
  });
  return params.toString();
}

function memoryFlag(status) {
  if (status === "stale" || status === "superseded" || status === "archived") {
    return status;
  }
  return "current";
}

function renderMemories(memories) {
  const list = el("memory-list");
  list.replaceChildren();
  memories.forEach((memory) => {
    const card = node("article", { class: "memory-card" });
    const heading = node("div", { class: "memory-card-heading" });
    const title = node("strong", { text: memory.title || memory.kind || "Memory" });
    const flags = node("div", { class: "memory-flags" });
    const kind = node("span", { class: "memory-flag", text: memory.kind || "memory" });
    const status = node("span", { class: `memory-flag ${memoryFlag(memory.status)}`, text: memory.status || "current" });
    flags.append(kind, status);
    heading.append(title, flags);

    const content = node("p", { class: "memory-content", text: memory.content || "" });

    const footer = node("div", { class: "memory-card-footer" });
    const details = node("span", { text: [memory.owner, memory.updated_at].filter(Boolean).join(" · ") });
    const share = node("label", { class: "share-toggle" });
    const toggle = node("input", { type: "checkbox", "aria-label": `Share ${memory.title || memory.id} with team` });
    toggle.checked = memory.visibility === "team";
    const shareText = node("span", { text: toggle.checked ? "Team" : "Personal" });
    toggle.addEventListener("change", async () => {
      toggle.disabled = true;
      const visibility = toggle.checked ? "team" : "personal";
      try {
        await post("/api/v1/settings/memory/share", { id: memory.id, visibility });
        memory.visibility = visibility;
        shareText.textContent = visibility === "team" ? "Team" : "Personal";
      } catch (error) {
        toggle.checked = !toggle.checked;
        el("memory-status-message").textContent = String(error);
      } finally {
        toggle.disabled = false;
      }
    });
    share.append(toggle, shareText);
    footer.append(details, share);
    card.append(heading, content, footer);
    list.append(card);
  });
}

async function loadMemories() {
  const message = el("memory-status-message");
  message.textContent = "Loading memories…";
  const query = memoryQuery();
  const data = await api(`/api/v1/settings/memory${query ? `?${query}` : ""}`);
  if (!data.available) {
    renderMemories([]);
    message.textContent = data.message || "Memory database is not available.";
    return;
  }
  const memories = data.memories || [];
  renderMemories(memories);
  message.textContent = memories.length ? `${memories.length} memories` : "No memories match these filters.";
}

async function exportMemories() {
  const message = el("memory-status-message");
  const query = memoryQuery();
  const response = await fetch(`/api/v1/settings/memory/export${query ? `?${query}` : ""}`);
  if (!response.ok) {
    message.textContent = `Export failed: ${await response.text()}`;
    return;
  }
  const blob = await response.blob();
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = "ibis-memories.json";
  link.click();
  URL.revokeObjectURL(url);
  message.textContent = "Memory export downloaded.";
}

el("memory-refresh").addEventListener("click", () => {
  loadMemories().catch((error) => {
    el("memory-status-message").textContent = String(error);
  });
});
el("memory-export").addEventListener("click", exportMemories);
["memory-kind", "memory-status", "memory-visibility"].forEach((id) => {
  el(id).addEventListener("change", () => {
    loadMemories().catch((error) => {
      el("memory-status-message").textContent = String(error);
    });
  });
});

// ---------------------------------------------------------------------------
// Runtime topology (WQ-10 T2.4, read-only)
// ---------------------------------------------------------------------------

function runtimeCard(label, value) {
  const card = node("div", { class: "summary-card" });
  card.append(node("strong", { text: value }), node("span", { text: label }));
  return card;
}

function runtimeEmpty(text) {
  return node("div", { class: "placeholder", text });
}

function renderRuntimeLeases(leases) {
  const list = el("runtime-leases");
  list.replaceChildren();
  if (!leases.length) {
    list.append(runtimeEmpty("No lease rows (leases disabled or the store is empty)."));
    return;
  }
  leases.forEach((lease) => {
    const card = node("article", { class: "card" });
    const heading = node("div", { class: "card-heading" });
    heading.append(
      node("strong", { text: lease.duty }),
      badge(
        lease.held_by_self ? "held by this process" : "held by a peer",
        lease.held_by_self ? "ok" : "muted",
      ),
    );
    card.append(
      heading,
      node("div", { class: "card-detail", text: `owner ${lease.owner} · epoch ${lease.epoch}` }),
      node("div", {
        class: "card-detail",
        text: `expires ${lease.expires_at || "n/a"} · heartbeat ${lease.heartbeat_at || "n/a"}`,
      }),
    );
    list.append(card);
  });
}

function renderRuntimePeers(peers) {
  const list = el("runtime-peers");
  list.replaceChildren();
  if (!peers.length) {
    list.append(runtimeEmpty("No registered peers (leases disabled or the store is empty)."));
    return;
  }
  peers.forEach((peer) => {
    const card = node("article", { class: "card" });
    const heading = node("div", { class: "card-heading" });
    heading.append(
      node("strong", { text: peer.host || peer.id }),
      badge(peer.is_self ? "this process" : "peer", peer.is_self ? "ok" : "muted"),
    );
    card.append(
      heading,
      node("div", { class: "card-detail", text: `${peer.id} · pid ${peer.pid} · v${peer.version}` }),
      node("div", {
        class: "card-detail",
        text: `roles ${(peer.roles || []).join(", ") || "n/a"} · capabilities ${(peer.capabilities || []).join(", ") || "n/a"}`,
      }),
      node("div", {
        class: "card-detail",
        text: `started ${peer.started_at || "n/a"} · last seen ${peer.last_seen || "n/a"}`,
      }),
    );
    list.append(card);
  });
}

function renderRuntimeStatus(data) {
  const summary = el("runtime-summary");
  summary.replaceChildren();
  const self = data.self || {};
  summary.append(runtimeCard("role", data.role || self.role || "n/a"));
  summary.append(runtimeCard("leases", String((data.leases || []).length)));
  summary.append(runtimeCard("peers", String((data.peers || []).length)));
  summary.append(runtimeCard("duties", (self.duties || []).join(", ") || "none"));
  summary.append(runtimeCard("owner", self.owner || "n/a"));
  summary.append(runtimeCard("leases enabled", self.leases_enabled ? "yes" : "no"));
  el("runtime-warnings").textContent = (data.warnings || []).join(" · ");
  renderRuntimeLeases(data.leases || []);
  renderRuntimePeers(data.peers || []);
}

async function loadRuntimeStatus() {
  const message = el("runtime-status-message");
  message.textContent = "Loading runtime status…";
  message.classList.remove("error-text");
  try {
    const data = await api("/api/v1/runtime/status");
    renderRuntimeStatus(data);
    message.textContent = `Updated ${data.generated_at || ""}`.trim();
  } catch (error) {
    message.textContent = String(error);
    message.classList.add("error-text");
    throw error;
  }
}

el("runtime-refresh").addEventListener("click", () => {
  loadRuntimeStatus().catch(() => {});
});

// ---------------------------------------------------------------------------
// Log sources (WQ-11 T2.4, review/monitor)
// ---------------------------------------------------------------------------

function logsStateBadge(state, muted) {
  const kind = state === "auto" ? "ok" : state === "review" ? "warn" : "muted";
  return badge(muted ? `${state} · muted` : state, kind);
}

function renderLogCounts(counts) {
  const box = el("logs-counts");
  box.replaceChildren();
  ["auto", "review", "manual", "stale", "muted", "anomalies"].forEach((key) => {
    const card = node("div", { class: "summary-card" });
    card.append(
      node("strong", { text: String(counts[key] || 0) }),
      node("span", { text: key }),
    );
    box.append(card);
  });
}

function renderLogSources(data) {
  const list = el("logs-list");
  list.replaceChildren();
  const sources = data.sources || [];
  if (!sources.length) {
    list.append(node("div", { class: "placeholder", text: "No log sources match the filter." }));
    return;
  }
  sources.forEach((source) => {
    const card = node("article", { class: "card" });
    card.style.cursor = "pointer";
    const heading = node("div", { class: "card-heading" });
    heading.append(
      node("strong", { text: `${source.project || "unknown"} / ${source.pattern || "?"}` }),
      logsStateBadge(source.state, source.muted),
    );
    card.append(
      heading,
      node("div", {
        class: "card-detail",
        text: `version ${source.version_ref || "n/a"} (${source.version_source || "n/a"}) · confidence ${Number(source.confidence || 0).toFixed(2)}`,
      }),
      node("div", {
        class: "card-detail",
        text: `commit ${source.resolved_commit || "n/a"} · branch/env ${source.branch || "n/a"}/${source.env || "n/a"}`,
      }),
      node("div", {
        class: "card-detail",
        text: `files ${source.files} · anomalies ${source.anomalies || 0} · last seen ${source.last_seen_at || "n/a"}${source.warnings.length ? ` · ${source.warnings.length} warning(s)` : ""}`,
      }),
    );
    card.addEventListener("click", () => {
      loadLogSourceDetail(source.id).catch((error) => {
        el("logs-status-message").textContent = String(error);
      });
    });
    list.append(card);
  });
}

async function loadLogSources() {
  const message = el("logs-status-message");
  message.textContent = "Loading log sources…";
  message.classList.remove("error-text");
  try {
    const params = new URLSearchParams();
    const state = el("logs-state").value;
    if (state && state !== "all") params.set("state", state);
    const project = el("logs-project").value.trim();
    if (project) params.set("project", project);
    const query = params.toString();
    const data = await api(`/api/v1/logs/sources${query ? `?${query}` : ""}`);
    renderLogCounts(data.counts || {});
    renderLogSources(data);
    message.textContent = `Updated ${data.generated_at || ""}`.trim();
  } catch (error) {
    message.textContent = String(error);
    message.classList.add("error-text");
    throw error;
  }
}

function renderLogSourceDetail(data) {
  const box = el("logs-detail");
  box.replaceChildren();
  const source = data.source || {};
  const card = node("article", { class: "card" });
  const heading = node("div", { class: "card-heading" });
  heading.append(
    node("strong", { text: `${source.project || "unknown"} / ${source.pattern || "?"}` }),
    logsStateBadge(source.state, source.muted),
  );
  card.append(heading);
  card.append(
    node("div", { class: "card-detail", text: `id ${source.id}` }),
    node("div", { class: "card-detail", text: `version ${source.version_ref || "n/a"} (${source.version_source || "n/a"}) · confidence ${Number(source.confidence || 0).toFixed(2)}` }),
    node("div", { class: "card-detail", text: `commit ${source.resolved_commit || "n/a"} · branch ${source.branch || "n/a"} · env ${source.env || "n/a"}` }),
    node("div", { class: "card-detail", text: `files ${source.files} · anomalies ${source.anomalies || 0} · last seen ${source.last_seen_at || "n/a"} · current ${source.is_current}` }),
  );
  if (source.warnings && source.warnings.length) {
    card.append(node("div", { class: "card-detail", text: `warnings: ${source.warnings.join(" · ")}` }));
  }
  if (source.confirmed_by) {
    card.append(node("div", { class: "card-detail", text: `confirmed by ${source.confirmed_by} at ${source.confirmed_at || "n/a"}${source.review_note ? ` — ${source.review_note}` : ""}` }));
  }
  if (source.muted) {
    card.append(node("div", { class: "card-detail", text: `muted by ${source.muted_by || "n/a"} at ${source.muted_at || "n/a"}` }));
  }
  if (data.files && data.files.length) {
    const files = node("div", { class: "card-detail" });
    files.append(node("strong", { text: "Files" }));
    data.files.forEach((file) => {
      files.append(node("div", { text: `${file.file_name || "?"} · ${file.path || "n/a"} · offset ${file.offset || 0} · anomalies ${file.anomalies || 0}` }));
    });
    card.append(files);
  }
  const actions = node("div", { class: "actions" });
  const note = node("input", { type: "text", placeholder: "review note (optional)" });
  const pattern = node("label", { class: "share-toggle" });
  const patternBox = node("input", { type: "checkbox" });
  pattern.append(patternBox, node("span", { text: "apply to pattern" }));
  const confirm = node("button", { class: "secondary", type: "button", text: "Confirm" });
  confirm.addEventListener("click", async () => {
    confirm.disabled = true;
    try {
      await post(`/api/v1/logs/sources/${encodeURIComponent(source.id)}/confirm`, {
        actor: "settings",
        note: note.value,
        apply_to_pattern: patternBox.checked,
      });
      await loadLogSources();
      await loadLogSourceDetail(source.id);
    } catch (error) {
      el("logs-status-message").textContent = String(error);
    } finally {
      confirm.disabled = false;
    }
  });
  const mute = node("button", { class: "secondary", type: "button", text: source.muted ? "Unmute" : "Mute" });
  mute.addEventListener("click", async () => {
    mute.disabled = true;
    try {
      await post(`/api/v1/logs/sources/${encodeURIComponent(source.id)}/mute`, {
        muted: !source.muted,
        actor: "settings",
      });
      await loadLogSources();
      await loadLogSourceDetail(source.id);
    } catch (error) {
      el("logs-status-message").textContent = String(error);
    } finally {
      mute.disabled = false;
    }
  });
  const reinfer = node("button", { class: "secondary", type: "button", text: "Re-infer (proposal)" });
  reinfer.disabled = !data.reinfer_available;
  reinfer.addEventListener("click", async () => {
    reinfer.disabled = true;
    try {
      const proposal = await post(`/api/v1/logs/sources/${encodeURIComponent(source.id)}/reinfer`, {});
      const pre = node("pre", { text: JSON.stringify(proposal, null, 2) });
      card.append(node("div", { class: "card-detail", text: "Re-infer proposal (read-only):" }), pre);
    } catch (error) {
      el("logs-status-message").textContent = String(error);
    } finally {
      reinfer.disabled = false;
    }
  });
  actions.append(note, pattern, confirm, mute, reinfer);
  card.append(actions);
  box.append(card);
}

async function loadLogSourceDetail(id) {
  const data = await api(`/api/v1/logs/sources/${encodeURIComponent(id)}`);
  renderLogSourceDetail(data);
}

el("logs-refresh").addEventListener("click", () => {
  loadLogSources().catch(() => {});
});
el("logs-load").addEventListener("click", () => {
  loadLogSources().catch(() => {});
});
el("logs-state").addEventListener("change", () => {
  loadLogSources().catch(() => {});
});
el("logs-bulk-confirm").addEventListener("click", async () => {
  const button = el("logs-bulk-confirm");
  button.disabled = true;
  try {
    const project = el("logs-project").value.trim();
    await post("/api/v1/logs/sources/confirm", {
      state: "auto",
      project: project || null,
      actor: "settings",
    });
    await loadLogSources();
  } catch (error) {
    el("logs-status-message").textContent = String(error);
  } finally {
    button.disabled = false;
  }
});

// ---------------------------------------------------------------------------
// Product health (WQ-14 T2.2)
// ---------------------------------------------------------------------------

function healthMetricValue(report, name) {
  const samples = Object.values(report.sections || {}).flat();
  const sample = samples.find((item) => item.name === name);
  return sample ? Number(sample.value) : null;
}

function formatHealthNumber(value, unit) {
  if (value === null || value === undefined || Number.isNaN(value)) return "n/a";
  if (unit === "bytes") {
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let size = value;
    let index = 0;
    while (size >= 1024 && index < units.length - 1) {
      size /= 1024;
      index += 1;
    }
    return `${size.toFixed(index === 0 ? 0 : 1)} ${units[index]}`;
  }
  if (unit === "ratio") return `${(value * 100).toFixed(1)}%`;
  if (unit === "ms") return `${value.toFixed(1)} ms`;
  if (unit === "usd") return `$${value.toFixed(2)}`;
  return Number.isInteger(value) ? String(value) : value.toFixed(2);
}

function healthStatusBadge(status) {
  const kind = status === "ok" ? "ok" : status === "degraded" ? "warn" : status === "error" ? "danger" : "muted";
  return badge(status || "unknown", kind);
}

function renderHealthStatus(report) {
  const card = el("health-status-card");
  card.replaceChildren();
  card.className = `health-status-card ${report.status || "disabled"}`;
  const heading = node("div", { class: "card-heading" });
  heading.append(
    node("strong", { text: `Health ${report.status || "unknown"}` }),
    healthStatusBadge(report.status),
  );
  card.append(
    heading,
    node("div", {
      class: "card-detail",
      text: `${report.generated_at || "never"} · ${report.scope || "global"}${report.project ? ` / ${report.project}` : ""} · role ${report.role || "n/a"} · v${report.version || "n/a"} · uptime ${report.uptime_secs || 0}s`,
    }),
  );
  if (report.warnings && report.warnings.length) {
    card.append(node("div", { class: "card-detail", text: `warnings: ${report.warnings.join(" · ")}` }));
  }
}

function renderHealthSummary(report) {
  const box = el("health-summary");
  box.replaceChildren();
  const summary = report.summary || {};
  const db = summary.db_latency_ms ?? healthMetricValue(report, "runtime.db.latency_ms");
  const memory = summary.memory_current ?? healthMetricValue(report, "memory.current.count");
  const pending = summary.pending_review ?? healthMetricValue(report, "memory.pending_review.count");
  const aiCalls = summary.ai_calls ?? healthMetricValue(report, "ai.calls.count");
  const aiErrors = summary.ai_errors_ratio ?? healthMetricValue(report, "ai.errors.ratio");
  const queued = summary.tasks_queued ?? healthMetricValue(report, "runtime.tasks.queued");
  const running = summary.tasks_running ?? healthMetricValue(report, "runtime.tasks.running");
  const failed = summary.tasks_failed ?? healthMetricValue(report, "runtime.tasks.failed");
  const storage = summary.storage_db_bytes ?? healthMetricValue(report, "storage.db.bytes");
  const cards = [
    ["DB latency", formatHealthNumber(db, "ms")],
    ["Memory current", formatHealthNumber(memory, "count")],
    ["Pending review", formatHealthNumber(pending, "count")],
    ["AI calls", formatHealthNumber(aiCalls, "count")],
    ["AI errors", formatHealthNumber(aiErrors, "ratio")],
    ["Tasks queued", formatHealthNumber(queued, "count")],
    ["Tasks running", formatHealthNumber(running, "count")],
    ["Tasks failed", formatHealthNumber(failed, "count")],
    ["DB size", formatHealthNumber(storage, "bytes")],
  ];
  cards.forEach(([label, value]) => {
    const card = node("div", { class: "summary-card" });
    card.append(node("strong", { text: value }), node("span", { text: label }));
    box.append(card);
  });
}

function adviceActionLabel(advice) {
  const action = advice.action;
  if (!action) return "";
  let label = action.tool || action.command || action.kind || "";
  const args = Object.entries(action.args || {});
  if (args.length) label += `(${args.map(([key, value]) => `${key}=${value}`).join(", ")})`;
  return label;
}

async function healthAdviceAction(id, action, label) {
  if (action === "apply") {
    const confirmed = window.confirm(
      "Mark this advice as applied? This records the manual audit (applied_by=manual, verdict=unknown) and does not execute the action. The auto_safe executor owns execution.",
    );
    if (!confirmed) return;
  }
  const note = window.prompt(`${label} note (optional, audit metadata)`, "");
  if (note === null) return;
  await post(`/api/v1/health/advice/${encodeURIComponent(id)}/${action}`, {
    note: note.trim() ? note.trim() : null,
  });
  await loadHealth();
}

function renderHealthAdvice(data) {
  const list = el("health-advice-list");
  list.replaceChildren();
  const empty = el("health-advice-empty");
  const advice = data.advice || [];
  if (data.warnings && data.warnings.length) {
    list.append(node("div", { class: "warning", text: data.warnings.join(" · ") }));
  }
  if (!data.advice_enabled) {
    empty.hidden = false;
    empty.textContent = "Advice is disabled (health.advice.mode=off).";
    return;
  }
  if (!advice.length) {
    empty.hidden = false;
    empty.textContent = "No advice matches status=open.";
    return;
  }
  empty.hidden = true;
  advice.forEach((item) => {
    const card = node("article", { class: "card advice-row" });
    const heading = node("div", { class: "card-heading" });
    heading.append(
      node("strong", { text: item.rule || "advice" }),
      healthStatusBadge(item.severity === "warn" ? "degraded" : item.severity),
      badge(item.status || "open", item.status === "open" ? "warn" : "muted"),
    );
    card.append(heading, node("div", { class: "card-detail", text: item.message || "" }));
    const evidence = Object.entries(item.evidence || {})
      .map(([metric, value]) => `${metric}=${value}`)
      .join(", ");
    if (evidence) {
      card.append(node("div", { class: "card-detail", text: `evidence: ${evidence}` }));
    }
    const actionLabel = adviceActionLabel(item);
    if (actionLabel) {
      card.append(node("div", { class: "card-detail", text: `action: ${actionLabel}` }));
    }
    if (item.note) {
      card.append(node("div", { class: "card-detail", text: `note: ${item.note}` }));
    }
    const actions = node("div", { class: "actions advice-actions" });
    [
      ["ack", "Accept"],
      ["dismiss", "Dismiss"],
      ["apply", "Apply"],
    ].forEach(([action, label]) => {
      const button = node("button", { class: action === "apply" ? "primary" : "secondary", type: "button", text: label });
      button.addEventListener("click", async () => {
        actions.querySelectorAll("button").forEach((other) => {
          other.disabled = true;
        });
        try {
          await healthAdviceAction(item.dedupe_key, action, label);
        } catch (error) {
          el("health-status-message").textContent = String(error);
        } finally {
          actions.querySelectorAll("button").forEach((other) => {
            other.disabled = false;
          });
        }
      });
      actions.append(button);
    });
    card.append(actions);
    list.append(card);
  });
}

function renderHealthTrend(data) {
  const box = el("health-trend");
  box.replaceChildren();
  const points = data.points || [];
  if (!points.length) {
    box.append(node("div", { class: "placeholder", text: `No samples for ${data.metric || "the metric"} in the window.` }));
    return;
  }
  const width = 520;
  const height = 80;
  const pad = 6;
  const values = points.map((point) => Number(point.value));
  const min = Math.min(...values);
  const max = Math.max(...values);
  const span = max - min || 1;
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", `0 0 ${width} ${height}`);
  svg.setAttribute("role", "img");
  svg.setAttribute("aria-label", `${data.metric} trend`);
  const coords = points.map((point, index) => {
    const x = points.length === 1 ? width / 2 : pad + (index / (points.length - 1)) * (width - pad * 2);
    const y = height - pad - ((Number(point.value) - min) / span) * (height - pad * 2);
    return [x, y];
  });
  const polyline = document.createElementNS("http://www.w3.org/2000/svg", "polyline");
  polyline.setAttribute("points", coords.map(([x, y]) => `${x.toFixed(1)},${y.toFixed(1)}`).join(" "));
  polyline.setAttribute("fill", "none");
  polyline.setAttribute("stroke", "#0b6e4f");
  polyline.setAttribute("stroke-width", "2");
  svg.append(polyline);
  const last = points[points.length - 1];
  box.append(
    svg,
    node("div", {
      class: "hint",
      text: `${data.metric} · latest ${formatHealthNumber(Number(last.value), data.unit)} · ${points.length} samples · ${points[0].at || ""} → ${last.at || ""}`,
    }),
  );
}

async function loadHealthTrend() {
  const metric = el("health-metric").value;
  const data = await api(`/api/v1/health/trend?metric=${encodeURIComponent(metric)}&days=7&limit=96`);
  renderHealthTrend(data);
}

async function loadHealth() {
  const message = el("health-status-message");
  message.textContent = "Loading health…";
  message.classList.remove("error-text");
  try {
    const report = await api("/api/v1/health/report");
    renderHealthStatus(report);
    renderHealthSummary(report);
    const disabled = el("health-disabled");
    const probe = el("health-probe");
    if (!report.enabled) {
      disabled.hidden = false;
      disabled.textContent = "health.enabled=false: the collector and probes are disabled; this screen is read-only and writes nothing.";
      probe.disabled = true;
      renderHealthAdvice({ advice: [], advice_enabled: false, warnings: [] });
      renderHealthTrend({ metric: el("health-metric").value, points: [] });
      message.textContent = "Health is disabled.";
      return;
    }
    disabled.hidden = true;
    probe.disabled = false;
    const advice = report.advice_enabled
      ? await api("/api/v1/health/advice?status=open&limit=50")
      : { advice: [], advice_enabled: false, warnings: [] };
    renderHealthAdvice(advice);
    await loadHealthTrend();
    message.textContent = `Updated ${report.generated_at || ""}`.trim();
  } catch (error) {
    if (String(error).includes("HTTP 404")) {
      message.textContent =
        "Health surfaces are not mounted in this settings session (plugin mode). Start the personal daemon to collect and view health.";
      message.classList.add("error-text");
      el("health-probe").disabled = true;
      return;
    }
    message.textContent = String(error);
    message.classList.add("error-text");
    throw error;
  }
}

el("health-refresh").addEventListener("click", () => {
  loadHealth().catch(() => {});
});
el("health-metric").addEventListener("change", () => {
  loadHealthTrend().catch((error) => {
    el("health-status-message").textContent = String(error);
  });
});
el("health-probe").addEventListener("click", async () => {
  const button = el("health-probe");
  button.disabled = true;
  el("health-status-message").textContent = "Running the bounded light probe…";
  try {
    await post("/api/v1/health/probe", {});
    await loadHealth();
  } catch (error) {
    el("health-status-message").textContent = String(error);
  } finally {
    button.disabled = false;
  }
});

// ---------------------------------------------------------------------------
// Boot
// ---------------------------------------------------------------------------

load().catch((error) => {
  el("probe").textContent = String(error);
  el("probe").classList.add("error-text");
});
loadMemories().catch((error) => {
  el("memory-status-message").textContent = String(error);
});
