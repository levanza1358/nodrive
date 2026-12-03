import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import "./styles.css";
import logo from "./assets/logo.png";
import { icon } from "./assets/icons";

// The webview's own menu (Save, Reload, Save as, Print) was put there for a browser page, not for
// an application window: right-click must not offer to save or print the app's UI.
document.addEventListener("contextmenu", (event) => event.preventDefault());

type Activity = {
  time: string;
  level: string;
  category: string;
  path: string;
  message: string;
  active: boolean;
  progress: number | null;
  transferred: number;
  total: number | null;
  saved_as: string;
  created: number;
};

type Settings = {
  server_url: string;
  sync_folder: string;
  start_with_windows: boolean;
  include_roots: string[];
  exclude_patterns: string[];
  bandwidth_limit_kib: number;
  schedule_interval_minutes: number;
};

type Checkpoint = {
  at: string;
  change_id: string;
  full: boolean;
};

type Snapshot = {
  status: string;
  running: boolean;
  last_sync: string | null;
  settings: Settings;
  activity: Activity[];
  failed: Activity[];
  conflicts: Activity[];
  checkpoint: Checkpoint | null;
  needs_setup: boolean;
  delete_blocked: string;
};

type BuildInfo = {
  version: string;
  build: string;
};

type ReleaseNote = {
  version: string;
  date: string;
  notes: string;
};

type PlatformInfo = {
  os: string;
  secret_store: string;
  autostart: string;
  suggested_folder: string;
};

const platform: PlatformInfo = { os: "", secret_store: "this computer", autostart: "Start at login", suggested_folder: "" };

function syncFolderPlaceholder(): string {
  return platform.os === "windows" ? "C:\\Users\\You\\NoDrive" : `${platform.os === "macos" ? "/Users/You" : "/home/you"}/NoDrive`;
}

type Page = "overview" | "activity" | "conflicts" | "settings";

const root = document.querySelector<HTMLDivElement>("#app");
if (!root) throw new Error("App root not found");

const savedTheme = localStorage.getItem("theme");
let dark = savedTheme ? savedTheme === "dark" : matchMedia("(prefers-color-scheme: dark)").matches;
document.documentElement.dataset.theme = dark ? "dark" : "light";

