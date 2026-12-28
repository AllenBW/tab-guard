//! Tab Guard: a menu-bar app that watches browsers' tab processes (Firefox
//! and Chrome, and the browsers built on them) and closes the ones that grow
//! past your limits.

mod closes;
mod config;
mod engine;
mod guard;
mod sampler;

use config::Config;
use engine::gb;
use guard::{local_time, next_morning, pause_end_text, unix_now, ClosesView, Guard, Snapshot, View};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Manager, RunEvent, State, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

struct Shared {
    guard: Mutex<Guard>,
    wake: Mutex<Sender<()>>,
    /// Tracked here so the monitor never has to ask the window (a main-thread call).
    window_open: AtomicBool,
    /// When the window was last in view: its page asks for `get_view` every
    /// 2 seconds, but only while macOS says some of it can be seen.
    window_seen: Mutex<Instant>,
    /// The version installed and waiting for a restart, if there is one.
    update_ready: Mutex<Option<String>>,
    /// The latest update check, in words, for the settings tab.
    update_status: Mutex<String>,
}

impl Shared {
    fn wake(&self) {
        let _ = self.wake.lock().unwrap().send(());
    }

    fn window_seen_now(&self) {
        *self.window_seen.lock().unwrap() = Instant::now();
    }

    /// Whether a restart would take the window away from someone using it,
    /// when the Mac has gone `idle` this long without keyboard, mouse or trackpad input.
    /// A window left on another desktop, minimized or covered for
    /// `OUT_OF_SIGHT` doesn't count: one once held an update back for days.
    /// Nor does one in view on a Mac nobody has touched for `NOBODY_HERE`.
    fn window_in_use(&self, idle: Duration) -> bool {
        self.window_open.load(Ordering::Relaxed)
            && self.window_seen.lock().unwrap().elapsed() < OUT_OF_SIGHT
            && idle < NOBODY_HERE
    }

    /// Return when it's time to restart into an installed update: in a moment
    /// when the user asked, otherwise once the window isn't in use.
    fn wait_to_restart(&self, by_user: bool, idle: impl Fn() -> Duration, mut sleep: impl FnMut(Duration)) {
        sleep(Duration::from_secs(2));
        while !by_user && self.window_in_use(idle()) {
            sleep(Duration::from_secs(10));
        }
    }

    fn update_ready(&self) -> Option<String> {
        self.update_ready.lock().unwrap().clone()
    }

    /// Whether the 6-hourly check should run. Not once an update is installed
    /// and waiting: this process would only install the same one again.
    fn check_due(&self) -> bool {
        self.update_ready().is_none() && self.guard.lock().unwrap().config.auto_update
    }

    /// Record that `version` is installed, and say when it starts.
    fn installed(&self, current: &str, version: String, by_user: bool) -> String {
        // The user can ask while it's already installed and waiting.
        if self.update_ready().is_none() {
            self.guard.lock().unwrap().push_event("info", format!("Updated from {current} to {version}"));
        }
        let when = if by_user { "Restarting…" } else { "It starts when you close this window, or by itself once you're not using it." };
        let text = format!("Installed Tab Guard {version}. {when}");
        set_update_status(self, text.clone());
        // The notice in the window is about waiting, which the user's own check doesn't.
        *self.update_ready.lock().unwrap() = (!by_user).then_some(version);
        text
    }

    /// What the window shows. Its page asks only while it's in view.
    fn window_view(&self, version: String) -> WindowView {
        self.window_seen_now();
        let view = self.guard.lock().unwrap().view();
        let update_status = self.update_status.lock().unwrap().clone();
        WindowView { view, version, update_status, update_ready: self.update_ready() }
    }
}

/// How long an open window has to be out of view before an installed update
/// stops waiting for it to be closed.
const OUT_OF_SIGHT: Duration = Duration::from_secs(5 * 60);

/// How long without keyboard, mouse or trackpad input before a window in view stops
/// holding an installed update back too, for a Mac whose display stays on.
const NOBODY_HERE: Duration = Duration::from_secs(10 * 60);

/// How long since the keyboard, mouse or trackpad was last used. Only the
/// time, never what was typed, so macOS asks for no permission.
fn idle_time() -> Duration {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }
    const HID_SYSTEM_STATE: i32 = 1;
    const ANY_INPUT: u32 = !0;
    let secs = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, ANY_INPUT) };
    // Anything that isn't a length of time counts as just used.
    Duration::try_from_secs_f64(secs).unwrap_or_default()
}

/// Ask a tab process to quit, then force it if it's still there. The
/// browser shows the tab as crashed, with a button to reload it.
fn close_process(pid: u32) {
    let start = sampler::proc_start(pid);
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        // Only the same process: the pid could have gone to something else.
        if sampler::proc_start(pid).is_some_and(|s| Some(s) == start) {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
    });
}

fn notify(text: &str) {
    let script = format!(
        "display notification \"{}\" with title \"Tab Guard\"",
        text.replace('\\', "").replace('"', "'")
    );
    let _ = std::process::Command::new("osascript").args(["-e", &script]).spawn();
}

// ---------------------------------------------------------------- tray menu

/// What the menu-bar shield's color says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayState {
    /// Tab Guard is paused: the shield is struck through.
    Off,
    /// Watch only, nothing to look at: the plain menu-bar icon.
    Watching,
    /// A closing mode, everything within limits: green.
    Guarding,
    /// Worth a look: tabs past the warning level, a tab Watch only would
    /// close, or the whole-browser limit paused: orange.
    Attention,
    /// Closing a tab that's over a limit: red.
    Closing,
}

impl TrayState {
    /// The shield's color, or None for the plain icon that follows the menu bar's.
    fn color(self) -> Option<[u8; 3]> {
        match self {
            TrayState::Off | TrayState::Watching => None,
            TrayState::Guarding => Some([48, 209, 88]),
            TrayState::Attention => Some([255, 159, 10]),
            TrayState::Closing => Some([255, 69, 58]),
        }
    }

    /// The same, as a dot in front of the menu's status line.
    fn dot(self) -> &'static str {
        match self {
            TrayState::Off => "⏸",
            TrayState::Watching => "⚪️",
            TrayState::Guarding => "🟢",
            TrayState::Attention => "🟠",
            TrayState::Closing => "🔴",
        }
    }
}

