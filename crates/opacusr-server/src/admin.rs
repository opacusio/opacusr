//! Admin dashboard (M3 — session/relay dashboards).
//!
//! Two routes, zero dependencies beyond what the server already carries:
//! * `GET /admin` — a self-contained HTML page (inline CSS/JS, no
//!   external assets, no build step) that renders the live snapshot;
//! * `GET /admin/snapshot` — the JSON it polls every couple of seconds.
//!
//! The snapshot is a read-only projection of state the server already
//! holds: the peer registry (who is online, which platform, how fresh
//! the last heartbeat is), the relay hub (live pipes with
//! per-direction byte counters, unpaired tickets) and the Prometheus
//! counters. Session payloads stay invisible — they never pass through
//! the server (E2E-encrypted WebRTC, app-encrypted relay), the
//! dashboard shows SIGNALING facts only.
//!
//! Authorization: the page itself is static (it carries no data), the
//! snapshot route requires `Authorization: Bearer <token>` when
//! `OPACUSR_ADMIN_TOKEN` is set; unset = open, matching the historical
//! `/metrics` posture. The token is compared constant-time (the same
//! helper the node mesh uses). The dashboard polls every 2 s, which
//! sits comfortably inside the default per-IP limiter budget.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::{node, AppState, ClientAddr, RegistryEntry};

/// Top-of-page summary: this node's identity and process age.
#[derive(Serialize)]
pub struct NodeSummary {
    pub id: String,
    pub region: String,
    pub public_url: String,
    pub relay_host: String,
    pub version: String,
    pub uptime_secs: u64,
    pub max_peers: usize,
}

/// Relay section of the snapshot: live pipes, unpaired tickets and the
/// lifetime totals (mirroring the Prometheus relay counters).
#[derive(Serialize)]
pub struct RelaySnapshot {
    pub pipes: Vec<crate::PipeInfo>,
    /// Unpaired tickets awaiting their second role.
    pub pending: Vec<crate::SlotInfo>,
    pub tickets_total: u64,
    pub paired_total: u64,
    pub bytes_total: u64,
}

/// The non-relay Prometheus counters, as cards on the dashboard.
#[derive(Serialize)]
pub struct CountersSnapshot {
    pub upgrades: u64,
    pub registrations: u64,
    pub peers: u64,
    pub turn_mints: u64,
    pub rate_limited: u64,
    pub node_forwards: u64,
    pub node_forward_errors: u64,
    pub node_links: u64,
}

/// The whole `GET /admin/snapshot` payload. `peers` reuses the
/// registry's own [`RegistryEntry`] — one source of truth, no copy of
/// the shape to drift.
#[derive(Serialize)]
pub struct AdminSnapshot {
    pub node: NodeSummary,
    pub peers: Vec<RegistryEntry>,
    pub relay: RelaySnapshot,
    pub counters: CountersSnapshot,
}

/// Assemble the snapshot from the live state (a cheap read: two short
/// mutex sections plus atomic loads — safe to poll every 2 s).
pub fn snapshot(state: &AppState) -> AdminSnapshot {
    let c = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
    AdminSnapshot {
        node: NodeSummary {
            id: state.node_info.id.clone(),
            region: state.node_info.region.clone(),
            public_url: state.node_info.public_url.clone(),
            relay_host: state.node_info.relay_host.clone(),
            version: state.version.clone(),
            uptime_secs: state.started.elapsed().as_secs(),
            max_peers: state.limits.max_peers,
        },
        peers: state.registry.entries(),
        relay: RelaySnapshot {
            pipes: state.relay.live_pipes(),
            pending: state.relay.pending_slots(),
            tickets_total: c(&state.metrics.tickets),
            paired_total: c(&state.metrics.paired),
            bytes_total: state.metrics.relay_bytes.load(Ordering::Relaxed),
        },
        counters: CountersSnapshot {
            upgrades: c(&state.metrics.upgrades),
            registrations: c(&state.metrics.registrations),
            peers: c(&state.metrics.peers),
            turn_mints: c(&state.metrics.turn_mints),
            rate_limited: c(&state.metrics.rate_limited),
            node_forwards: c(&state.metrics.node_forwards),
            node_forward_errors: c(&state.metrics.node_forward_errors),
            node_links: c(&state.metrics.node_links),
        },
    }
}

/// `true` when the request may read the snapshot: no token configured
/// (open, like `/metrics`), or a `Bearer` token matching the configured
/// one in constant time (SHA-256 on both sides — the operator presents
/// the RAW token, unlike the mesh route where peers present the
/// pre-computed digest).
fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(expected) = state.admin_token.as_deref() else {
        return true;
    };
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|presented| {
            node::digest_eq(&node::auth_digest(presented), &node::auth_digest(expected))
        })
}

