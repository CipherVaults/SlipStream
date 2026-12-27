import type { TransferSnapshot } from "@slipstream/ipc-types";
import { extension as api } from "../shared/browser";
import { httpUrl, matchesSite, readBypassKey, readPausedSites, readSettings } from "../shared/downloads";
import { HANDOFF_ISSUE_KEY } from "../shared/downloadHandoff";
import {
  applyAppearance, emptyState, formatSpeed, isRefreshableHttpTransfer, PAUSED_SITES_KEY, ratio, readState,
  SETTINGS_KEY, STATE_KEY, truncateTitle,
  type ActionResult, type BridgeState, type BrowserMessage, type PopupAction,
} from "../shared/state";
import "../shared/theme.css";
import "./style.css";

const element = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as T;
const theme = matchMedia("(prefers-color-scheme: dark)");
const feedback = element("feedback");
const transfers = element("transfers");
const openDesktop = element<HTMLButtonElement>("open-desktop");
const handoffRecovery = element("handoff-recovery");
const refreshId = new URL(location.href).searchParams.get("refresh");
const refresh = element<HTMLFormElement>("refresh-form");
const refreshSelect = element<HTMLSelectElement>("refresh-transfer");
const commands = new Set<string>();
let state: BridgeState = emptyState;
let refreshOptions = "";

async function perform(message: BrowserMessage, key: string): Promise<ActionResult | undefined> {
  if (commands.has(key)) return undefined;
  commands.add(key);
  feedback.textContent = "";
  render();
  try {
    const result: ActionResult = await api.runtime.sendMessage(message);
    feedback.textContent = result?.message ?? (result?.ok ? "Sent to SlipStream." : "SlipStream is unavailable.");
    return result;
  } catch {
    feedback.textContent = "SlipStream is unavailable.";
    return undefined;
  } finally {
    commands.delete(key);
    render();
  }
}

function desktop(request: PopupAction): void {
  void perform({ kind: "desktop", request }, "transfer_id" in request ? request.transfer_id : request.type);
}

function transferRow(item: TransferSnapshot): HTMLLIElement {
  const row = document.createElement("li");
  const heading = document.createElement("div");
  heading.className = "transfer-title";
  const filename = document.createElement("strong");
  filename.title = item.filename;
  filename.textContent = truncateTitle(item.filename, 72);
  const fraction = item.total_bytes ? ratio(item.downloaded_bytes / item.total_bytes) : undefined;
  const progress = document.createElement("span");
  progress.textContent = fraction === undefined ? "—" : Math.floor(fraction * 100) + "%";
  heading.append(filename, progress);

  const bar = document.createElement("div");
  bar.className = "progress";
  bar.setAttribute("role", "progressbar");
  bar.setAttribute("aria-label", item.filename);
  if (fraction !== undefined) bar.setAttribute("aria-valuenow", String(Math.floor(fraction * 100)));
  const fill = document.createElement("span");
  fill.style.width = (fraction ?? 0) * 100 + "%";
  bar.append(fill);

  const segments = document.createElement("div");
  segments.className = "segments";
  segments.setAttribute("aria-hidden", "true");
  for (let index = 0; index < 16; index++) {
    const segment = document.createElement("span");
    const fill = document.createElement("i");
    fill.style.width = ratio(item.ui_segments?.[index] ?? 0) * 100 + "%";
    segment.append(fill);
    segments.append(segment);
  }
  const footer = document.createElement("div");
  footer.className = "transfer-footer";
  const speed = document.createElement("span");
  const paused = item.status === "paused";
  speed.textContent = item.status === "active" || item.status === "seeding"
    ? formatSpeed(item.download_speed_bps) : item.status[0].toUpperCase() + item.status.slice(1);
  footer.append(speed);
  if (["queued", "probing", "active", "paused", "seeding"].includes(item.status)) {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = paused ? "Resume" : "Pause";
    button.disabled = !state.connected || commands.has(item.id);
    button.dataset.transfer = item.id;
    button.addEventListener("click", () => desktop({
      type: paused ? "resume_transfer" : "pause_transfer", transfer_id: item.id,
    }));
    footer.append(button);
  }
  row.append(heading, bar, segments, footer);
  return row;
}

