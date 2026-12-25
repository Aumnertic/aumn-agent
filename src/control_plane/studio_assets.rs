//! Zero-CDN Embedded Web Studio Frontend Asset Bundle (`/studio/app.css`,
//! `/studio/app.js`, `/studio/favicon.svg`, `/studio/manifest.json`).
//!
//! Self-contained dark/light Mission Control UI implementing live `EventSource`
//! SSE streaming, interactive chat & tool call inspection, human-in-the-loop
//! approval decisions with `X-CSRF-Token`, cron dry-run previews, server-rendered
//! SVG DAG / Trace Waterfall / Knowledge-Graph pan-zoom viewer, hybrid memory
//! search, and live TOML config unified-diff previewing.

/// Embedded Studio vector emblem (`image/svg+xml`).
pub const STUDIO_FAVICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <defs>
    <linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#38bdf8"/>
      <stop offset="100%" stop-color="#6366f1"/>
    </linearGradient>
  </defs>
  <rect width="64" height="64" rx="16" fill="#0b1020"/>
  <path d="M32 12 L50 48 L41 48 L36.5 38 L27.5 38 L23 48 L14 48 Z M32 23 L29.2 31 L34.8 31 Z" fill="url(#g)"/>
  <circle cx="49" cy="16" r="5" fill="#10b981"/>
</svg>"##;

/// Progressive Web App manifest served from `/studio/manifest.json`.
pub const STUDIO_MANIFEST_JSON: &str = r###"{
  "name": "Aumn-Agent Mission Control Studio",
  "short_name": "Aumn Studio",
  "start_url": "/studio",
  "display": "standalone",
  "background_color": "#0b1020",
  "theme_color": "#38bdf8",
  "icons": [
    {
      "src": "/studio/favicon.svg",
      "sizes": "any",
      "type": "image/svg+xml"
    }
  ]
}"###;

/// Zero-CDN dark & light design-system stylesheet served from `/studio/app.css`.
pub const STUDIO_STYLES_CSS: &str = r###"
:root, [data-theme="dark"] {
  --bg-root: #070b16;
  --bg-panel: #0f172a;
  --bg-elevated: #162038;
  --bg-input: #0b1222;
  --border-subtle: #1e293b;
  --border-strong: #334155;
  --fg-primary: #f1f5f9;
  --fg-secondary: #94a3b8;
  --fg-muted: #64748b;
  --accent-primary: #38bdf8;
  --accent-indigo: #6366f1;
  --accent-ok: #10b981;
  --accent-warn: #f59e0b;
  --accent-danger: #ef4444;
  --diff-add-bg: rgba(16, 185, 129, 0.14);
  --diff-del-bg: rgba(239, 68, 68, 0.14);
  --shadow-card: 0 10px 28px rgba(2, 6, 23, 0.55);
}

[data-theme="light"] {
  --bg-root: #f1f5f9;
  --bg-panel: #ffffff;
  --bg-elevated: #f8fafc;
  --bg-input: #ffffff;
  --border-subtle: #e2e8f0;
  --border-strong: #cbd5e1;
  --fg-primary: #0f172a;
  --fg-secondary: #475569;
  --fg-muted: #64748b;
  --accent-primary: #0284c7;
  --accent-indigo: #4f46e5;
  --accent-ok: #059669;
  --accent-warn: #d97706;
  --accent-danger: #dc2626;
  --diff-add-bg: rgba(5, 150, 105, 0.12);
  --diff-del-bg: rgba(220, 38, 38, 0.12);
  --shadow-card: 0 8px 20px rgba(15, 23, 42, 0.08);
}

* { box-sizing: border-box; margin: 0; padding: 0; }
html, body {
  height: 100%;
  background: var(--bg-root);
  color: var(--fg-primary);
  font-family: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
  font-size: 14px;
  line-height: 1.45;
}

.studio-shell {
  display: grid;
  grid-template-columns: 248px 1fr 340px;
  grid-template-rows: 56px 1fr;
  height: 100vh;
}

.studio-topbar {
  grid-column: 1 / -1;
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 0 20px;
  background: var(--bg-panel);
  border-bottom: 1px solid var(--border-subtle);
}

.brand-cluster { display: flex; align-items: center; gap: 12px; font-weight: 700; font-size: 15px; }
.brand-cluster img { width: 26px; height: 26px; }
.sse-pill {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  padding: 4px 10px;
  border-radius: 999px;
  font-size: 12px;
  font-family: ui-monospace, SFMono-Regular, monospace;
  background: var(--bg-elevated);
  border: 1px solid var(--border-subtle);
}
.sse-dot { width: 8px; height: 8px; border-radius: 50%; background: var(--accent-warn); }
.sse-dot.online { background: var(--accent-ok); box-shadow: 0 0 8px var(--accent-ok); }