/// The dashboard shell. Static by design: no peer data, no secrets —
/// everything dynamic is fetched from the (guarded) snapshot route, so
/// the page itself can stay reachable without the token.
pub(crate) async fn admin_page() -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        ADMIN_HTML,
    )
        .into_response()
}

/// The JSON the dashboard polls. Rate limited per IP like `/turn`
/// (the 2 s poll cycle sits well inside the default budget), bearer
/// token required when one is configured.
pub(crate) async fn admin_snapshot(
    State(state): State<Arc<AppState>>,
    ClientAddr(ip): ClientAddr,
    headers: HeaderMap,
) -> Response {
    if let Some(ip) = ip {
        if !state.limiter.allow(ip) {
            state.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(target: "opacusr", "rate limit: /admin/snapshot from {ip}");
            return (StatusCode::TOO_MANY_REQUESTS, "too many requests").into_response();
        }
    }
    if !authorized(&state, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            "admin token required (set OPACUSR_ADMIN_TOKEN on the server)",
        )
            .into_response();
    }
    let snap = snapshot(&state);
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&snap)
            .unwrap_or_else(|_| "{\"error\":\"snapshot serialization failed\"}".into()),
    )
        .into_response()
}

/// Self-contained dashboard page. Rendering is DOM-text only
/// (textContent, never innerHTML) — peer-supplied display names cannot
/// inject markup. The token, when required, is entered once and kept in
/// localStorage; a 401 re-opens the prompt.
const ADMIN_HTML: &str = r##"<!doctype html>
<html lang="ru">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>OpacusR — админ-панель</title>
<style>
:root { color-scheme: dark; --bg:#111418; --panel:#181d24; --line:#242b35; --fg:#d7dde6; --dim:#7b8794; --warn:#e0a23c; }
* { box-sizing: border-box; }
body { margin:0; padding:20px 24px 48px; background:var(--bg); color:var(--fg); font:14px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif; }
h1 { font-size:17px; margin:0 0 2px; }
h2 { font-size:12.5px; text-transform:uppercase; letter-spacing:.08em; color:var(--dim); margin:26px 0 8px; }
.sub { color:var(--dim); font-size:13px; }
.sub b { color:var(--fg); font-weight:600; }
header { border-bottom:1px solid var(--line); padding-bottom:12px; }
table { width:100%; border-collapse:collapse; background:var(--panel); border:1px solid var(--line); border-radius:8px; overflow:hidden; }
th,td { text-align:left; padding:7px 12px; border-bottom:1px solid var(--line); font-variant-numeric:tabular-nums; }
th { color:var(--dim); font-weight:600; font-size:12px; background:#141922; }
tr:last-child td { border-bottom:none; }
td.num, th.num { text-align:right; }
.empty { color:var(--dim); padding:10px 12px; font-style:italic; }
.cards { display:grid; grid-template-columns:repeat(auto-fill,minmax(160px,1fr)); gap:10px; }
.card { background:var(--panel); border:1px solid var(--line); border-radius:8px; padding:10px 12px; }
.card .v { font-size:17px; font-weight:600; font-variant-numeric:tabular-nums; }
.card .k { color:var(--dim); font-size:11.5px; margin-top:2px; }
#tokenbox { margin:14px 0 0; display:flex; gap:8px; max-width:460px; }
/* A display:flex rule would override the UA's [hidden] { display:none }
   (ID specificity beats the UA sheet) — keep the box honest. */
#tokenbox[hidden] { display:none; }
#tokenbox input { flex:1; background:#0d1116; border:1px solid var(--line); color:var(--fg); border-radius:6px; padding:7px 10px; font:inherit; }
#tokenbox button { background:#1d2530; color:var(--fg); border:1px solid var(--line); border-radius:6px; padding:7px 14px; cursor:pointer; }
#status { margin-top:10px; color:var(--warn); font-size:12.5px; min-height:16px; }
</style>
</head>
<body>
<header>
<h1>OpacusR — админ-панель</h1>
<div class="sub" id="node">загрузка…</div>
<div class="sub" id="uptime"></div>
<div id="tokenbox" hidden>
  <input id="token" type="password" placeholder="Токен OPACUSR_ADMIN_TOKEN" autocomplete="off">
  <button onclick="saveToken()">Сохранить</button>
</div>
<div id="status"></div>
</header>

<h2>Пиры онлайн</h2>
<table id="t-peers"><thead><tr><th>ID</th><th>Имя</th><th>Платформа</th><th>Роль</th><th>Связь</th><th>Онлайн</th></tr></thead><tbody></tbody></table>

<h2>Релей — активные каналы</h2>
<table id="t-pipes"><thead><tr><th>#</th><th>Возраст</th><th class="num">Зритель → хост</th><th class="num">Хост → зритель</th><th class="num">Скорость ↑/↓</th></tr></thead><tbody></tbody></table>

<h2>Релей — ожидающие тикеты</h2>
<table id="t-slots"><thead><tr><th>Владелец</th><th>Возраст</th><th>Зритель</th><th>Хост</th></tr></thead><tbody></tbody></table>

<h2>Счётчики</h2>
<div class="cards" id="cards"></div>

<script>
"use strict";
const POLL_MS = 2000;
const SNAPSHOT_URL = "/admin/snapshot";
let token = localStorage.getItem("opacusr_admin_token") || "";
let prevPipes = new Map(); // pipe id → {t, up, down} — база для скорости

const $ = (id) => document.getElementById(id);

function fmtBytes(n) {
  if (!isFinite(n) || n < 0) return "—";
  if (n < 1024) return Math.round(n) + " Б";
  const u = ["КБ", "МБ", "ГБ", "ТБ"];
  let i = -1;
  do { n /= 1024; i++; } while (n >= 1024 && i < u.length - 1);
  return (n >= 100 ? n.toFixed(0) : n.toFixed(1)) + " " + u[i];
}
function fmtAgo(s) {
  if (s < 60) return s + " с";
  if (s < 3600) return Math.floor(s / 60) + " м " + (s % 60) + " с";
  return Math.floor(s / 3600) + " ч " + Math.floor((s % 3600) / 60) + " м";
}
function clear(el) { el.textContent = ""; }
function row(tb, cells) {
  const tr = document.createElement("tr");
  for (const c of cells) {
    const td = document.createElement("td");
    if (c && typeof c === "object") {
      if (c.cls) td.className = c.cls;
      td.textContent = c.text;
    } else {
      td.textContent = c;
    }
    tr.appendChild(td);
  }
  tb.appendChild(tr);
}
function emptyRow(tb, cols, msg) {
  const tr = document.createElement("tr");
  const td = document.createElement("td");
  td.colSpan = cols; td.className = "empty"; td.textContent = msg;
  tr.appendChild(td); tb.appendChild(tr);
}

async function tick() {
  const headers = token ? { "Authorization": "Bearer " + token } : {};
  let resp;
  try {
    resp = await fetch(SNAPSHOT_URL, { headers, cache: "no-store" });
  } catch (e) {
    $("status").textContent = "сервер недоступен";
    return;
  }
  if (resp.status === 401) {
    $("tokenbox").hidden = false;
    $("status").textContent = "требуется токен администратора (OPACUSR_ADMIN_TOKEN)";
    return;
  }
  $("tokenbox").hidden = true;
  $("status").textContent = "";
  if (!resp.ok) { $("status").textContent = "HTTP " + resp.status; return; }
  let s;
  try { s = await resp.json(); } catch (e) { $("status").textContent = "битый JSON"; return; }
  render(s);
}

function render(s) {
  clear($("node"));
  const b = document.createElement("b");
  b.textContent = s.node.id;
  $("node").append("узел ", b,
    " · регион " + s.node.region,
    " · v" + s.node.version,
    " · лимит пиров " + (s.node.max_peers > 1000000000 ? "—" : s.node.max_peers),
    s.node.public_url ? " · " + s.node.public_url : "",
    s.node.relay_host ? " · релей " + s.node.relay_host : "");
  $("uptime").textContent = "аптайм " + fmtAgo(s.node.uptime_secs) +
    " · обновлено " + new Date().toLocaleTimeString();

  // Пиры
  const tp = $("t-peers").tBodies[0];
  clear(tp);
  if (!s.peers.length) emptyRow(tp, 6, "нет подключённых пиров");
  for (const p of s.peers) {
    const role = (p.info.is_agent ? "агент" : "зритель") + (p.info.unattended ? " · авто" : "");
    row(tp, [String(p.id), p.info.display_name, p.info.platform, role,
             fmtAgo(p.idle_secs) + " назад", fmtAgo(p.connected_secs)]);
  }

  // Активные релейные каналы + скорость по дельтам
  const tq = $("t-pipes").tBodies[0];
  clear(tq);
  const nowT = Date.now();
  if (!s.relay.pipes.length) emptyRow(tq, 5,
    "активных каналов нет (P2P-сессии через сервер не идут — они E2E)");
  const next = new Map();
  for (const p of s.relay.pipes) {
    let upRate = 0, downRate = 0;
    const pr = prevPipes.get(p.id);
    if (pr && nowT > pr.t) {
      const dt = (nowT - pr.t) / 1000;
      upRate = Math.max(0, (p.to_host_bytes - pr.up) / dt);
      downRate = Math.max(0, (p.to_viewer_bytes - pr.down) / dt);
    }
    next.set(p.id, { t: nowT, up: p.to_host_bytes, down: p.to_viewer_bytes });
    row(tq, [String(p.id), fmtAgo(p.age_secs),
             { text: fmtBytes(p.to_host_bytes), cls: "num" },
             { text: fmtBytes(p.to_viewer_bytes), cls: "num" },
             { text: fmtBytes(upRate) + "/с · " + fmtBytes(downRate) + "/с", cls: "num" }]);
  }
  prevPipes = next;

  // Ожидающие тикеты
  const ts = $("t-slots").tBodies[0];
  clear(ts);
  if (!s.relay.pending.length) emptyRow(ts, 4, "ожидающих тикетов нет");
  for (const sl of s.relay.pending) {
    row(ts, [String(sl.owner), fmtAgo(sl.age_secs),
             sl.has_viewer ? "есть" : "—", sl.has_host ? "есть" : "—"]);
  }

  // Карточки счётчиков
  const cards = [
    ["Пиров онлайн", s.counters.peers],
    ["Соединений WS", s.counters.upgrades],
    ["Регистраций", s.counters.registrations],
    ["Активных каналов", s.relay.pipes.length],
    ["Ожидающих тикетов", s.relay.pending.length],
    ["Тикетов релея (всего)", s.relay.tickets_total],
    ["Спаренных релеев (всего)", s.relay.paired_total],
    ["Байт через релей", fmtBytes(s.relay.bytes_total)],
    ["TURN-выдач", s.counters.turn_mints],
    ["Лимит-отказов", s.counters.rate_limited],
    ["Mesh-форвардов", s.counters.node_forwards],
    ["Ошибок mesh", s.counters.node_forward_errors],
    ["Mesh-связей", s.counters.node_links],
  ];
  const cd = $("cards");
  clear(cd);
  for (const [k, v] of cards) {
    const d = document.createElement("div");
    d.className = "card";
    const dv = document.createElement("div");
    dv.className = "v"; dv.textContent = String(v);
    const dk = document.createElement("div");
    dk.className = "k"; dk.textContent = k;
    d.append(dv, dk);
    cd.appendChild(d);
  }
}

function saveToken() {
  token = $("token").value.trim();
  localStorage.setItem("opacusr_admin_token", token);
  tick();
}

setInterval(tick, POLL_MS);
tick();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_serializes_all_sections() {
        let state = AppState::new(0);
        let snap = snapshot(&state);
        let v = serde_json::to_value(&snap).unwrap();
        assert!(v["node"]["id"] == "single");
        assert!(v["node"]["uptime_secs"].is_u64());
        assert!(v["peers"].is_array());
        assert!(v["relay"]["pipes"].is_array());
        assert!(v["relay"]["pending"].is_array());
        assert!(v["relay"]["bytes_total"].is_u64());
        assert!(v["counters"]["upgrades"].is_u64());
    }

    #[test]
    fn admin_page_is_html_without_data() {
        assert!(ADMIN_HTML.contains("админ-панель"));
        assert!(ADMIN_HTML.contains("/admin/snapshot"));
        // The page must not embed any snapshot JSON — it is static; the
        // JS renderer may name FIELDS (p.info.display_name) but never
        // carries values.
        assert!(!ADMIN_HTML.contains("\"peers\":"));
        assert!(!ADMIN_HTML.contains("\"node\":{"));
    }

    #[test]
    fn open_when_no_token_configured() {
        let state = AppState::new(0);
        let headers = HeaderMap::new();
        assert!(authorized(&state, &headers));
    }

    #[test]
    fn token_gate_is_constant_time_and_strict() {
        let state = AppState::new(0).with_admin_token(Some("s3cret".into()));
        let mut headers = HeaderMap::new();
        assert!(!authorized(&state, &headers), "no header must fail");
        headers.insert(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer s3cret"),
        );
        assert!(authorized(&state, &headers), "the right token must pass");
        let mut wrong = HeaderMap::new();
        wrong.insert(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer s3cerT"),
        );
        assert!(!authorized(&state, &wrong), "a wrong token must fail");
        let mut garbage = HeaderMap::new();
        garbage.insert(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_str("Basic s3cret").unwrap(),
        );
        assert!(!authorized(&state, &garbage), "non-bearer auth must fail");
    }
}