root.innerHTML = `
  <div class="app-shell">
    <aside class="sidebar">
      <div class="brand"><img class="brand-mark" src="${logo}" alt="" width="34" height="34"><strong>NoDrive</strong></div>
      <nav class="nav" aria-label="Main navigation">
        <button class="nav-item active" data-page="overview"><span class="ico">${icon("overview")}</span><span>Overview</span></button>
        <button class="nav-item" data-page="activity"><span class="ico">${icon("activity")}</span><span>Activity</span><span id="activityBadge" class="badge hidden"></span></button>
        <button class="nav-item" data-page="conflicts"><span class="ico">${icon("conflicts")}</span><span>Conflicts</span><span id="conflictBadge" class="badge warning hidden"></span></button>
        <button class="nav-item" data-page="settings"><span class="ico">${icon("settings")}</span><span>Settings</span></button>
      </nav>
      <button id="themeButton" class="theme-button" type="button" aria-label="Switch to dark mode"><span id="themeIcon" class="ico">${icon("moon")}</span><span id="themeLabel">Dark mode</span></button>
      <div class="sidebar-footer">
        <div id="sideStatusDot" class="status-dot paused"></div>
        <div><small>SYNC STATUS</small><strong id="sideStatus">Loading…</strong></div>
      </div>
      <p class="build-stamp" id="buildStamp" title="Installed build">—</p>
    </aside>

    <main class="main">
      <div id="globalAlert" class="alert hidden" role="alert"><span id="alertText"></span><button id="dismissAlert" class="ico" aria-label="Dismiss message">${icon("close")}</button></div>
      <div id="deleteBanner" class="info-banner hidden"><span class="ico">${icon("alert")}</span><p><strong>Server deletions are on hold.</strong> <span id="deleteBannerText"></span> <button id="confirmDeleteButton" class="text-button danger" type="button">Delete on the server too</button></p></div>

      <section class="page active" data-view="overview">
        <header class="page-header">
          <div><h1>Overview</h1><p class="subtitle">Local and server files stay in sync.</p></div>
          <button id="syncButton" class="button primary" disabled><span id="syncButtonIcon" class="ico">${icon("play")}</span><span id="syncButtonText">Loading</span></button>
        </header>

        <section class="sync-panel">
          <div class="sync-visual"><div id="heroIcon" class="sync-icon paused">${icon("activity")}</div><span id="heroPulse" class="pulse hidden"></span></div>
          <div class="sync-copy"><div class="status-line"><span id="heroStatus">Setting up NoDrive</span><span id="heroPill" class="status-pill paused">Loading</span></div><p id="heroDetail">Reading app settings…</p><p id="lastSync" class="last-sync">Never synced</p></div>
          <button id="retryButton" class="button secondary hidden">Try again</button>
        </section>

        <div class="stat-grid">
          <article class="stat-card"><span class="stat-icon blue">${icon("activity")}</span><div><small>ACTIVITY</small><strong id="activityCount">0</strong><span>recent operations</span></div></article>
          <article class="stat-card"><span class="stat-icon red">${icon("alert")}</span><div><small>FAILED</small><strong id="failedCount">0</strong><span>need attention</span></div></article>
          <article class="stat-card"><span class="stat-icon amber">${icon("conflicts")}</span><div><small>CONFLICTS</small><strong id="conflictCount">0</strong><span>copies preserved</span></div></article>
        </div>

        <div class="content-grid">
          <section class="panel"><div class="panel-head"><div><h2>Recent activity</h2><p>Latest changes from this device</p></div><button class="text-button" data-go="activity">View all</button></div><div id="recentActivity" class="activity-list"></div></section>
          <section class="panel quick-panel"><div class="panel-head"><div><h2>Quick access</h2><p>Your folder and connection</p></div></div><button id="openFolderButton" class="quick-action"><span class="quick-icon">${icon("folder")}</span><span><strong>Open sync folder</strong><small id="folderSummary">Not selected</small></span><span class="ico chevron">${icon("chevron")}</span></button><button class="quick-action" data-go="settings"><span class="quick-icon">${icon("link")}</span><span><strong>Connection settings</strong><small id="serverSummary">Not configured</small></span><span class="ico chevron">${icon("chevron")}</span></button><button id="openLogButton" class="quick-action"><span class="quick-icon">${icon("log")}</span><span><strong>Open diagnostic log</strong><small>For troubleshooting</small></span><span class="ico chevron">${icon("chevron")}</span></button></section>
        </div>
      </section>

      <section class="page" data-view="activity">
        <header class="page-header compact"><div><h1>Activity</h1><p class="subtitle">Recent transfers, cleared after 5 minutes. Failures stay under Failed.</p></div><div class="header-actions"><button id="clearActivityButton" class="button secondary">Clear activity</button><button id="activityRetryButton" class="button secondary">Sync now</button></div></header>
        <div class="filter-tabs" role="tablist" aria-label="Activity filter"><button class="active" data-filter="all" role="tab">All <span id="allCount">0</span></button><button data-filter="failed" role="tab">Failed <span id="filterFailedCount">0</span></button></div>
        <section class="panel list-panel"><div id="activityList" class="activity-list full"></div></section>
      </section>

      <section class="page" data-view="conflicts">
        <header class="page-header compact"><div><h1>Conflicts</h1><p class="subtitle">A local copy is preserved when both sides change.</p></div><button id="conflictFolderButton" class="button secondary">Open sync folder</button></header>
        <div class="info-banner"><span class="ico">${icon("info")}</span><p><strong>Your data stays safe.</strong> When both sides changed, your copy is renamed instead of overwriting either version. <strong>Keep mine</strong> makes your copy the current file and uploads it; <strong>Discard my copy</strong> leaves the server version in place.</p></div>
        <section class="panel list-panel"><div id="conflictList" class="activity-list full"></div></section>
      </section>

      <section class="page" data-view="settings">
        <header class="page-header compact"><div><h1>Settings</h1><p class="subtitle">Server, local folder, and app behavior.</p></div></header>
        <form id="settingsForm" class="settings-layout">
          <section class="panel settings-card"><div class="section-title"><span>${icon("link")}</span><div><h2>Server connection</h2><p>Credentials are securely stored in <span id="secretStoreHint">this computer's credential store</span>.</p></div></div><label for="serverUrl">Server URL</label><input id="serverUrl" name="serverUrl" type="url" spellcheck="false" placeholder="https://drive.example.com" required><p class="field-help">HTTPS is required except for localhost development servers.</p><label for="password">Password</label><div class="password-field"><input id="password" name="password" type="password" autocomplete="current-password" placeholder="Leave blank to use the saved password"><button id="showPassword" class="ico" type="button" aria-label="Show password">${icon("eye")}</button></div><div class="form-actions"><button id="testButton" type="button" class="button secondary">Test connection</button><span id="testResult" class="test-result" aria-live="polite"></span></div></section>
          <section class="panel settings-card"><div class="section-title"><span>${icon("folder")}</span><div><h2>Local folder</h2><p>Choose which paths are mirrored to the server.</p></div></div><label for="syncFolder">Sync folder location</label><input id="syncFolder" name="syncFolder" type="text" spellcheck="false" placeholder="${syncFolderPlaceholder()}" required><p class="field-help">Use a dedicated folder. Deletions are also propagated to the server.</p><label for="includeRoots">Include roots</label><textarea id="includeRoots" rows="3" spellcheck="false" placeholder="Documents&#10;Photos"></textarea><p class="field-help">Relative folders, separated by commas or new lines. Empty includes everything.</p><label for="excludePatterns">Exclusion patterns</label><textarea id="excludePatterns" rows="3" spellcheck="false" placeholder="*.tmp&#10;cache/*"></textarea><p class="field-help">Use * and ? wildcards. Excluded paths are never transferred or deleted.</p></section>
          <section class="panel settings-card"><div class="section-title"><span>${icon("clock")}</span><div><h2>Transfer and schedule</h2><p>Control network use and automatic checks.</p></div></div><label for="bandwidthLimit">Bandwidth limit (KiB/s)</label><input id="bandwidthLimit" type="number" min="0" max="10485760" step="1" value="0"><p class="field-help">0 means unlimited. The limit applies to each upload or download.</p><label for="scheduleInterval">Sync interval (minutes)</label><input id="scheduleInterval" type="number" min="0" max="10080" step="1" value="0"><p class="field-help">0 checks continuously. Otherwise the server is checked at this interval while resumed; local edits sync as soon as they settle.</p><label class="switch-row"><span><strong id="autostartLabel">Start at login</strong><small>NoDrive runs in the system tray after you sign in.</small></span><input id="startWithWindows" type="checkbox"><span class="switch" aria-hidden="true"></span></label></section>
          <section class="panel settings-card release-card"><div class="section-title"><span>${icon("info")}</span><div><h2>Release notes</h2><p>What changed in each version.</p></div></div><div id="releaseList" class="release-list"><p class="field-help">Loading release notes…</p></div><p class="field-help">Notes come from the release feed, so they need a working connection to git.miraya.my.id.</p></section>
          <section class="panel settings-card danger-card"><div class="section-title"><span>${icon("alert")}</span><div><h2>Reset client data</h2><p>Return this app to its factory state.</p></div></div><p class="field-help">Removes the saved server, password, sync baselines, and logs from this computer, and turns off <span id="autostartResetHint">start at login</span>. Files already synchronized are <strong>not</strong> deleted: they stay on this PC and on the server. After a reset you link a new empty folder.</p><div class="form-actions"><button id="resetClientButton" type="button" class="button danger">Reset client data</button></div></section>
          <div class="save-bar" id="saveBar" data-dirty="false"><div><strong id="saveTitle">Unsaved changes</strong><span id="saveHint">Save to restart sync with the new configuration.</span></div><button id="saveButton" type="submit" class="button primary">Save settings</button></div>
        </form>
      </section>
    </main>
  </div>
  <section id="setupScreen" class="setup-screen hidden" aria-labelledby="setupTitle">
    <form id="setupForm" class="panel setup-card" novalidate>
      <div class="brand"><img class="brand-mark" src="${logo}" alt="" width="34" height="34"><strong>NoDrive</strong></div>
      <h1 id="setupTitle">Connect this computer</h1>
      <p class="subtitle">Point NoDrive at your server, then choose the folder it mirrors.</p>
      <label for="setupServerUrl">Server URL</label>
      <input id="setupServerUrl" name="setupServerUrl" type="url" spellcheck="false" placeholder="https://drive.example.com" required autocomplete="url">
      <p class="field-help">HTTPS is required except for localhost development servers.</p>
      <label for="setupPassword">Password</label>
      <div class="password-field"><input id="setupPassword" name="setupPassword" type="password" autocomplete="current-password" required><button id="setupShowPassword" class="ico" type="button" aria-label="Show password">${icon("eye")}</button></div>
      <p class="field-help">Stored in <span id="setupSecretStore">this computer's credential store</span>.</p>
      <label for="setupFolder">Sync folder</label>
      <div class="setup-folder-row"><input id="setupFolder" name="setupFolder" type="text" spellcheck="false" required><button id="setupBrowse" class="button secondary" type="button">Browse</button></div>
      <p class="field-help">Must be empty the first time it is linked. Files in it are mirrored to the server.</p>
      <div id="setupError" class="setup-error hidden" role="alert"></div>
      <div class="form-actions"><button id="setupSubmit" class="button primary" type="submit">Start syncing</button><span id="setupResult" class="test-result" aria-live="polite"></span></div>
    </form>
  </section>
  <div id="toast" class="toast" role="status" aria-live="polite"></div>
  <div id="confirmBackdrop" class="modal-backdrop hidden">
    <div class="modal" role="dialog" aria-modal="true" aria-labelledby="confirmTitle" aria-describedby="confirmBody">
      <h2 id="confirmTitle">Reset NoDrive to factory settings?</h2>
      <div id="confirmBody">
        <p>The saved server, password, sync baselines, and logs on this computer are removed, and start at login is turned off.</p>
        <p><strong>Synchronized files are kept</strong>, both on this PC and on the server. After the reset you link a new empty folder.</p>
      </div>
      <label class="confirm-field" for="confirmPhrase">Type <strong>RESET</strong> to confirm</label>
      <input id="confirmPhrase" type="text" spellcheck="false" autocomplete="off" placeholder="RESET" aria-describedby="confirmPhraseHelp">
      <p class="field-help" id="confirmPhraseHelp">The button stays disabled until the word matches exactly.</p>
      <div class="modal-actions">
        <button id="confirmCancel" type="button" class="button secondary">Cancel</button>
        <button id="confirmAccept" type="button" class="button danger" disabled>Reset client data</button>
      </div>
    </div>
  </div>
`;

