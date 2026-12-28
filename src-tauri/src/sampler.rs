//! Finds browsers' processes and measures them, straight from the kernel.
//!
//! Each pass lists every pid, but only looks closely at browsers': a pid's
//! path and arguments are read once and cached, and one `proc_pid_rusage`
//! call per browser process gives its memory, CPU time and start time.
//!
//! Two families are supported, both of which run each site in its own
//! process and show a closed one as a crashed tab the user can reload:
//! Firefox and the browsers built on it, and Chrome and the browsers built
//! on Chromium. Several can run at once (or one with a second profile).
//! Each process is tied to the browser that started it, so their limits can
//! be applied separately.

use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Main,
    Tab,
    Gpu,
    Other,
}

/// Which engine a browser is built on. It decides how its processes are
/// told apart and how the user finds out which site is in which.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Family {
    /// Firefox, Zen, LibreWolf, Waterfox, Floorp, Mullvad Browser, Tor Browser.
    Gecko,
    /// Chrome, Edge, Brave, Arc, Vivaldi, Opera, Chromium.
    Chromium,
}

/// Supported browsers, by the start of their app's name. "Firefox" also
/// covers "Firefox Nightly"; "Google Chrome" covers "Google Chrome Beta".
/// Apps built on the same engines that aren't browsers (Thunderbird, or
/// Electron apps like Slack) aren't listed, so they're left alone.
/// Browsers a test tool drives are left alone too: see `AUTOMATION_APPS`
/// and `automation_flag`.
const BROWSERS: [(&str, Family); 14] = [
    ("Firefox", Family::Gecko),
    ("Zen", Family::Gecko),
    ("LibreWolf", Family::Gecko),
    ("Waterfox", Family::Gecko),
    ("Floorp", Family::Gecko),
    ("Mullvad Browser", Family::Gecko),
    ("Tor Browser", Family::Gecko),
    ("Google Chrome", Family::Chromium),
    ("Microsoft Edge", Family::Chromium),
    ("Brave Browser", Family::Chromium),
    ("Arc", Family::Chromium),
    ("Vivaldi", Family::Chromium),
    ("Opera", Family::Chromium),
    ("Chromium", Family::Chromium),
];

/// Apps that are only ever driven by a test tool, though their names start
/// like a supported browser's. Playwright and Puppeteer download "Google
/// Chrome for Testing"; a page in it belongs to a test run, and closing it
/// fails the run with a crashed page and no reason given. (Their other
/// download, chrome-headless-shell, is a bare executable outside any app, so
/// it was never taken for a browser.)
const AUTOMATION_APPS: [&str; 1] = ["Google Chrome for Testing"];

/// What a browser is started with when a test tool or a script drives it,
/// without the leading dashes: Chrome's remote debugging (Playwright,
/// Puppeteer, Selenium), its automation switch, either family's headless
/// mode, and Firefox's Marionette (Selenium, geckodriver).
const AUTOMATION_FLAGS: [&str; 5] =
    ["remote-debugging-pipe", "remote-debugging-port", "enable-automation", "headless", "marionette"];

/// Whether a browser process's arguments say a tool is driving it. Both
/// families take one dash or two, and some flags take a value
/// ("--remote-debugging-port=9222", "--headless=new"). Firefox reads its
/// flags in any letter case ("-HEADLESS", "-Marionette"), so the case is
/// ignored.
pub fn automation_flag(args: &[String]) -> bool {
    args.iter().skip(1).any(|a| {
        let Some(flag) = a.strip_prefix("--").or_else(|| a.strip_prefix('-')) else { return false };
        let name = flag.split_once('=').map_or(flag, |(name, _)| name);
        AUTOMATION_FLAGS.iter().any(|known| name.eq_ignore_ascii_case(known))
    })
}

/// Whether a test tool is driving a browser process: it was started with an
/// automation flag, or the browser process that started it was
/// (`parent_args`; None when its parent isn't a browser's process).
pub fn driven(args: &[String], parent_args: Option<&[String]>) -> bool {
    automation_flag(args) || parent_args.is_some_and(automation_flag)
}

#[derive(Debug, Clone, Serialize)]
pub struct Proc {
    pub pid: u32,
    /// The browser it belongs to: a `Browser::id`.
    pub browser: u32,
    pub kind: Kind,
    /// Physical footprint, the number Activity Monitor shows as "Memory".
    pub mem_mb: u64,
    /// Percent of one CPU core since the previous sample.
    pub cpu: f32,
    /// Seconds since the process started.
    pub age_secs: u64,
    /// Memory growth over the last few minutes, MB per minute.
    pub growth_mb_per_min: f64,
    /// The most it has ever used, which the kernel keeps: a spike between
    /// two checks shows here and nowhere else.
    pub peak_mb: u64,
    /// The site a Firefox tab process holds ("linkedin.com"), when Firefox
    /// is set to say so (see `gecko_content`).
    pub site: Option<String>,
    /// A tab process's memory over the last few minutes, oldest first, as
    /// (seconds ago, MB). Kept for the record of a close, not for the window.
    #[serde(skip)]
    pub trail: Vec<(u64, u64)>,
}

/// One running browser.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Browser {
    /// Its main process's pid.
    pub id: u32,
    /// "Firefox", "Firefox Nightly", "Google Chrome", "Firefox (work)", "Firefox (2)"
    pub name: String,
    pub family: Family,
    /// The app bundle, for bringing it forward or opening about:processes.
    pub app: String,
    /// What its settings are saved under: the app, plus the profile if it
    /// was started with one. Stays the same from one launch to the next.
    pub key: String,
}

/// `Browser::key` for an app and profile.
pub fn browser_key(app: &str, profile: Option<&str>) -> String {
    match profile {
        Some(p) => format!("{app}#{p}"),
        None => app.to_string(),
    }
}

/// The name for a saved `Browser::key`, for copies that aren't running.
pub fn key_name(key: &str) -> String {
    let (app, profile) = key.split_once('#').map_or((key, None), |(a, p)| (a, Some(p)));
    let base = app.rsplit('/').next().unwrap_or(app).trim_end_matches(".app");
    match profile {
        Some(p) => format!("{base} ({p})"),
        None => base.to_string(),
    }
}

#[derive(Debug, Clone)]
pub enum Known {
    NotBrowser,
    /// `start` tells a reused pid apart from the process we classified.
    /// `content` marks a Firefox content process, whose kind comes from
    /// the name it gives macOS; `named` says that name has been seen (see
    /// `name_content`), and `site` is the site that name gave, if it did.
    Browser {
        kind: Kind,
        start: u64,
        parent: u32,
        family: Family,
        app: String,
        profile: Option<String>,
        content: bool,
        named: bool,
        site: Option<String>,
        /// A test tool is driving it (see `automation_flag`): it's measured
        /// like any other, then left out by `group`.
        automated: bool,
    },
}

/// What grouping needs to know about one browser process.
#[derive(Debug, Clone)]
pub struct Member<'a> {
    pub pid: u32,
    pub kind: Kind,
    pub parent: u32,
    pub start: u64,
    pub family: Family,
    pub app: &'a str,
    pub profile: Option<&'a str>,
    /// It, or the browser process that started it, was started with an
    /// automation flag.
    pub automated: bool,
}

pub struct Sampler {
    /// Mach time units to nanoseconds: ns = ticks * numer / denom.
    timebase: (u64, u64),
    known: HashMap<u32, Known>,
    /// pid -> (mach time, CPU ticks) at the previous sample.
    prev_cpu: HashMap<u32, (u64, u64)>,
    /// pid -> recent (time, MB) samples, for the growth rate.
    history: HashMap<u32, VecDeque<(Instant, u64)>>,
    /// App bundle -> the name of its main executable, read once per app.
    main_exe: HashMap<String, String>,
    pid_buf: Vec<libc::pid_t>,
    /// When Firefox content processes' names were last read.
    names_read: Option<Instant>,
}

const HISTORY_WINDOW_SECS: u64 = 300;
/// How long to wait for a new Firefox content process to name itself
/// before treating it as a tab without one.
const NAME_WAIT_SECS: u64 = 30;
/// How often to read the names again: Firefox renames a spare process
/// when it gives it a job.
const NAME_REFRESH: Duration = Duration::from_secs(15);
const MB: u64 = 1024 * 1024;
/// How many points of a tab process's recent memory a `Proc` carries.
const TRAIL_POINTS: usize = 20;

impl Sampler {
    pub fn new() -> Self {
        let mut tb = MachTimebase { numer: 1, denom: 1 };
        unsafe { mach_timebase_info(&mut tb) };
        Sampler {
            timebase: (tb.numer.max(1) as u64, tb.denom.max(1) as u64),
            known: HashMap::new(),
            prev_cpu: HashMap::new(),
            history: HashMap::new(),
            main_exe: HashMap::new(),
            pid_buf: Vec::new(),
            names_read: None,
        }
    }

    fn ticks_to_ns(&self, ticks: u64) -> u64 {
        (ticks as u128 * self.timebase.0 as u128 / self.timebase.1 as u128) as u64
    }