.studio-nav {
  background: var(--bg-panel);
  border-right: 1px solid var(--border-subtle);
  padding: 14px 10px;
  display: flex;
  flex-direction: column;
  gap: 4px;
  overflow-y: auto;
}

.nav-btn {
  display: flex;
  align-items: center;
  justify-content: space-between;
  width: 100%;
  padding: 9px 12px;
  border: 1px solid transparent;
  border-radius: 8px;
  background: transparent;
  color: var(--fg-secondary);
  font-weight: 600;
  text-align: left;
  cursor: pointer;
  transition: background 120ms ease, color 120ms ease;
}
.nav-btn:hover { background: var(--bg-elevated); color: var(--fg-primary); }
.nav-btn.active {
  background: var(--bg-elevated);
  color: var(--accent-primary);
  border-color: var(--border-strong);
}

.badge {
  padding: 1px 7px;
  border-radius: 999px;
  font-size: 11px;
  font-family: ui-monospace, SFMono-Regular, monospace;
  background: var(--bg-root);
  color: var(--fg-secondary);
}
.badge.alert { background: rgba(239, 68, 68, 0.2); color: var(--accent-danger); }

.studio-main {
  padding: 18px 22px;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.kpi-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(150px, 1fr));
  gap: 12px;
}
.kpi-card {
  background: var(--bg-panel);
  border: 1px solid var(--border-subtle);
  border-radius: 10px;
  padding: 12px 14px;
  box-shadow: var(--shadow-card);
}
.kpi-label { font-size: 11px; text-transform: uppercase; letter-spacing: 0.05em; color: var(--fg-muted); }
.kpi-val { font-size: 22px; font-weight: 700; margin-top: 4px; font-family: ui-monospace, SFMono-Regular, monospace; }

.pane-card {
  background: var(--bg-panel);
  border: 1px solid var(--border-subtle);
  border-radius: 12px;
  padding: 16px;
  box-shadow: var(--shadow-card);
}
.pane-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 12px;
  padding-bottom: 10px;
  border-bottom: 1px solid var(--border-subtle);
}

