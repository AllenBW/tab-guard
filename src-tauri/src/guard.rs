//! Tab Guard's state between checks: settings, spared tabs, the activity
//! log, the record of closes, the cooldown, and the whole-browser limit's
//! back-off for each browser. `pass` runs one check's bookkeeping. Nothing here touches Tauri,
//! so it can be tested directly.

use crate::closes::{CloseLog, CloseRecord, Why};
use crate::config::Config;
use crate::engine::{self, gb, Row, Status};
use crate::sampler::{Browser, Family, Kind, Proc};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub const MAX_EVENTS: usize = 300;

/// A close's record waits this long for its browser's total to be read
/// again, so it can say what the close freed: at the first check after, about
/// 15 seconds later with the window closed. Long enough for the process to be
/// gone (it's forced after 3 seconds), short enough that little else changes.
pub const SETTLE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    /// Unix seconds.
    pub at: u64,
    /// "closed", "would-close", "warn", "info"
    pub kind: &'static str,
    pub text: String,
}

/// One running browser, for the window and the menu bar.
#[derive(Debug, Clone, Serialize)]
pub struct BrowserSummary {
    pub id: u32,
    pub name: String,
    pub family: Family,
    /// The app bundle, for opening about:processes in the right one.
    #[serde(skip)]
    pub app: String,
    pub total_mb: u64,
    pub tab_count: usize,
    /// Whether it names its tab processes after their sites (see
    /// `sampler::gecko_content`): true once any of them carries one.
    pub sites: bool,
}

/// How far back each site's closes are counted, for the process list to
/// point out the ones that keep coming back: a week.
pub const REPEAT_WINDOW_SECS: u64 = 7 * 24 * 3600;

#[derive(Debug, Clone, Default, Serialize)]
pub struct Snapshot {
    pub browser_running: bool,
    /// How many browsers are running that Tab Guard leaves alone because a
    /// test tool is driving them (see `sampler::group`). They're in none of
    /// the figures below.
    pub left_alone: usize,
    /// Every browser together.
    pub total_mb: u64,
    pub tab_count: usize,
    pub flagged: usize,
    pub over: usize,
    pub rows: Vec<Row>,
    /// The browsers running, oldest first. Usually just one.
    pub browsers: Vec<BrowserSummary>,
    /// Seconds until another close is allowed, if a cooldown is running.
    pub cooldown_secs: u64,
    /// Why the whole-browser limit is paused, and until when, if it is (for
    /// any browser).
    pub total_hold: Option<String>,
    pub checked_at: u64,
}

/// A browser whose limits can be set in the window.
#[derive(Debug, Serialize, PartialEq)]
pub struct LimitTarget {
    /// `Browser::key`, as in `Config::browser_limits`.
    pub key: String,
    pub name: String,
    pub running: bool,
    /// Whether it has limits of its own yet.
    pub own: bool,
}

#[derive(Serialize)]
pub struct View {
    pub config: Config,
    pub snapshot: Snapshot,
    /// Running copies first (oldest first), then ones with saved limits.
    pub limit_targets: Vec<LimitTarget>,
    pub events: Vec<Event>,
    pub spared: Vec<u32>,
    pub log_path: String,
    /// Goes up whenever the record of closes changes, so the window knows
    /// when to ask for it again.
    pub closes_rev: u64,
    pub closes_path: String,
    /// How often each site was closed in the last week, for the process
    /// list to point out the ones that keep coming back.
    pub site_closes: BTreeMap<String, usize>,
}

/// The record of closes, for the window.
#[derive(Serialize)]
pub struct ClosesView {
    /// Newest first, up to the number asked for.
    pub records: Vec<CloseRecord>,
    /// How many are kept in all.
    pub total: usize,
}

/// What a pass closed, for the caller to report.
#[derive(Debug, PartialEq)]
pub struct Closed {
    pub pid: u32,
    pub mem_mb: u64,
    /// The name of the browser it belonged to.
    pub browser: String,
    /// The site it held, if the browser said.
    pub site: Option<String>,
}

/// "linkedin.com, 2.1 GB", or just "2.1 GB" when the site isn't known.
fn sized(p: &Proc) -> String {
    match &p.site {
        Some(site) => format!("{site}, {}", gb(p.mem_mb)),
        None => gb(p.mem_mb),
    }
}

/// The whole-browser limit's state for one browser.
#[derive(Default)]
struct TotalLimit {
    /// When each close for this limit in the last hour happened.
    closes: VecDeque<Instant>,
    /// The latest close, still to be judged: (when, this browser's total just
    /// before, the tab's size).
    unjudged: Option<(Instant, u64, u64)>,
    /// Paused until then; the text says why.
    hold: Option<(Instant, String)>,
}

pub struct Guard {
    pub config: Config,
    /// Where settings are saved; None in tests.
    config_dir: Option<PathBuf>,
    /// The activity log file; None in tests.
    log_path: Option<PathBuf>,
    spared: HashSet<u32>,
    events: VecDeque<Event>,
    /// (pid, status) pairs already written to the activity log.
    logged: HashSet<(u32, Status)>,
    last_close: Option<Instant>,
    /// The whole-browser limit, for each browser by browser id.
    limits: HashMap<u32, TotalLimit>,
    /// The browsers seen in the latest check.
    browsers: Vec<Browser>,
    /// How many more were running but left alone, for the snapshot. Set
    /// before each `pass`.
    pub left_alone: usize,
    closes: CloseLog,
    /// Closes whose records are waiting out `SETTLE`: (when, browser id, record).
    settling: Vec<(Instant, u32, CloseRecord)>,
    closes_rev: u64,
    /// A failure to write the record has been logged; once is enough.
    closes_failed: bool,
    pub snapshot: Snapshot,
}

/// When "Until 6 in the morning" ends: the next 6:00, local time. Paused
/// after midnight, that's the same day.
pub fn next_morning(now_unix: u64) -> u64 {
    let t = now_unix as libc::time_t;
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    if tm.tm_hour >= 6 {
        tm.tm_mday += 1;
    }
    tm.tm_hour = 6;
    tm.tm_min = 0;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    unsafe { libc::mktime(&mut tm) as u64 }
}