    /// Browsers' processes, biggest first, the browsers they belong to,
    /// oldest first, and how many more browsers are running but left alone
    /// because a test tool is driving them (see `group`).
    pub fn sample(&mut self) -> (Vec<Proc>, Vec<Browser>, usize) {
        list_pids(&mut self.pid_buf);
        let now = Instant::now();
        let now_ticks = unsafe { mach_absolute_time() };
        let alive: HashSet<u32> = self.pid_buf.iter().map(|&p| p as u32).collect();
        // Forget pids that exited, so a reused pid gets looked at afresh.
        self.known.retain(|pid, _| alive.contains(pid));
        self.prev_cpu.retain(|pid, _| alive.contains(pid));
        self.history.retain(|pid, _| alive.contains(pid));

        let mut procs = Vec::new();
        let mut members = Vec::new();
        for i in 0..self.pid_buf.len() {
            let pid = self.pid_buf[i] as u32;
            if pid == 0 {
                continue;
            }
            if !self.known.contains_key(&pid) {
                let k = identify(pid, &mut self.main_exe);
                self.known.insert(pid, k);
            }
            let Some(Known::Browser { kind, start, parent, site, .. }) = self.known.get(&pid) else { continue };
            let (kind, start, parent, site) = (*kind, *start, *parent, site.clone());
            let Some(ri) = rusage(pid) else {
                self.known.remove(&pid);
                continue;
            };
            if ri.ri_proc_start_abstime != start && start != 0 {
                // Same pid, different process: classify it again next pass.
                self.known.remove(&pid);
                continue;
            }

            let cpu_ticks = ri.ri_user_time + ri.ri_system_time;
            let cpu = match self.prev_cpu.insert(pid, (now_ticks, cpu_ticks)) {
                Some((t0, c0)) if now_ticks > t0 => {
                    let wall = self.ticks_to_ns(now_ticks - t0) as f64;
                    let used = self.ticks_to_ns(cpu_ticks.saturating_sub(c0)) as f64;
                    (100.0 * used / wall) as f32
                }
                _ => 0.0,
            };

            let mem_mb = ri.ri_phys_footprint / MB;
            let age_secs = self.ticks_to_ns(now_ticks.saturating_sub(ri.ri_proc_start_abstime)) / 1_000_000_000;
            let hist = self.history.entry(pid).or_default();
            hist.push_back((now, mem_mb));
            while hist.front().is_some_and(|(t, _)| now.duration_since(*t).as_secs() > HISTORY_WINDOW_SECS) {
                hist.pop_front();
            }

            procs.push(Proc {
                pid,
                browser: pid,
                kind,
                mem_mb,
                cpu,
                age_secs,
                growth_mb_per_min: growth_mb_per_min(hist),
                peak_mb: (ri.ri_lifetime_max_phys_footprint / MB).max(mem_mb),
                site,
                trail: if kind == Kind::Tab { trail(hist, now, TRAIL_POINTS) } else { Vec::new() },
            });
            members.push((pid, kind, parent, start));
        }

        self.name_content(now, &mut procs, &mut members);

        let members: Vec<Member> = members
            .iter()
            .filter_map(|&(pid, kind, parent, start)| match self.known.get(&pid)? {
                Known::Browser { family, app, profile, automated, .. } => Some(Member {
                    pid,
                    kind,
                    parent,
                    start,
                    family: *family,
                    app,
                    profile: profile.as_deref(),
                    automated: *automated,
                }),
                Known::NotBrowser => None,
            })
            .collect();
        let (of, browsers, left_alone) = group(&members);
        keep_grouped(&mut procs, &of);
        procs.sort_by(|a, b| b.mem_mb.cmp(&a.mem_mb).then(a.pid.cmp(&b.pid)));
        (procs, browsers, left_alone)
    }

    /// Firefox starts every content process the same way, so its arguments
    /// can't tell a tab from the extensions process or the one for its own
    /// about: pages. Each one does name itself to macOS ("FirefoxCP
    /// WebExtensions"), so the names are read from there: on every pass
    /// while a new process hasn't named itself yet, and every NAME_REFRESH
    /// otherwise, because a spare process starts as "Web Content" and is
    /// renamed when Firefox gives it a job.
    fn name_content(&mut self, now: Instant, procs: &mut [Proc], members: &mut [(u32, Kind, u32, u64)]) {
        let content = |k: &Known| matches!(k, Known::Browser { content: true, .. });
        if !self.known.values().any(content) {
            return;
        }
        let unnamed = self.known.values().any(|k| matches!(k, Known::Browser { content: true, named: false, .. }));
        let due = self.names_read.is_none_or(|t| now.duration_since(t) >= NAME_REFRESH);
        if !unnamed && !due {
            return;
        }
        // Couldn't read them: keep what's known and try again next pass.
        let Some(names) = content_names() else { return };
        self.names_read = Some(now);
        for p in procs.iter_mut() {
            let Some(Known::Browser { kind, content: true, named, site, .. }) = self.known.get_mut(&p.pid) else { continue };
            match names.get(&p.pid) {
                Some(name) => {
                    (*kind, *site) = gecko_content(name);
                    *named = true;
                }
                // Not named yet. A browser that never names them leaves them tabs.
                None => *named = p.age_secs > NAME_WAIT_SECS,
            }
            p.kind = *kind;
            p.site = site.clone();
            if let Some(m) = members.iter_mut().find(|m| m.0 == p.pid) {
                m.1 = *kind;
            }
        }
    }
}

/// Tie each process to its browser (`of`, from `group`) and drop the ones
/// that have none. A browser a test tool is driving isn't in `of`, so this
/// is where its processes leave: nothing after it can flag or close them.
/// Keeping one would be worse than listing its browser, since a process
/// without a listed browser is judged by the general limits.
pub fn keep_grouped(procs: &mut Vec<Proc>, of: &HashMap<u32, u32>) {
    procs.retain_mut(|p| match of.get(&p.pid) {
        Some(browser) => {
            p.browser = *browser;
            true
        }
        None => false,
    });
}

/// What a Firefox content process is, and the site it holds if it says,
/// from the name it gives macOS: web pages ("FirefoxCP Web Content",
/// "FirefoxCP Isolated Web Content") and local files are tabs; extensions,
/// Firefox's own pages and service workers aren't.
///
/// With `fission.processSiteNames` turned on in about:config, Firefox names
/// each process that belongs to one site after it ("FirefoxCP
/// https://linkedin.com"; checked in Firefox 162). That's the only way to
/// learn the site from outside the browser. It names a site's service
/// worker process the same way, so those count as tabs of the site then.
/// Private windows keep the plain name.
pub fn gecko_content(name: &str) -> (Kind, Option<String>) {
    let site = site_in(name);
    let tab = site.is_some() || name.ends_with("Web Content") || name.ends_with("File Content");
    (if tab { Kind::Tab } else { Kind::Other }, site)
}

/// "linkedin.com" from "FirefoxCP https://linkedin.com": what follows the
/// scheme, without the container Firefox adds after a "^". Only the
/// characters a host and port can have are kept, since this goes into the
/// log and the window.
fn site_in(name: &str) -> Option<String> {
    let (_, rest) = name.split_once("://")?;
    let host: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'))
        .take(100)
        .collect();
    (!host.is_empty()).then_some(host)
}

/// pid -> the name each running process gave macOS, from `lsappinfo list`,
/// or None if it failed or took more than a few seconds.
fn content_names() -> Option<HashMap<u32, String>> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("/usr/bin/lsappinfo").arg("list").stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    // Read as it writes, so a long list can't fill the pipe and stall.
    let reader = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut text = String::new();
        stdout.read_to_string(&mut text).ok().map(|_| text)
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    Some(parse_lsappinfo(&reader.join().ok()??))
}

/// Each entry starts `12) "Name" ASN:…` and has a `pid = 123 …` line.
pub fn parse_lsappinfo(text: &str) -> HashMap<u32, String> {
    let mut names = HashMap::new();
    let mut name = None;
    for line in text.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.split_once(") \"").filter(|(n, _)| n.chars().all(|c| c.is_ascii_digit())).map(|(_, r)| r) {
            name = rest.split_once('"').map(|(n, _)| n.to_string());
        } else if let Some(pid) = t.strip_prefix("pid = ").and_then(|r| r.split_whitespace().next()?.parse().ok()) {
            if let Some(n) = name.take() {
                names.insert(pid, n);
            }
        }
    }
    names
}

/// Look at a pid we haven't seen before. `main_exe` caches each app's main
/// executable name. This only reads; `describe` decides.
fn identify(pid: u32, main_exe: &mut HashMap<String, String>) -> Known {
    let Some(path) = browser_path([pid_path(pid), exec_path(pid)]) else { return Known::NotBrowser };
    let (family, app) = browser_app(&path).expect("chosen for being a browser's");
    let exe = main_exe.entry(app.to_string()).or_insert_with(|| main_executable(app, family));
    let args = proc_args(pid).unwrap_or_default();
    let start = rusage(pid).map(|r| r.ri_proc_start_abstime).unwrap_or(0);
    let parent = parent_pid(pid);
    // The arguments of the process that started it, when that's a browser's too.
    let parent_args = browser_path([pid_path(parent), exec_path(parent)]).and_then(|_| proc_args(parent));
    describe(&path, exe, &args, start, parent, parent_args.as_deref())
}

/// What a process is, from what was read about it: its `path` (inside a
/// supported browser, or it isn't one), its app's main executable `exe`, its
/// arguments, when it started, its parent, and its parent's arguments if the
/// parent is a browser's process too.
///
/// A helper doesn't always repeat the automation flag its browser was
/// started with, so the browser process that started it is asked as well.
/// A browser's main process answers for itself: whatever started it (a
/// browser handing a link to another, say) says nothing about who drives it.
pub fn describe(path: &str, exe: &str, args: &[String], start: u64, parent: u32, parent_args: Option<&[String]>) -> Known {
    let Some((family, app)) = browser_app(path) else { return Known::NotBrowser };
    let is_main = is_main_process(family, app, exe, path, args);
    let kind = classify(family, path, args, is_main);
    // Chromium browsers run every profile in one process; Firefox runs one per profile.
    let profile = if kind == Kind::Main && family == Family::Gecko { profile_name(args) } else { None };
    let content = family == Family::Gecko && kind == Kind::Tab;
    let automated = driven(args, parent_args.filter(|_| kind != Kind::Main));
    Known::Browser { kind, start, parent, family, app: app.to_string(), profile, content, named: !content, site: None, automated }
}