fn tray_state(cfg: &Config, snap: &Snapshot) -> TrayState {
    let closes = cfg.mode.closes();
    if !cfg.enabled {
        TrayState::Off
    } else if snap.over > 0 && closes {
        TrayState::Closing
    } else if snap.over > 0 || snap.flagged > 0 || (closes && snap.total_hold.is_some()) {
        TrayState::Attention
    } else if closes {
        TrayState::Guarding
    } else {
        TrayState::Watching
    }
}

/// The menu-bar icon with a slash through it, for paused. The slash has a
/// clear gap on each side so it reads at menu-bar size.
fn slashed(base: &Image<'_>) -> Image<'static> {
    let (w, h) = (base.width() as f64, base.height() as f64);
    // The shield sits in a square as wide as the icon, halfway down it.
    let top = (h - w) / 2.0;
    // From the top left to the bottom right, a little inside the square's edges.
    let (x0, y0, x1, y1) = (0.18 * w, top + 0.12 * w, 0.82 * w, top + 0.88 * w);
    let (dx, dy) = (x1 - x0, y1 - y0);
    let len = (dx * dx + dy * dy).sqrt();
    let (line, gap) = (0.045 * w, 0.09 * w);
    let mut rgba = base.rgba().to_vec();
    for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = ((i as f64 % w) + 0.5, (i as f64 / w).floor() + 0.5);
        let t = (((x - x0) * dx + (y - y0) * dy) / (len * len)).clamp(0.0, 1.0);
        let d = ((x - x0 - t * dx).powi(2) + (y - y0 - t * dy).powi(2)).sqrt();
        if d <= line {
            px.copy_from_slice(&[0, 0, 0, 255]);
        } else if d <= gap {
            px[3] = 0;
        }
    }
    Image::new_owned(rgba, base.width(), base.height())
}

/// The menu-bar icon (black plus transparency) in one color.
fn tinted(base: &Image<'_>, [r, g, b]: [u8; 3]) -> Image<'static> {
    let mut rgba = base.rgba().to_vec();
    for px in rgba.as_chunks_mut::<4>().0 {
        px[..3].copy_from_slice(&[r, g, b]);
    }
    Image::new_owned(rgba, base.width(), base.height())
}

#[derive(Clone)]
struct TrayItems {
    tray: TrayIcon,
    menu: Menu<tauri::Wry>,
    /// The plain icon, to tint or strike through for each state.
    icon: Image<'static>,
    status: MenuItem<tauri::Wry>,
    sizes: MenuItem<tauri::Wry>,
    /// Pause › while on, Resume Tab Guard while paused: one is in the menu.
    pause: Submenu<tauri::Wry>,
    resume: MenuItem<tauri::Wry>,
    showing_resume: Arc<AtomicBool>,
}

/// Where Pause › or Resume Tab Guard sits: after the two status lines and a separator.
const PAUSE_POSITION: usize = 3;

/// "Paused 42m" or "Paused 1h 5m" in the menu bar while a timed pause
/// runs: the time left, rounded up to the minute.
fn pause_countdown(until: u64, now_unix: u64) -> String {
    let mins = until.saturating_sub(now_unix).div_ceil(60);
    match (mins / 60, mins % 60) {
        (0, m) => format!("Paused {m}m"),
        (h, 0) => format!("Paused {h}h"),
        (h, m) => format!("Paused {h}h {m}m"),
    }
}

/// "1 tab process", "3 tab processes".
fn tab_processes(n: usize) -> String {
    format!("{n} tab process{}", if n == 1 { "" } else { "es" })
}

/// The menu-bar title, the menu's status line, and the line of sizes.
type TrayText = (Option<String>, String, String);

fn tray_text(cfg: &Config, snap: &Snapshot, now_unix: u64) -> TrayText {
    if !cfg.enabled {
        let (title, status) = match cfg.paused_until {
            Some(until) => (pause_countdown(until, now_unix), format!("Paused until {}", pause_end_text(until, now_unix))),
            None => ("Paused".to_string(), "Paused until you turn it back on".to_string()),
        };
        let sizes = if snap.browser_running { sizes_line(snap) } else { no_browser(snap).0.to_string() };
        return (Some(title), status, sizes);
    }
    if !snap.browser_running {
        let (status, why) = no_browser(snap);
        let detail = why.unwrap_or_else(|| format!("Mode: {}", cfg.mode.label()));
        return (None, status.into(), detail);
    }
    let detail = match (snap.over, snap.flagged) {
        // "Whole-browser limit paused until 08:31", without the why.
        (0, 0) if snap.total_hold.is_some() => {
            let hold = snap.total_hold.as_deref().unwrap_or_default();
            hold.split_once(": ").map_or(hold, |(short, _)| short).to_string()
        }
        (0, 0) => "Everything's within your limits".to_string(),
        (0, n) => format!("{} past the warning level", tab_processes(n)),
        (o, _) if !cfg.mode.closes() => format!("Watch only: {} would be closed", tab_processes(o)),
        (o, _) => format!("{} over a limit, closing one at a time", tab_processes(o)),
    };
    let mark = if snap.over > 0 { "⚠︎ " } else { "" };
    let title = format!("{mark}{:.1}G", snap.total_mb as f64 / 1024.0);
    (Some(title), detail, sizes_line(snap))
}

/// What the menu says when no browser is listed, and why if one is running
/// all the same: a browser started with an automation flag is left alone
/// (see `sampler::group`), and "No browser is running" would be untrue.
fn no_browser(snap: &Snapshot) -> (&'static str, Option<String>) {
    match snap.left_alone {
        0 => ("No browser is running", None),
        1 => ("No browser to guard", Some("1 browser left alone: started with an automation flag".into())),
        n => ("No browser to guard", Some(format!("{n} browsers left alone: started with an automation flag"))),
    }
}

fn sizes_line(snap: &Snapshot) -> String {
    // "Firefox: 9.2 GB", or "Firefox 7.1 GB · Google Chrome 2.3 GB".
    let sizes = match snap.browsers.as_slice() {
        [one] => format!("{}: {}", one.name, gb(snap.total_mb)),
        [] => format!("Browsers: {}", gb(snap.total_mb)),
        _ => snap.browsers.iter().map(|b| format!("{} {}", b.name, gb(b.total_mb))).collect::<Vec<_>>().join(" · "),
    };
    format!("{sizes} · {} tab processes", snap.tab_count)
}

impl TrayItems {
    fn refresh(&self, cfg: &Config, snap: &Snapshot) {
        let (title, status, sizes) = tray_text(cfg, snap, unix_now());
        let state = tray_state(cfg, snap);
        let _ = match (state, state.color()) {
            (TrayState::Off, _) => self.tray.set_icon(Some(slashed(&self.icon))),
            (_, Some(color)) => self.tray.set_icon(Some(tinted(&self.icon, color))),
            (_, None) => self.tray.set_icon(Some(self.icon.clone())),
        };
        // Set after the icon: a plain one follows the menu bar's light or dark.
        let _ = self.tray.set_icon_as_template(state.color().is_none());
        let _ = self.status.set_text(format!("{} {status}", state.dot()));
        let _ = self.sizes.set_text(sizes);
        let _ = self.tray.set_title(title);

        let paused = !cfg.enabled;
        if self.showing_resume.swap(paused, Ordering::Relaxed) != paused {
            if paused {
                let _ = self.menu.remove(&self.pause);
                let _ = self.menu.insert(&self.resume, PAUSE_POSITION);
            } else {
                let _ = self.menu.remove(&self.resume);
                let _ = self.menu.insert(&self.pause, PAUSE_POSITION);
            }
        }
    }
}

/// The menu: what's happening, Pause › (or Resume), Open, Quit. Modes,
/// limits and About live in the window.
fn build_tray(app: &AppHandle, cfg: &Config) -> tauri::Result<TrayItems> {
    let status = MenuItem::with_id(app, "status", "Checking your browsers…", false, None::<&str>)?;
    let sizes = MenuItem::with_id(app, "sizes", "", false, None::<&str>)?;
    let pause = Submenu::with_items(
        app,
        "Pause",
        true,
        &[
            &MenuItem::with_id(app, "pause:hour", "For 1 hour", true, None::<&str>)?,
            &MenuItem::with_id(app, "pause:tomorrow", "Until 6 in the morning", true, None::<&str>)?,
            &MenuItem::with_id(app, "pause:off", "Until I turn it back on", true, None::<&str>)?,
        ],
    )?;
    let resume = MenuItem::with_id(app, "resume", "Resume Tab Guard", true, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open Tab Guard…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Tab Guard", true, None::<&str>)?;
    let sep = || PredefinedMenuItem::separator(app);
    let menu = Menu::with_items(app, &[&status, &sizes, &sep()?, &pause, &open, &sep()?, &quit])?;

    let icon = Image::from_bytes(include_bytes!("../icons/tray.png"))?.to_owned();
    let tray = TrayIconBuilder::with_id("tab-guard")
        .icon(icon.clone())
        .icon_as_template(true)
        .tooltip("Tab Guard")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| {
            let shared = app.state::<Arc<Shared>>();
            let id = event.id.as_ref();
            let pause_until = |until: Option<u64>| {
                move |c: &mut Config| {
                    c.enabled = false;
                    c.paused_until = until;
                }
            };
            match id {
                "open" => show_window(app),
                "quit" => app.exit(0),
                "pause:hour" => update_config(app, &shared, pause_until(Some(unix_now() + 3600))),
                "pause:tomorrow" => update_config(app, &shared, pause_until(Some(next_morning(unix_now())))),
                "pause:off" => update_config(app, &shared, pause_until(None)),
                "resume" => update_config(app, &shared, |c| c.enabled = true),
                _ => {}
            }
        })
        .build(app)?;

    let showing_resume = Arc::new(AtomicBool::new(false));
    let items = TrayItems { tray, menu, icon, status, sizes, pause, resume, showing_resume };
    items.refresh(cfg, &Snapshot::default());
    Ok(items)
}

const MIN_HEIGHT: f64 = 480.0;

/// Open the window, creating it if needed. It's destroyed again when
/// closed, so its web view isn't holding memory while Tab Guard sits in the
/// menu bar.
fn show_window(app: &AppHandle) {
    let shared = app.state::<Arc<Shared>>();
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    } else {
        let built = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
            .title("Tab Guard")
            .inner_size(980.0, 680.0)
            .min_inner_size(720.0, MIN_HEIGHT)
            .focused(true)
            .build();
        match built {
            Ok(w) => {
                let shared2 = shared.inner().clone();
                w.on_window_event(move |e| {
                    if let WindowEvent::Destroyed = e {
                        shared2.window_open.store(false, Ordering::Relaxed);
                    }
                });
            }
            Err(e) => {
                shared.guard.lock().unwrap().push_event("info", format!("Couldn't open the window: {e}"));
                return;
            }
        }
    }
    shared.window_seen_now();
    shared.window_open.store(true, Ordering::Relaxed);
    shared.wake();
}