const element = <T extends HTMLElement>(id: string): T => {
  const value = document.getElementById(id) as T | null;
  if (!value) throw new Error(`Missing element: ${id}`);
  return value;
};

let snapshot: Snapshot | null = null;
let page: Page = "overview";
let activityFilter: "all" | "failed" = "all";
let saving = false;

const statusTone = (value: string, running: boolean) => {
  if (/fix password/i.test(value)) return "error";
  if (/fail|error/i.test(value)) return "error";
  if (/up to date/i.test(value)) return "success";
  return running ? "syncing" : "paused";
};

const friendlyStatus = (value: string) => ({
  Paused: "Paused",
  Syncing: "Syncing",
  "Up to date": "Up to date",
  "Sync failed": "Sync failed",
}[value] ?? value);

const detailFor = (value: string, running: boolean) => {
  if (/fix password/i.test(value)) return "Sync stopped because the server rejected the password. Open Settings, re-enter the password, then save.";
  if (/fail|error/i.test(value)) return "The last sync failed. Check your connection and try again.";
  if (/up to date/i.test(value)) return "All local and server changes are synced.";
  if (running) return "NoDrive is checking for local and server changes.";
  return "Sync is paused. Changes will not transfer until resumed.";
};

const formatTime = (value: string | null) => {
  if (!value) return "Never synced";
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? value : `Last successful sync ${new Intl.DateTimeFormat("en-US", { dateStyle: "medium", timeStyle: "short" }).format(date)}`;
};