/// The first of a process's paths that's inside a supported browser: where
/// the kernel says its executable is, then the path it was started by.
/// They differ for a browser that was updated on disk while it ran. Chrome
/// hard-links its executable into a "code sign clone" of its bundle under
/// the temp folder at every launch, so its signature survives an update;
/// once the update replaces the copy in /Applications, the kernel names
/// the running browser by that link, in a folder called "Google Chrome.app
/// .bundle" that isn't an app, while its arguments still say
/// /Applications/Google Chrome.app. The kernel can't name an executable
/// that was deleted outright at all. Either way, its helpers are still
/// named by their paths in the app, so without this the browser process
/// went unrecognised and each helper stood alone.
pub fn browser_path(paths: [Option<String>; 2]) -> Option<String> {
    paths.into_iter().flatten().find(|p| browser_app(p).is_some())
}

/// The outermost app bundle a path is in: "/Applications/Google
/// Chrome.app" for its main executable and for the helper apps nested inside.
pub fn app_bundle(path: &str) -> Option<&str> {
    let i = path.find(".app/Contents/")?;
    Some(&path[..i + 4])
}

/// The family and app bundle of a supported browser's process.
pub fn browser_app(path: &str) -> Option<(Family, &str)> {
    let app = app_bundle(path)?;
    let name = app.rsplit('/').next()?.trim_end_matches(".app");
    if AUTOMATION_APPS.iter().any(|a| name.starts_with(a)) {
        return None;
    }
    let (_, family) = BROWSERS.iter().find(|(start, _)| name == *start || name.starts_with(&format!("{start} ")))?;
    Some((*family, app))
}

/// The name of an app's main executable, from its Info.plist, with a
/// sensible guess if that can't be read.
fn main_executable(app: &str, family: Family) -> String {
    let plist = format!("{app}/Contents/Info.plist");
    let out = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleExecutable", "raw", "-o", "-", &plist])
        .output();
    match out {
        Ok(o) if o.status.success() && !o.stdout.is_empty() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => match family {
            Family::Gecko => "firefox".into(),
            Family::Chromium => app.rsplit('/').next().unwrap_or(app).trim_end_matches(".app").to_string(),
        },
    }
}

/// Whether a process is its browser's main one: the app's own executable
/// (`exe`, from its Info.plist), or, in a Chromium browser, the one process
/// in Contents/MacOS without a `--type` (every helper has one), in case the
/// Info.plist couldn't be read or names something else.
pub fn is_main_process(family: Family, app: &str, exe: &str, path: &str, args: &[String]) -> bool {
    if path == format!("{app}/Contents/MacOS/{exe}") {
        return true;
    }
    family == Family::Chromium
        && path.strip_prefix(&format!("{app}/Contents/MacOS/")).is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
        && !args.iter().any(|a| a.starts_with("--type="))
}

/// The profile a copy of Firefox was started with (`-P work`, or
/// `-profile /path/to/work`), if it was given one.
pub fn profile_name(args: &[String]) -> Option<String> {
    let i = args.iter().position(|a| matches!(a.as_str(), "-P" | "-p" | "--P" | "-profile" | "--profile"))?;
    let value = args.get(i + 1).filter(|v| !v.starts_with('-'))?;
    let name = value.trim_end_matches('/').rsplit('/').next().unwrap_or(value);
    (!name.is_empty()).then(|| name.to_string())
}

/// Tie each process to the browser it belongs to, and name the browsers.
/// A process belongs to the browser that started it; one that was handed to
/// launchd (Firefox's crash helper does this) belongs to the oldest browser
/// from the same app. An app with no main process in sight (it couldn't be
/// read, or has just quit and its helpers haven't yet) is still one browser,
/// not one per helper: its id is the oldest helper's parent, which is the
/// browser process itself while that's alive, so its limits carry on.
///
/// A browser a test tool is driving is left out, with every process it
/// started: one whose main process was started with an automation flag, or,
/// with no main in sight, one any of whose helpers was (each helper carries
/// its parent's answer, see `describe`). Its pids aren't in the map.
/// Returns pid -> browser id, the browsers, oldest first, and how many
/// browsers were left out.
pub fn group(members: &[Member]) -> (HashMap<u32, u32>, Vec<Browser>, usize) {
    let mut mains: Vec<&Member> = members.iter().filter(|m| m.kind == Kind::Main).collect();
    mains.sort_by_key(|m| (m.start, m.pid));
    let mut of = HashMap::new();
    let mut unowned: Vec<&Member> = Vec::new();
    for m in members {
        let owner = if m.kind == Kind::Main {
            Some(m.pid)
        } else {
            mains.iter().find(|b| b.pid == m.parent).or_else(|| mains.iter().find(|b| b.app == m.app)).map(|b| b.pid)
        };
        match owner {
            Some(owner) => {
                of.insert(m.pid, owner);
            }
            None => unowned.push(m),
        }
    }

    // One head per app without a main, with the id explained above (or the
    // oldest helper's own pid when its parent is launchd or already taken).
    unowned.sort_by_key(|m| (m.start, m.pid));
    let mut heads: Vec<(&Member, u32)> = Vec::new();
    for m in &unowned {
        let id = match heads.iter().find(|(h, _)| h.app == m.app) {
            Some(&(_, id)) => id,
            None => {
                let taken = |id: u32| mains.iter().any(|b| b.pid == id) || heads.iter().any(|&(_, h)| h == id);
                let id = if m.parent > 1 && !taken(m.parent) { m.parent } else { m.pid };
                heads.push((m, id));
                id
            }
        };
        of.insert(m.pid, id);
    }

    // The automated ones go, before the rest are named and numbered.
    let driven: HashSet<u32> = mains
        .iter()
        .filter(|m| m.automated)
        .map(|m| m.pid)
        .chain(unowned.iter().filter(|m| m.automated).filter_map(|m| of.get(&m.pid).copied()))
        .collect();
    of.retain(|pid, owner| !driven.contains(owner) && !members.iter().any(|m| m.pid == *pid && m.automated));

    let mut browsers: Vec<Browser> = mains
        .iter()
        .map(|m| (*m, m.pid))
        .chain(heads.iter().copied())
        .filter(|(_, id)| !driven.contains(id))
        .map(|(m, id)| {
            let key = browser_key(m.app, m.profile);
            Browser { id, name: key_name(&key), family: m.family, app: m.app.to_string(), key }
        })
        .collect();
    // Two copies with the same name: number the later ones.
    let names: Vec<String> = browsers.iter().map(|b| b.name.clone()).collect();
    for (i, b) in browsers.iter_mut().enumerate().skip(1) {
        let earlier = names[..i].iter().filter(|n| **n == names[i]).count();
        if earlier > 0 {
            b.name = format!("{} ({})", names[i], earlier + 1);
        }
    }
    (of, browsers, driven.len())
}

/// Which kind of browser process this is. `is_main` says it's the app's
/// own executable.
pub fn classify(family: Family, path: &str, args: &[String], is_main: bool) -> Kind {
    if is_main {
        return Kind::Main;
    }
    match family {
        Family::Gecko => {
            if path.contains("gpu-helper") {
                return Kind::Gpu;
            }
            // Web content processes run plugin-container with -isForBrowser
            // and end their arguments with the process type "tab".
            let is_browser = args.iter().any(|a| a == "-isForBrowser");
            if path.contains("plugin-container") && is_browser && args.last().is_some_and(|a| a == "tab") {
                return Kind::Tab;
            }
            Kind::Other
        }
        Family::Chromium => {
            // Helpers say what they are with --type=. Extensions run in
            // renderers too, marked --extension-process; they aren't tabs.
            let kind = args.iter().find_map(|a| a.strip_prefix("--type="));
            match kind {
                Some("renderer") if !args.iter().any(|a| a == "--extension-process") => Kind::Tab,
                Some("gpu-process") => Kind::Gpu,
                _ => Kind::Other,
            }
        }
    }
}

/// MB per minute between the oldest and newest sample, once they're at
/// least 20 seconds apart.
pub fn growth_mb_per_min(hist: &VecDeque<(Instant, u64)>) -> f64 {
    match (hist.front(), hist.back()) {
        (Some((t0, m0)), Some((t1, m1))) => {
            let secs = t1.duration_since(*t0).as_secs_f64();
            if secs < 20.0 {
                0.0
            } else {
                (*m1 as f64 - *m0 as f64) / (secs / 60.0)
            }
        }
        _ => 0.0,
    }
}

/// Up to `points` of a process's recent samples, evenly spread and always
/// ending with the newest, as (seconds ago, MB), oldest first.
pub fn trail(hist: &VecDeque<(Instant, u64)>, now: Instant, points: usize) -> Vec<(u64, u64)> {
    let n = hist.len();
    let take = n.min(points);
    (0..take)
        .map(|i| {
            // The last of `take` evenly spaced picks is the newest sample.
            let (t, mb) = hist[if take == 1 { n - 1 } else { i * (n - 1) / (take - 1) }];
            (now.duration_since(t).as_secs(), mb)
        })
        .collect()
}

/// The exec path at the front of a KERN_PROCARGS2 buffer, after argc.
pub fn parse_exec_path(buf: &[u8]) -> Option<String> {
    let rest = buf.get(4..)?;
    let end = rest.iter().position(|&b| b == 0)?;
    let path = std::str::from_utf8(&rest[..end]).ok()?;
    (!path.is_empty()).then(|| path.to_string())
}