.btn {
  padding: 7px 13px;
  border-radius: 7px;
  border: 1px solid var(--border-strong);
  background: var(--bg-elevated);
  color: var(--fg-primary);
  font-weight: 600;
  font-size: 12.5px;
  cursor: pointer;
}
.btn.primary { background: var(--accent-indigo); border-color: var(--accent-indigo); color: #fff; }
.btn.ok { background: var(--accent-ok); border-color: var(--accent-ok); color: #fff; }
.btn.danger { background: var(--accent-danger); border-color: var(--accent-danger); color: #fff; }

input, textarea, select {
  background: var(--bg-input);
  color: var(--fg-primary);
  border: 1px solid var(--border-strong);
  border-radius: 7px;
  padding: 8px 10px;
  font-size: 13px;
  width: 100%;
}
textarea.code-editor {
  font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  min-height: 240px;
  line-height: 1.5;
}

.chat-transcript {
  display: flex;
  flex-direction: column;
  gap: 10px;
  max-height: 400px;
  overflow-y: auto;
  padding: 6px 2px;
}
.msg-bubble {
  padding: 10px 13px;
  border-radius: 10px;
  border: 1px solid var(--border-subtle);
  background: var(--bg-elevated);
}
.msg-bubble.user { border-left: 3px solid var(--accent-primary); }
.msg-bubble.assistant { border-left: 3px solid var(--accent-indigo); }
.msg-meta { font-size: 11px; color: var(--fg-muted); margin-bottom: 4px; font-family: ui-monospace, monospace; }

.svg-viewport {
  width: 100%;
  min-height: 360px;
  overflow: auto;
  border: 1px solid var(--border-subtle);
  border-radius: 10px;
  background: var(--bg-input);
  display: flex;
  align-items: center;
  justify-content: center;
}

.studio-inspector {
  background: var(--bg-panel);
  border-left: 1px solid var(--border-subtle);
  padding: 14px;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.event-feed-item {
  padding: 8px 10px;
  border-radius: 8px;
  background: var(--bg-elevated);
  border: 1px solid var(--border-subtle);
  font-family: ui-monospace, SFMono-Regular, monospace;
  font-size: 11.5px;
  word-break: break-word;
}

.cp-diff-table { width: 100%; border-collapse: collapse; font-family: ui-monospace, monospace; font-size: 12px; }
.cp-diff-table td { padding: 2px 8px; white-space: pre-wrap; }
.cp-diff-table td.ln { width: 42px; text-align: right; color: var(--fg-muted); user-select: none; }
.cp-diff-add { background: var(--diff-add-bg); }
.cp-diff-del { background: var(--diff-del-bg); }
.cp-diff-hunk { background: var(--bg-elevated); color: var(--accent-primary); font-weight: 600; }
.hidden { display: none !important; }

@media (max-width: 1080px) {
  .studio-shell { grid-template-columns: 200px 1fr; }
  .studio-inspector { display: none; }
}
"###;

/// Zero-CDN interactive Mission Control Studio client runtime served from `/studio/app.js`.
pub const STUDIO_APP_JS: &str = r###"
(function () {
  "use strict";

  const state = {
    activeTab: "chat",
    theme: document.documentElement.getAttribute("data-theme") || "dark",
    csrfToken: (document.querySelector('meta[name="csrf-token"]') || {}).content || "",
    bearerToken: localStorage.getItem("aumn_cp_bearer") || "",
    activeSessionId: "sess_welcome",
    lastEventId: 0,
    sseSource: null,
  };

  function authHeaders(extra) {
    const hdrs = Object.assign({ "Accept": "application/json" }, extra || {});
    if (state.csrfToken) {
      hdrs["X-CSRF-Token"] = state.csrfToken;
    }
    if (state.bearerToken) {
      hdrs["Authorization"] = "Bearer " + state.bearerToken;
    }
    return hdrs;
  }

  async function apiFetch(path, options) {
    const opts = Object.assign({ credentials: "same-origin" }, options || {});
    opts.headers = authHeaders(opts.headers);
    const resp = await fetch(path, opts);
    const ct = resp.headers.get("content-type") || "";
    if (!resp.ok) {
      const errBody = ct.includes("json") ? await resp.json() : { detail: await resp.text() };
      throw new Error(errBody.detail || ("HTTP " + resp.status));
    }
    if (ct.includes("application/json")) {
      return resp.json();
    }
    return resp.text();
  }

  function setText(id, val) {
    const el = document.getElementById(id);
    if (el) el.textContent = String(val);
  }

  async function refreshOverview() {
    try {
      const env = await apiFetch("/api/v1/overview");
      const d = env.data || {};
      setText("kpi-sessions", d.active_sessions ?? 0);
      setText("kpi-tasks", (d.queued_tasks ?? 0) + (d.running_tasks ?? 0));
      setText("kpi-approvals", d.pending_approvals ?? 0);
      setText("kpi-schedules", d.enabled_schedules ?? 0);
      setText("kpi-cost", "$" + (((d.total_cost_micros ?? 0) / 1000000).toFixed(4)));
      setText("nav-badge-approvals", d.pending_approvals ?? 0);
    } catch (err) {
      appendFeedEvent("system.warn", err.message);
    }
  }

  function appendFeedEvent(topic, summary) {
    const list = document.getElementById("sse-live-feed");
    if (!list) return;
    const item = document.createElement("div");
    item.className = "event-feed-item";
    const ts = new Date().toLocaleTimeString();
    item.textContent = "[" + ts + "] " + topic + " — " + summary;
    list.prepend(item);
    while (list.children.length > 45) {
      list.removeChild(list.lastChild);
    }
  }

  function connectSseStream() {
    if (state.sseSource) {
      state.sseSource.close();
    }
    const url = "/api/v1/events?topics=*" +
      (state.lastEventId > 0 ? "&last_event_id=" + state.lastEventId : "");
    const es = new EventSource(url, { withCredentials: true });
    state.sseSource = es;

    const dot = document.getElementById("sse-status-dot");
    const lbl = document.getElementById("sse-status-label");

    es.onopen = function () {
      if (dot) dot.classList.add("online");
      if (lbl) lbl.textContent = "SSE LIVE";
    };

    es.onerror = function () {
      if (dot) dot.classList.remove("online");
      if (lbl) lbl.textContent = "SSE RECONNECTING";
    };

    const trackedEvents = [
      "system.connected", "chat.session_created", "chat.message_appended",
      "chat.turn_started", "chat.turn_delta", "chat.turn_complete",
      "task.queued", "task.progress", "task.completed", "task.failed",
      "approval.requested", "approval.decided", "schedule.triggered", "config.updated"
    ];
    trackedEvents.forEach(function (evName) {
      es.addEventListener(evName, function (ev) {
        if (ev.lastEventId) {
          state.lastEventId = Number(ev.lastEventId) || state.lastEventId;
          setText("sse-seq-id", "#" + state.lastEventId);
        }
        appendFeedEvent(evName, (ev.data || "").slice(0, 140));
        refreshOverview();
        if (evName.startsWith("chat.") && state.activeTab === "chat") {
          loadSessionMessages(state.activeSessionId);
        } else if (evName.startsWith("approval.") && state.activeTab === "approvals") {
          loadApprovals();
        } else if (evName.startsWith("task.") && state.activeTab === "tasks") {
          loadTasks();
        }
      });
    });
  }

  async function loadSessions() {
    const res = await apiFetch("/api/v1/sessions?limit=30");
    const sel = document.getElementById("chat-session-select");
    if (!sel) return;
    sel.innerHTML = "";
    (res.items || []).forEach(function (s) {
      const opt = document.createElement("option");
      opt.value = s.session_id;
      opt.textContent = s.title + " (" + s.model_id + ")";
      if (s.session_id === state.activeSessionId) opt.selected = true;
      sel.appendChild(opt);
    });
    if ((res.items || []).length > 0 && !sel.value) {
      state.activeSessionId = res.items[0].session_id;
      sel.value = state.activeSessionId;
    }
    await loadSessionMessages(state.activeSessionId);
  }

  async function loadSessionMessages(sessionId) {
    if (!sessionId) return;
    const res = await apiFetch("/api/v1/sessions/" + encodeURIComponent(sessionId) + "/messages?limit=80");
    const box = document.getElementById("chat-transcript");
    if (!box) return;
    box.innerHTML = "";
    (res.items || []).forEach(function (m) {
      const div = document.createElement("div");
      div.className = "msg-bubble " + m.role;
      const meta = document.createElement("div");
      meta.className = "msg-meta";
      meta.textContent = "#" + m.seq_no + " • " + m.role.toUpperCase() + " • " + m.token_count + " tok";
      const body = document.createElement("div");
      body.textContent = m.content;
      div.appendChild(meta);
      div.appendChild(body);
      box.appendChild(div);
    });
    box.scrollTop = box.scrollHeight;
  }

  async function sendChatMessage() {
    const input = document.getElementById("chat-prompt-input");
    if (!input || !input.value.trim()) return;
    const text = input.value.trim();
    input.value = "";
    await apiFetch("/api/v1/sessions/" + encodeURIComponent(state.activeSessionId) + "/turns", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ prompt: text }),
    });
    await loadSessionMessages(state.activeSessionId);
  }

  async function loadApprovals() {
    const res = await apiFetch("/api/v1/approvals?status=pending&limit=30");
    const container = document.getElementById("approvals-list");
    if (!container) return;
    container.innerHTML = "";
    const items = res.items || [];
    if (items.length === 0) {
      container.textContent = "Approval inbox clear — zero pending gate requests.";
      return;
    }
    items.forEach(function (item) {
      const row = document.createElement("div");
      row.className = "msg-bubble";
      const title = document.createElement("div");
      title.className = "msg-meta";
      title.textContent = "[" + item.risk_level.toUpperCase() + "] " + item.tool_name + " • " + item.approval_id;
      const summary = document.createElement("div");
      summary.textContent = item.summary + " — args: " + JSON.stringify(item.arguments);
      const actions = document.createElement("div");
      actions.style.marginTop = "8px";
      actions.style.display = "flex";
      actions.style.gap = "8px";

      ["approve", "deny"].forEach(function (act) {
        const b = document.createElement("button");
        b.className = "btn " + (act === "approve" ? "ok" : "danger");
        b.textContent = act.toUpperCase();
        b.onclick = async function () {
          await apiFetch("/api/v1/approvals/" + encodeURIComponent(item.approval_id) + "/decide", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ action: act, reason: "Decided in Mission Control Studio" }),
          });
          await loadApprovals();
          await refreshOverview();
        };
        actions.appendChild(b);
      });
      row.appendChild(title);
      row.appendChild(summary);
      row.appendChild(actions);
      container.appendChild(row);
    });
  }

  async function loadTasks() {
    const res = await apiFetch("/api/v1/tasks?limit=30");
    const box = document.getElementById("tasks-list");
    if (!box) return;
    box.innerHTML = "";
    (res.items || []).forEach(function (t) {
      const card = document.createElement("div");
      card.className = "msg-bubble";
      card.textContent = "[" + t.status.toUpperCase() + " " + t.progress_pct + "%] " +
        t.title + " (" + t.kind + ", prio=" + t.priority + ")";
      box.appendChild(card);
    });
  }

  async function previewCronDryRun() {
    const expr = (document.getElementById("cron-expr-input") || {}).value || "*/15 * * * *";
    const tz = (document.getElementById("cron-tz-input") || {}).value || "UTC";
    const res = await apiFetch("/api/v1/schedules/dry-run", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ cron_expr: expr, timezone: tz, count: 6 }),
    });
    const out = document.getElementById("cron-preview-output");
    if (out) {
      out.textContent = (res.data.occurrences || [])
        .map(function (o) { return "#" + o.index + "  " + o.local_iso + (o.dst_offset_changed ? " [DST SHIFT]" : ""); })
        .join("\n");
    }
  }

  async function loadDagAndMemorySvg(endpoint, targetId) {
    const svgText = await apiFetch(endpoint + "?theme=" + encodeURIComponent(state.theme));
    const slot = document.getElementById(targetId);
    if (slot) slot.innerHTML = svgText;
  }

  async function runMemorySearch() {
    const q = (document.getElementById("memory-query-input") || {}).value || "";
    const res = await apiFetch("/api/v1/studio/memory/search?q=" + encodeURIComponent(q));
    const box = document.getElementById("memory-search-results");
    if (!box) return;
    box.innerHTML = "";
    ((res.data || {}).hits || []).forEach(function (h) {
      const d = document.createElement("div");
      d.className = "msg-bubble";
      d.textContent = "[" + h.node.kind + " • score=" + h.score.toFixed(2) + "] " +
        h.node.label + " — " + h.node.summary;
      box.appendChild(d);
    });
  }

  async function loadActiveToml() {
    const res = await apiFetch("/api/v1/studio/config/toml");
    const editor = document.getElementById("toml-editor-textarea");
    if (editor && res.data) {
      editor.value = res.data.toml_text || "";
    }
  }

  async function previewTomlDiff() {
    const editor = document.getElementById("toml-editor-textarea");
    if (!editor) return;
    const html = await apiFetch("/api/v1/studio/config/diff.html", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ proposed_toml: editor.value }),
    });
    const slot = document.getElementById("toml-diff-preview");
    if (slot) slot.innerHTML = html;
  }

  function switchTab(tabName) {
    state.activeTab = tabName;
    document.querySelectorAll(".nav-btn").forEach(function (b) {
      b.classList.toggle("active", b.getAttribute("data-tab") === tabName);
    });
    document.querySelectorAll("[data-pane]").forEach(function (p) {
      p.classList.toggle("hidden", p.getAttribute("data-pane") !== tabName);
    });
    if (tabName === "chat") loadSessions();
    if (tabName === "approvals") loadApprovals();
    if (tabName === "tasks") { loadTasks(); previewCronDryRun(); }
    if (tabName === "dag") loadDagAndMemorySvg("/api/v1/studio/dag/tasks.svg", "dag-svg-slot");
    if (tabName === "memory") {
      loadDagAndMemorySvg("/api/v1/studio/memory/graph.svg", "memory-svg-slot");
      runMemorySearch();
    }
    if (tabName === "config") loadActiveToml();
  }

  function toggleTheme() {
    state.theme = state.theme === "dark" ? "light" : "dark";
    document.documentElement.setAttribute("data-theme", state.theme);
    document.cookie = "aumn_studio_theme=" + state.theme + "; Path=/; SameSite=Strict";
    if (state.activeTab === "dag") loadDagAndMemorySvg("/api/v1/studio/dag/tasks.svg", "dag-svg-slot");
    if (state.activeTab === "memory") loadDagAndMemorySvg("/api/v1/studio/memory/graph.svg", "memory-svg-slot");
  }

  document.addEventListener("DOMContentLoaded", function () {
    document.querySelectorAll(".nav-btn").forEach(function (btn) {
      btn.addEventListener("click", function () {
        switchTab(btn.getAttribute("data-tab"));
      });
    });
    const themeBtn = document.getElementById("toggle-theme-btn");
    if (themeBtn) themeBtn.addEventListener("click", toggleTheme);
    const sendBtn = document.getElementById("chat-send-btn");
    if (sendBtn) sendBtn.addEventListener("click", sendChatMessage);
    const cronBtn = document.getElementById("cron-preview-btn");
    if (cronBtn) cronBtn.addEventListener("click", previewCronDryRun);
    const memBtn = document.getElementById("memory-search-btn");
    if (memBtn) memBtn.addEventListener("click", runMemorySearch);
    const diffBtn = document.getElementById("toml-diff-btn");
    if (diffBtn) diffBtn.addEventListener("click", previewTomlDiff);
    const sel = document.getElementById("chat-session-select");
    if (sel) {
      sel.addEventListener("change", function () {
        state.activeSessionId = sel.value;
        loadSessionMessages(state.activeSessionId);
      });
    }

    refreshOverview();
    loadSessions();
    connectSseStream();
  });
})();
"###;
