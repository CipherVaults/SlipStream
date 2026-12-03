"use strict";

const field = id => document.getElementById(id);
let token = sessionStorage.getItem("slipstream-device");
let refreshRunning = false;
const bytes = new Intl.NumberFormat();

async function api(path, payload) {
  const headers = {};
  if (token) headers.Authorization = `Bearer ${token}`;
  if (payload !== undefined) headers["Content-Type"] = "application/json";
  const response = await fetch(`/api/${path}`, {
    method: payload === undefined ? "GET" : "POST",
    headers,
    body: payload === undefined ? undefined : JSON.stringify(payload),
  });
  if (response.status === 401 && path !== "pair") {
    sessionStorage.removeItem("slipstream-device");
    token = null;
    showPanels();
  }
  const body = await response.json();
  if (!response.ok) throw new Error(body.error || "Request failed");
  return body;
}

function showPanels() {
  field("pair").hidden = Boolean(token);
  field("control").hidden = !token;
}

async function refresh() {
  if (!token || refreshRunning) return;
  refreshRunning = true;
  try {
    const [status, list] = await Promise.all([api("status"), api("downloads")]);
    field("status").textContent = `${status.active} active · ${status.waiting} waiting · ${bytes.format(status.download_speed_bps)} B/s`;
    const activeAction = document.activeElement?.dataset.action;
    const activeId = document.activeElement?.dataset.id;
    const rows = list.downloads.map(download => {
      const row = document.createElement("li");
      const name = document.createElement("strong");
      name.textContent = download.filename || download.id;
      const progress = document.createElement("div");
      const total = download.total_bytes === null ? "" : ` / ${bytes.format(download.total_bytes)}`;
      progress.textContent = `${download.status} · ${bytes.format(download.downloaded_bytes)}${total} bytes`;
      const actions = document.createElement("div");
      actions.className = "actions";
      for (const action of ["pause", "resume", "remove"]) {
        const button = document.createElement("button");
        button.textContent = action[0].toUpperCase() + action.slice(1);
        button.dataset.action = action;
        button.dataset.id = download.id;
        button.addEventListener("click", () => perform(() => api(action, { id: download.id })));
        actions.append(button);
      }
      row.append(name, progress, actions);
      return row;
    });
    field("downloads").replaceChildren(...(rows.length ? rows : ["No downloads"]));
    for (const button of field("downloads").querySelectorAll("button")) {
      if (button.dataset.action === activeAction && button.dataset.id === activeId) button.focus();
    }
  } catch (error) {
    field("notice").textContent = error.message;
  } finally {
    refreshRunning = false;
  }
}

async function perform(operation) {
  try {
    await operation();
    field("notice").textContent = "";
    await refresh();
  } catch (error) {
    field("notice").textContent = error.message;
  }
}

field("pair").addEventListener("submit", event => {
  event.preventDefault();
  perform(async () => {
    const paired = await api("pair", { code: field("code").value });
    token = paired.token;
    sessionStorage.setItem("slipstream-device", token);
    field("code").value = "";
    showPanels();
  });
});
field("add").addEventListener("submit", event => {
  event.preventDefault();
  perform(async () => {
    await api("add", { url: field("url").value });
    field("url").value = "";
  });
});
field("limit").addEventListener("submit", event => {
  event.preventDefault();
  perform(() => api("speed-limit", { bytes_per_second: field("rate").value ? Number(field("rate").value) : null }));
});
showPanels();
refresh();
setInterval(refresh, 3000);