fn update_config(app: &AppHandle, shared: &Shared, change: impl FnOnce(&mut Config)) {
    let (cfg, snap) = {
        let mut g = shared.guard.lock().unwrap();
        let mut cfg = g.config.clone();
        change(&mut cfg);
        g.apply_config(cfg);
        (g.config.clone(), g.snapshot.clone())
    };
    // Outside the lock: see the note in `monitor`.
    if let Some(items) = app.try_state::<TrayItems>() {
        items.refresh(&cfg, &snap);
    }
    shared.wake();
}

// ---------------------------------------------------------------- monitor loop

fn monitor(app: AppHandle, shared: Arc<Shared>, wake: Receiver<()>) {
    let mut sampler = sampler::Sampler::new();
    // CPU use is measured between two samples, so prime it before judging
    // which tabs are idle.
    sampler.sample();
    std::thread::sleep(Duration::from_secs(1));
    // What the menu bar shows: its text, and the shield's state.
    let mut last_tray: Option<(TrayText, TrayState)> = None;
    loop {
        let (procs, browsers, left_alone) = sampler.sample();
        let (cfg, snap, closed) = {
            let mut g = shared.guard.lock().unwrap();
            g.left_alone = left_alone;
            g.resume_if_due(unix_now());
            let closed = g.pass(&procs, &browsers, Instant::now(), &mut close_process);
            (g.config.clone(), g.snapshot.clone(), closed)
        };
        if let (Some(c), true) = (&closed, cfg.notify_on_close) {
            notify(&close_notice(c));
        }

        // Tray calls block until the main thread runs them, and the main
        // thread takes `guard` to answer the window's commands. Making them
        // while holding `guard` deadlocks the app, so they come after. Skip
        // them entirely when nothing visible changed.
        let text = (tray_text(&cfg, &snap, unix_now()), tray_state(&cfg, &snap));
        if last_tray.as_ref() != Some(&text) {
            if let Some(items) = app.try_state::<TrayItems>() {
                items.refresh(&cfg, &snap);
            }
            last_tray = Some(text);
        }

        let open = shared.window_open.load(Ordering::Relaxed);
        let interval = Duration::from_secs(if open { 3 } else { cfg.interval_secs });
        // Sleep until the next check, or until something wakes us early.
        let _ = wake.recv_timeout(interval);
        while wake.try_recv().is_ok() {}
    }
}