function render(): void {
  applyAppearance(document.documentElement, state, theme.matches);
  const badge = element("connection");
  badge.textContent = state.connected ? "Connected" : "Disconnected";
  badge.dataset.connected = String(state.connected);
  const items = state.batch?.transfers ?? [];
  if (refreshId) {
    const eligible = items.filter(isRefreshableHttpTransfer);
    const signature = JSON.stringify(eligible.map(({ id, filename }) => [id, filename]));
    if (refreshOptions !== signature) {
      const selected = refreshSelect.value;
      const placeholder = new Option("Choose a download", "");
      refreshSelect.replaceChildren(placeholder, ...eligible.map(({ id, filename }) => new Option(filename, id)));
      if (eligible.some(({ id }) => id === selected)) refreshSelect.value = selected;
      refreshOptions = signature;
    }
    refresh.querySelector("button")!.disabled = !state.connected || !eligible.length || commands.has(refreshId);
    return;
  }
  element("down").textContent = state.connected ? formatSpeed(state.batch?.aggregate_down_bps ?? 0) : "—";
  element("up").textContent = state.connected ? formatSpeed(state.batch?.aggregate_up_bps ?? 0) : "—";
  element("active-count").textContent = state.connected ? (state.batch?.active_count ?? 0) + " active" : "";
  const current = items.filter(({ status }) => !["completed", "failed", "canceled"].includes(status));
  const empty = element("empty");
  empty.hidden = current.length > 0;
  empty.textContent = state.connected ? "No active transfers" : "Open SlipStream on your desktop to connect.";
  const focused = (document.activeElement as HTMLElement | null)?.dataset.transfer;
  const scroll = transfers.scrollTop;
  transfers.replaceChildren(...current.map(transferRow));
  transfers.scrollTop = scroll;
  if (focused) {
    Array.from(transfers.querySelectorAll("button")).find((button) => button.dataset.transfer === focused)?.focus();
  }
  openDesktop.disabled = !state.connected || commands.has("open_desktop_window");
}

let hasStoragePush = false;
let hasHandoffPush = false;
let hasPausedPush = false;
let wakeResolved = false;
let pausedSites: string[] = [];
let onPausedSitesChanged: (() => void) | undefined;

openDesktop.addEventListener("click", () => desktop({ type: "open_desktop_window" }));
theme.addEventListener("change", render);
api.storage.onChanged.addListener((changes, area) => {
  if (area !== "session") return;
  if (HANDOFF_ISSUE_KEY in changes) {
    hasHandoffPush = true;
    handoffRecovery.hidden = changes[HANDOFF_ISSUE_KEY].newValue !== true;
  }
  if (PAUSED_SITES_KEY in changes) {
    hasPausedPush = true;
    pausedSites = readPausedSites(changes[PAUSED_SITES_KEY].newValue);
    onPausedSitesChanged?.();
  }
  if (!(STATE_KEY in changes)) return;
  hasStoragePush = true;
  state = readState(changes[STATE_KEY].newValue);
  render();
});
if (typeof api.storage?.session?.get === "function") {
  void api.storage.session.get([STATE_KEY, HANDOFF_ISSUE_KEY, PAUSED_SITES_KEY]).then((values) => {
    if (!hasHandoffPush) handoffRecovery.hidden = values[HANDOFF_ISSUE_KEY] !== true;
    if (!hasPausedPush && PAUSED_SITES_KEY in values) {
      pausedSites = readPausedSites(values[PAUSED_SITES_KEY]);
      onPausedSitesChanged?.();
    }
    if (hasStoragePush || wakeResolved) return;
    state = readState(values[STATE_KEY]);
    render();
  }).catch(render);
}
void api.runtime.sendMessage({ kind: "wake" } satisfies BrowserMessage).then((reply?: { ok?: boolean; state?: unknown; pausedSites?: unknown }) => {
  if (!hasPausedPush && Array.isArray(reply?.pausedSites)) {
    pausedSites = readPausedSites(reply.pausedSites);
    onPausedSitesChanged?.();
  }
  if (hasStoragePush || !reply?.state) return;
  wakeResolved = true;
  state = readState(reply.state);
  render();
}).catch(() => {});