// checkpointLabel shows how far this device has caught up, so "synced" is a concrete change
// number instead of an unverifiable "just now".
const checkpointLabel = (value: Snapshot) => {
  const checkpoint = value.checkpoint;
  if (!checkpoint) return formatTime(value.last_sync);
  const date = new Date(checkpoint.at);
  const when = Number.isNaN(date.getTime())
    ? checkpoint.at
    : new Intl.DateTimeFormat("en-US", { dateStyle: "medium", timeStyle: "short" }).format(date);
  return `Synced to change ${checkpoint.change_id} · ${when}`;
};

const categoryIcon = (category: string) => {
  if (/upload/i.test(category)) return icon("upload");
  if (/download/i.test(category)) return icon("download");
  if (/delete/i.test(category)) return icon("close");
  if (/rename|move/i.test(category)) return icon("activity");
  if (/conflict/i.test(category)) return icon("conflicts");
  if (/sync/i.test(category)) return icon("activity");
  return icon("dot");
};

const formatBytes = (value: number) => {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let size = value;
  let unit = 0;
  while (size >= 1024 && unit < units.length - 1) {
    size /= 1024;
    unit += 1;
  }
  return `${unit === 0 ? size : size.toFixed(size < 10 ? 1 : 0)} ${units[unit]}`;
};

const RING = 2 * Math.PI * 12;

const progressRing = (item: Activity) => {
  const percent = item.progress ?? 0;
  const offset = item.progress === null ? RING * 0.75 : RING * (1 - percent / 100);
  return `<span class="activity-icon ring ${item.progress === null ? "spin" : ""}" role="img" aria-label="${item.progress === null ? "Transferring" : `${percent}% complete`}"><svg viewBox="0 0 28 28" aria-hidden="true"><circle class="ring-track" cx="14" cy="14" r="12"></circle><circle class="ring-value" cx="14" cy="14" r="12" stroke-dasharray="${RING.toFixed(2)}" stroke-dashoffset="${offset.toFixed(2)}"></circle></svg><em aria-hidden="true">${categoryIcon(item.category)}</em></span>`;
};

const activityDetail = (item: Activity) => {
  if (!item.active) return item.path ? `${escapeHtml(item.message)} · ${escapeHtml(item.time)}` : escapeHtml(item.time);
  const verb = /upload/i.test(item.category) ? "Uploading" : "Downloading";
  const size = item.total === null ? formatBytes(item.transferred) : `${formatBytes(item.transferred)} of ${formatBytes(item.total)}`;
  return `${verb} · ${escapeHtml(size)}${item.progress === null ? "" : ` · ${item.progress}%`}`;
};

const conflictMarkup = (items: Activity[]) => {
  if (!items.length) return `<div class="empty-state"><span class="ico">${icon("check")}</span><h3>No conflicts</h3><p>All changes synced without conflicts.</p></div>`;
  return items.map((item) => {
    const saved = item.saved_as ? `Your copy was saved as ${escapeHtml(item.saved_as)} · ${escapeHtml(item.time)}` : escapeHtml(item.message);
    const action = (name: "keep_mine" | "keep_server", label: string, danger = false) => `<button class="text-button${danger ? " danger" : ""}" type="button" data-conflict="${escapeHtml(item.path)}" data-action="${name}" aria-label="${label} for ${escapeHtml(item.path)}"${item.saved_as ? "" : " disabled"}>${label}</button>`;
    return `<article class="activity-item warning conflict-row"><span class="activity-icon conflict">${icon("conflicts")}</span><div><strong>${escapeHtml(item.path)}</strong><span>${saved}</span></div><div class="conflict-actions">${action("keep_mine", "Keep mine")}${action("keep_server", "Discard my copy", true)}</div></article>`;
  }).join("");
};

// pendingDiscard tracks the conflict whose discard is armed. The list re-renders on every
// snapshot, so the armed label is re-applied instead of living only on the old button element.
let pendingDiscard = "";

function applyDiscardArm() {
  const buttons = document.querySelectorAll<HTMLButtonElement>("#conflictList button[data-action='keep_server']");
  buttons.forEach((button) => {
    const armed = button.dataset.conflict?.toLowerCase() === pendingDiscard;
    button.textContent = armed ? "Confirm discard" : "Discard my copy";
    button.setAttribute("aria-label", armed ? `Confirm discarding your copy of ${button.dataset.conflict}` : `Discard my copy of ${button.dataset.conflict}`);
  });
}