/// What the notification says about a close.
fn close_notice(c: &guard::Closed) -> String {
    let site = c.site.as_ref().map(|s| format!(" ({s})")).unwrap_or_default();
    format!(
        "Closed a {} tab process{site} using {}. Its tabs show as crashed, with a button to reload them.",
        c.browser,
        gb(c.mem_mb)
    )
}

// ---------------------------------------------------------------- commands

/// What the window shows: the guard's state plus app-level details.
#[derive(serde::Serialize)]
struct WindowView {
    #[serde(flatten)]
    view: View,
    version: String,
    update_status: String,
    /// The version that starts once this window is out of the way.
    update_ready: Option<String>,
}

#[tauri::command]
fn get_view(app: AppHandle, shared: State<'_, Arc<Shared>>) -> WindowView {
    shared.window_view(app.package_info().version.to_string())
}

/// The newest closes on record, for the window's "Closed tabs" view. Asked
/// for only when that view is showing and `closes_rev` has moved.
#[tauri::command]
fn get_closes(shared: State<'_, Arc<Shared>>) -> ClosesView {
    shared.guard.lock().unwrap().closes(CLOSES_SHOWN)
}

/// How many closes the window adds up.
const CLOSES_SHOWN: usize = 500;

#[tauri::command]
fn save_config(app: AppHandle, shared: State<'_, Arc<Shared>>, config: Config) {
    update_config(&app, &shared, |c| *c = config);
}

#[tauri::command]
fn close_tab(shared: State<'_, Arc<Shared>>, pid: u32) -> Result<(), String> {
    shared.guard.lock().unwrap().close_by_user(pid, &mut close_process)?;
    shared.wake();
    Ok(())
}

#[tauri::command]
fn set_spared(shared: State<'_, Arc<Shared>>, pid: u32, spared: bool) {
    shared.guard.lock().unwrap().set_spared(pid, spared);
    shared.wake();
}

#[tauri::command]
fn get_autostart(app: AppHandle) -> bool {
    app.autolaunch().is_enabled().unwrap_or(false)
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let m = app.autolaunch();
    if enabled { m.enable() } else { m.disable() }.map_err(|e| e.to_string())?;
    Ok(m.is_enabled().unwrap_or(false))
}

