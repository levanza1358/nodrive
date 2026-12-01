import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./summary.css";
import { icon } from "./assets/icons";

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

const row = (item: Activity, failed: boolean) => {
  const glyph = failed ? icon("alert") : /upload/i.test(item.category) ? icon("upload") : /download/i.test(item.category) ? icon("download") : icon("activity");
  const detail = item.active ? "Transferring" : item.path ? `${item.path} · ${item.time}` : item.message;
  return `<div class="summary-row${failed ? " error" : ""}"><span class="activity-icon">${glyph}</span><div class="summary-text"><strong>${escapeHtml(item.path || item.message)}</strong><span>${escapeHtml(detail)}</span></div></div>`;
};

function render(value: Snapshot) {
  const label = value.status || (value.running ? "Syncing" : "Paused");
  const rows = [...value.failed.map((item) => row(item, true)), ...value.activity.map((item) => row(item, false))].slice(0, 4);
  root!.innerHTML = `
    <div class="summary">
      <header class="summary-head">
        <span class="summary-brand">${icon("activity")}</span>
        <div><strong>NoDrive</strong><p>${escapeHtml(stamp(value))}</p></div>
        <button id="openButton" class="text-button" type="button">Open</button>
      </header>
      <div class="summary-status"><span class="status-dot ${tone(value.status)}"></span><strong id="summaryStatus">${escapeHtml(label)}</strong></div>
      <div class="summary-counts">
        <div class="summary-count"><small>Activity</small><strong>${value.activity.length}</strong></div>
        <div class="summary-count error"><small>Failed</small><strong>${value.failed.length}</strong></div>
        <div class="summary-count warning"><small>Conflicts</small><strong>${value.conflicts.length}</strong></div>
      </div>
      <div class="summary-list">${rows.length ? rows.join("") : `<div class="summary-empty"><strong>No recent activity</strong><span>Transfers appear here as they happen.</span></div>`}</div>
      <div class="summary-actions">
        <button id="toggleButton" class="button ${value.running ? "secondary" : "primary"}" type="button">${value.running ? "Pause sync" : "Resume sync"}</button>
      </div>
    </div>`;
  root!.querySelector("#openButton")?.addEventListener("click", () => void invoke("open_main"));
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
    root!.innerHTML = `<div class="summary"><div class="summary-empty"><strong>NoDrive is starting</strong><span>Sync status will appear in a moment.</span></div></div>`;
  }
}

void initialize();

export {};
