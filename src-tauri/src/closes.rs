//! A record of every tab process that was closed and what it was doing at
//! the time, kept on this Mac as one line of JSON per close. It's what the
//! window's "Closed tabs" view adds up, and it can be read with any tool.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::Write as _;
use std::path::PathBuf;

/// How many closes are kept. The file is cut back to this when Tab Guard
/// starts, so it stays under a megabyte or so.
pub const MAX_RECORDS: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Why {
    /// Over the per-tab limit.
    PerTab,
    /// Picked to bring its browser under the whole-browser limit.
    WholeBrowser,
    /// Closed by the user, from the window.
    User,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloseRecord {
    /// Unix seconds.
    pub at: u64,
    /// The browser's name, as the window shows it.
    pub browser: String,
    /// The site the process held, when the browser says (see
    /// `sampler::gecko_content`).
    #[serde(default)]
    pub site: Option<String>,
    pub pid: u32,
    pub why: Why,
    /// The limit it was closed for; none when the user closed it.
    #[serde(default)]
    pub limit_mb: Option<u64>,
    pub mem_mb: u64,
    /// The most the process ever used.
    pub peak_mb: u64,
    /// Percent of one core over the last check.
    pub cpu: f32,
    /// How long the process had been running: for a per-tab close, how long
    /// it took to reach the limit.
    pub age_secs: u64,
    pub growth_mb_per_min: f64,
    /// Its memory over the last few minutes, oldest first: (seconds before
    /// the close, MB).
    #[serde(default)]
    pub trail: Vec<(u64, u64)>,
    /// All of its browser just before, and how many tab processes it had.
    pub browser_mb: u64,
    pub browser_tabs: usize,
    /// All of its browser a little after the close (see `guard::SETTLE`), to
    /// show what the close freed. None if the browser quit first or Tab
    /// Guard did.
    #[serde(default)]
    pub browser_after_mb: Option<u64>,
}

/// The records, oldest first, and the file they're appended to.
pub struct CloseLog {
    /// None in tests.
    path: Option<PathBuf>,
    records: VecDeque<CloseRecord>,
}

impl CloseLog {
    /// Read what's on disk, keeping the newest `MAX_RECORDS`. Lines that
    /// can't be read (cut short by a crash, or from a newer version) are
    /// skipped.
    pub fn load(path: Option<PathBuf>) -> CloseLog {
        let text = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        let lines = text.lines().filter(|l| !l.trim().is_empty()).count();
        let mut records: VecDeque<CloseRecord> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let cut = records.len().saturating_sub(MAX_RECORDS);
        records.drain(..cut);
        let log = CloseLog { path, records };
        // Rewrite only when there's something to drop.
        if lines > log.records.len() {
            let _ = log.rewrite();
        }
        log
    }

    /// Replace the file with what's kept, by way of a temporary file so a
    /// crash can't leave half of it.
    fn rewrite(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        let tmp = path.with_extension("jsonl.tmp");
        let mut text = String::new();
        for r in &self.records {
            text.push_str(&serde_json::to_string(r).expect("a close record serializes"));
            text.push('\n');
        }
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }

    pub fn push(&mut self, record: CloseRecord) -> std::io::Result<()> {
        let line = serde_json::to_string(&record).expect("a close record serializes");
        self.records.push_back(record);
        if self.records.len() > MAX_RECORDS {
            self.records.pop_front();
        }
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(f, "{line}")
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Newest first.
    pub fn newest(&self) -> impl Iterator<Item = &CloseRecord> {
        self.records.iter().rev()
    }

    pub fn path(&self) -> Option<&PathBuf> {
        self.path.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(at: u64, site: Option<&str>) -> CloseRecord {
        CloseRecord {
            at,
            browser: "Firefox".into(),
            site: site.map(String::from),
            pid: 7,
            why: Why::PerTab,
            limit_mb: Some(2048),
            mem_mb: 2100,
            peak_mb: 2300,
            cpu: 41.5,
            age_secs: 310,
            growth_mb_per_min: 380.0,
            trail: vec![(60, 1700), (0, 2100)],
            browser_mb: 9000,
            browser_tabs: 24,
            browser_after_mb: Some(6950),
        }
    }

    fn temp_file(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tab-guard-closes-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("closes.jsonl")
    }

    #[test]
    fn records_survive_a_restart() {
        let path = temp_file("restart");
        let mut log = CloseLog::load(Some(path.clone()));
        assert_eq!(log.len(), 0, "no file yet");
        log.push(record(1, Some("linkedin.com"))).unwrap();
        log.push(record(2, None)).unwrap();
        let back = CloseLog::load(Some(path.clone()));
        let at: Vec<u64> = back.newest().map(|r| r.at).collect();
        assert_eq!(at, [2, 1], "newest first");
        assert_eq!(back.newest().last(), Some(&record(1, Some("linkedin.com"))));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn one_line_of_json_per_close() {
        let line = serde_json::to_string(&record(1_797_000_000, Some("linkedin.com"))).unwrap();
        assert!(!line.contains('\n'));
        assert!(line.contains(r#""site":"linkedin.com""#), "{line}");
        assert!(line.contains(r#""why":"per-tab""#), "{line}");
        assert!(line.contains(r#""trail":[[60,1700],[0,2100]]"#), "{line}");
    }

    #[test]
    fn unreadable_lines_are_skipped_and_dropped() {
        let path = temp_file("broken");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let good = serde_json::to_string(&record(5, None)).unwrap();
        // A line from before `trail` and `site` existed still reads.
        let old = r#"{"at":4,"browser":"Firefox","pid":3,"why":"user","mem_mb":900,"peak_mb":950,"cpu":0.0,"age_secs":60,"growth_mb_per_min":0.0,"browser_mb":5000,"browser_tabs":9}"#;
        std::fs::write(&path, format!("{old}\nnot json\n{good}\n{{\"at\":")).unwrap();
        let log = CloseLog::load(Some(path.clone()));
        assert_eq!(log.newest().map(|r| r.at).collect::<Vec<_>>(), [5, 4]);
        assert_eq!(log.newest().last().unwrap().why, Why::User);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2, "the file was tidied");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn only_the_newest_are_kept() {
        let path = temp_file("cap");
        let mut log = CloseLog::load(Some(path.clone()));
        for at in 0..(MAX_RECORDS as u64 + 5) {
            log.push(record(at, None)).unwrap();
        }
        assert_eq!(log.len(), MAX_RECORDS);
        assert_eq!(log.newest().next().unwrap().at, MAX_RECORDS as u64 + 4);
        // The file holds them all until the next start cuts it back.
        let back = CloseLog::load(Some(path.clone()));
        assert_eq!(back.len(), MAX_RECORDS);
        assert_eq!(back.newest().last().unwrap().at, 5);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), MAX_RECORDS);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