/// Run a command, giving up after `limit`.
fn run_with_timeout(cmd: &mut std::process::Command, limit: Duration) -> bool {
    let Ok(mut child) = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() else {
        return false;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// The only pages the window can open, in the default browser.
const LINKS: [(&str, &str); 6] = [
    ("project", "https://allenbw.github.io/tab-guard/"),
    ("source", "https://github.com/AllenBW/tab-guard"),
    ("changelog", "https://github.com/AllenBW/tab-guard/blob/main/CHANGELOG.md"),
    ("privacy", "https://github.com/AllenBW/tab-guard/blob/main/PRIVACY.md"),
    ("issues", "https://github.com/AllenBW/tab-guard/issues"),
    ("walk", "https://allenmanzanowight.com/walk/?ref=tab-guard-app"),
];

fn link_url(name: &str) -> Option<&'static str> {
    LINKS.iter().find(|(n, _)| *n == name).map(|(_, url)| *url)
}

#[tauri::command]
fn open_link(name: String) -> Result<(), String> {
    let url = link_url(&name).ok_or("Unknown link")?;
    std::process::Command::new("open").arg(url).spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// Where a browser shows which site is in which process: about:processes in
/// Firefox-family browsers, chrome://process-internals in Chrome-family ones.
/// `browser` says which browser (by its app, so two profiles of the same app
/// can't be told apart). Async so the wait runs off the main thread.
#[tauri::command]
async fn open_about_processes(browser: Option<u32>, shared: State<'_, Arc<Shared>>) -> Result<String, String> {
    let (app, name, family) = {
        let g = shared.guard.lock().unwrap();
        let b = g.snapshot.browsers.iter().find(|b| Some(b.id) == browser).or(g.snapshot.browsers.first());
        let b = b.ok_or("No browser is running")?;
        (b.app.clone(), b.name.clone(), b.family)
    };
    match family {
        sampler::Family::Gecko => Ok(open_gecko_processes_page(&app, &name)),
        sampler::Family::Chromium => {
            // Chrome-family browsers open their own pages when handed the
            // address, unlike Firefox (whose about: scheme `open` doesn't know).
            let opened = run_with_timeout(
                std::process::Command::new("open").args(["-a", &app, PROCESS_INTERNALS]),
                Duration::from_secs(5),
            );
            Ok(if opened {
                format!("Opened {name}'s process page. Under Frame Trees, each tab is listed with its site and process ID.")
            } else {
                task_manager_hint(&name)
            })
        }
    }
}

/// The Chrome page that lists each tab's frames with their site and process.
const PROCESS_INTERNALS: &str = "chrome://process-internals/#web-contents";

/// If the process page can't be opened: where to find the Task Manager in a
/// Chrome-family browser. Chrome keeps
/// it under Window; the others move it around, so they get a general hint.
fn task_manager_hint(name: &str) -> String {
    if name.starts_with("Google Chrome") || name.starts_with("Chromium") {
        format!("In {name}, choose Window › Task Manager. It lists each tab with its process ID.")
    } else {
        format!("Open {name}'s Task Manager (in Chrome it's Window › Task Manager). It lists each tab with its process ID.")
    }
}

/// The about:config setting that makes a Firefox-family browser name each
/// tab process after its site (see `sampler::gecko_content`).
const SITE_NAMES_SETTING: &str = "fission.processSiteNames";

/// Put some text on the clipboard.
fn copy(text: &str) -> bool {
    use std::io::Write as _;
    let mut pbcopy = std::process::Command::new("pbcopy");
    pbcopy.stdin(std::process::Stdio::piped());
    let Ok(mut child) = pbcopy.spawn() else { return false };
    let wrote = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    child.wait().is_ok_and(|s| s.success()) && wrote
}

/// Open about:config in a Firefox-family browser, for turning on site
/// names. `browser` says which one, as for `open_about_processes`.
#[tauri::command]
async fn open_about_config(browser: Option<u32>, shared: State<'_, Arc<Shared>>) -> Result<String, String> {
    let (app, name) = {
        let g = shared.guard.lock().unwrap();
        let gecko = |b: &&guard::BrowserSummary| b.family == sampler::Family::Gecko;
        let mut all = g.snapshot.browsers.iter().filter(gecko);
        let b = all.clone().find(|b| Some(b.id) == browser).or(all.next());
        let b = b.ok_or("No Firefox-family browser is running")?;
        (b.app.clone(), b.name.clone())
    };
    Ok(if ask_gecko_to_open(&app, "about:config") {
        format!("Asked {name} to open about:config. If no tab appeared, type about:config in its address bar.")
    } else {
        format!("{name} didn't accept the request. Type about:config in its address bar.")
    })
}

/// Copy the site-names setting's name, to paste into about:config's search box.
#[tauri::command]
fn copy_site_setting() -> Result<String, String> {
    if copy(SITE_NAMES_SETTING) {
        Ok(format!("Copied {SITE_NAMES_SETTING}. Paste it into about:config's search box."))
    } else {
        Err(format!("Couldn't copy it. The setting is {SITE_NAMES_SETTING}."))
    }
}

/// Ask a Firefox-family browser over Apple Events to open one of its about:
/// pages (`open` doesn't know the about: scheme). False if it didn't accept.
fn ask_gecko_to_open(app: &str, page: &str) -> bool {
    let tell = format!("tell application \"{}\"", app.replace(['\\', '"'], ""));
    let open = format!("open location \"{}\"", page.replace(['\\', '"'], ""));
    run_with_timeout(
        std::process::Command::new("osascript").args([
            "-e",
            "with timeout of 5 seconds",
            "-e",
            &tell,
            "-e",
            "activate",
            "-e",
            &open,
            "-e",
            "end tell",
            "-e",
            "end timeout",
        ]),
        Duration::from_secs(7),
    )
}

/// Ask a Firefox-family browser to open about:processes, with the address
/// on the clipboard as a fallback.
fn open_gecko_processes_page(app: &str, name: &str) -> String {
    let asked = ask_gecko_to_open(app, "about:processes");
    if asked {
        format!("Asked {name} to open about:processes. If no tab appeared, type about:processes in its address bar.")
    } else {
        // Only now is the clipboard worth taking over.
        copy("about:processes");
        let _ = run_with_timeout(std::process::Command::new("open").args(["-a", app]), Duration::from_secs(5));
        format!(
            "{name} didn't accept the request. If you declined to let Tab Guard control it, allow it in System Settings › \
             Privacy & Security › Automation. Or, in {name}, press ⌘L, then ⌘V and Return: the address is on your clipboard."
        )
    }
}

// ---------------------------------------------------------------- updates

/// Check for a newer release and install it. Returns the new version, if any.
async fn install_update(app: &AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = app.updater().map_err(|e| e.to_string())?;
    let Some(update) = found_update(updater.check().await)? else { return Ok(None) };
    let version = update.version.clone();
    update.download_and_install(|_, _| {}, || {}).await.map_err(|e| e.to_string())?;
    Ok(Some(version))
}

/// What a check's result means: an update to install, nothing newer, or an
/// error to show. No release manifest on GitHub (nothing published yet)
/// means there's nothing newer.
fn found_update<T>(checked: Result<Option<T>, tauri_plugin_updater::Error>) -> Result<Option<T>, String> {
    match checked {
        Ok(found) => Ok(found),
        Err(tauri_plugin_updater::Error::ReleaseNotFound) => Ok(None),
        Err(e) => Err(update_error(&e)),
    }
}

/// Words for a failed check. Network trouble is the usual cause, and the
/// updater's own messages are written for developers.
fn update_error(e: &tauri_plugin_updater::Error) -> String {
    use tauri_plugin_updater::Error::*;
    match e {
        Reqwest(_) | Network(_) => "Couldn't reach GitHub to check for updates.".into(),
        e => format!("The update check failed ({e})."),
    }
}

fn set_update_status(shared: &Shared, text: String) {
    *shared.update_status.lock().unwrap() = text;
}

/// Run one check and report it. After an install, restart into the new
/// version: right away when the user asked, otherwise once the window is
/// closed or not in use, so it doesn't vanish under them.
async fn check_for_updates_now(app: &AppHandle, shared: &Arc<Shared>, by_user: bool) -> Result<String, String> {
    let current = app.package_info().version.to_string();
    let at = || local_time(unix_now())[11..16].to_string();
    // One already installed and waiting isn't downloaded again.
    let waiting = shared.update_ready();
    let found = if waiting.is_some() { Ok(waiting) } else { install_update(app).await };
    match found {
        Ok(None) => {
            let text = format!("Tab Guard {current} is the latest version (checked {})", at());
            set_update_status(shared, text.clone());
            Ok(text)
        }
        Ok(Some(version)) => {
            let text = shared.installed(&current, version, by_user);
            let (app, shared) = (app.clone(), shared.clone());
            std::thread::spawn(move || {
                shared.wait_to_restart(by_user, idle_time, std::thread::sleep);
                app.restart();
            });
            Ok(text)
        }
        Err(e) => {
            let again = shared.guard.lock().unwrap().config.auto_update;
            let text = if again { format!("{e} Tab Guard tries again in 6 hours.") } else { e };
            set_update_status(shared, text.clone());
            Err(text)
        }
    }
}

/// A minute after launch, then every 6 hours, while automatic updates are on.
fn update_loop(app: AppHandle, shared: Arc<Shared>) {
    std::thread::sleep(Duration::from_secs(60));
    loop {
        if shared.check_due() {
            let _ = tauri::async_runtime::block_on(check_for_updates_now(&app, &shared, false));
        }
        std::thread::sleep(Duration::from_secs(6 * 3600));
    }
}

/// Make the window tall enough for `height` points of content, up to the
/// height of the screen, and keep it on screen. The page measures Settings
/// and About and calls this once when it loads.
#[tauri::command]
fn fit_window(window: tauri::WebviewWindow, height: f64) {
    let Ok(Some(monitor)) = window.current_monitor() else { return };
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let (top, avail) = (area.position.y as f64 / scale, area.size.height as f64 / scale);
    let Ok(size) = window.inner_size() else { return };
    let Ok(outer) = window.outer_size() else { return };
    let title_bar = (outer.height as f64 - size.height as f64) / scale;
    let height = fit_height(height, avail - title_bar);
    let _ = window.set_size(tauri::LogicalSize::new(size.width as f64 / scale, height));
    if let Ok(pos) = window.outer_position() {
        let y = pos.y as f64 / scale;
        if y + title_bar + height > top + avail {
            let x = pos.x as f64 / scale;
            let _ = window.set_position(tauri::LogicalPosition::new(x, top.max(top + avail - title_bar - height)));
        }
    }
}

/// The window's content height: what the page needs, no taller than the
/// screen allows and no shorter than the minimum.
fn fit_height(wanted: f64, available: f64) -> f64 {
    wanted.ceil().min(available).max(MIN_HEIGHT)
}

#[tauri::command]
async fn check_for_updates(app: AppHandle, shared: State<'_, Arc<Shared>>) -> Result<String, String> {
    check_for_updates_now(&app, shared.inner(), true).await
}

// ---------------------------------------------------------------- app

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, None))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            get_view,
            get_closes,
            save_config,
            close_tab,
            set_spared,
            get_autostart,
            set_autostart,
            open_about_processes,
            open_about_config,
            copy_site_setting,
            open_link,
            check_for_updates,
            fit_window
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let config_dir = app.path().app_config_dir()?;
            let first_run = !Config::path(&config_dir).exists();
            let config = Config::load(&config_dir);
            if first_run {
                let _ = config.save(&config_dir);
                // Start at login unless the user turns it off in settings.
                let _ = app.autolaunch().enable();
            }
            let log_dir = app.path().home_dir()?.join("Library/Logs");
            let _ = std::fs::create_dir_all(&log_dir);

            let mut guard = Guard::new(config.clone(), Some(config_dir), Some(log_dir.join("Tab Guard.log")));
            guard.push_event("info", format!("Started in “{}” mode", config.mode.label()));
            let (tx, rx) = mpsc::channel();
            let shared = Arc::new(Shared {
                guard: Mutex::new(guard),
                wake: Mutex::new(tx),
                window_open: AtomicBool::new(false),
                window_seen: Mutex::new(Instant::now()),
                update_ready: Mutex::new(None),
                update_status: Mutex::new(String::new()),
            });
            app.manage(shared.clone());
            app.manage(build_tray(app.handle(), &config)?);

            // Show the welcome until it's been seen, including on installs
            // from before it existed.
            if first_run || !config.welcomed {
                show_window(app.handle());
            }
            let handle = app.handle().clone();
            let for_updates = shared.clone();
            std::thread::spawn(move || monitor(handle, shared, rx));
            let handle = app.handle().clone();
            std::thread::spawn(move || update_loop(handle, for_updates));
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Tab Guard");

    app.run(|app, event| match event {
        // Closing the last window would normally quit; Tab Guard lives in the
        // menu bar, so only an explicit Quit (which passes an exit code) does.
        RunEvent::ExitRequested { api, code: None, .. } => api.prevent_exit(),
        // Opening Tab Guard again (from Spotlight or Applications) while it's
        // running shows the window.
        RunEvent::Reopen { .. } => show_window(app),
        // Quitting: keep the records of closes still waiting to settle.
        RunEvent::Exit => app.state::<Arc<Shared>>().guard.lock().unwrap().flush_closes(),
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Mode;
    use crate::engine::Row;

    const NOW: u64 = 1_793_178_785;

    fn snap(total_mb: u64, over: usize, flagged: usize) -> Snapshot {
        Snapshot { browser_running: true, total_mb, tab_count: 20, over, flagged, rows: Vec::<Row>::new(), ..Default::default() }
    }

    #[test]
    fn tray_title_shows_total_and_warning() {
        let cfg = Config::default();
        assert_eq!(tray_text(&cfg, &snap(9216, 0, 0), NOW).0.as_deref(), Some("9.0G"));
        assert_eq!(tray_text(&cfg, &snap(9216, 1, 0), NOW).0.as_deref(), Some("⚠︎ 9.0G"));
        let paused = Config { enabled: false, ..Config::default() };
        assert_eq!(tray_text(&paused, &snap(9216, 1, 0), NOW).0.as_deref(), Some("Paused"));
        let for_a_while = Config { paused_until: Some(NOW + 42 * 60), ..paused.clone() };
        assert_eq!(tray_text(&for_a_while, &snap(9216, 1, 0), NOW).0.as_deref(), Some("Paused 42m"));
    }

    #[test]
    fn the_shield_is_colored_by_state() {
        use TrayState::*;
        let watch = Config::default();
        let close = Config { mode: Mode::Close, ..Config::default() };
        let off = Config { enabled: false, ..close.clone() };
        let held = Snapshot { total_hold: Some("paused".into()), ..snap(9216, 0, 0) };
        let cases = [
            (&off, snap(1, 2, 0), Off),
            (&watch, snap(1, 0, 0), Watching),
            (&watch, snap(1, 0, 1), Attention),
            (&watch, snap(1, 1, 0), Attention),
            (&watch, held.clone(), Watching),
            (&close, snap(1, 0, 0), Guarding),
            (&close, snap(1, 0, 2), Attention),
            (&close, held, Attention),
            (&close, snap(1, 1, 0), Closing),
            (&close, Snapshot::default(), Guarding),
        ];
        for (cfg, s, want) in cases {
            assert_eq!(tray_state(cfg, &s), want, "{:?} over {} flagged {}", cfg.mode, s.over, s.flagged);
        }
        assert_eq!(Watching.color(), None, "the plain icon follows the menu bar");
        assert_eq!(Off.color(), None, "paused is the plain shield, struck through");
        assert!([Guarding, Attention, Closing].iter().all(|s| s.color().is_some()));
    }

    #[test]
    fn tinting_keeps_the_shape() {
        let base = Image::new_owned(vec![0, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 128], 3, 1);
        let red = tinted(&base, [255, 69, 58]);
        assert_eq!(red.rgba(), [255, 69, 58, 255, 255, 69, 58, 0, 255, 69, 58, 128]);
        assert_eq!((red.width(), red.height()), (3, 1));
    }

    #[test]
    fn tray_detail_says_whether_it_will_close() {
        let watch = Config::default();
        assert_eq!(tray_text(&watch, &snap(1, 2, 0), NOW).1, "Watch only: 2 tab processes would be closed");
        let close = Config { mode: Mode::Close, ..Config::default() };
        assert_eq!(tray_text(&close, &snap(1, 2, 0), NOW).1, "2 tab processes over a limit, closing one at a time");
        let paused = Config { enabled: false, ..close.clone() };
        assert_eq!(tray_text(&paused, &snap(1, 2, 0), NOW).1, "Paused until you turn it back on");
        assert_eq!(tray_text(&paused, &snap(1, 2, 0), NOW).2, "Browsers: 0.0 GB · 20 tab processes", "sizes still show");
        assert_eq!(tray_text(&close, &snap(1, 0, 3), NOW).1, "3 tab processes past the warning level");
        assert_eq!(tray_text(&close, &snap(1, 0, 0), NOW).1, "Everything's within your limits");
    }

    #[test]
    fn a_timed_pause_says_when_it_ends() {
        // A day ahead, whatever the time zone.
        let until = NOW + 24 * 3600;
        let paused = Config { enabled: false, paused_until: Some(until), ..Config::default() };
        let (title, status, _) = tray_text(&paused, &Snapshot::default(), NOW);
        assert_eq!(status, format!("Paused until tomorrow {}", &local_time(until)[11..16]));
        assert!(title.unwrap().starts_with("Paused "));
    }

    #[test]
    fn the_countdown_rounds_up_to_the_minute() {
        assert_eq!(pause_countdown(NOW + 3600, NOW), "Paused 1h");
        assert_eq!(pause_countdown(NOW + 61, NOW), "Paused 2m");
        assert_eq!(pause_countdown(NOW + 3900, NOW), "Paused 1h 5m");
        assert_eq!(pause_countdown(NOW + 20 * 3600, NOW), "Paused 20h");
        assert_eq!(pause_countdown(NOW, NOW + 5), "Paused 0m", "a pause just ended reads as none left");
    }

    #[test]
    fn the_slash_crosses_the_middle_with_a_gap() {
        let base = Image::new_owned([0u8, 0, 0, 255].repeat(44 * 44), 44, 44);
        let s = slashed(&base);
        let alpha = |x: usize, y: usize| s.rgba()[(y * 44 + x) * 4 + 3];
        assert_eq!(alpha(22, 22), 255, "the slash itself");
        assert_eq!(alpha(24, 20), 0, "the gap beside it");
        assert_eq!(alpha(40, 4), 255, "the shield away from the slash");
    }

    #[test]
    fn the_menu_bar_icon_leaves_room_above_and_below() {
        // Tauri draws the icon 22pt tall whatever its size in pixels, so the
        // shield's own size is set by the clear rows around it.
        let icon = Image::from_bytes(include_bytes!("../icons/tray.png")).unwrap();
        assert_eq!((icon.width(), icon.height()), (36, 44));
        for i in [icon.clone(), slashed(&icon)] {
            let drawn = |y: usize| i.rgba()[y * 36 * 4..(y + 1) * 36 * 4].as_chunks::<4>().0.iter().any(|px| px[3] > 0);
            let rows: Vec<usize> = (0..44).filter(|y| drawn(*y)).collect();
            let (first, last) = (rows[0], rows[rows.len() - 1]);
            assert!(first >= 4 && last < 40, "drawn from row {first} to {last}");
            assert!(last - first >= 28, "drawn from row {first} to {last}");
        }
    }

    #[test]
    fn tray_detail_mentions_a_paused_whole_browser_limit() {
        let close = Config { mode: Mode::Close, ..Config::default() };
        let held = Snapshot {
            total_hold: Some("Whole-browser limit paused until 08:31: closing a 0.9 GB tab didn't help".into()),
            ..snap(9216, 0, 0)
        };
        assert_eq!(tray_text(&close, &held, NOW).1, "Whole-browser limit paused until 08:31");
        // A tab over its own limit still comes first.
        assert_eq!(tray_text(&close, &Snapshot { over: 1, ..held }, NOW).1, "1 tab process over a limit, closing one at a time");
    }

    #[test]
    fn only_listed_links_open() {
        assert_eq!(link_url("walk"), Some("https://allenmanzanowight.com/walk/?ref=tab-guard-app"));
        assert_eq!(link_url("https://evil.example"), None);
        assert!(LINKS.iter().all(|(_, url)| url.starts_with("https://")));
    }

    #[test]
    fn window_fits_content_within_the_screen() {
        assert_eq!(fit_height(812.4, 1100.0), 813.0);
        assert_eq!(fit_height(2400.0, 1100.0), 1100.0, "never taller than the screen");
        assert_eq!(fit_height(300.0, 1100.0), MIN_HEIGHT);
    }

    /// The app's state with its window open and in view.
    fn with_window() -> Shared {
        Shared {
            guard: Mutex::new(Guard::new(Config::default(), None, None)),
            wake: Mutex::new(mpsc::channel().0),
            window_open: AtomicBool::new(true),
            window_seen: Mutex::new(Instant::now()),
            update_ready: Mutex::new(None),
            update_status: Mutex::new(String::new()),
        }
    }

    const IN_USE: Duration = Duration::ZERO;

    /// How long an update waits, in seconds, for up to an hour. `each` runs
    /// after every sleep with the time since the start; sleeping takes no time
    /// but ages the last look at the window.
    fn waited(shared: &Shared, by_user: bool, idle: impl Fn(u64) -> Duration, mut each: impl FnMut(u64)) -> u64 {
        let total = std::cell::Cell::new(0);
        shared.wait_to_restart(by_user, || idle(total.get()), |d| {
            total.set(total.get() + d.as_secs());
            if total.get() > 3600 {
                shared.window_open.store(false, Ordering::Relaxed);
            }
            *shared.window_seen.lock().unwrap() -= d;
            each(total.get());
        });
        total.get()
    }

    #[test]
    fn an_update_doesnt_wait_for_a_forgotten_window() {
        let secs = waited(&with_window(), false, |_| IN_USE, |_| {});
        assert!((300..=310).contains(&secs), "out of sight, restarted after {secs} s");
    }

    #[test]
    fn an_update_waits_while_the_window_is_in_view_and_in_use() {
        let s = with_window();
        // The page asks for the view while it can be seen; that alone keeps the window.
        let secs = waited(&s, false, |_| IN_USE, |_| drop(s.window_view("1.0.0".into())));
        assert!(secs > 3600, "restarted under the user after {secs} s");
        // Closing it ends the wait at the next look.
        let s = with_window();
        let secs = waited(&s, false, |_| IN_USE, |t| {
            s.window_seen_now();
            s.window_open.store(t < 1000, Ordering::Relaxed);
        });
        assert!((1000..=1010).contains(&secs), "closed at 1000 s, restarted after {secs} s");
    }

    #[test]
    fn an_update_doesnt_wait_for_a_window_in_view_on_an_idle_mac() {
        let s = with_window();
        let secs = waited(&s, false, Duration::from_secs, |_| s.window_seen_now());
        assert!((600..=610).contains(&secs), "nobody there, restarted after {secs} s");
    }

    #[test]
    fn an_update_restarts_at_once_with_no_window_or_when_asked() {
        let s = with_window();
        assert_eq!(waited(&s, true, |_| IN_USE, |_| {}), 2, "asked for");
        s.window_open.store(false, Ordering::Relaxed);
        assert_eq!(waited(&s, false, |_| IN_USE, |_| {}), 2, "no window");
    }

    #[test]
    fn a_waiting_update_shows_in_the_window_and_isnt_installed_again() {
        let s = with_window();
        s.guard.lock().unwrap().config.auto_update = true;
        assert!(s.check_due());
        assert_eq!(s.window_view("1.0.0".into()).update_ready, None);

        let text = s.installed("1.0.0", "1.0.1".into(), false);
        assert!(text.contains("when you close this window"), "{text}");
        let view = s.window_view("1.0.0".into());
        assert_eq!((view.update_ready.as_deref(), view.update_status), (Some("1.0.1"), text));
        assert!(!s.check_due(), "it's already installed");

        // Asking for it now restarts: nothing is waiting for the window, and it was installed once.
        let text = s.installed("1.0.0", "1.0.1".into(), true);
        assert!(text.ends_with("Restarting…"), "{text}");
        let view = s.window_view("1.0.0".into());
        assert_eq!((view.update_ready, view.update_status), (None, text));
        assert_eq!(view.view.events.iter().filter(|e| e.text.starts_with("Updated from")).count(), 1);
    }

    #[test]
    fn the_6_hourly_check_can_be_turned_off() {
        let s = with_window();
        s.guard.lock().unwrap().config.auto_update = false;
        assert!(!s.check_due());
    }

    #[test]
    fn no_published_release_means_up_to_date() {
        use tauri_plugin_updater::Error;
        assert_eq!(found_update(Ok(Some(7))), Ok(Some(7)));
        assert_eq!(found_update::<u8>(Ok(None)), Ok(None));
        assert_eq!(found_update::<u8>(Err(Error::ReleaseNotFound)), Ok(None));
        assert_eq!(
            found_update::<u8>(Err(Error::Network("timed out".into()))),
            Err("Couldn't reach GitHub to check for updates.".into())
        );
        // Anything else (a bad signature, say) is reported as it is.
        assert!(found_update::<u8>(Err(Error::UnsupportedOs)).unwrap_err().len() > 5);
    }

    #[test]
    fn network_trouble_reads_plainly() {
        let e = tauri_plugin_updater::Error::Network("timed out".into());
        assert_eq!(update_error(&e), "Couldn't reach GitHub to check for updates.");
    }

    #[test]
    fn tray_sizes_each_firefox_when_several_run() {
        let b = |id, name: &str, total_mb| crate::guard::BrowserSummary {
            id,
            name: name.into(),
            family: sampler::Family::Gecko,
            app: String::new(),
            total_mb,
            tab_count: 0,
            sites: false,
        };
        let mut s = snap(9625, 0, 0);
        s.browsers = vec![b(1, "Firefox", 7270)];
        assert_eq!(tray_text(&Config::default(), &s, NOW).2, "Firefox: 9.4 GB · 20 tab processes");
        s.browsers.push(b(2, "Firefox Nightly", 2355));
        assert_eq!(tray_text(&Config::default(), &s, NOW).2, "Firefox 7.1 GB · Firefox Nightly 2.3 GB · 20 tab processes");
    }

    #[test]
    fn task_manager_hints_are_specific_where_its_known() {
        assert_eq!(
            task_manager_hint("Google Chrome"),
            "In Google Chrome, choose Window › Task Manager. It lists each tab with its process ID."
        );
        assert!(task_manager_hint("Brave Browser").starts_with("Open Brave Browser's Task Manager"));
    }

    #[test]
    fn the_notification_names_the_site_when_its_known() {
        let mut c = guard::Closed { pid: 7, mem_mb: 2150, browser: "Firefox".into(), site: None };
        assert!(close_notice(&c).starts_with("Closed a Firefox tab process using 2.1 GB. "));
        c.site = Some("linkedin.com".into());
        assert!(close_notice(&c).starts_with("Closed a Firefox tab process (linkedin.com) using 2.1 GB. "));
    }

    #[test]
    fn tray_without_a_browser() {
        let none = Snapshot::default();
        let (title, status, _) = tray_text(&Config::default(), &none, NOW);
        assert_eq!(title, None);
        assert_eq!(status, "No browser is running");
    }

    #[test]
    fn the_menu_doesnt_say_no_browser_is_running_when_one_is_left_alone() {
        let watch = Config::default();
        let driven = |n| Snapshot { left_alone: n, ..Snapshot::default() };
        let (title, status, detail) = tray_text(&watch, &driven(1), NOW);
        assert_eq!(title, None);
        assert_eq!(status, "No browser to guard");
        assert_eq!(detail, "1 browser left alone: started with an automation flag");
        assert_eq!(tray_text(&watch, &driven(3), NOW).2, "3 browsers left alone: started with an automation flag");
        // Paused: the pause leads, and the second line still isn't untrue.
        let paused = Config { enabled: false, ..Config::default() };
        let (_, status, detail) = tray_text(&paused, &driven(1), NOW);
        assert_eq!((status.as_str(), detail.as_str()), ("Paused until you turn it back on", "No browser to guard"));
        assert_eq!(tray_text(&paused, &Snapshot::default(), NOW).2, "No browser is running");
        // With none left alone, as before.
        assert_eq!(tray_text(&watch, &Snapshot::default(), NOW).2, "Mode: Watch only");
        // The user's own browser running beside a driven one: the menu is about theirs.
        let both = Snapshot { left_alone: 1, ..snap(9216, 0, 0) };
        assert_eq!(tray_text(&watch, &both, NOW).1, "Everything's within your limits");
    }

    #[test]
    fn timeout_kills_slow_commands() {
        let t = Instant::now();
        assert!(!run_with_timeout(std::process::Command::new("sleep").arg("5"), Duration::from_millis(200)));
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(run_with_timeout(&mut std::process::Command::new("true"), Duration::from_secs(2)));
        assert!(!run_with_timeout(&mut std::process::Command::new("false"), Duration::from_secs(2)));
    }
}