/// Parse a KERN_PROCARGS2 buffer: argc, the exec path, NUL padding, then
/// argc NUL-terminated arguments (environment follows; ignored).
pub fn parse_procargs(buf: &[u8]) -> Option<Vec<String>> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    if argc < 0 {
        return None;
    }
    let mut rest = &buf[4..];
    // Skip the exec path and the padding after it.
    let end = rest.iter().position(|&b| b == 0)?;
    rest = &rest[end..];
    let start = rest.iter().position(|&b| b != 0)?;
    rest = &rest[start..];
    let mut args = Vec::with_capacity(argc as usize);
    for part in rest.split(|&b| b == 0).take(argc as usize) {
        args.push(String::from_utf8_lossy(part).into_owned());
    }
    (args.len() == argc as usize).then_some(args)
}

// ---------------------------------------------------------------- syscalls

// Declared here: libc deprecates its copies in favour of the mach2 crate,
// which isn't worth a dependency for two functions.
#[repr(C)]
struct MachTimebase {
    numer: u32,
    denom: u32,
}

extern "C" {
    fn mach_timebase_info(info: *mut MachTimebase) -> libc::c_int;
    fn mach_absolute_time() -> u64;
}

fn list_pids(buf: &mut Vec<libc::pid_t>) {
    let needed = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Leave room for processes started between the two calls.
    let cap = (needed.max(0) as usize) + 64;
    buf.clear();
    buf.resize(cap, 0);
    let n = unsafe {
        libc::proc_listallpids(
            buf.as_mut_ptr() as *mut libc::c_void,
            (cap * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    buf.truncate(n.max(0) as usize);
}

/// Where the kernel says a pid's executable is now.
fn pid_path(pid: u32) -> Option<String> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid as libc::c_int, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

/// The path a pid was started by, which its arguments keep.
fn exec_path(pid: u32) -> Option<String> {
    procargs(pid).and_then(|b| parse_exec_path(&b))
}

fn parent_pid(pid: u32) -> u32 {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr() as *mut libc::c_void, size)
    };
    if n == size { unsafe { info.assume_init() }.pbi_ppid } else { 0 }
}

fn proc_args(pid: u32) -> Option<Vec<String>> {
    parse_procargs(&procargs(pid)?)
}

/// A pid's KERN_PROCARGS2 buffer: argc, the exec path, then the arguments.
fn procargs(pid: u32) -> Option<Vec<u8>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) };
    if rc != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let rc = unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut size, std::ptr::null_mut(), 0)
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(size);
    Some(buf)
}

/// Unlike resident size, the physical footprint doesn't count memory shared
/// with other processes, so footprints can be summed.
/// When a process started, in Mach time, so a reused pid can be told from it.
pub fn proc_start(pid: u32) -> Option<u64> {
    rusage(pid).map(|r| r.ri_proc_start_abstime)
}

/// Version 4 of the kernel's figures, the first with the lifetime peak.
fn rusage(pid: u32) -> Option<libc::rusage_info_v4> {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
    let rc = unsafe {
        libc::proc_pid_rusage(pid as libc::c_int, libc::RUSAGE_INFO_V4, info.as_mut_ptr() as *mut libc::rusage_info_t)
    };
    (rc == 0).then(|| unsafe { info.assume_init() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn family(path: &str) -> Option<Family> {
        browser_app(path).map(|(f, _)| f)
    }

    const CHROME_RENDERER: &str = "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/\
        Versions/131.0.6778.86/Helpers/Google Chrome Helper (Renderer).app/Contents/MacOS/Google Chrome Helper (Renderer)";

    #[test]
    fn recognizes_supported_browsers_anywhere() {
        use Family::*;
        assert_eq!(family("/Applications/Firefox.app/Contents/MacOS/firefox"), Some(Gecko));
        assert_eq!(
            family("/Applications/Firefox.app/Contents/MacOS/plugin-container.app/Contents/MacOS/plugin-container"),
            Some(Gecko)
        );
        assert_eq!(family("/Users/a/Applications/Firefox Nightly.app/Contents/MacOS/firefox"), Some(Gecko));
        assert_eq!(family("/Applications/Firefox Developer Edition.app/Contents/MacOS/firefox"), Some(Gecko));
        for app in ["Zen", "Zen Browser", "LibreWolf", "Waterfox", "Floorp", "Mullvad Browser", "Tor Browser"] {
            assert_eq!(family(&format!("/Applications/{app}.app/Contents/MacOS/x")), Some(Gecko), "{app}");
        }
        assert_eq!(family(CHROME_RENDERER), Some(Chromium));
        for app in ["Google Chrome", "Google Chrome Beta", "Microsoft Edge", "Brave Browser", "Arc", "Vivaldi", "Opera", "Opera GX", "Chromium"] {
            assert_eq!(family(&format!("/Applications/{app}.app/Contents/MacOS/x")), Some(Chromium), "{app}");
        }
        // Chrome for Testing is what Playwright and Puppeteer drive: never the user's own browser.
        let testing = "/Users/a/Library/Caches/ms-playwright/chromium-1260/chrome-mac-arm64/Google Chrome for Testing.app";
        assert_eq!(family(&format!("{testing}/Contents/MacOS/Google Chrome for Testing")), None);
        // Not browsers, or not ones Tab Guard supports.
        for app in ["Safari", "Thunderbird", "Slack", "Visual Studio Code", "Arcade", "Zenly", "Operator"] {
            assert_eq!(family(&format!("/Applications/{app}.app/Contents/MacOS/x")), None, "{app}");
        }
        assert_eq!(family("/usr/bin/firefox"), None);
        // A folder named Firefox isn't enough; the app itself must be.
        assert_eq!(family("/Users/a/Firefox/Other.app/Contents/MacOS/other"), None);
    }

    #[test]
    fn a_browser_is_known_by_the_path_it_was_started_by_too() {
        // Where the kernel named a Chrome that was updated while it ran (seen 2026-10-30).
        let clone = "/private/var/folders/tf/3b/X/com.google.Chrome.code_sign_clone/code_sign_clone.aQ18im/\
            Google Chrome.app.bundle/Contents/MacOS/Google Chrome";
        let started = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        assert_eq!(family(clone), None, "the clone's folder isn't an app");
        assert_eq!(browser_path([Some(clone.into()), Some(started.into())]).as_deref(), Some(started));
        // The kernel's path wins when it's a browser's; a deleted executable has none.
        assert_eq!(browser_path([Some(CHROME_RENDERER.into()), Some(started.into())]).as_deref(), Some(CHROME_RENDERER));
        assert_eq!(browser_path([None, Some(started.into())]).as_deref(), Some(started));
        assert_eq!(browser_path([Some("/usr/bin/x".into()), Some("/usr/bin/x".into())]), None);
        assert_eq!(browser_path([None, None]), None);
    }

    #[test]
    fn finds_the_app_and_profile() {
        let nightly = "/Applications/Firefox Nightly.app";
        assert_eq!(app_bundle(&format!("{nightly}/Contents/MacOS/firefox")), Some(nightly));
        assert_eq!(app_bundle(CHROME_RENDERER), Some("/Applications/Google Chrome.app"), "the outer app, not the helper");
        assert_eq!(
            app_bundle(&format!("{nightly}/Contents/MacOS/plugin-container.app/Contents/MacOS/plugin-container")),
            Some(nightly)
        );
        assert_eq!(profile_name(&args(&["firefox", "-P", "work"])), Some("work".into()));
        assert_eq!(profile_name(&args(&["firefox", "-profile", "/Users/a/Profiles/abc.work/"])), Some("abc.work".into()));
        assert_eq!(profile_name(&args(&["firefox", "-P"])), None);
        assert_eq!(profile_name(&args(&["firefox", "-P", "-no-remote"])), None);
        assert_eq!(profile_name(&args(&["firefox"])), None);
    }

    fn member<'a>(pid: u32, kind: Kind, parent: u32, app: &'a str) -> Member<'a> {
        let family = if app.contains("Chrome") { Family::Chromium } else { Family::Gecko };
        Member { pid, kind, parent, start: pid as u64, family, app, profile: None, automated: false }
    }

    #[test]
    fn groups_processes_by_the_firefox_that_started_them() {
        let (rel, nightly) = ("/Applications/Firefox.app", "/Applications/Firefox Nightly.app");
        let members = [
            member(10, Kind::Main, 1, rel),
            member(11, Kind::Tab, 10, rel),
            member(12, Kind::Gpu, 10, rel),
            member(13, Kind::Other, 1, rel), // the crash helper, handed to launchd
            member(20, Kind::Main, 1, nightly),
            member(21, Kind::Tab, 20, nightly),
        ];
        let (of, browsers, _) = group(&members);
        assert_eq!([of[&11], of[&12], of[&13], of[&21]], [10, 10, 10, 20]);
        let names: Vec<&str> = browsers.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["Firefox", "Firefox Nightly"]);
        assert_eq!(browsers[1].app, nightly);
    }

    #[test]
    fn names_copies_of_the_same_firefox_apart() {
        let rel = "/Applications/Firefox.app";
        let mut work = member(30, Kind::Main, 1, rel);
        work.profile = Some("work");
        let members = [
            member(10, Kind::Main, 1, rel),
            member(20, Kind::Main, 1, rel),
            work,
            member(40, Kind::Main, 1, rel),
            member(21, Kind::Tab, 20, rel),
        ];
        let (of, browsers, _) = group(&members);
        assert_eq!(of[&21], 20, "a tab stays with its own Firefox, not the oldest");
        let names: Vec<&str> = browsers.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["Firefox", "Firefox (2)", "Firefox (work)", "Firefox (3)"]);
        // Unnamed copies of the same app share their settings; a profile has its own.
        assert_eq!(browsers[0].key, browsers[1].key);
        assert_eq!(browsers[2].key, "/Applications/Firefox.app#work");
        assert_eq!(key_name(&browsers[2].key), "Firefox (work)");
    }

    #[test]
    fn a_tab_whose_firefox_is_gone_stands_alone() {
        let (of, browsers, _) = group(&[member(11, Kind::Tab, 1, "/Applications/Firefox.app")]);
        assert_eq!(of[&11], 11);
        assert_eq!(browsers.len(), 1);
    }

    #[test]
    fn helpers_of_a_browser_that_cant_be_seen_are_one_browser() {
        let (fx, chrome) = ("/Applications/Firefox.app", "/Applications/Google Chrome.app");
        // Chrome's browser process (30) isn't among the members; its helpers are.
        let members = [
            member(10, Kind::Main, 1, fx),
            member(11, Kind::Tab, 10, fx),
            member(33, Kind::Other, 1, chrome), // crashpad, handed to launchd
            member(31, Kind::Tab, 30, chrome),
            member(32, Kind::Gpu, 30, chrome),
            member(34, Kind::Tab, 30, chrome),
        ];
        let (of, browsers, _) = group(&members);
        assert_eq!([of[&31], of[&32], of[&33], of[&34]], [30, 30, 30, 30], "one group, headed by their parent");
        let names: Vec<&str> = browsers.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["Firefox", "Google Chrome"], "named after the app, not numbered");
        assert_eq!(browsers[1].id, 30);
        assert_eq!(browsers[1].key, chrome);
        assert_eq!(browsers[1].family, Family::Chromium);
        // Only the crash handler left, whose parent is launchd: its own pid heads the group.
        let (of, browsers, _) = group(&[member(33, Kind::Other, 1, chrome)]);
        assert_eq!((of[&33], browsers[0].id), (33, 33));
        // Two helpers of two apps that share a parent can't share an id.
        let members = [member(31, Kind::Tab, 30, chrome), member(41, Kind::Tab, 30, fx)];
        let (of, _, _) = group(&members);
        assert_ne!(of[&31], of[&41]);
    }

    #[test]
    fn finds_the_main_process_without_its_info_plist() {
        let chrome = "/Applications/Google Chrome.app";
        let main = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        let is = |exe: &str, path: &str, a: &[&str]| is_main_process(Family::Chromium, chrome, exe, path, &args(a));
        assert!(is("Google Chrome", main, &[main]));
        // The Info.plist couldn't be read, or names something else: the one
        // process in Contents/MacOS without a --type is the browser.
        assert!(is("Something Else", main, &[main, "--no-first-run"]));
        assert!(!is("Something Else", CHROME_RENDERER, &["helper", "--type=renderer"]));
        assert!(!is("Something Else", "/Applications/Google Chrome.app/Contents/MacOS/Tools/x", &["x"]));
        assert!(!is("Something Else", "/Applications/Google Chrome.app/Contents/MacOS/", &["x"]));
        // Firefox's Contents/MacOS holds helpers too, so only its named executable counts.
        let fx = "/Applications/Firefox.app";
        assert!(is_main_process(Family::Gecko, fx, "firefox", &format!("{fx}/Contents/MacOS/firefox"), &[]));
        assert!(!is_main_process(Family::Gecko, fx, "firefox", &format!("{fx}/Contents/MacOS/crashhelper"), &[]));
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn classifies_firefox_processes() {
        let g = |path: &str, a: &[&str]| classify(Family::Gecko, path, &args(a), false);
        let base = "/Applications/Firefox.app/Contents/MacOS";
        let pc = format!("{base}/plugin-container.app/Contents/MacOS/plugin-container");
        assert_eq!(classify(Family::Gecko, &format!("{base}/firefox"), &[], true), Kind::Main);
        assert_eq!(g(&format!("{base}/gpu-helper.app/Contents/MacOS/Firefox GPU Helper"), &[]), Kind::Gpu);
        assert_eq!(g(&pc, &["pc", "-isForBrowser", "-prefsHandle", "0:1", "tab"]), Kind::Tab);
        // Utility, socket and media processes aren't tabs.
        assert_eq!(g(&pc, &["pc", "-appDir", "x", "socket"]), Kind::Other);
        assert_eq!(g(&pc, &["pc", "-isForBrowser", "rdd"]), Kind::Other);
        assert_eq!(g(&pc, &["pc", "tab"]), Kind::Other);
        assert_eq!(g(&format!("{base}/crashhelper"), &[]), Kind::Other);
    }

    #[test]
    fn names_firefox_content_processes() {
        let kind = |name: &str| gecko_content(name).0;
        assert_eq!(kind("FirefoxCP Isolated Web Content"), Kind::Tab);
        assert_eq!(kind("FirefoxCP Web Content"), Kind::Tab);
        assert_eq!(kind("LibreWolfCP File Content"), Kind::Tab);
        assert_eq!(kind("FirefoxCP WebExtensions"), Kind::Other);
        assert_eq!(kind("FirefoxCP Privileged Content"), Kind::Other);
        assert_eq!(kind("FirefoxCP Isolated Service Worker"), Kind::Other);
        assert_eq!(gecko_content("FirefoxCP Isolated Web Content").1, None);
        let text = r#"
41) "Firefox" ASN:0x0-0x32032: (in front)
    bundleID="org.mozilla.firefox"
    pid = 1267 token=[sess=100015 pid=1267] type="Foreground"
128) "FirefoxCP WebExtensions" ASN:0x0-0xa83a83:
    bundleID="org.mozilla.plugincontainer"
    pid = 64290 token=[sess=100015 pid=64290] type="BackgroundOnly"
