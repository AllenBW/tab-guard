// Serves the window's UI in a normal browser with a fake Tauri backend, so
// the layout can be checked without building the app.
//   node scripts/preview-server.mjs   ->  http://localhost:5174
// Every command the page sends is kept in window.__calls, for the browser
// tests in tests/ui.
import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import { extname, join, normalize } from "node:path";

const root = new URL("../src/", import.meta.url).pathname;
const port = Number(process.env.PORT) || 5174;
const types = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css" };

const mock = `
(() => {
  const now = () => Math.floor(Date.now() / 1000);
  // ?browsers=2 shows Firefox and Nightly side by side, ?browsers=mixed
  // Firefox and Chrome, and ?browsers=chrome Chrome alone. ?browsers=driven
  // is one browser running that was started with an automation flag: left
  // alone, so nothing is listed.
  const mode = new URLSearchParams(location.search).get("browsers");
  const several = mode === "2" || mode === "mixed";
  const first = mode === "chrome"
    ? { id: 48857, name: "Google Chrome", family: "chromium", key: "/Applications/Google Chrome.app" }
    : { id: 48857, name: "Firefox", family: "gecko", key: "/Applications/Firefox.app" };
  const second = mode === "mixed"
    ? { id: 90001, name: "Google Chrome", family: "chromium", key: "/Applications/Google Chrome.app" }
    : { id: 90001, name: "Firefox Nightly", family: "gecko", key: "/Applications/Firefox Nightly.app" };
  const tab = (pid, mem_mb, cpu, age_secs, growth_mb_per_min = 0, browser = 48857, site = null) =>
    ({ pid, browser, kind: "tab", mem_mb, peak_mb: mem_mb + 40, site, cpu, age_secs, growth_mb_per_min, status: "ok", reason: null, action: null });
  // ?sites=off is a Firefox that doesn't name its sites yet: no sites on the rows, and the tip shows.
  const sitesOff = new URLSearchParams(location.search).get("sites") === "off";
  // ?paused=hour starts in a pause that ends in an hour.
  const pausedForAnHour = new URLSearchParams(location.search).get("paused") === "hour";
  let config = { enabled: !pausedForAnHour, paused_until: pausedForAnHour ? now() + 3600 : null, mode: "watch", warn_mb: 1024, kill_mb: 2048, total_mb: 8192, total_min_victim_mb: 400,
    total_backoff_mins: 15, total_max_per_hour: 3, auto_update: true, welcomed: false, site_tip_dismissed: false,
    interval_secs: 15, kill_cooldown_secs: 60, prefer_idle: true, idle_cpu_percent: 2, notify_on_close: false,
    browser_limits: {} };
  const rows = [
    { ...tab(48991, 2210, 0.4, 32358, 14), status: "over", reason: "Over the 2.0 GB per-tab limit", action: "Would close" },
    // Two rows carry a site, as Firefox gives them with fission.processSiteNames on.
    { ...tab(48983, 1063, 7.7, 32359, 3, 48857, mode === "chrome" ? null : "linkedin.com"), status: "warn", reason: "Past the 1.0 GB warning level" },
    tab(50214, 796, 1.9, 32350),
    { pid: 48880, browser: 48857, kind: "gpu", mem_mb: 777, cpu: 0.1, age_secs: 32359, growth_mb_per_min: 0, status: "ok", reason: null, action: null },
    { pid: 48857, browser: 48857, kind: "main", mem_mb: 743, cpu: 3.8, age_secs: 32360, growth_mb_per_min: 0, status: "ok", reason: null, action: null },
    tab(73899, 616, 0.6, 32172, 0, several ? 90001 : 48857, mode === "mixed" || mode === "chrome" ? null : "example.org"), tab(75737, 474, 0, 2011, 0, several ? 90001 : 48857), { ...tab(48984, 442, 0.3, 32358), status: "spared", reason: "You chose to spare this tab" },
    // The other 17 tabs, so the table holds the 24 the headline counts and the sizes add up to its total.
    ...[312, 240, 188, 150, 131, 118, 102, 96, 88, 76, 70, 64, 58, 44, 36, 28, 22].map((mb, i) =>
      tab(51000 + i * 37, mb, [0.2, 0, 0.1, 0, 0, 0.4, 0][i % 7], 32300 - i * 900, 0)),
  ];
  const events = [
    { at: now() - 30, kind: "would-close", text: "Would close tab process 48991 (2.2 GB): Over the 2.0 GB per-tab limit" },
    { at: now() - 31, kind: "warn", text: "Flagged tab process 48983 (1.0 GB): Past the 1.0 GB warning level" },
    { at: now() - 600, kind: "closed", text: "Closed tab process 51001 (2.4 GB): Over the 2.0 GB per-tab limit" },
    { at: now() - 900, kind: "info", text: "Started in “Watch only” mode" },
  ];
  // The record of closes: a site that keeps hitting its limit minutes after
  // each reload, one closed for the whole-browser limit, and ones from before
  // Firefox was naming sites. ?closes=none starts with none.
  const closed = (mins_ago, site, why, mem_mb, age_secs, growth_mb_per_min, browser_mb, browser_after_mb, browser = first.name) =>
    ({ at: now() - mins_ago * 60, browser, site: first.family === "chromium" ? null : site, pid: 60000 + mins_ago, why, limit_mb: why === "user" ? null : why === "per-tab" ? 2048 : 8192,
      mem_mb, peak_mb: mem_mb + 60, cpu: 38.5, age_secs, growth_mb_per_min, trail: [[60, mem_mb - 300], [0, mem_mb]],
      browser_mb, browser_tabs: 24, browser_after_mb });
  const closes = new URLSearchParams(location.search).get("closes") === "none" ? [] : [
    closed(10, "linkedin.com", "per-tab", 2410, 290, 412, 9100, 6800),
    closed(22, "linkedin.com", "per-tab", 2150, 340, 380, 8900, 6700),
    closed(47, "linkedin.com", "per-tab", 2090, 410, 301, 8700, 6650),
    closed(200, "linkedin.com", "user", 1500, 900, 120, 8000, 6500),
    closed(95, "youtube.com", "whole-browser", 912, 20400, 2, 8400, 8300),
    closed(3000, null, "whole-browser", 760, 30100, 0, 8300, 8350),
    closed(4500, null, "per-tab", 2200, 5200, 40, 8600, null),
    ...(several ? [closed(600, null, "per-tab", 2300, 7000, 55, 3100, 800, second.name)] : []),
  ];
  if (sitesOff) for (const r of rows) r.site = null;
  const sites = (b) => rows.some((r) => r.browser === b.id && r.site);
  const weekAgo = now() - 7 * 86400;
  const siteCloses = {};
  for (const c of closes) if (c.site && c.at >= weekAgo) siteCloses[c.site] = (siteCloses[c.site] ?? 0) + 1;
  let autostart = true;
  // ?update=ready is an update installed and waiting for the window to close.
  const updateReady = new URLSearchParams(location.search).get("update") === "ready" ? "1.0.1" : null;
  // Like the app, the latest update check's result is kept and shown on every refresh.
  let updateStatus = "Tab Guard 1.0.0 is the latest version (checked 09:15)";
  const handlers = {
    get_view: () => ({ config, events, version: "1.0.0",
      limit_targets: (several ? [first, second] : [first])
        .map(({ key, name }) => ({ key, name, running: true, own: key in config.browser_limits })),
      update_status: updateStatus, update_ready: updateReady, spared: [48984], log_path: "~/Library/Logs/Tab Guard.log",
      site_closes: siteCloses, closes_rev: 1, closes_path: "~/Library/Application Support/local.tabguard/closes.jsonl",
      snapshot: mode === "driven"
        ? { browser_running: false, left_alone: 1, total_mb: 0, tab_count: 0, flagged: 0, over: 0, rows: [], browsers: [], cooldown_secs: 0, total_hold: null, checked_at: now() }
        : { browser_running: true, left_alone: 0, total_mb: 8944, tab_count: 24, flagged: 1, over: 1, rows, cooldown_secs: 0, checked_at: now(),
        browsers: several
          ? [{ ...first, total_mb: 7854, tab_count: 22, sites: sites(first) }, { ...second, total_mb: 1090, tab_count: 2, sites: sites(second) }]
          : [{ ...first, total_mb: 8944, tab_count: 24, sites: sites(first) }],
        total_hold: config.mode === "watch" ? null
          : "Whole-browser limit paused until 08:31: closing a 0.9 GB tab process didn't lower Firefox's total (8.7 GB before, 9.7 GB now)" } }),
    get_closes: () => ({ records: closes, total: closes.length }),
    save_config: (a) => { config = a.config; },
    get_autostart: () => autostart,
    set_autostart: (a) => (autostart = a.enabled),
    close_tab: () => {},
    set_spared: () => {},
    open_link: () => {},
    check_for_updates: () => (updateStatus = "Tab Guard 1.0.0 is the latest version (checked 09:16)"),
    fit_window: () => {},
    open_about_config: () => "Asked Firefox to open about:config. If no tab appeared, type about:config in its address bar.",
    copy_site_setting: () => "Copied fission.processSiteNames. Paste it into about:config's search box.",
    open_about_processes: () =>
      "Asked Firefox to open about:processes. If no tab appeared, press ⌘L, then ⌘V and Return: the address is on your clipboard.",
  };
  window.__calls = [];
  window.__TAURI__ = { core: { invoke: async (cmd, args) => {
    window.__calls.push([cmd, args ?? null]);
    return handlers[cmd]?.(args);
  } } };
})();`;

createServer(async (req, res) => {
  const path = normalize(decodeURIComponent(new URL(req.url, "http://x").pathname)).replace(/^\/+/, "") || "index.html";
  try {
    let body = await readFile(join(root, path));
    if (path === "index.html") body = body.toString().replace("<script", `<script>${mock}</script><script`);
    res.writeHead(200, { "content-type": types[extname(path)] ?? "application/octet-stream" }).end(body);
  } catch {
    res.writeHead(404).end("not found");
  }
}).listen(port, () => console.log(`UI preview at http://localhost:${port}`));
