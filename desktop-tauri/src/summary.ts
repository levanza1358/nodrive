import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./summary.css";
import { icon } from "./assets/icons";

// The summary window is a Tauri window, not a document: no Save or Print menu on right-click.
document.addEventListener("contextmenu", (event) => event.preventDefault());

type Activity = {
  time: string;
  level: string;
  category: string;
  path: string;
  message: string;
  active: boolean;
};

type Snapshot = {
  status: string;
  running: boolean;
  last_sync: string | null;
  activity: Activity[];
  failed: Activity[];
  conflicts: Activity[];
  checkpoint: { at: string; change_id: string } | null;
};

const root = document.querySelector<HTMLDivElement>("#app");
if (!root) throw new Error("Summary root not found");
// The popup mirrors state; a failed open is reported by the main window, not by a toast here.
const quiet = async (action: () => Promise<unknown>) => {
  try { await action(); } catch { /* nothing to show in a 344px panel */ }
};

const escapeHtml = (value: string) =>
  value.replace(/[&<>'"]/g, (character) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "'": "&#39;", '"': "&quot;" })[character] ?? character);

const applyTheme = () => {
  const saved = localStorage.getItem("theme");
  const dark = saved ? saved === "dark" : matchMedia("(prefers-color-scheme: dark)").matches;
  document.documentElement.dataset.theme = dark ? "dark" : "light";
};

const tone = (value: string) => {
  if (/fix password|fail|error/i.test(value)) return "error";
  if (/paused/i.test(value)) return "paused";
  if (/up to date/i.test(value)) return "success";
  return "syncing";
};

const stamp = (value: Snapshot) => {
  const iso = value.checkpoint?.at ?? value.last_sync;
  if (!iso) return "Never synced";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return `Last sync ${new Intl.DateTimeFormat("en-US", { dateStyle: "medium", timeStyle: "short" }).format(date)}`;
};

// A finished row states what happened in one word; the long explanation stays in the log.
const verb = (item: Activity) => {
  if (/move|rename/i.test(item.category)) return "Moved";
  if (/delete/i.test(item.category)) return "Deleted";
  if (/upload|download/i.test(item.category)) return "Edited";
  return item.message;
};

const row = (item: Activity, failed: boolean) => {
  const glyph = failed ? icon("alert") : /upload/i.test(item.category) ? icon("upload") : /download/i.test(item.category) ? icon("download") : icon("activity");
  const detail = item.active ? "Transferring" : `${verb(item)} · ${item.time}`;
  return `<div class="summary-row${failed ? " error" : ""}"><span class="activity-icon">${glyph}</span><div class="summary-text"><strong>${escapeHtml(item.path || item.message)}</strong><span>${escapeHtml(detail)}</span></div></div>`;
};

// A zero in red reads as an alarm, so the count only takes the status colour when it is not zero.
const count = (label: string, value: number, tint = "") => {
  const tone = value > 0 && tint ? ` ${tint}` : "";
  return `<div class="summary-count${tone}"><strong>${value}</strong><small>${label}</small></div>`;
};

function render(value: Snapshot) {
  const label = value.status || (value.running ? "Syncing" : "Paused");
  const rows = [...value.failed.map((item) => row(item, true)), ...value.activity.map((item) => row(item, false))].slice(0, 5);
  const empty = `<div class="empty-state"><span>${icon("check")}</span><h3>No transfers yet</h3><p>Uploads and downloads show up here.</p></div>`;
  root!.innerHTML = `
    <div class="summary">
      <header class="summary-head">
        <span class="summary-brand">${icon("activity")}</span>
        <strong class="summary-name">NoDrive</strong>
      </header>
      <div class="summary-hero">
        <div class="summary-verdict"><span class="status-dot ${tone(value.status)}"></span><strong id="summaryStatus" aria-live="polite">${escapeHtml(label)}</strong></div>
        <span class="summary-stamp">${escapeHtml(stamp(value))}</span>
      </div>
      <div class="summary-counts">
        ${count("Activity", value.activity.length)}
        ${count("Failed", value.failed.length, "error")}
        ${count("Conflicts", value.conflicts.length, "warning")}
      </div>
      <section class="summary-feed">
        <h2 class="summary-feed-title">Recent activity</h2>
        <div class="summary-list">${rows.length ? rows.join("") : empty}</div>
      </section>
      <div class="summary-actions">
        <button id="toggleButton" class="button ${value.running ? "secondary" : "primary"}" type="button">${value.running ? "Pause sync" : "Resume sync"}</button>
      </div>
      <nav class="summary-links" aria-label="Open in">
        <button class="link-button" id="openClientButton" type="button">${icon("overview")}<span>Open</span></button>
        <button class="link-button" id="openFolderButton" type="button">${icon("folder")}<span>Open folder</span></button>
        <button class="link-button" id="openWebButton" type="button">${icon("link")}<span>Open web</span></button>
      </nav>
    </div>`;
  root!.querySelector("#openClientButton")?.addEventListener("click", () => void invoke("open_main"));
  root!.querySelector("#openFolderButton")?.addEventListener("click", () => void quiet(() => invoke("open_sync_folder")));
  root!.querySelector("#openWebButton")?.addEventListener("click", () => void quiet(() => invoke("open_web")));
  root!.querySelector("#toggleButton")?.addEventListener("click", async () => {
    try {
      render(await invoke<Snapshot>("toggle_sync"));
    } catch {
      /* the main window reports the failure; the popup only mirrors state */
    }
  });
}

applyTheme();
window.addEventListener("storage", applyTheme);

async function initialize() {
  await listen<Snapshot>("state-changed", (event) => render(event.payload));
  try {
    render(await invoke<Snapshot>("get_snapshot"));
  } catch {
    root!.innerHTML = `<div class="summary"><div class="empty-state"><span>${icon("clock")}</span><h3>NoDrive is starting</h3><p>Sync status will appear in a moment.</p></div></div>`;
  }
}

void initialize();

export {};