const activityMarkup = (items: Activity[], emptyTitle: string, emptyText: string) => {
  if (!items.length) return `<div class="empty-state"><span class="ico">${icon("check")}</span><h3>${emptyTitle}</h3><p>${emptyText}</p></div>`;
  return items.map((item) => {
    const body = `${item.active ? progressRing(item) : `<span class="activity-icon ${item.category.toLowerCase()}">${categoryIcon(item.category)}</span>`}<div><strong>${escapeHtml(item.path || item.message)}</strong><span>${activityDetail(item)}</span></div><span class="level-dot" title="${escapeHtml(item.level)}"></span>`;
    const tone = `activity-item ${item.level.toLowerCase()}${item.active ? " active" : ""}`;
    // A row that names a path opens that file or folder; a sync-level message is not a target.
    if (!item.path || item.active) return `<article class="${tone}">${body}</article>`;
    return `<button type="button" class="${tone}" data-activity-path="${escapeHtml(item.path)}" title="${escapeHtml(item.path)}">${body}</button>`;
  }).join("");
};

const escapeHtml = (value: string) => value.replace(/[&<>'"]/g, (character) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "'": "&#39;", '"': "&quot;" })[character] ?? character);

function render(value: Snapshot) {
  snapshot = value;
  showSetup(value.needs_setup);
  const tone = statusTone(value.status, value.running);
  const label = friendlyStatus(value.status);
  element("sideStatus").textContent = label;
  element("sideStatusDot").className = `status-dot ${tone}`;
  element("heroStatus").textContent = label;
  element("heroPill").textContent = label;
  element("heroPill").className = `status-pill ${tone}`;
  element("heroIcon").className = `sync-icon ${tone}`;
  element("heroDetail").textContent = detailFor(value.status, value.running);
  element("lastSync").textContent = checkpointLabel(value);
  element("heroPulse").classList.toggle("hidden", tone !== "syncing");
  element("retryButton").classList.toggle("hidden", tone !== "error");
  element("deleteBanner").classList.toggle("hidden", !value.delete_blocked);
  element("deleteBannerText").textContent = value.delete_blocked;

  const syncButton = element<HTMLButtonElement>("syncButton");
  syncButton.disabled = saving;
  element("syncButtonText").textContent = value.running ? "Pause sync" : "Resume sync";
  element("syncButtonIcon").innerHTML = value.running ? icon("pause") : icon("play");

  element("activityCount").textContent = String(value.activity.length);
  element("failedCount").textContent = String(value.failed.length);
  element("conflictCount").textContent = String(value.conflicts.length);
  setBadge("activityBadge", value.activity.length);
  setBadge("conflictBadge", value.conflicts.length);
  element("folderSummary").textContent = value.settings.sync_folder || "Not selected";
  element("serverSummary").textContent = value.settings.server_url || "Not configured";
  element("recentActivity").innerHTML = activityMarkup(value.activity.slice(0, 5), "No activity yet", "Transfer activity will appear here.");
  element("allCount").textContent = String(value.activity.length);
  element("filterFailedCount").textContent = String(value.failed.length);
  renderActivityList();
  element("conflictList").innerHTML = conflictMarkup(value.conflicts);
  applyDiscardArm();
  fillSettings(value.settings);
}

function setBadge(id: string, count: number) {
  const badge = element(id);
  badge.textContent = count > 99 ? "99+" : String(count);
  badge.classList.toggle("hidden", count === 0);
}

function fillSettings(settings: Settings) {
  const form = element<HTMLFormElement>("settingsForm");
  if (form.dataset.dirty === "true") return;
  element<HTMLInputElement>("serverUrl").value = settings.server_url;
  element<HTMLInputElement>("syncFolder").value = settings.sync_folder;
  element<HTMLInputElement>("startWithWindows").checked = settings.start_with_windows;
  element<HTMLTextAreaElement>("includeRoots").value = settings.include_roots.join("\n");
  element<HTMLTextAreaElement>("excludePatterns").value = settings.exclude_patterns.join("\n");
  element<HTMLInputElement>("bandwidthLimit").value = String(settings.bandwidth_limit_kib);
  element<HTMLInputElement>("scheduleInterval").value = String(settings.schedule_interval_minutes);
  element<HTMLInputElement>("password").value = "";
  setDirty(false);
}

function renderActivityList() {
  if (!snapshot) return;
  const items = activityFilter === "failed" ? snapshot.failed : snapshot.activity;
  element("activityList").innerHTML = activityMarkup(items, activityFilter === "failed" ? "No failures" : "No activity yet", activityFilter === "failed" ? "Sync is running without issues." : "Start sync to see change history.");
}

function navigate(next: Page) {
  page = next;
  document.querySelectorAll<HTMLElement>("[data-view]").forEach((view) => view.classList.toggle("active", view.dataset.view === page));
  document.querySelectorAll<HTMLButtonElement>("[data-page]").forEach((button) => button.classList.toggle("active", button.dataset.page === page));
  if (page === "settings") void loadReleaseNotes();
}

// Release notes are fetched the first time the page is opened, and once more after a failure: an
// offline machine shows the reason instead of an empty card, and never blocks the rest of settings.
let releaseNotesLoaded = false;

async function loadReleaseNotes() {
  if (releaseNotesLoaded) return;
  const list = element("releaseList");
  try {
    const notes = await invoke<ReleaseNote[]>("release_history");
    releaseNotesLoaded = true;
    list.innerHTML = notes.length
      ? notes.map((note) => `<article class="release-item"><div class="release-head"><strong>v${escapeHtml(note.version)}</strong><span>${escapeHtml(note.date)}</span></div><p>${escapeHtml(note.notes).replace(/\n/g, "<br>")}</p></article>`).join("")
      : `<p class="field-help">No release notes are published yet.</p>`;
  } catch (error) {
    list.innerHTML = `<p class="field-help">Release notes are unavailable right now. ${escapeHtml(String(error).replace(/^Error:\s*/, ""))}</p>`;
  }
}

function setDirty(dirty: boolean) {
  const form = element<HTMLFormElement>("settingsForm");
  form.dataset.dirty = String(dirty);
  element("saveBar").dataset.dirty = String(dirty);
  element("saveTitle").textContent = dirty ? "Unsaved changes" : "Settings saved";
  element("saveHint").textContent = dirty ? "Save to apply the new configuration." : "NoDrive is using this configuration.";
  element<HTMLButtonElement>("saveButton").disabled = !dirty || saving;
}

function showAlert(message: string) {
  element("alertText").textContent = message;
  element("globalAlert").classList.remove("hidden");
}

function hideAlert() { element("globalAlert").classList.add("hidden"); }
function toast(message: string) {
  const value = element("toast");
  value.textContent = message;
  value.classList.add("show");
  window.setTimeout(() => value.classList.remove("show"), 2800);
}

async function run(action: () => Promise<void>, errorPrefix: string) {
  try { hideAlert(); await action(); }
  catch (error) {
    const text = String(error).replace(/^Error:\s*/, "").trim();
    const friendly = /^(Server |Sign-in|Could not|Connection|Transfer|Item |Unexpected|File |Cannot|Saved |Session )/.test(text);
    showAlert(friendly ? text : `${errorPrefix}. ${text.charAt(0).toLowerCase()}${text.slice(1)}`);
  }
}

async function toggleSync() {
  await run(async () => render(await invoke<Snapshot>("toggle_sync")), "Could not change sync status");
}

async function retrySync() {
  await run(async () => { await invoke("retry_sync"); render(await invoke<Snapshot>("get_snapshot")); toast("Sync scheduled now"); }, "Could not retry sync");
}

let confirmResolve: ((value: boolean) => void) | null = null;
const RESET_PHRASE = "RESET";

function askConfirm(): Promise<boolean> {
  const input = element<HTMLInputElement>("confirmPhrase");
  input.value = "";
  syncConfirmPhrase();
  element("confirmBackdrop").classList.remove("hidden");
  input.focus();
  return new Promise((resolve) => { confirmResolve = resolve; });
}

function syncConfirmPhrase() {
  element<HTMLButtonElement>("confirmAccept").disabled = element<HTMLInputElement>("confirmPhrase").value.trim() !== RESET_PHRASE;
}

function closeConfirm(value: boolean) {
  if (value && element<HTMLButtonElement>("confirmAccept").disabled) return;
  element("confirmBackdrop").classList.add("hidden");
  const resolve = confirmResolve;
  confirmResolve = null;
  resolve?.(value);
}

async function resetClient() {
  if (!(await askConfirm())) return;
  await run(async () => { render(await invoke<Snapshot>("reset_client")); navigate("settings"); toast("Client reset to factory settings"); }, "Could not reset client");
}

async function resolveConflict(path: string, action: string) {
  // Discarding deletes the preserved copy, so the first click only arms the button.
  if (action === "keep_server" && pendingDiscard !== path.toLowerCase()) {
    pendingDiscard = path.toLowerCase();
    applyDiscardArm();
    window.setTimeout(() => {
      if (pendingDiscard === path.toLowerCase()) { pendingDiscard = ""; applyDiscardArm(); }
    }, 4000);
    return;
  }
  pendingDiscard = "";
  await run(async () => {
    render(await invoke<Snapshot>("resolve_conflict", { path, action }));
    toast(action === "keep_mine" ? "Your copy is now the current file" : "Preserved copy discarded");
  }, "Could not resolve the conflict");
}

async function clearActivity() {
  await run(async () => { render(await invoke<Snapshot>("clear_activity")); toast("Activity cleared"); }, "Could not clear activity");
}

async function openFolder() { await run(() => invoke("open_sync_folder"), "Could not open folder"); }

const listValue = (id: string) => element<HTMLTextAreaElement>(id).value.split(/[\n,]/).map((value) => value.trim()).filter(Boolean);

// The setup screen reuses save_settings: it already validates the URL, refuses a populated folder
// on a first bind, and proves the password by logging in. Errors belong next to the fields here.
function showSetup(show: boolean) {
  element("setupScreen").classList.toggle("hidden", !show);
  document.querySelector<HTMLElement>(".app-shell")?.classList.toggle("hidden", show);
}

function setupError(message: string) {
  const box = element("setupError");
  box.textContent = message;
  box.classList.toggle("hidden", !message);
}

async function browseFolder() {
  try {
    const picked = await open({ directory: true, multiple: false, title: "Choose the NoDrive folder" });
    if (typeof picked === "string") element<HTMLInputElement>("setupFolder").value = picked;
  } catch (error) {
    setupError(String(error).replace(/^Error:\s*/, ""));
  }
}

async function submitSetup(event: SubmitEvent) {
  event.preventDefault();
  const form = event.currentTarget as HTMLFormElement;
  if (!form.reportValidity()) return;
  const button = element<HTMLButtonElement>("setupSubmit");
  button.disabled = true;
  element("setupResult").textContent = "Connecting…";
  setupError("");
  try {
    const value = await invoke<Snapshot>("save_settings", {
      serverUrl: element<HTMLInputElement>("setupServerUrl").value.trim(),
      syncFolder: element<HTMLInputElement>("setupFolder").value.trim(),
      password: element<HTMLInputElement>("setupPassword").value,
      startWithWindows: true,
      includeRoots: [],
      excludePatterns: [],
      bandwidthLimitKib: 0,
      scheduleIntervalMinutes: 0,
    });
    render(value);
    void refreshStamp(value.settings.server_url);
    toast("Connected. Files are syncing now.");
  } catch (error) {
    const text = String(error).replace(/^Error:\s*/, "").trim();
    setupError(text);
  } finally {
    element("setupResult").textContent = "";
    button.disabled = false;
  }
}

async function saveSettings(event: SubmitEvent) {
  event.preventDefault();
  const form = event.currentTarget as HTMLFormElement;
  if (!form.reportValidity()) return;
  saving = true;
  element<HTMLButtonElement>("saveButton").disabled = true;
  element("saveButton").textContent = "Saving…";
  await run(async () => {
    const value = await invoke<Snapshot>("save_settings", {
      serverUrl: element<HTMLInputElement>("serverUrl").value.trim(),
      syncFolder: element<HTMLInputElement>("syncFolder").value.trim(),
      password: element<HTMLInputElement>("password").value,
      startWithWindows: element<HTMLInputElement>("startWithWindows").checked,
      includeRoots: listValue("includeRoots"),
      excludePatterns: listValue("excludePatterns"),
      bandwidthLimitKib: Number(element<HTMLInputElement>("bandwidthLimit").value),
      scheduleIntervalMinutes: Number(element<HTMLInputElement>("scheduleInterval").value),
    });
    render(value);
    void refreshStamp(value.settings.server_url);
    setDirty(false);
    toast("Settings saved successfully");
  }, "Could not save settings");
  saving = false;
  element("saveButton").textContent = "Save settings";
  element<HTMLButtonElement>("saveButton").disabled = element<HTMLFormElement>("settingsForm").dataset.dirty !== "true";
}

async function testConnection() {
  const button = element<HTMLButtonElement>("testButton");
  const result = element("testResult");
  button.disabled = true;
  button.textContent = "Testing…";
  result.textContent = "";
  await run(async () => {
    const password = element<HTMLInputElement>("password").value;
    await invoke("test_connection", { serverUrl: element<HTMLInputElement>("serverUrl").value.trim(), password });
    result.innerHTML = `<span class="ico">${icon("check")}</span>Server reachable, password matches, sync access confirmed`;
    result.className = "test-result success";
  }, "Connection test failed");
  button.disabled = false;
  button.textContent = "Test connection";
}

document.querySelectorAll<HTMLButtonElement>("[data-page]").forEach((button) => button.addEventListener("click", () => navigate(button.dataset.page as Page)));
document.querySelectorAll<HTMLButtonElement>("[data-go]").forEach((button) => button.addEventListener("click", () => navigate(button.dataset.go as Page)));
document.querySelectorAll<HTMLButtonElement>("[data-filter]").forEach((button) => button.addEventListener("click", () => {
  activityFilter = button.dataset.filter as "all" | "failed";
  document.querySelectorAll<HTMLButtonElement>("[data-filter]").forEach((item) => item.classList.toggle("active", item === button));
  renderActivityList();
}));

element("syncButton").addEventListener("click", toggleSync);
element("setupForm").addEventListener("submit", submitSetup);
element("setupBrowse").addEventListener("click", () => void browseFolder());
element("setupShowPassword").addEventListener("click", () => {
  const input = element<HTMLInputElement>("setupPassword");
  input.type = input.type === "password" ? "text" : "password";
  element("setupShowPassword").innerHTML = icon(input.type === "password" ? "eye" : "eyeOff");
  element("setupShowPassword").setAttribute("aria-label", input.type === "password" ? "Show password" : "Hide password");
});
// Deleting on the server is recoverable from the Recycle bin, but it is still a mass deletion the
// user asked for, so the first click only arms the button.
let confirmDeleteArmed = false;

function applyConfirmDeleteArm() {
  const button = element<HTMLButtonElement>("confirmDeleteButton");
  button.textContent = confirmDeleteArmed ? "Click again to confirm" : "Delete on the server too";
}

async function confirmEmptyFolder() {
  if (!confirmDeleteArmed) {
    confirmDeleteArmed = true;
    applyConfirmDeleteArm();
    window.setTimeout(() => { confirmDeleteArmed = false; applyConfirmDeleteArm(); }, 5000);
    return;
  }
  confirmDeleteArmed = false;
  applyConfirmDeleteArm();
  await run(async () => { render(await invoke<Snapshot>("confirm_empty_folder")); toast("Server deletions will follow in the next sync"); }, "Could not confirm the empty folder");
}

element("retryButton").addEventListener("click", retrySync);
element("confirmDeleteButton").addEventListener("click", confirmEmptyFolder);
element("activityRetryButton").addEventListener("click", retrySync);
element("clearActivityButton").addEventListener("click", clearActivity);
element("resetClientButton").addEventListener("click", resetClient);
element("confirmCancel").addEventListener("click", () => closeConfirm(false));
element("confirmAccept").addEventListener("click", () => closeConfirm(true));
element("confirmPhrase").addEventListener("input", syncConfirmPhrase);
element("confirmPhrase").addEventListener("keydown", (event) => {
  if ((event as KeyboardEvent).key === "Enter") { event.preventDefault(); closeConfirm(true); }
});
element("confirmBackdrop").addEventListener("click", (event) => { if (event.target === element("confirmBackdrop")) closeConfirm(false); });
document.addEventListener("keydown", (event) => {
  if (confirmResolve === null) return;
  if (event.key === "Escape") { event.preventDefault(); closeConfirm(false); }
  if (event.key === "Tab") {
    const focusable = [element("confirmPhrase"), element("confirmCancel"), element("confirmAccept")];
    const index = focusable.indexOf(document.activeElement as HTMLElement);
    event.preventDefault();
    focusable[(index + (event.shiftKey ? focusable.length - 1 : 1)) % focusable.length].focus();
  }
});
element("openFolderButton").addEventListener("click", openFolder);
element("conflictFolderButton").addEventListener("click", openFolder);
element("conflictList").addEventListener("click", (event) => {
  const button = (event.target as HTMLElement).closest<HTMLButtonElement>("button[data-conflict]");
  if (button && !button.disabled) void resolveConflict(button.dataset.conflict ?? "", button.dataset.action ?? "");
});
element("openLogButton").addEventListener("click", () => run(() => invoke("open_log"), "Could not open log"));
["activityList", "recentActivity"].forEach((id) => element(id).addEventListener("click", (event) => {
  const row = (event.target as HTMLElement).closest<HTMLElement>("button[data-activity-path]");
  if (row) void run(() => invoke("open_activity_path", { path: row.dataset.activityPath ?? "" }), "Could not open item");
}));
element("dismissAlert").addEventListener("click", hideAlert);
element("settingsForm").addEventListener("submit", saveSettings);
element("settingsForm").addEventListener("input", () => setDirty(true));
element("testButton").addEventListener("click", testConnection);
element("showPassword").addEventListener("click", () => {
  const input = element<HTMLInputElement>("password");
  input.type = input.type === "password" ? "text" : "password";
  element("showPassword").innerHTML = icon(input.type === "password" ? "eye" : "eyeOff");
  element("showPassword").setAttribute("aria-label", input.type === "password" ? "Show password" : "Hide password");
});

function renderTheme() {
  document.documentElement.dataset.theme = dark ? "dark" : "light";
  element("themeIcon").innerHTML = dark ? icon("sun") : icon("moon");
  element("themeLabel").textContent = dark ? "Light mode" : "Dark mode";
  element("themeButton").setAttribute("aria-label", dark ? "Switch to light mode" : "Switch to dark mode");
}

element("themeButton").addEventListener("click", () => {
  dark = !dark;
  localStorage.setItem("theme", dark ? "dark" : "light");
  renderTheme();
});
renderTheme();

async function initialize() {
  await listen<Snapshot>("state-changed", (event) => render(event.payload));
  await run(async () => render(await invoke<Snapshot>("get_snapshot")), "NoDrive failed to load");
  try {
    const info = await invoke<PlatformInfo>("platform_info");
    Object.assign(platform, info);
    element("secretStoreHint").textContent = info.secret_store;
    element("autostartLabel").textContent = info.autostart;
    element("autostartResetHint").textContent = info.autostart.toLowerCase();
    element<HTMLInputElement>("syncFolder").placeholder = syncFolderPlaceholder();
    element("setupSecretStore").textContent = info.secret_store;
    element<HTMLInputElement>("setupFolder").value = info.suggested_folder;
    element<HTMLInputElement>("setupServerUrl").placeholder = "https://drive.example.com";
  } catch {
    platform.os = "";
  }
  try {
    await refreshStamp(storeUrl());
  } catch {
    element("buildStamp").textContent = "";
  }
}

async function refreshStamp(serverUrl: string) {
  const info = await invoke<BuildInfo>("build_info");
  renderStamp(info.version, info.build, await serverVersion(serverUrl));
}

function storeUrl(): string {
  const input = element<HTMLInputElement>("serverUrl").value.trim();
  return input || snapshot?.settings.server_url || "";
}

// The app version is always known; the server release is fetched separately so a slow or offline
// server delays only the footer text, never startup.
async function serverVersion(serverUrl: string): Promise<string | null> {
  if (!serverUrl) return null;
  try {
    return (await invoke<string | null>("server_version", { serverUrl })) ?? null;
  } catch {
    return null;
  }
}

function renderStamp(appVersion: string, build: string, server: string | null) {
  const stamp = element("buildStamp");
  const text = `App v${appVersion}${server ? ` · server v${server}` : ""}`;
  stamp.textContent = text;
  stamp.title = `App version ${appVersion}, build ${build}${server ? `, server version ${server}` : ", server version unavailable"}`;
}

void initialize();