if (refreshId) {
  element("dashboard").hidden = true;
  element("refresh-panel").hidden = false;
  refresh.addEventListener("submit", (event) => {
    event.preventDefault();
    if (refreshSelect.value) void perform({ kind: "refresh", id: refreshId, transferId: refreshSelect.value }, refreshId);
  });
} else {
  const preferencesPanel = element("preferences");
  preferencesPanel.hidden = true;
  const canEdit = async () => {
    if (api.extension?.inIncognitoContext || !api.tabs?.query) return false;
    const [activeTab] = await api.tabs.query({ active: true, currentWindow: true });
    return activeTab?.incognito !== true;
  };
  const pauseSite = element<HTMLButtonElement>("pause-site");
  const toggle = element<HTMLButtonElement>("toggle-site");
  const images = element<HTMLButtonElement>("find-images");
  const reason = element("kept-in-browser");
  let pageUrl: URL | undefined;
  let host: string | undefined;
  const reflectExcluded = (preferences: ReturnType<typeof readSettings>) => {
    const excluded = !!host && preferences.excludedSites.some((entry) => entry.trim().toLowerCase().replace(/\.$/, "") === host);
    toggle.setAttribute("aria-pressed", String(excluded));
    toggle.textContent = excluded ? "Take downloads from this site again" : "Never take downloads from this site";
  };
  const reflectPaused = () => {
    const paused = !!pageUrl && matchesSite(pageUrl, pausedSites);
    pauseSite.setAttribute("aria-pressed", String(paused));
    pauseSite.textContent = paused ? "Resume on this site" : "Pause on this site (until browser closes)";
  };
  onPausedSitesChanged = reflectPaused;
  if (api.tabs?.query) void api.tabs.query({ active: true, currentWindow: true }).then(async ([tab]) => {
    pageUrl = httpUrl(tab?.url);
    host = pageUrl?.hostname.replace(/\.$/, "");
    if (!host) return;
    images.hidden = false;
    if (!tab?.incognito && !api.extension?.inIncognitoContext) {
      reflectExcluded(readSettings((await api.storage.local.get(SETTINGS_KEY))[SETTINGS_KEY]));
      reflectPaused();
      pauseSite.hidden = false;
      toggle.hidden = false;
    }
    const result: ActionResult = await api.runtime.sendMessage({ kind: "diagnostic" });
    if (result?.ok && result.message) {
      reason.textContent = "Kept in browser · " + result.message;
      reason.hidden = false;
    }
  }).catch(() => {});
  pauseSite.addEventListener("click", () => void perform({ kind: "toggle-pause-site" }, "toggle-pause-site").then((result) => {
    if (Array.isArray(result?.pausedSites)) {
      hasPausedPush = true;
      pausedSites = readPausedSites(result.pausedSites);
      reflectPaused();
    }
  }));
  toggle.addEventListener("click", () => void perform({ kind: "toggle-site" }, "toggle-site"));
  images.addEventListener("click", () => void perform({ kind: "find-images" }, "find-images"));
  api.storage.onChanged.addListener((changes, area) => {
    if (area !== "local" || !(SETTINGS_KEY in changes)) return;
    const preferences = readSettings(changes[SETTINGS_KEY].newValue);
    reflectExcluded(preferences);
    input("excluded").value = preferences.excludedSites.join(", ");
    element<HTMLSelectElement>("bypass-key").value = preferences.bypassKey;
  });
  const settingsForm = element<HTMLFormElement>("settings");
  const input = (id: string) => element<HTMLInputElement>(id);
  const cookieToggle = input("share-cookies");
  const cookiePermission: chrome.permissions.Permissions = { permissions: ["cookies"] };
  async function reflectCookieSharing(): Promise<void> {
    const values = await api.storage.local.get(SETTINGS_KEY);
    cookieToggle.checked = readSettings(values[SETTINGS_KEY]).shareCookies === true
      && (await api.permissions?.contains(cookiePermission).catch(() => false)) === true;
  }
  api.permissions?.onRemoved?.addListener(() => void reflectCookieSharing().catch(() => {}));
  cookieToggle.addEventListener("change", async () => {
    const enable = cookieToggle.checked;
    cookieToggle.disabled = true;
    try {
      // The permission prompt must start inside the checkbox's user gesture.
      const granted = enable && (await api.permissions?.request(cookiePermission).catch(() => false)) === true;
      if (!enable || granted) await perform({ kind: "share-cookies", enabled: enable }, "share-cookies");
      else feedback.textContent = "Cookie permission was declined.";
      await reflectCookieSharing();
    } catch {
      cookieToggle.checked = false;
      feedback.textContent = "Could not update cookie sharing.";
    } finally {
      cookieToggle.disabled = false;
    }
  });
  const parseList = (id: string) => [...new Set(input(id).value.split(/[,\s]+/).map((item) => item.toLowerCase()).filter(Boolean))];
  const mib = 1024 * 1024;
  void canEdit().then(async (allowed) => {
    if (!allowed) return;
    const values = await api.storage.local.get(SETTINGS_KEY);
    const preferences = readSettings(values[SETTINGS_KEY]);
    input("enabled").checked = preferences.enabled;
    input("intercept-magnets").checked = preferences.interceptMagnets;
    input("intercept-inline").checked = preferences.interceptInlineOpen === true;
    input("show-in-fullscreen").checked = preferences.showInFullscreen;
    element<HTMLSelectElement>("bypass-key").value = preferences.bypassKey;
    input("extensions").value = preferences.extensions.join(", ");
    input("min-size").value = String(preferences.minBytes / mib);
    input("excluded").value = preferences.excludedSites.join(", ");
    input("muted").value = preferences.mutedSites.join(", ");
    await reflectCookieSharing();
    preferencesPanel.hidden = false;
  }).catch(() => { feedback.textContent = "Could not load preferences."; });
  settingsForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (preferencesPanel.hidden || !await canEdit().catch(() => false)) {
      preferencesPanel.hidden = true;
      return;
    }
    void perform({
      kind: "save-settings",
      settings: {
        enabled: input("enabled").checked,
        interceptMagnets: input("intercept-magnets").checked,
        interceptInlineOpen: input("intercept-inline").checked,
        showInFullscreen: input("show-in-fullscreen").checked,
        bypassKey: readBypassKey(element<HTMLSelectElement>("bypass-key").value),
        extensions: parseList("extensions"),
        minBytes: Math.min(Number.MAX_SAFE_INTEGER, Math.round(input("min-size").valueAsNumber * mib)),
        excludedSites: parseList("excluded"),
        mutedSites: parseList("muted"),
      },
    }, "settings");
  });
}
render();