129) "Has no pid" ASN:0x0-0x1:
130) "FirefoxCP Isolated Web Content" ASN:0x0-0xd40d4:
    pid = 15574 token=[]
"#;
        let names = parse_lsappinfo(text);
        assert_eq!(names.get(&1267).map(String::as_str), Some("Firefox"));
        assert_eq!(names.get(&64290).map(String::as_str), Some("FirefoxCP WebExtensions"));
        assert_eq!(names.get(&15574).map(String::as_str), Some("FirefoxCP Isolated Web Content"));
        assert_eq!(names.len(), 3);
    }

    #[test]
    fn a_firefox_process_named_after_its_site_is_a_tab() {
        // What Firefox 162 calls them with fission.processSiteNames on (seen 2026-12-18).
        let site = |name: &str| gecko_content(name);
        assert_eq!(site("FirefoxCP https://linkedin.com"), (Kind::Tab, Some("linkedin.com".into())));
        assert_eq!(site("Firefox Developer EditionCP https://wikipedia.org"), (Kind::Tab, Some("wikipedia.org".into())));
        assert_eq!(site("FirefoxCP http://localhost:5174"), (Kind::Tab, Some("localhost:5174".into())));
        // A container tab's process carries the container after a "^".
        assert_eq!(site("FirefoxCP https://example.com^userContextId=2"), (Kind::Tab, Some("example.com".into())));
        // Nothing but a host gets into the log or the window.
        assert_eq!(site("FirefoxCP https://a.example/<b>\" x").1.as_deref(), Some("a.example"));
        assert_eq!(site("FirefoxCP https://").1, None);
        assert_eq!(site(&format!("FirefoxCP https://{}", "a".repeat(300))).1.map(|s| s.len()), Some(100));
        assert_eq!(site("FirefoxCP WebExtensions"), (Kind::Other, None));
    }

    #[test]
    fn a_trail_is_spread_over_the_history_and_ends_now() {
        let t0 = Instant::now();
        let hist: VecDeque<(Instant, u64)> = (0..101).map(|i| (t0 + Duration::from_secs(3 * i), 500 + i)).collect();
        let now = t0 + Duration::from_secs(300);
        let t = trail(&hist, now, 20);
        assert_eq!(t.len(), 20);
        assert_eq!((t[0], t[19]), ((300, 500), (0, 600)), "oldest first, newest last");
        assert!(t.windows(2).all(|w| w[0].0 > w[1].0));
        // Fewer samples than points: all of them.
        let few: VecDeque<(Instant, u64)> = hist.iter().copied().take(3).collect();
        assert_eq!(trail(&few, t0 + Duration::from_secs(6), 20), [(6, 500), (3, 501), (0, 502)]);
        assert_eq!(trail(&few, now, 1), [(294, 502)]);
        assert!(trail(&VecDeque::new(), now, 20).is_empty());
    }

    #[test]
    fn classifies_chrome_processes() {
        let c = |a: &[&str]| classify(Family::Chromium, CHROME_RENDERER, &args(a), false);
        let main = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        assert_eq!(classify(Family::Chromium, main, &args(&[main]), true), Kind::Main);
        assert_eq!(c(&["helper", "--type=renderer", "--lang=en-US", "--renderer-client-id=7"]), Kind::Tab);
        assert_eq!(c(&["helper", "--type=renderer", "--extension-process", "--renderer-client-id=8"]), Kind::Other);
        assert_eq!(c(&["helper", "--type=gpu-process", "--gpu-preferences=x"]), Kind::Gpu);
        assert_eq!(c(&["helper", "--type=utility", "--utility-sub-type=network.mojom.NetworkService"]), Kind::Other);
        assert_eq!(c(&["chrome_crashpad_handler", "--monitor-self"]), Kind::Other);
    }

    #[test]
    fn reads_an_apps_main_executable() {
        assert_eq!(main_executable("/System/Applications/Calculator.app", Family::Gecko), "Calculator");
        // An app that can't be read falls back to a guess.
        assert_eq!(main_executable("/nowhere/Firefox.app", Family::Gecko), "firefox");
        assert_eq!(main_executable("/nowhere/Brave Browser.app", Family::Chromium), "Brave Browser");
    }

    #[test]
    fn groups_chrome_with_its_helpers_beside_firefox() {
        let (fx, chrome) = ("/Applications/Firefox.app", "/Applications/Google Chrome.app");
        let members = [
            member(10, Kind::Main, 1, fx),
            member(11, Kind::Tab, 10, fx),
            member(30, Kind::Main, 1, chrome),
            member(31, Kind::Tab, 30, chrome),
            member(32, Kind::Gpu, 30, chrome),
        ];
        let (of, browsers, _) = group(&members);
        assert_eq!([of[&11], of[&31], of[&32]], [10, 30, 30]);
        assert_eq!(browsers[1].name, "Google Chrome");
        assert_eq!(browsers[1].family, Family::Chromium);
        assert_eq!(browsers[0].family, Family::Gecko);
    }

    // ------------------------------------------------------------ automation

    /// One line of a recorded process list: pid, parent pid, the path of the
    /// executable, and the arguments after it.
    type Recorded<'a> = (u32, u32, &'a str, &'a [&'a str]);

    /// What the sampler makes of a recorded process list: each line goes
    /// through `describe` as `identify` hands it over, then `group` and
    /// `keep_grouped` as in `sample`. Returns the browsers it lists and the
    /// processes it keeps as (pid, kind, browser id).
    fn sampled(list: &[Recorded]) -> (Vec<Browser>, Vec<(u32, Kind, u32)>) {
        let (browsers, kept, _) = sampled_with_count(list);
        (browsers, kept)
    }

    /// The same, with how many browsers were left alone.
    fn sampled_with_count(list: &[Recorded]) -> (Vec<Browser>, Vec<(u32, Kind, u32)>, usize) {
        let argv = |path: &str, rest: &[&str]| -> Vec<String> {
            std::iter::once(path).chain(rest.iter().copied()).map(str::to_string).collect()
        };
        let known: Vec<(u32, Known)> = list
            .iter()
            .map(|&(pid, parent, path, rest)| {
                let exe = browser_app(path).map(|(family, app)| main_executable(app, family)).unwrap_or_default();
                // As `identify` reads them: the parent's arguments, when the parent is a browser's process.
                let parent_args = list.iter().find(|l| l.0 == parent && browser_app(l.2).is_some()).map(|l| argv(l.2, l.3));
                (pid, describe(path, &exe, &argv(path, rest), pid as u64, parent, parent_args.as_deref()))
            })
            .collect();
        let members: Vec<Member> = known
            .iter()
            .filter_map(|(pid, k)| match k {
                Known::Browser { kind, start, parent, family, app, profile, automated, .. } => Some(Member {
                    pid: *pid,
                    kind: *kind,
                    parent: *parent,
                    start: *start,
                    family: *family,
                    app,
                    profile: profile.as_deref(),
                    automated: *automated,
                }),
                Known::NotBrowser => None,
            })
            .collect();
        let (of, browsers, left_alone) = group(&members);
        // Every browser process is measured, then the ones without a browser are dropped.
        let mut procs: Vec<Proc> = members.iter().map(|m| Proc { kind: m.kind, ..proc(m.pid) }).collect();
        keep_grouped(&mut procs, &of);
        let mut kept: Vec<(u32, Kind, u32)> = procs.iter().map(|p| (p.pid, p.kind, p.browser)).collect();
        kept.sort_by_key(|k| k.0);
        (browsers, kept, left_alone)
    }

    /// A measured process that hasn't been tied to a browser yet, as `sample` first makes it.
    fn proc(pid: u32) -> Proc {
        Proc { pid, browser: pid, kind: Kind::Tab, mem_mb: 100, cpu: 0.0, age_secs: 60, growth_mb_per_min: 0.0, peak_mb: 100, site: None, trail: Vec::new() }
    }

    const TESTING: &str = "/Users/a/Library/Caches/ms-playwright/chromium-1260/chrome-mac-arm64/Google Chrome for Testing.app";
    const CHROME: &str = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
    const FIREFOX: &str = "/Applications/Firefox.app/Contents/MacOS/firefox";
    const FIREFOX_TAB: &str = "/Applications/Firefox.app/Contents/MacOS/plugin-container.app/Contents/MacOS/plugin-container";

    #[test]
    fn chrome_for_testing_is_left_out() {
        // As Playwright started it on 2026-12-27 (most switches left out; the
        // paths are as recorded but for the user's name). Before this, its
        // renderer was listed as a Google Chrome for Testing tab and closed
        // at 2 GB, seconds into a test run.
        let main = format!("{TESTING}/Contents/MacOS/Google Chrome for Testing");
        let helpers = format!("{TESTING}/Contents/Frameworks/Google Chrome for Testing Framework.framework/Versions/161.0.8219.4/Helpers");
        let renderer = format!("{helpers}/Google Chrome for Testing Helper (Renderer).app/Contents/MacOS/Google Chrome for Testing Helper (Renderer)");
        let gpu = format!("{helpers}/Google Chrome for Testing Helper (GPU).app/Contents/MacOS/Google Chrome for Testing Helper (GPU)");
        let list: [Recorded; 5] = [
            (64557, 64554, &main, &["--disable-field-trial-config", "--disable-background-networking", "--no-first-run", "--user-data-dir=/tmp/profile", "--remote-debugging-pipe", "about:blank"]),
            (64565, 64557, &gpu, &["--type=gpu-process", "--no-sandbox", "--disable-breakpad", "--headless", "--use-angle=swiftshader"]),
            (64569, 64557, &renderer, &["--type=renderer", "--noerrdialogs", "--user-data-dir=/tmp/profile", "--no-sandbox", "--remote-debugging-pipe", "--lang=en-US", "--renderer-client-id=6"]),
            // The user's own Firefox beside it is untouched.
            (57300, 1, FIREFOX, &[]),
            (70656, 57300, FIREFOX_TAB, &["-isForBrowser", "-prefsHandle", "0:1", "tab"]),
        ];
        let (browsers, kept) = sampled(&list);
        assert_eq!(browsers.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["Firefox"]);
        assert_eq!(kept, [(57300, Kind::Main, 57300), (70656, Kind::Tab, 57300)]);
        // By its name alone, whatever it was started with.
        assert_eq!(sampled(&[(1, 1, &main, &[]), (2, 1, &renderer, &["--type=renderer"])]), (vec![], vec![]));
        assert_eq!(family(&format!("{TESTING}/Contents/MacOS/Google Chrome for Testing")), None);
    }

    #[test]
    fn the_headless_shell_was_never_a_browser() {
        // Playwright's other download is a bare executable, not an app.
        let shell = "/Users/a/Library/Caches/ms-playwright/chromium_headless_shell-1260/chrome-headless-shell-mac-arm64/chrome-headless-shell";
        assert_eq!(family(shell), None);
        assert_eq!(browser_path([Some(shell.into()), Some(shell.into())]), None);
        let list: [Recorded; 2] =
            [(10, 1, shell, &["--headless", "--remote-debugging-pipe"]), (11, 10, shell, &["--type=renderer", "--headless"])];
        assert_eq!(sampled(&list), (vec![], vec![]));
        // Nor is Playwright's own build of Firefox, which is called Nightly.
        assert_eq!(family("/Users/a/Library/Caches/ms-playwright/firefox-1509/firefox/Nightly.app/Contents/MacOS/firefox"), None);
    }

    #[test]
    fn knows_each_automation_flag() {
        let on = |a: &[&str]| automation_flag(&args(a));
        for flag in [
            "--remote-debugging-pipe",
            "--remote-debugging-port=9222",
            "--remote-debugging-port",
            "--enable-automation",
            "--headless",
            "--headless=new",
            "-headless",
            "-marionette",
            "--marionette",
            "-remote-debugging-port",
            // Firefox reads its flags in any letter case.
            "-HEADLESS",
            "-Marionette",
            "--Remote-Debugging-Port=9222",
            "--HEADLESS=new",
        ] {
            assert!(on(&["browser", "--no-first-run", flag, "about:blank"]), "{flag}");
        }
        // An ordinary launch, and flags that only look alike.
        assert!(!on(&["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"]));
        assert!(!on(&["firefox", "-P", "work", "-no-remote", "--new-window", "https://example.org"]));
        assert!(!on(&["chrome", "--type=renderer", "--lang=en-US", "--enable-automation-extras", "--headless-ish", "--disable-headless"]));
        // A value or an address that merely contains a flag's name isn't one.
        assert!(!on(&["chrome", "--user-data-dir=/tmp/--headless", "https://example.org/?q=--enable-automation", "headless"]));
        // The program's own name is never read as a flag.
        assert!(!on(&["-marionette"]));
        assert!(!on(&[]));
    }

    #[test]
    fn a_browser_started_with_any_automation_flag_is_left_out_with_its_tabs() {
        // The user's Google Chrome app, started by a test tool: on 2026-12-27
        // two such copies ran here, listed as "Google Chrome" and "Google Chrome (2)".
        let renderer = &["--type=renderer", "--lang=en-US", "--renderer-client-id=7"];
        for flag in ["--remote-debugging-pipe", "--remote-debugging-port=9222", "--enable-automation", "--headless=new"] {
            let driven_args = ["--disable-background-networking", "--no-first-run", flag, "--user-data-dir=/tmp/profile"];
            let list: [Recorded; 6] = [
                // The user's own Chrome, started first, and one of its tabs.
                (100, 1, CHROME, &[]),
                (101, 100, CHROME_RENDERER, renderer),
                // The driven copy. Its helpers don't repeat the flag.
                (200, 150, CHROME, &driven_args),
                (201, 200, CHROME_RENDERER, renderer),
                (202, 200, CHROME_RENDERER, &["--type=gpu-process"]),
                (203, 200, CHROME_RENDERER, &["--type=renderer", "--extension-process"]),
            ];
            let (browsers, kept) = sampled(&list);
            assert_eq!(browsers.iter().map(|b| (b.id, b.name.as_str())).collect::<Vec<_>>(), [(100, "Google Chrome")], "{flag}");
            assert_eq!(kept, [(100, Kind::Main, 100), (101, Kind::Tab, 100)], "{flag}");
            // Alone, nothing is listed at all.
            assert_eq!(sampled(&list[2..]), (vec![], vec![]), "{flag}");
        }
        // Firefox under Selenium or geckodriver.
        for flag in ["-marionette", "--marionette", "-headless", "--remote-debugging-port=0"] {
            let driven_args = [flag, "-foreground", "-no-remote", "-profile", "/tmp/rust_mozprofile"];
            let list: [Recorded; 4] = [
                (57300, 1, FIREFOX, &[]),
                (70656, 57300, FIREFOX_TAB, &["-isForBrowser", "-prefsHandle", "0:1", "tab"]),
                (300, 299, FIREFOX, &driven_args),
                (301, 300, FIREFOX_TAB, &["-isForBrowser", "-prefsHandle", "0:2", "tab"]),
            ];
            let (browsers, kept) = sampled(&list);
            assert_eq!(browsers.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["Firefox"], "{flag}");
            assert_eq!(kept, [(57300, Kind::Main, 57300), (70656, Kind::Tab, 57300)], "{flag}");
        }
    }

    #[test]
    fn the_users_own_browsers_are_still_guarded() {
        // No automation flag anywhere: everything is kept, as before.
        let list: [Recorded; 5] = [
            (100, 1, CHROME, &["--restart"]),
            (101, 100, CHROME_RENDERER, &["--type=renderer", "--lang=en-US"]),
            (57300, 1, FIREFOX, &["-P", "work"]),
            (70656, 57300, FIREFOX_TAB, &["-isForBrowser", "-prefsHandle", "0:1", "tab"]),
            (70657, 57300, FIREFOX_TAB, &["-isForBrowser", "-prefsHandle", "0:2", "tab"]),
        ];
        let (browsers, kept) = sampled(&list);
        assert_eq!(browsers.len(), 2);
        assert_eq!(kept.iter().filter(|k| k.1 == Kind::Tab).count(), 3);
        assert_eq!(kept.len(), 5);
    }

    #[test]
    fn driven_helpers_whose_browser_cant_be_seen_are_left_out_together() {
        let chrome = "/Applications/Google Chrome.app";
        let auto = |pid, kind, parent| Member { automated: true, ..member(pid, kind, parent, chrome) };
        // The driven browser process (30) isn't among the members. One helper
        // knows (it carries the flag, or read its parent's); the crash handler doesn't.
        let members = [auto(31, Kind::Tab, 30), member(32, Kind::Gpu, 30, chrome), member(33, Kind::Other, 1, chrome)];
        let (of, browsers, _) = group(&members);
        assert!(of.is_empty() && browsers.is_empty(), "{of:?}");
        // Beside the user's own Chrome, only the driven one goes, and the
        // user's keeps its plain name.
        let members = [
            member(10, Kind::Main, 1, chrome),
            member(11, Kind::Tab, 10, chrome),
            Member { automated: true, ..member(20, Kind::Main, 1, chrome) },
            member(21, Kind::Tab, 20, chrome),
        ];
        let (of, browsers, _) = group(&members);
        assert_eq!(of.keys().copied().collect::<HashSet<_>>(), HashSet::from([10, 11]));
        assert_eq!(browsers.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["Google Chrome"]);
        // A parent's flag reaches a helper that doesn't repeat it, and only from a parent.
        assert!(driven(&args(&["helper", "--type=renderer"]), Some(&args(&["chrome", "--remote-debugging-pipe"]))));
        assert!(driven(&args(&["helper", "--type=renderer", "--enable-automation"]), None));
        assert!(!driven(&args(&["helper", "--type=renderer"]), Some(&args(&["chrome"]))));
        assert!(!driven(&args(&["helper", "--type=renderer"]), None));
    }

    fn automated(k: &Known) -> Option<bool> {
        match k {
            Known::Browser { automated, .. } => Some(*automated),
            Known::NotBrowser => None,
        }
    }

    #[test]
    fn describe_ties_the_flag_to_the_process_and_to_what_it_started() {
        let d = |path: &str, a: &[&str], parent: Option<&[&str]>| {
            let exe = if path == FIREFOX { "firefox" } else { "Google Chrome" };
            let parent = parent.map(args);
            automated(&describe(path, exe, &args(a), 7, 100, parent.as_deref()))
        };
        // The browser process itself, by its own arguments.
        assert_eq!(d(CHROME, &[CHROME, "--remote-debugging-pipe"], None), Some(true));
        assert_eq!(d(CHROME, &[CHROME], None), Some(false));
        assert_eq!(d(FIREFOX, &[FIREFOX, "-marionette"], None), Some(true));
        assert_eq!(d(FIREFOX, &[FIREFOX, "-P", "work"], None), Some(false));
        // A helper that repeats the flag, and one that leaves it to its browser.
        let renderer = ["helper", "--type=renderer", "--lang=en-US"];
        assert_eq!(d(CHROME_RENDERER, &["helper", "--type=renderer", "--remote-debugging-pipe"], None), Some(true));
        assert_eq!(d(CHROME_RENDERER, &renderer, Some(&[CHROME, "--remote-debugging-port=9222"])), Some(true));
        assert_eq!(d(CHROME_RENDERER, &renderer, Some(&[CHROME])), Some(false));
        assert_eq!(d(CHROME_RENDERER, &renderer, None), Some(false));
        let tab = ["pc", "-isForBrowser", "-prefsHandle", "0:1", "tab"];
        assert_eq!(d(FIREFOX_TAB, &tab, Some(&[FIREFOX, "-headless"])), Some(true));
        assert_eq!(d(FIREFOX_TAB, &tab, Some(&[FIREFOX])), Some(false));
        // A browser's own process isn't driven just because a driven browser started it.
        assert_eq!(d(CHROME, &[CHROME], Some(&[FIREFOX, "-marionette"])), Some(false));
        // The rest of what `identify` used to work out is still worked out.
        let k = describe(FIREFOX, "firefox", &args(&[FIREFOX, "-P", "work", "-marionette"]), 7, 100, None);
        let Known::Browser { kind, start, parent, family, app, profile, content, named, automated, .. } = k else { panic!("a browser") };
        assert_eq!((kind, start, parent, family, app.as_str()), (Kind::Main, 7, 100, Family::Gecko, "/Applications/Firefox.app"));
        assert_eq!((profile.as_deref(), content, named, automated), (Some("work"), false, true, true));
        let Known::Browser { kind, content, named, .. } = describe(FIREFOX_TAB, "firefox", &args(&tab), 7, 100, None) else { panic!() };
        assert_eq!((kind, content, named), (Kind::Tab, true, false), "a Firefox content process waits for its name");
        assert!(matches!(describe("/usr/bin/true", "", &[], 0, 1, None), Known::NotBrowser));
    }

    #[test]
    fn a_process_without_a_listed_browser_is_dropped_not_kept() {
        // 201 belongs to a driven browser, so `group` gave it no browser. Kept,
        // it would be judged by the general limits and closed.
        let mut procs = vec![proc(100), proc(101), proc(201)];
        keep_grouped(&mut procs, &HashMap::from([(100, 100), (101, 100)]));
        assert_eq!(procs.iter().map(|p| (p.pid, p.browser)).collect::<Vec<_>>(), [(100, 100), (101, 100)]);
        let mut procs = vec![proc(201)];
        keep_grouped(&mut procs, &HashMap::new());
        assert!(procs.is_empty());
    }

    #[test]
    fn a_flagged_helper_is_dropped_even_when_its_browser_isnt_driven() {
        let chrome = "/Applications/Google Chrome.app";
        let members = [
            member(10, Kind::Main, 1, chrome),
            member(11, Kind::Tab, 10, chrome),
            Member { automated: true, ..member(12, Kind::Tab, 10, chrome) },
        ];
        let (of, browsers, left_alone) = group(&members);
        assert_eq!(of.keys().copied().collect::<HashSet<_>>(), HashSet::from([10, 11]));
        assert_eq!((browsers.len(), left_alone), (1, 0), "its browser is still listed, and none is counted as left alone");
    }

    #[test]
    fn counts_the_browsers_left_alone() {
        let renderer = &["--type=renderer"];
        let list: [Recorded; 6] = [
            (100, 1, CHROME, &[]),
            (101, 100, CHROME_RENDERER, renderer),
            (200, 1, CHROME, &["--remote-debugging-pipe"]),
            (201, 200, CHROME_RENDERER, renderer),
            (300, 1, FIREFOX, &["-MARIONETTE"]),
            (301, 300, FIREFOX_TAB, &["-isForBrowser", "tab"]),
        ];
        let (browsers, kept, left_alone) = sampled_with_count(&list);
        assert_eq!((browsers.len(), kept.len(), left_alone), (1, 2, 2));
        // Only driven browsers running: nothing listed, and the count says why.
        let (browsers, kept, left_alone) = sampled_with_count(&list[2..]);
        assert_eq!((browsers.len(), kept.len(), left_alone), (0, 0, 2));
        assert_eq!(sampled_with_count(&list[..2]).2, 0);
    }

    /// Stands in for a browser process in the test below: it does nothing
    /// until the test that started it goes away or kills it. Started with
    /// TAB_GUARD_STAND_IN_HELPER naming a second copy of this program, it
    /// starts that as its helper first. Run by hand it returns at once.
    #[test]
    #[ignore]
    fn stand_in_browser() {
        if std::env::var_os("TAB_GUARD_STAND_IN").is_none() {
            return;
        }
        let helper = std::env::var_os("TAB_GUARD_STAND_IN_HELPER").map(|path| {
            std::process::Command::new(path)
                .args(["sampler::tests::stand_in_browser", "--ignored", "--exact", "--", "--type=renderer"])
                .env_remove("TAB_GUARD_STAND_IN_HELPER")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("the stand-in helper starts")
        });
        // Until the parent is gone (then launchd is the parent), or a minute at most.
        for _ in 0..600 {
            if unsafe { libc::getppid() } == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if let Some(mut h) = helper {
            let _ = h.kill();
            let _ = h.wait();
        }
    }

    /// Kills the stand-ins and removes their folder, whatever the test does.
    struct StandIns(Vec<std::process::Child>, std::path::PathBuf);
    impl Drop for StandIns {
        fn drop(&mut self) {
            for c in &mut self.0 {
                let _ = c.kill();
                let _ = c.wait();
            }
            let _ = std::fs::remove_dir_all(&self.1);
        }
    }

    /// The whole of `Sampler::sample`, kernel calls included, on real
    /// processes: copies of this test program placed where a Google Chrome
    /// would be, one started plainly and one with an automation flag, each
    /// with a renderer that doesn't repeat it. The sampler must list the
    /// plain one with its tab and leave the driven one out altogether.
    #[test]
    fn the_sampler_leaves_a_running_driven_browser_out() {
        use std::process::{Command, Stdio};
        let dir = std::env::temp_dir().join(format!("tab-guard-stand-ins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let me = std::env::current_exe().unwrap();
        // Each needs a file of its own. A hard link won't do: the kernel
        // names a process by any one of its file's names (how a Chrome
        // updated while it ran got lost in 1.0.0). On this file system a
        // copy shares its blocks with the original, so it costs nothing.
        let place = |to: &std::path::Path| {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(&me, to).unwrap();
        };
        let mut stand_ins = StandIns(Vec::new(), dir.clone());
        let mut start = |folder: &str, flags: &[&str]| -> (u32, String) {
            let app = dir.join(folder).join("Google Chrome.app");
            let main = app.join("Contents/MacOS/Google Chrome");
            let helper = app.join("Contents/Frameworks/Helper.app/Contents/MacOS/Helper");
            place(&main);
            place(&helper);
            let child = Command::new(&main)
                .args(["sampler::tests::stand_in_browser", "--ignored", "--exact", "--"])
                .args(flags)
                .env("TAB_GUARD_STAND_IN", "1")
                .env("TAB_GUARD_STAND_IN_HELPER", &helper)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("the stand-in starts");
            let pid = child.id();
            stand_ins.0.push(child);
            // As the kernel will name it (the temp folder is behind a symlink).
            (pid, std::fs::canonicalize(&app).unwrap().to_string_lossy().into_owned())
        };
        let (plain, plain_app) = start("plain", &[]);
        let (driven, driven_app) = start("driven", &["--remote-debugging-pipe"]);

        // Each stand-in needs a moment to start its helper.
        let mut sampler = Sampler::new();
        let mut seen = None;
        for _ in 0..100 {
            let (procs, browsers, left_alone) = sampler.sample();
            let helper_up = |app: &str| {
                sampler.known.values().any(|k| matches!(k, Known::Browser { kind: Kind::Tab, app: a, .. } if a == app))
            };
            if helper_up(&plain_app) && helper_up(&driven_app) {
                seen = Some((procs, browsers, left_alone));
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let (procs, browsers, left_alone) = seen.expect("both stand-ins and their helpers were seen within ten seconds");

        // The plain one is a browser with one tab.
        let listed: Vec<&Browser> = browsers.iter().filter(|b| b.app == plain_app).collect();
        assert_eq!(listed.iter().map(|b| b.id).collect::<Vec<_>>(), [plain]);
        let mine: Vec<(Kind, bool)> = procs.iter().filter(|p| p.browser == plain).map(|p| (p.kind, p.pid == plain)).collect();
        assert_eq!(mine.len(), 2, "{mine:?}");
        assert!(mine.contains(&(Kind::Main, true)) && mine.contains(&(Kind::Tab, false)), "{mine:?}");

        // The driven one isn't listed, none of its processes is kept, and it's counted.
        assert!(browsers.iter().all(|b| b.app != driven_app), "{browsers:?}");
        let its: HashSet<u32> = sampler
            .known
            .iter()
            .filter(|(_, k)| matches!(k, Known::Browser { app, .. } if *app == driven_app))
            .map(|(pid, _)| *pid)
            .collect();
        assert_eq!(its.len(), 2, "its main and its helper were both looked at");
        assert!(its.contains(&driven));
        for (pid, k) in sampler.known.iter().filter(|(pid, _)| its.contains(pid)) {
            assert_eq!(automated(k), Some(true), "pid {pid} is known to be driven, the helper through its parent");
        }
        assert!(procs.iter().all(|p| !its.contains(&p.pid) && !its.contains(&p.browser)), "none of its processes is kept");
        assert!(left_alone >= 1);
    }

    fn procargs(argc: i32, exec: &str, pad: usize, argv: &[&str], env: &[&str]) -> Vec<u8> {
        let mut b = argc.to_ne_bytes().to_vec();
        b.extend(exec.as_bytes());
        b.extend(std::iter::repeat_n(0, pad));
        for s in argv.iter().chain(env) {
            b.extend(s.as_bytes());
            b.push(0);
        }
        b
    }

    #[test]
    fn parses_procargs() {
        let buf = procargs(3, "/bin/pc", 5, &["/bin/pc", "-isForBrowser", "tab"], &["HOME=/x"]);
        assert_eq!(parse_procargs(&buf), Some(args(&["/bin/pc", "-isForBrowser", "tab"])));
        // No padding beyond the single terminator.
        let buf = procargs(1, "/bin/a", 1, &["a"], &[]);
        assert_eq!(parse_procargs(&buf), Some(args(&["a"])));
        // argc says more than the buffer holds.
        let buf = procargs(4, "/bin/a", 1, &["a", "b"], &[]);
        assert_eq!(parse_procargs(&buf), None);
        assert_eq!(parse_procargs(&[1, 0]), None);
        assert_eq!(parse_procargs(&(-1i32).to_ne_bytes()), None);
        // The exec path comes first, whether or not the file still exists.
        let buf = procargs(3, "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", 3, &["Google Chrome", "-a", "b"], &[]);
        assert_eq!(parse_exec_path(&buf).as_deref(), Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
        assert_eq!(parse_exec_path(&procargs(1, "", 1, &["a"], &[])), None);
        assert_eq!(parse_exec_path(&[1, 0]), None);
    }

    #[test]
    fn growth_needs_twenty_seconds_of_history() {
        let t0 = Instant::now();
        let mut h = VecDeque::from([(t0, 500)]);
        assert_eq!(growth_mb_per_min(&h), 0.0);
        h.push_back((t0 + Duration::from_secs(10), 600));
        assert_eq!(growth_mb_per_min(&h), 0.0);
        h.push_back((t0 + Duration::from_secs(120), 700));
        assert!((growth_mb_per_min(&h) - 100.0).abs() < 1e-9);
        // Shrinking reads as negative growth.
        let h = VecDeque::from([(t0, 800), (t0 + Duration::from_secs(60), 500)]);
        assert!((growth_mb_per_min(&h) + 300.0).abs() < 1e-9);
        assert_eq!(growth_mb_per_min(&VecDeque::new()), 0.0);
    }

    #[test]
    fn sees_its_own_process_but_not_as_a_browser() {
        let me = std::process::id();
        let path = pid_path(me).expect("own path");
        assert!(browser_app(&path).is_none());
        let ri = rusage(me).expect("own rusage");
        assert!(ri.ri_phys_footprint > 0);
        assert!(ri.ri_lifetime_max_phys_footprint >= ri.ri_phys_footprint / 2, "the kernel keeps a peak");
        assert_eq!(parent_pid(me), unsafe { libc::getppid() } as u32);
        let args = proc_args(me).expect("own args");
        assert!(!args.is_empty());
        let exec = exec_path(me).expect("own exec path");
        assert!(exec.ends_with(path.rsplit('/').next().unwrap()), "{exec} vs {path}");
        let mut buf = Vec::new();
        list_pids(&mut buf);
        assert!(buf.contains(&(me as libc::pid_t)));
    }

    /// Needs Firefox running: `cargo test live_sample -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_sample() {
        let mut s = Sampler::new();
        s.sample();
        std::thread::sleep(Duration::from_secs(1));
        let (procs, browsers, left_alone) = s.sample();
        let total: u64 = procs.iter().map(|p| p.mem_mb).sum();
        let tabs = procs.iter().filter(|p| p.kind == Kind::Tab).count();
        println!("{} browser processes, {tabs} tabs, {total} MB; {left_alone} more browsers left alone", procs.len());
        for b in &browsers {
            let n = procs.iter().filter(|p| p.browser == b.id).count();
            println!("{} ({}): {n} processes, {}", b.name, b.id, b.app);
            for p in procs.iter().filter(|p| p.browser == b.id && p.kind != Kind::Other) {
                println!("    {:>6} {:?} {} MB (peak {}) {}", p.pid, p.kind, p.mem_mb, p.peak_mb, p.site.as_deref().unwrap_or(""));
            }
        }
        for p in procs.iter().take(8) {
            println!("{:>6} {:?} {} MB cpu {:.1}% age {}s", p.pid, p.kind, p.mem_mb, p.cpu, p.age_secs);
        }
        assert!(tabs > 0, "is Firefox running?");
    }

    /// `cargo test --release bench_sample -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_sample() {
        let mut s = Sampler::new();
        let t = Instant::now();
        s.sample();
        println!("first sample: {:?}", t.elapsed());
        let t = Instant::now();
        for _ in 0..20 {
            s.sample();
        }
        println!("steady sample: {:?} each", t.elapsed() / 20);
    }
}