/// "14:30", or "tomorrow 06:00" when it's on a later day.
pub fn pause_end_text(until: u64, now_unix: u64) -> String {
    let (end, now) = (local_time(until), local_time(now_unix));
    let day = if end[..10] == now[..10] { "" } else { "tomorrow " };
    format!("{day}{}", &end[11..16])
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// "2026-10-26 21:30:05" in the Mac's time zone, for the log file.
pub fn local_time(unix: u64) -> String {
    let t = unix as libc::time_t;
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

impl Guard {
    pub fn new(config: Config, config_dir: Option<PathBuf>, log_path: Option<PathBuf>) -> Self {
        let closes = CloseLog::load(config_dir.as_ref().map(|d| d.join("closes.jsonl")));
        Guard {
            config,
            config_dir,
            log_path,
            closes,
            settling: Vec::new(),
            closes_rev: 0,
            closes_failed: false,
            spared: HashSet::new(),
            events: VecDeque::new(),
            logged: HashSet::new(),
            last_close: None,
            limits: HashMap::new(),
            browsers: Vec::new(),
            left_alone: 0,
            snapshot: Snapshot::default(),
        }
    }

    pub fn push_event(&mut self, kind: &'static str, text: String) {
        let at = unix_now();
        if let Some(path) = &self.log_path {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{} {kind}: {text}", local_time(at));
            }
        }
        self.events.push_front(Event { at, kind, text });
        self.events.truncate(MAX_EVENTS);
    }

    #[cfg(test)]
    pub fn events(&self) -> impl Iterator<Item = &Event> {
        self.events.iter()
    }

    pub fn apply_config(&mut self, cfg: Config) {
        let cfg = cfg.sanitized();
        let old = self.config.clone();
        if (old.enabled, old.paused_until) != (cfg.enabled, cfg.paused_until) {
            let text = match (cfg.enabled, cfg.paused_until) {
                (true, _) => "Tab Guard turned on".to_string(),
                (false, Some(until)) => format!("Tab Guard paused until {}", pause_end_text(until, unix_now())),
                (false, None) => "Tab Guard paused until you turn it back on".to_string(),
            };
            self.push_event("info", text);
        }
        if old.mode != cfg.mode {
            self.push_event("info", format!("Mode changed to “{}”", cfg.mode.label()));
        }
        // New whole-browser settings get a fresh start. The hourly count
        // stays, so the cap still holds.
        let total_changed = (old.total_mb, old.total_backoff_mins, old.total_max_per_hour)
            != (cfg.total_mb, cfg.total_backoff_mins, cfg.total_max_per_hour)
            || old.browser_limits != cfg.browser_limits;
        if total_changed {
            let mut ended = false;
            for lim in self.limits.values_mut() {
                ended |= lim.hold.take().is_some();
                lim.unjudged = None;
            }
            if ended {
                self.push_event("info", "The whole-browser limit is back on, with your new settings".into());
            }
        }
        if let Some(dir) = self.config_dir.clone() {
            if let Err(e) = cfg.save(&dir) {
                self.push_event("info", format!("Couldn't save settings: {e}"));
            }
        }
        // Re-log flags under new rules; a change elsewhere (a notification
        // setting, say) leaves the log alone.
        let rules_changed = (old.enabled, old.mode, old.warn_mb, old.kill_mb, old.total_mb, old.total_min_victim_mb, old.prefer_idle)
            != (cfg.enabled, cfg.mode, cfg.warn_mb, cfg.kill_mb, cfg.total_mb, cfg.total_min_victim_mb, cfg.prefer_idle)
            || old.idle_cpu_percent != cfg.idle_cpu_percent
            || old.browser_limits != cfg.browser_limits;
        self.config = cfg;
        if rules_changed {
            self.logged.clear();
        }
    }

    /// Turn back on when a timed pause is over. True if it did.
    pub fn resume_if_due(&mut self, now_unix: u64) -> bool {
        match self.config.paused_until {
            Some(until) if !self.config.enabled && now_unix >= until => {
                self.config.enabled = true;
                self.config.paused_until = None;
                if let Some(dir) = self.config_dir.clone() {
                    if let Err(e) = self.config.save(&dir) {
                        self.push_event("info", format!("Couldn't save settings: {e}"));
                    }
                }
                self.push_event("info", "Your pause is over: Tab Guard is back on".into());
                // Re-log flags now that they count again.
                self.logged.clear();
                true
            }
            _ => false,
        }
    }

    /// Start the record of a close. It's kept once `SETTLE` has passed.
    fn record_close(&mut self, p: &Proc, why: Why, limit_mb: Option<u64>, browser_mb: u64, browser_tabs: usize, now: Instant) {
        let tenth = |x: f64| (x * 10.0).round() / 10.0;
        let record = CloseRecord {
            at: unix_now(),
            browser: self.browsers.iter().find(|b| b.id == p.browser).map_or("Browser".into(), |b| b.name.clone()),
            site: p.site.clone(),
            pid: p.pid,
            why,
            limit_mb,
            mem_mb: p.mem_mb,
            peak_mb: p.peak_mb,
            cpu: tenth(p.cpu as f64) as f32,
            age_secs: p.age_secs,
            growth_mb_per_min: tenth(p.growth_mb_per_min),
            trail: p.trail.clone(),
            browser_mb,
            browser_tabs,
            browser_after_mb: None,
        };
        self.settling.push((now, p.browser, record));
        self.closes_rev += 1;
    }

    fn keep_record(&mut self, record: CloseRecord) {
        self.closes_rev += 1;
        if let Err(e) = self.closes.push(record) {
            if !std::mem::replace(&mut self.closes_failed, true) {
                self.push_event("info", format!("Couldn't write the record of closes: {e}"));
            }
        }
    }

    /// Keep the records that have waited out `SETTLE`, with what their
    /// browsers use now (`totals`, by browser id).
    fn settle(&mut self, totals: &HashMap<u32, u64>, now: Instant) {
        let (due, waiting) =
            std::mem::take(&mut self.settling).into_iter().partition(|(at, ..)| now.duration_since(*at) >= SETTLE);
        self.settling = waiting;
        for (_, browser, mut record) in due {
            record.browser_after_mb = totals.get(&browser).copied();
            self.keep_record(record);
        }
    }

    /// Keep the records still waiting, as they are. For when Tab Guard quits.
    pub fn flush_closes(&mut self) {
        for (_, _, record) in std::mem::take(&mut self.settling) {
            self.keep_record(record);
        }
    }

    /// How many times each known site was closed in the `REPEAT_WINDOW_SECS`
    /// before `now_unix`.
    pub fn site_closes(&self, now_unix: u64) -> BTreeMap<String, usize> {
        let since = now_unix.saturating_sub(REPEAT_WINDOW_SECS);
        let waiting = self.settling.iter().map(|(_, _, r)| r);
        // Newest first, so the walk stops at the first record that's too old.
        let recent = waiting.chain(self.closes.newest().take_while(|r| r.at >= since));
        let mut counts = BTreeMap::new();
        for site in recent.filter(|r| r.at >= since).filter_map(|r| r.site.as_ref()) {
            *counts.entry(site.clone()).or_default() += 1;
        }
        counts
    }

    /// The newest `limit` closes, newest first.
    pub fn closes(&self, limit: usize) -> ClosesView {
        let waiting = self.settling.iter().rev().map(|(_, _, r)| r);
        ClosesView {
            records: waiting.chain(self.closes.newest()).take(limit).cloned().collect(),
            total: self.settling.len() + self.closes.len(),
        }
    }

    fn cooldown_left(&self, now: Instant) -> Duration {
        let cooldown = Duration::from_secs(self.config.kill_cooldown_secs);
        self.last_close.map(|t| cooldown.saturating_sub(now.duration_since(t))).unwrap_or_default()
    }

    /// " for Firefox Nightly" when more than one browser is running, so
    /// messages say which one they mean; otherwise nothing.
    fn which(&self, browser: u32) -> String {
        match self.browsers.iter().find(|b| b.id == browser) {
            Some(b) if self.browsers.len() > 1 => format!(" for {}", b.name),
            _ => String::new(),
        }
    }

    /// "tab process 123", or "Firefox Nightly tab process 123" when more
    /// than one browser is running.
    fn tab_name(&self, browser: u32, pid: u32) -> String {
        match self.browsers.iter().find(|b| b.id == browser) {
            Some(b) if self.browsers.len() > 1 => format!("{} tab process {pid}", b.name),
            _ => format!("tab process {pid}"),
        }
    }

    fn hold_total(&mut self, lim: &mut TotalLimit, b: &Browser, until: Instant, now: Instant, why: String) {
        let at = local_time(unix_now() + until.saturating_duration_since(now).as_secs());
        let text = format!("Whole-browser limit{} paused until {}: {why}", self.which(b.id), &at[11..16]);
        self.push_event("info", text.clone());
        lim.hold = Some((until, text));
        // A close judged after the pause would be judged against stale figures.
        lim.unjudged = None;
    }

    /// Pause the whole-browser limit for one browser when closing its tabs
    /// isn't bringing it down, or when it has closed its hourly maximum.
    /// Browsers keep some memory no tab close can free, so a limit set below
    /// that would otherwise close a tab every cooldown, forever.
    fn update_total_hold(&mut self, b: &Browser, total_mb: u64, now: Instant) {
        let mut lim = self.limits.remove(&b.id).unwrap_or_default();
        self.judge_total(&mut lim, b, total_mb, now);
        self.limits.insert(b.id, lim);
    }

    fn judge_total(&mut self, lim: &mut TotalLimit, b: &Browser, total_mb: u64, now: Instant) {
        let hour = Duration::from_secs(3600);
        while lim.closes.front().is_some_and(|t| now.duration_since(*t) >= hour) {
            lim.closes.pop_front();
        }
        if let Some((until, _)) = &lim.hold {
            if now < *until {
                return;
            }
            lim.hold = None;
            self.push_event("info", format!("The whole-browser limit{} is back on", self.which(b.id)));
        }
        let cfg = self.config.clone();
        // This browser's own limit, which the rule that picks the tab uses too.
        let limit = cfg.limits_for(&b.key).total_mb;
        let over = limit > 0 && total_mb > limit;

        // Judge the last close once the cooldown is up, just before the
        // rule would pick another tab. It helped if this browser is under the
        // limit, or down by at least half of what the tab was using.
        if let Some((at, before, freed)) = lim.unjudged {
            if now.duration_since(at) >= Duration::from_secs(cfg.kill_cooldown_secs) {
                lim.unjudged = None;
                let dropped = before.saturating_sub(total_mb);
                if over && dropped < freed / 2 && cfg.total_backoff_mins > 0 {
                    let until = now + Duration::from_secs(cfg.total_backoff_mins * 60);
                    let why = format!(
                        "closing a {} tab process didn't lower {}'s total ({} before, {} now)",
                        gb(freed),
                        b.name,
                        gb(before),
                        gb(total_mb)
                    );
                    self.hold_total(lim, b, until, now, why);
                    return;
                }
            }
        }

        let cap = cfg.total_max_per_hour as usize;
        if over && cap > 0 && lim.closes.len() >= cap {
            let until = lim.closes[lim.closes.len() - cap] + hour;
            let why = format!("it has closed {cap} tab{} in the last hour", if cap == 1 { "" } else { "s" });
            self.hold_total(lim, b, until, now, why);
        }
    }

    /// One check: judge `procs` (biggest first) from the browsers
    /// in `browsers`, log what's new, close at most one tab through `close`,
    /// and update the snapshot.
    pub fn pass(
        &mut self,
        procs: &[Proc],
        browsers: &[Browser],
        now: Instant,
        close: &mut dyn FnMut(u32),
    ) -> Option<Closed> {
        self.browsers = browsers.to_vec();
        // A browser that quit takes its pauses and hourly count with it.
        self.limits.retain(|id, _| browsers.iter().any(|b| b.id == *id));
        // A pause ends on time whatever the mode, so Watch only doesn't keep it alive.
        let ended: Vec<u32> = self
            .limits
            .iter_mut()
            .filter(|(_, lim)| lim.hold.as_ref().is_some_and(|(until, _)| now >= *until))
            .map(|(id, lim)| {
                lim.hold = None;
                *id
            })
            .collect();
        for id in ended {
            self.push_event("info", format!("The whole-browser limit{} is back on", self.which(id)));
        }
        let totals = engine::totals(procs);
        self.settle(&totals, now);
        // Only a closing mode builds up whole-browser closes to judge.
        if self.config.enabled && self.config.mode.closes() {
            for b in browsers {
                self.update_total_hold(b, totals.get(&b.id).copied().unwrap_or(0), now);
            }
        }
        let can_close = self.cooldown_left(now).is_zero();
        let held: HashSet<u32> =
            self.limits.iter().filter(|(_, lim)| lim.hold.is_some()).map(|(id, _)| *id).collect();
        let eval = engine::evaluate(&self.config, procs, browsers, &self.spared, can_close, &held);

        // Forget processes that are gone.
        let alive: HashSet<u32> = procs.iter().map(|p| p.pid).collect();
        self.spared.retain(|p| alive.contains(p));
        self.logged.retain(|(p, _)| alive.contains(p));

        for row in &eval.rows {
            if !matches!(row.status, Status::Warn | Status::Over) || self.logged.contains(&(row.proc.pid, row.status)) {
                continue;
            }
            if eval.close.as_ref().is_some_and(|(pid, _)| *pid == row.proc.pid) {
                continue; // logged as "closed" below
            }
            self.logged.insert((row.proc.pid, row.status));
            let reason = row.reason.clone().unwrap_or_default();
            let (kind, verb) = match (row.status, row.action.as_deref()) {
                (Status::Over, Some("Would close")) => ("would-close", "Would close"),
                (Status::Over, _) => ("warn", "Next to close"),
                _ => ("warn", "Flagged"),
            };
            let name = self.tab_name(row.proc.browser, row.proc.pid);
            self.push_event(kind, format!("{verb} {name} ({}): {reason}", sized(&row.proc)));
        }

        let mut closed = None;
        if let Some((pid, reason)) = &eval.close {
            let p = procs.iter().find(|p| p.pid == *pid).expect("the tab to close is one of the sampled ones");
            let (mem_mb, browser) = (p.mem_mb, p.browser);
            close(*pid);
            self.last_close = Some(now);
            let before = totals.get(&browser).copied().unwrap_or(0);
            if eval.close_by_total {
                let lim = self.limits.entry(browser).or_default();
                lim.closes.push_back(now);
                lim.unjudged = Some((now, before, mem_mb));
            }
            let limits = self.config.limits_for(browsers.iter().find(|b| b.id == browser).map_or("", |b| &b.key));
            let (why, limit_mb) =
                if eval.close_by_total { (Why::WholeBrowser, limits.total_mb) } else { (Why::PerTab, limits.kill_mb) };
            let tabs = procs.iter().filter(|q| q.browser == browser && q.kind == Kind::Tab).count();
            self.record_close(p, why, Some(limit_mb), before, tabs, now);
            let name = self.tab_name(browser, *pid);
            self.push_event("closed", format!("Closed {name} ({}): {reason}", sized(p)));
            let browser = browsers.iter().find(|b| b.id == browser).map_or("browser".into(), |b| b.name.clone());
            closed = Some(Closed { pid: *pid, mem_mb, browser, site: p.site.clone() });
        }

        let is_tab = |r: &&Row| r.proc.kind == Kind::Tab;
        let tabs = eval.rows.iter().filter(is_tab);
        // Holds in the order the browsers are listed.
        let holds: Vec<&str> = browsers
            .iter()
            .filter_map(|b| self.limits.get(&b.id)?.hold.as_ref().map(|(_, text)| text.as_str()))
            .collect();
        self.snapshot = Snapshot {
            browser_running: !procs.is_empty(),
            left_alone: self.left_alone,
            total_mb: eval.total_mb,
            tab_count: tabs.clone().count(),
            flagged: tabs.clone().filter(|r| r.status == Status::Warn).count(),
            over: tabs.filter(|r| r.status == Status::Over).count(),
            browsers: browsers
                .iter()
                .map(|b| BrowserSummary {
                    id: b.id,
                    name: b.name.clone(),
                    family: b.family,
                    app: b.app.clone(),
                    total_mb: totals.get(&b.id).copied().unwrap_or(0),
                    tab_count: eval.rows.iter().filter(is_tab).filter(|r| r.proc.browser == b.id).count(),
                    sites: eval.rows.iter().any(|r| r.proc.browser == b.id && r.proc.site.is_some()),
                })
                .collect(),
            rows: eval.rows,
            cooldown_secs: self.cooldown_left(now).as_secs(),
            total_hold: (!holds.is_empty()).then(|| holds.join(". ")),
            checked_at: unix_now(),
        };
        closed
    }

    /// The user closing a tab from the window. Only tabs in the latest check
    /// can be closed, so a stale or reused pid is never signalled.
    pub fn close_by_user(&mut self, pid: u32, close: &mut dyn FnMut(u32)) -> Result<(), String> {
        let row = self
            .snapshot
            .rows
            .iter()
            .find(|r| r.proc.pid == pid && r.proc.kind == Kind::Tab)
            .cloned()
            .ok_or("That tab process is gone, or isn't a browser tab")?;
        close(pid);
        let summary = self.snapshot.browsers.iter().find(|b| b.id == row.proc.browser);
        let (browser_mb, tabs) = summary.map_or((0, 0), |b| (b.total_mb, b.tab_count));
        self.record_close(&row.proc, Why::User, None, browser_mb, tabs, Instant::now());
        let name = self.tab_name(row.proc.browser, pid);
        self.push_event("closed", format!("You closed {name} ({})", sized(&row.proc)));
        Ok(())
    }

    pub fn set_spared(&mut self, pid: u32, spared: bool) {
        if spared {
            if self.spared.insert(pid) {
                self.push_event("info", format!("Sparing tab process {pid} until it exits or Tab Guard restarts"));
            }
        } else if self.spared.remove(&pid) {
            self.push_event("info", format!("Stopped sparing tab process {pid}"));
        }
    }

    pub fn view(&self) -> View {
        let mut limit_targets: Vec<LimitTarget> = Vec::new();
        let running = self.browsers.iter().map(|b| (b.key.as_str(), true));
        let saved = self.config.browser_limits.keys().map(|k| (k.as_str(), false));
        for (key, running) in running.chain(saved) {
            if !limit_targets.iter().any(|t| t.key == key) {
                limit_targets.push(LimitTarget {
                    key: key.to_string(),
                    name: crate::sampler::key_name(key),
                    running,
                    own: self.config.browser_limits.contains_key(key),
                });
            }
        }
        View {
            config: self.config.clone(),
            snapshot: self.snapshot.clone(),
            limit_targets,
            events: self.events.iter().cloned().collect(),
            spared: self.spared.iter().copied().collect(),
            log_path: self.log_path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            closes_rev: self.closes_rev,
            closes_path: self.closes.path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            site_closes: self.site_closes(unix_now()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Mode;

    fn tab(pid: u32, mem_mb: u64) -> Proc {
        Proc {
            pid,
            browser: 0,
            kind: Kind::Tab,
            mem_mb,
            cpu: 0.0,
            age_secs: 60,
            growth_mb_per_min: 0.0,
            peak_mb: mem_mb,
            site: None,
            trail: vec![(0, mem_mb)],
        }
    }

    /// A tab process Firefox has named after its site.
    fn site_tab(pid: u32, mem_mb: u64, site: &str) -> Proc {
        Proc { site: Some(site.into()), ..tab(pid, mem_mb) }
    }

    fn browser(id: u32, name: &str) -> Browser {
        let app = format!("/Applications/{name}.app");
        let family = if name.contains("Chrome") { Family::Chromium } else { Family::Gecko };
        Browser { id, name: name.into(), family, key: app.clone(), app }
    }

    /// The one Firefox most tests run with.
    fn firefox() -> Vec<Browser> {
        vec![browser(0, "Firefox")]
    }

    fn guard(mode: Mode) -> Guard {
        Guard::new(Config { mode, ..Config::default() }, None, None)
    }

    /// Run a pass and return the pids it closed.
    fn run(g: &mut Guard, procs: &[Proc], now: Instant) -> Vec<u32> {
        let mut closed = Vec::new();
        g.pass(procs, &firefox(), now, &mut |pid| closed.push(pid));
        closed
    }

    fn kinds(g: &Guard) -> Vec<&'static str> {
        g.events().map(|e| e.kind).collect()
    }

    #[test]
    fn watch_mode_logs_once_and_closes_nothing() {
        let mut g = guard(Mode::Watch);
        let procs = [tab(1, 2500), tab(2, 1200)];
        let t = Instant::now();
        assert!(run(&mut g, &procs, t).is_empty());
        assert_eq!(kinds(&g), ["warn", "would-close"]);
        // The same flags on later passes aren't logged again.
        run(&mut g, &procs, t + Duration::from_secs(15));
        run(&mut g, &procs, t + Duration::from_secs(30));
        assert_eq!(g.events().count(), 2);
        assert_eq!(g.snapshot.over, 1);
        assert_eq!(g.snapshot.flagged, 1);
    }

    #[test]
    fn closes_one_per_cooldown() {
        let mut g = guard(Mode::Close);
        let procs = [tab(1, 3000), tab(2, 2500)];
        let t = Instant::now();
        assert_eq!(run(&mut g, &procs, t), [1]);
        assert_eq!(g.snapshot.cooldown_secs, 60);
        // pid 1 is gone; pid 2 waits out the cooldown.
        let after = [tab(2, 2500)];
        assert!(run(&mut g, &after, t + Duration::from_secs(30)).is_empty());
        assert_eq!(g.snapshot.cooldown_secs, 30);
        assert_eq!(run(&mut g, &after, t + Duration::from_secs(61)), [2]);
        assert_eq!(kinds(&g).iter().filter(|k| **k == "closed").count(), 2);
    }

    #[test]
    fn pass_reports_what_it_closed() {
        let mut g = guard(Mode::WarnThenClose);
        let closed = g.pass(&[tab(7, 2100)], &firefox(), Instant::now(), &mut |_| {});
        assert_eq!(closed, Some(Closed { pid: 7, mem_mb: 2100, browser: "Firefox".into(), site: None }));
        assert!(g.events().next().unwrap().text.contains("Closed tab process 7 (2.1 GB)"));
    }

    #[test]
    fn a_known_site_is_named_in_the_log_and_the_report() {
        let mut g = guard(Mode::WarnThenClose);
        let t = Instant::now();
        let procs = [site_tab(7, 2100, "linkedin.com"), site_tab(8, 1100, "example.org")];
        let closed = g.pass(&procs, &firefox(), t, &mut |_| {}).unwrap();
        assert_eq!(closed.site.as_deref(), Some("linkedin.com"));
        let texts: Vec<&str> = g.events().map(|e| e.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Closed tab process 7 (linkedin.com, 2.1 GB): Over the 2.0 GB per-tab limit",
                "Flagged tab process 8 (example.org, 1.1 GB): Past the 1.0 GB warning level",
            ]
        );
        g.close_by_user(8, &mut |_| {}).unwrap();
        assert_eq!(g.events().next().unwrap().text, "You closed tab process 8 (example.org, 1.1 GB)");
    }

    #[test]
    fn a_close_is_recorded_with_what_it_freed() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        let big = Proc {
            cpu: 41.26,
            age_secs: 310,
            growth_mb_per_min: 380.04,
            peak_mb: 2300,
            trail: vec![(60, 1700), (0, 2100)],
            ..site_tab(7, 2100, "linkedin.com")
        };
        let main = Proc { kind: Kind::Main, ..tab(1, 900) };
        assert_eq!(run(&mut g, &[big, tab(8, 500), main.clone()], t), [7]);
        // Listed straight away, before what it freed is known.
        let view = g.closes(10);
        assert_eq!((view.total, view.records.len()), (1, 1));
        assert_eq!(view.records[0].browser_after_mb, None);
        let rev = g.view().closes_rev;

        // Too soon to tell; then the first check after SETTLE reads the total again.
        run(&mut g, &[tab(8, 500), main.clone()], t + secs(3));
        assert_eq!(g.closes(10).records[0].browser_after_mb, None);
        run(&mut g, &[tab(8, 520), main], t + secs(15));
        let r = g.closes(10).records.remove(0);
        assert!(g.view().closes_rev > rev, "the window is told to read it again");
        assert!(r.at > 0);
        assert_eq!(
            CloseRecord { at: 0, ..r },
            CloseRecord {
                at: 0,
                browser: "Firefox".into(),
                site: Some("linkedin.com".into()),
                pid: 7,
                why: Why::PerTab,
                limit_mb: Some(2048),
                mem_mb: 2100,
                peak_mb: 2300,
                cpu: 41.3,
                age_secs: 310,
                growth_mb_per_min: 380.0,
                trail: vec![(60, 1700), (0, 2100)],
                browser_mb: 3500,
                browser_tabs: 2,
                browser_after_mb: Some(1420),
            }
        );
    }

    #[test]
    fn whole_browser_and_user_closes_are_recorded_too() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        assert_eq!(run(&mut g, &crowd(&[], 0), t), [1]);
        g.close_by_user(2, &mut |_| {}).unwrap();
        // Firefox quits before either has settled: nothing to say about what they freed.
        g.pass(&[], &[], t + secs(20), &mut |_| {});
        let view = g.closes(10);
        let got: Vec<_> = view.records.iter().map(|r| (r.pid, r.why, r.limit_mb, r.browser_mb, r.browser_after_mb)).collect();
        assert_eq!(got, [(2, Why::User, None, 10800, None), (1, Why::WholeBrowser, Some(8192), 10800, None)]);
        assert_eq!(view.records[0].browser_tabs, 12);
        assert_eq!(g.closes(1).records.len(), 1);
        assert_eq!(g.closes(1).total, 2);
    }

    #[test]
    fn counts_each_sites_closes_this_week() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        for i in 0..3u64 {
            let procs = [site_tab(10 + i as u32, 2100, "linkedin.com"), site_tab(50, 300, "example.org"), tab(60, 300)];
            run(&mut g, &procs, t + secs(61 * i));
        }
        g.close_by_user(50, &mut |_| {}).unwrap();
        g.close_by_user(60, &mut |_| {}).unwrap();
        let now = unix_now();
        let counts = g.site_closes(now);
        assert_eq!(counts.get("linkedin.com"), Some(&3), "settled or still waiting");
        assert_eq!(counts.get("example.org"), Some(&1));
        assert_eq!(counts.len(), 2, "a close without a site isn't counted");
        assert_eq!(g.view().site_closes, counts);
        assert!(g.site_closes(now + REPEAT_WINDOW_SECS + 60).is_empty(), "a week later they've aged out");
        // The window is told which browsers name their sites.
        assert!(g.snapshot.browsers[0].sites);
        run(&mut g, &[tab(60, 300)], t + secs(400));
        assert!(!g.snapshot.browsers[0].sites);
    }

    #[test]
    fn quitting_keeps_the_records_still_waiting() {
        let dir = std::env::temp_dir().join(format!("tab-guard-quit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut g = Guard::new(Config { mode: Mode::Close, ..Config::default() }, Some(dir.clone()), None);
        run(&mut g, &[site_tab(7, 2100, "linkedin.com")], Instant::now());
        assert!(!dir.join("closes.jsonl").exists(), "not written until it settles");
        g.flush_closes();
        let text = std::fs::read_to_string(dir.join("closes.jsonl")).unwrap();
        assert!(text.contains(r#""site":"linkedin.com""#) && text.contains(r#""browser_after_mb":null"#), "{text}");
        // The next launch reads it back.
        let g = Guard::new(Config::default(), Some(dir.clone()), None);
        assert_eq!(g.closes(10).records[0].pid, 7);
        assert!(g.view().closes_path.ends_with("closes.jsonl"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mode_change_relogs_under_new_rules() {
        let mut g = guard(Mode::Watch);
        let procs = [tab(1, 2500)];
        let t = Instant::now();
        run(&mut g, &procs, t);
        g.apply_config(Config { mode: Mode::Close, ..g.config.clone() });
        assert_eq!(g.events().next().unwrap().text, "Mode changed to “Close at limit”");
        assert_eq!(run(&mut g, &procs, t + Duration::from_secs(1)), [1]);
    }

    #[test]
    fn pausing_stops_closing() {
        let mut g = guard(Mode::Close);
        g.apply_config(Config { enabled: false, ..g.config.clone() });
        assert_eq!(g.events().next().unwrap().text, "Tab Guard paused until you turn it back on");
        assert!(run(&mut g, &[tab(1, 5000)], Instant::now()).is_empty());
    }

    #[test]
    fn spared_tab_is_skipped_until_it_exits() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        run(&mut g, &[tab(2, 100)], t); // pid 1 not seen yet
        g.set_spared(1, true);
        assert!(run(&mut g, &[tab(1, 3000), tab(2, 100)], t).is_empty());
        // Sparing twice doesn't log twice.
        g.set_spared(1, true);
        assert_eq!(kinds(&g).iter().filter(|k| **k == "info").count(), 1);
        // Once it exits, a new process with the same pid isn't spared.
        run(&mut g, &[tab(2, 100)], t);
        assert_eq!(run(&mut g, &[tab(1, 3000)], t), [1]);
    }

    #[test]
    fn user_can_only_close_tabs_from_the_last_check() {
        let mut g = guard(Mode::Watch);
        let main = Proc { kind: Kind::Main, ..tab(9, 800) };
        run(&mut g, &[tab(1, 500), main], Instant::now());
        let mut closed = Vec::new();
        assert!(g.close_by_user(1, &mut |p| closed.push(p)).is_ok());
        assert!(g.close_by_user(9, &mut |p| closed.push(p)).is_err(), "never closes Firefox itself");
        assert!(g.close_by_user(42, &mut |p| closed.push(p)).is_err());
        assert_eq!(closed, [1]);
    }

    #[test]
    fn activity_log_is_capped() {
        let mut g = guard(Mode::Watch);
        for i in 0..(MAX_EVENTS + 50) {
            g.push_event("info", format!("event {i}"));
        }
        assert_eq!(g.events().count(), MAX_EVENTS);
        assert_eq!(g.events().next().unwrap().text, format!("event {}", MAX_EVENTS + 49));
    }

    #[test]
    fn no_firefox_means_empty_snapshot() {
        let mut g = guard(Mode::Close);
        run(&mut g, &[], Instant::now());
        assert!(!g.snapshot.browser_running);
        assert_eq!(g.snapshot.total_mb, 0);
        assert!(g.events().next().is_none());
    }

    #[test]
    fn the_snapshot_says_how_many_browsers_are_left_alone() {
        let mut g = guard(Mode::Close);
        g.left_alone = 2;
        run(&mut g, &[], Instant::now());
        assert!(!g.snapshot.browser_running);
        assert_eq!(g.snapshot.left_alone, 2);
        assert_eq!(g.view().snapshot.left_alone, 2);
        // The driven browsers quit, or the user's own starts: the count follows each check.
        g.left_alone = 0;
        run(&mut g, &[tab(1, 500)], Instant::now());
        assert_eq!((g.snapshot.browser_running, g.snapshot.left_alone), (true, 0));
    }

    #[test]
    fn writes_the_log_file() {
        let dir = std::env::temp_dir().join(format!("tab-guard-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log.txt");
        let mut g = Guard::new(Config::default(), Some(dir.clone()), Some(log.clone()));
        g.push_event("info", "hello".into());
        g.apply_config(Config { mode: Mode::Close, ..Config::default() });
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains(" info: hello\n"));
        assert!(text.contains("Mode changed to “Close at limit”"));
        assert!(Config::load(&dir).mode == Mode::Close, "settings were saved");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Twelve 900 MB tabs: 10.5 GB, over the default 8 GB whole-browser
    /// limit with no tab over a per-tab limit. `drop` leaves out tabs that
    /// were closed; `extra` adds what Firefox grew back.
    fn crowd(drop: &[u32], extra: u64) -> Vec<Proc> {
        let mut v: Vec<Proc> = (1..=12).filter(|p| !drop.contains(p)).map(|p| tab(p, 900)).collect();
        if extra > 0 {
            v.push(Proc { kind: Kind::Main, ..tab(99, extra) });
        }
        v.sort_by(|a, b| b.mem_mb.cmp(&a.mem_mb).then(a.pid.cmp(&b.pid)));
        v
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn backs_off_when_a_close_doesnt_lower_the_total() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        assert_eq!(run(&mut g, &crowd(&[], 0), t), [1]);
        // Firefox grows the 900 MB straight back, elsewhere.
        assert!(run(&mut g, &crowd(&[1], 900), t + secs(61)).is_empty());
        let hold = g.snapshot.total_hold.clone().expect("paused");
        assert!(hold.contains("closing a 0.9 GB tab process didn't lower Firefox's total"), "{hold}");
        assert!(hold.contains("10.5 GB before, 10.5 GB now"), "{hold}");
        assert_eq!(g.snapshot.over, 0, "nothing is marked to close while paused");
        // Still paused 14 minutes later; back on after 15.
        assert!(run(&mut g, &crowd(&[1], 900), t + secs(61 + 14 * 60)).is_empty());
        assert_eq!(run(&mut g, &crowd(&[1], 900), t + secs(61 + 15 * 60)), [2]);
        assert!(g.events().any(|e| e.text == "The whole-browser limit is back on"));
    }

    #[test]
    fn keeps_going_when_closes_help() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        assert_eq!(run(&mut g, &crowd(&[], 0), t), [1]);
        // Each close takes the tab's 900 MB off the total.
        assert_eq!(run(&mut g, &crowd(&[1], 0), t + secs(61)), [2]);
        assert!(g.snapshot.total_hold.is_none());
    }

    #[test]
    fn caps_whole_browser_closes_per_hour() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        let mut gone = vec![];
        for i in 0..3u64 {
            // 2 GB of Firefox that no close frees keeps it over the limit.
            let closed = run(&mut g, &crowd(&gone, 2048), t + secs(61 * i));
            assert_eq!(closed.len(), 1);
            gone.extend(closed);
        }
        // Each close helped, but Firefox is still over; the fourth waits.
        assert!(run(&mut g, &crowd(&gone, 2048), t + secs(61 * 3)).is_empty());
        let hold = g.snapshot.total_hold.clone().expect("paused");
        assert!(hold.contains("it has closed 3 tabs in the last hour"), "{hold}");
        // An hour after the first close, one more is allowed.
        assert_eq!(run(&mut g, &crowd(&gone, 2048), t + secs(3600)).len(), 1);
    }

    #[test]
    fn a_browsers_own_limit_is_capped_and_backs_off() {
        // The main limit is off; this Firefox has its own 8 GB one.
        let own = crate::config::Limits { warn_mb: 1024, kill_mb: 2048, total_mb: 8 * 1024, total_min_victim_mb: 400 };
        let cfg = Config {
            mode: Mode::Close,
            total_mb: 0,
            browser_limits: [("/Applications/Firefox.app".to_string(), own)].into(),
            ..Config::default()
        };
        let mut g = Guard::new(cfg.clone(), None, None);
        let t = Instant::now();
        let mut gone = vec![];
        for i in 0..3u64 {
            let closed = run(&mut g, &crowd(&gone, 2048), t + secs(61 * i));
            assert_eq!(closed.len(), 1);
            gone.extend(closed);
        }
        assert!(run(&mut g, &crowd(&gone, 2048), t + secs(61 * 3)).is_empty(), "the hourly cap holds");
        assert!(g.snapshot.total_hold.is_some());

        let mut g = Guard::new(cfg, None, None);
        assert_eq!(run(&mut g, &crowd(&[], 0), t), [1]);
        assert!(run(&mut g, &crowd(&[1], 900), t + secs(61)).is_empty(), "a close that didn't help backs off");
        assert!(g.snapshot.total_hold.is_some());
    }

    #[test]
    fn a_pause_ends_on_time_in_watch_only_too() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        run(&mut g, &crowd(&[], 0), t);
        run(&mut g, &crowd(&[1], 900), t + secs(61));
        assert!(g.snapshot.total_hold.is_some());
        g.apply_config(Config { mode: Mode::Watch, ..g.config.clone() });
        run(&mut g, &crowd(&[1], 900), t + secs(61 + 14 * 60));
        assert!(g.snapshot.total_hold.is_some(), "still paused in Watch only");
        run(&mut g, &crowd(&[1], 900), t + secs(61 + 15 * 60));
        assert!(g.snapshot.total_hold.is_none(), "ended on time without a closing mode");
        assert!(g.events().any(|e| e.text == "The whole-browser limit is back on"));
        assert_eq!(g.snapshot.over, 1, "Watch only shows what it would close again");
    }

    #[test]
    fn a_pause_forgets_the_close_waiting_to_be_judged() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        let mut gone = vec![];
        for i in 0..3u64 {
            gone.extend(run(&mut g, &crowd(&gone, 2048), t + secs(61 * i)));
        }
        // The third close is still unjudged when the hourly cap pauses, 3 s later.
        run(&mut g, &crowd(&gone, 2048), t + secs(61 * 2 + 3));
        let lim = g.limits.values().next().expect("one browser");
        assert!(lim.hold.is_some() && lim.unjudged.is_none());
    }

    #[test]
    fn saving_an_unrelated_setting_doesnt_relog_flags() {
        let mut g = guard(Mode::Watch);
        let t = Instant::now();
        run(&mut g, &[tab(1, 3000)], t);
        let before = g.events().count();
        g.apply_config(Config { notify_on_close: true, ..g.config.clone() });
        run(&mut g, &[tab(1, 3000)], t + secs(15));
        assert_eq!(g.events().count(), before, "no new Would close line");
        g.apply_config(Config { kill_mb: 2500, ..g.config.clone() });
        run(&mut g, &[tab(1, 3000)], t + secs(30));
        assert_eq!(g.events().count(), before + 1, "a new rule re-logs the flag");
    }

    #[test]
    fn per_tab_limits_ignore_the_pause() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        run(&mut g, &crowd(&[], 0), t);
        run(&mut g, &crowd(&[1], 900), t + secs(61));
        assert!(g.snapshot.total_hold.is_some());
        let mut procs = crowd(&[1], 900);
        procs.insert(0, tab(50, 3000));
        assert_eq!(run(&mut g, &procs, t + secs(122)), [50]);
    }

    #[test]
    fn zero_turns_off_back_off_and_cap() {
        let cfg = Config { mode: Mode::Close, total_backoff_mins: 0, total_max_per_hour: 0, ..Config::default() };
        let mut g = Guard::new(cfg, None, None);
        let t = Instant::now();
        let mut closed = vec![];
        for i in 0..5u64 {
            // Firefox never gets any smaller.
            closed.extend(run(&mut g, &crowd(&closed, 900 * closed.len() as u64), t + secs(61 * i)));
        }
        assert_eq!(closed.len(), 5);
        assert!(g.snapshot.total_hold.is_none());
    }

    #[test]
    fn new_whole_browser_settings_end_the_pause() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        run(&mut g, &crowd(&[], 0), t);
        run(&mut g, &crowd(&[1], 900), t + secs(61));
        assert!(g.snapshot.total_hold.is_some());
        // Changing something unrelated keeps it paused.
        g.apply_config(Config { notify_on_close: true, ..g.config.clone() });
        run(&mut g, &crowd(&[1], 900), t + secs(62));
        assert!(g.snapshot.total_hold.is_some());
        g.apply_config(Config { total_mb: 12 * 1024, ..g.config.clone() });
        run(&mut g, &crowd(&[1], 900), t + secs(63));
        assert!(g.snapshot.total_hold.is_none());
        assert_eq!(g.snapshot.over, 0, "10.5 GB is under the new 12 GB limit");
    }

    #[test]
    fn watch_mode_never_pauses() {
        let mut g = guard(Mode::Watch);
        let t = Instant::now();
        for i in 0..5u64 {
            run(&mut g, &crowd(&[], 0), t + secs(61 * i));
        }
        assert!(g.snapshot.total_hold.is_none());
        assert_eq!(g.snapshot.over, 1, "still shows what would be closed");
    }

    /// `crowd` for Firefox (id 0, pids 1-12) beside Nightly (id 1, pids
    /// 101-112), each 10.5 GB: both over the 8 GB limit on their own.
    fn two_crowds(drop: &[u32], extra: [u64; 2]) -> Vec<Proc> {
        let nightly_drop: Vec<u32> = drop.iter().filter(|p| **p > 100).map(|p| p - 100).collect();
        let mut v = crowd(drop, extra[0]);
        v.extend(crowd(&nightly_drop, extra[1]).into_iter().map(|p| Proc {
            pid: p.pid + 100,
            browser: 1,
            ..p
        }));
        v.sort_by(|a, b| b.mem_mb.cmp(&a.mem_mb).then(a.pid.cmp(&b.pid)));
        v
    }

    fn run_two(g: &mut Guard, procs: &[Proc], now: Instant) -> Vec<u32> {
        let mut closed = Vec::new();
        g.pass(procs, &[browser(0, "Firefox"), browser(1, "Firefox Nightly")], now, &mut |pid| closed.push(pid));
        closed
    }

    #[test]
    fn each_firefox_backs_off_on_its_own() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        // Firefox's tabs are the biggest-first pick: pid 1.
        assert_eq!(run_two(&mut g, &two_crowds(&[], [0, 0]), t), [1]);
        // Firefox grows it straight back; Firefox pauses, Nightly carries on.
        assert_eq!(run_two(&mut g, &two_crowds(&[1], [900, 0]), t + secs(61)), [101]);
        let hold = g.snapshot.total_hold.clone().expect("Firefox paused");
        assert!(hold.starts_with("Whole-browser limit for Firefox paused until"), "{hold}");
        assert!(hold.contains("didn't lower Firefox's total"), "{hold}");
        assert!(g.events().any(|e| e.text.starts_with("Closed Firefox Nightly tab process 101 (0.9 GB): Firefox Nightly is at 10.5 GB")));
        // Nightly's close helped, so it keeps going.
        assert_eq!(run_two(&mut g, &two_crowds(&[1, 101], [900, 0]), t + secs(122)), [102]);
        assert_eq!(g.snapshot.browsers.iter().map(|b| b.tab_count).collect::<Vec<_>>(), [11, 11]);
    }

    #[test]
    fn a_firefox_that_quits_takes_its_pause_with_it() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        run(&mut g, &crowd(&[], 0), t);
        run(&mut g, &crowd(&[1], 900), t + secs(61));
        assert!(g.snapshot.total_hold.is_some());
        // Firefox quits, then starts again.
        g.pass(&[], &[], t + secs(70), &mut |_| {});
        assert_eq!(run(&mut g, &crowd(&[], 0), t + secs(140)), [1]);
    }

    #[test]
    fn one_firefox_keeps_the_old_wording() {
        let mut g = guard(Mode::Watch);
        run(&mut g, &[tab(1, 2500)], Instant::now());
        let text = &g.events().next().unwrap().text;
        assert!(text.starts_with("Would close tab process 1 (2.4 GB): Over the"), "{text}");
        assert_eq!(g.snapshot.browsers.len(), 1);
    }

    #[test]
    fn new_limits_for_one_firefox_end_the_pause() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        run(&mut g, &crowd(&[], 0), t);
        run(&mut g, &crowd(&[1], 900), t + secs(61));
        assert!(g.snapshot.total_hold.is_some());
        let own = crate::config::Limits { warn_mb: 1024, kill_mb: 2048, total_mb: 12 * 1024, total_min_victim_mb: 400 };
        g.apply_config(Config {
            browser_limits: [("/Applications/Firefox.app".to_string(), own)].into(),
            ..g.config.clone()
        });
        assert_eq!(g.events().next().unwrap().text, "The whole-browser limit is back on, with your new settings");
        run(&mut g, &crowd(&[1], 900), t + secs(62));
        assert!(g.snapshot.total_hold.is_none());
        assert_eq!(g.snapshot.over, 0, "10.5 GB is under this Firefox's new 12 GB limit");
    }

    #[test]
    fn both_pauses_are_shown_when_both_firefoxes_pause() {
        let mut g = guard(Mode::Close);
        let t = Instant::now();
        run_two(&mut g, &two_crowds(&[], [0, 0]), t);
        run_two(&mut g, &two_crowds(&[1], [900, 0]), t + secs(61)); // Firefox pauses; Nightly closes 101
        run_two(&mut g, &two_crowds(&[1, 101], [900, 900]), t + secs(122)); // Nightly grew it back
        let hold = g.snapshot.total_hold.clone().expect("paused");
        assert!(hold.starts_with("Whole-browser limit for Firefox paused"), "{hold}");
        assert!(hold.contains(". Whole-browser limit for Firefox Nightly paused"), "{hold}");
        assert_eq!(g.snapshot.over, 0, "neither closes while paused");
    }

    #[test]
    fn closes_name_the_firefox_when_several_run() {
        let mut g = guard(Mode::Watch);
        let nightly = Proc { browser: 1, ..tab(101, 500) };
        run_two(&mut g, &[tab(1, 500), nightly], Instant::now());
        g.close_by_user(101, &mut |_| {}).unwrap();
        assert_eq!(g.events().next().unwrap().text, "You closed Firefox Nightly tab process 101 (0.5 GB)");

        // And what a pass reports, for the notification.
        let mut g = guard(Mode::Close);
        let nightly = Proc { browser: 1, ..tab(102, 3000) };
        let closed = g.pass(&[nightly], &[browser(0, "Firefox"), browser(1, "Firefox Nightly")], Instant::now(), &mut |_| {});
        assert_eq!(closed.unwrap().browser, "Firefox Nightly");
    }

    #[test]
    fn lists_running_and_saved_copies_for_settings() {
        let mut g = guard(Mode::Watch);
        let saved = crate::config::Limits { warn_mb: 500, kill_mb: 900, total_mb: 0, total_min_victim_mb: 400 };
        g.apply_config(Config {
            browser_limits: [
                ("/Applications/Firefox Nightly.app".to_string(), saved),
                ("/Applications/Firefox Beta.app".to_string(), saved),
            ]
            .into(),
            ..g.config.clone()
        });
        g.pass(&[], &[browser(0, "Firefox"), browser(1, "Firefox Nightly")], Instant::now(), &mut |_| {});
        let view = g.view();
        let t: Vec<(&str, bool, bool)> = view.limit_targets.iter().map(|t| (t.name.as_str(), t.running, t.own)).collect();
        assert_eq!(t, [("Firefox", true, false), ("Firefox Nightly", true, true), ("Firefox Beta", false, true)]);
    }

    #[test]
    fn a_timed_pause_turns_itself_back_on() {
        let mut g = guard(Mode::Close);
        let now = unix_now();
        g.apply_config(Config { enabled: false, paused_until: Some(now + 3600), ..g.config.clone() });
        assert!(g.events().next().unwrap().text.starts_with("Tab Guard paused until "));
        assert!(run(&mut g, &[tab(1, 5000)], Instant::now()).is_empty(), "nothing closes while paused");
        assert!(!g.resume_if_due(now + 3599));
        assert!(g.resume_if_due(now + 3600));
        assert!(g.config.enabled && g.config.paused_until.is_none());
        assert_eq!(g.events().next().unwrap().text, "Your pause is over: Tab Guard is back on");
        assert_eq!(run(&mut g, &[tab(1, 5000)], Instant::now()), [1]);
        assert!(!g.resume_if_due(now + 9999), "only once");
    }

    #[test]
    fn a_pause_until_you_turn_it_back_on_stays() {
        let mut g = guard(Mode::Close);
        g.apply_config(Config { enabled: false, paused_until: None, ..g.config.clone() });
        assert_eq!(g.events().next().unwrap().text, "Tab Guard paused until you turn it back on");
        assert!(!g.resume_if_due(u64::MAX));
        assert!(!g.config.enabled);
    }

    #[test]
    fn next_morning_is_the_next_six_oclock() {
        // Local times on one day, so the test holds in any time zone.
        let at = |hour: i32| {
            let t = 1_793_178_785 as libc::time_t;
            let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
            unsafe { libc::localtime_r(&t, &mut tm) };
            (tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_isdst) = (hour, 0, 0, -1);
            unsafe { libc::mktime(&mut tm) as u64 }
        };
        let evening = at(21);
        let t = next_morning(evening);
        assert_eq!(&local_time(t)[11..19], "06:00:00");
        assert_ne!(&local_time(t)[..10], &local_time(evening)[..10]);
        assert_eq!(pause_end_text(t, evening), "tomorrow 06:00");
        // Paused at 1 in the morning, it ends five hours later, the same day.
        let night = at(1);
        assert_eq!(next_morning(night) - night, 5 * 3600);
        assert_eq!(pause_end_text(next_morning(night), night), "06:00");
    }

    #[test]
    fn local_time_looks_like_a_timestamp() {
        let s = local_time(1_793_065_258);
        assert_eq!(s.len(), 19);
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[13..14], ":");
    }
}
