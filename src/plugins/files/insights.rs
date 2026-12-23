//! Home's dashboard: what changed today, what could be cleaned up, the latest screenshots.
//! One walk over the user's places with a time budget; the result is cached for a minute.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use super::fsx::{self, Entry};

#[derive(Debug, Default, Serialize)]
pub(super) struct Insights {
    /// Files changed in the last 24 hours, newest first.
    pub today: Vec<Entry>,
    /// The biggest files, largest first.
    pub big: Vec<Entry>,
    /// Installers in Downloads untouched for 30 days.
    pub installers: Vec<Entry>,
    /// Latest screenshots, newest first.
    pub screenshots: Vec<Entry>,
    /// The walk ran out of time: the lists may be missing something.
    pub partial: bool,
}

pub(super) struct Opts {
    pub big_min: u64,
    pub budget: Duration,
}

const DAY_MS: i64 = 86_400_000;
const INSTALLERS: [&str; 5] = ["exe", "msi", "msix", "msixbundle", "appx"];
const IMAGES: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];
/// Folders that are never worth walking for this (tool caches, source trees' dependencies).
const SKIP: [&str; 6] = ["node_modules", "target", "__pycache__", "venv", ".venv", "$recycle.bin"];

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn keep(v: &mut Vec<Entry>, e: Entry, n: usize, key: impl Fn(&Entry) -> i64) {
    v.push(e);
    v.sort_by_key(|e| std::cmp::Reverse(key(e)));
    v.truncate(n);
}

/// Walk `roots` (breadth first, skipping hidden folders, junctions and SKIP) for today's files
/// and big files; look at the top of `downloads` for old installers and of `screenshots` for the
/// latest shots.
pub(super) fn scan(roots: &[PathBuf], downloads: Option<&Path>, screenshots: Option<&Path>, o: Opts) -> Insights {
    let start = Instant::now();
    let now = now_ms();
    let mut out = Insights::default();
    let mut queue: VecDeque<PathBuf> = roots.iter().cloned().collect();
    let mut seen = std::collections::HashSet::new();
    while let Some(dir) = queue.pop_front() {
        if start.elapsed() > o.budget {
            out.partial = true;
            break;
        }
        if !seen.insert(dir.to_string_lossy().to_lowercase()) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(fsx::verbatim(&dir)) else { continue };
        for de in rd.flatten() {
            let Ok(m) = de.metadata() else { continue };
            let path = dir.join(de.file_name());
            let e = fsx::entry_from(&path.to_string_lossy(), &m);
            if e.hidden || e.system || e.reparse || e.name.starts_with('.') {
                continue;
            }
            if e.dir {
                if !SKIP.contains(&e.name.to_lowercase().as_str()) {
                    queue.push_back(path);
                }
                continue;
            }
            if now - e.modified < DAY_MS {
                keep(&mut out.today, e.clone(), 30, |e| e.modified);
            }
            if e.size >= o.big_min && !e.online_only {
                keep(&mut out.big, e, 10, |e| e.size as i64);
            }
        }
    }
    let top = |dir: &Path| -> Vec<Entry> {
        std::fs::read_dir(fsx::verbatim(dir)).map(|rd| rd.flatten().filter_map(|de| de.metadata().ok().map(|m| fsx::entry_from(&dir.join(de.file_name()).to_string_lossy(), &m))).filter(|e| !e.dir && !e.hidden).collect()).unwrap_or_default()
    };
    if let Some(d) = downloads {
        let mut v: Vec<Entry> = top(d).into_iter().filter(|e| INSTALLERS.contains(&e.ext.as_str()) && now - e.modified > 30 * DAY_MS).collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.size));
        v.truncate(10);
        out.installers = v;
    }
    if let Some(d) = screenshots {
        let mut v: Vec<Entry> = top(d).into_iter().filter(|e| IMAGES.contains(&e.ext.as_str())).collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.modified));
        v.truncate(8);
        out.screenshots = v;
    }
    out
}

static CACHE: Mutex<Option<(Instant, String)>> = Mutex::new(None);

/// The dashboard for this user, as JSON (cached for a minute; the walk gets 1.5 s at most).
pub(super) fn current() -> String {
    if let Some((at, json)) = CACHE.lock().ok().and_then(|c| c.clone()) {
        if at.elapsed() < Duration::from_secs(60) {
            return json;
        }
    }
    let places = fsx::places();
    let path_of = |k: &str| places.iter().find(|p| p.key == k).map(|p| PathBuf::from(&p.path));
    let roots: Vec<PathBuf> = places.iter().map(|p| PathBuf::from(&p.path)).collect();
    let downloads = path_of("downloads");
    let shots = path_of("pictures").map(|p| p.join("Screenshots"));
    let i = scan(&roots, downloads.as_deref(), shots.as_deref(), Opts { big_min: 500 * 1024 * 1024, budget: Duration::from_millis(1500) });
    let json = serde_json::to_string(&i).unwrap_or_else(|_| "{}".into());
    if let Ok(mut c) = CACHE.lock() {
        *c = Some((Instant::now(), json.clone()));
    }
    json
}

/// Something changed (a delete from the dashboard): the next look walks again.
pub(super) fn forget() {
    if let Ok(mut c) = CACHE.lock() {
        *c = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lumifiles-insights-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn file(p: &Path, bytes: usize, age_days: f64) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![0u8; bytes]).unwrap();
        let t = SystemTime::now() - Duration::from_secs_f64(age_days * 86400.0);
        std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }
    fn names(v: &[crate::plugins::files::fsx::Entry]) -> Vec<String> {
        v.iter().map(|e| e.name.clone()).collect()
    }

    #[test]
    fn finds_today_space_savers_and_screenshots() {
        let r = tmp("scan");
        let (docs, dl, shots) = (r.join("Documents"), r.join("Downloads"), r.join("Pictures").join("Screenshots"));
        file(&docs.join("notes.txt"), 10, 0.1);
        file(&docs.join("deep").join("draft.docx"), 10, 0.5);
        file(&docs.join("old.txt"), 10, 9.0);
        file(&docs.join("movie.mkv"), 3000, 40.0);
        file(&docs.join(".hidden").join("secret.txt"), 10, 0.1);
        file(&dl.join("setup.exe"), 500, 45.0);
        file(&dl.join("fresh-setup.msi"), 500, 2.0);
        file(&shots.join("Screenshot 1.png"), 10, 3.0);
        file(&shots.join("Screenshot 2.png"), 10, 1.0);
        let roots = vec![docs.clone(), dl.clone(), r.join("Pictures")];
        let i = scan(&roots, Some(&dl), Some(&shots), Opts { big_min: 2000, budget: Duration::from_secs(5) });

        assert_eq!(names(&i.today), ["notes.txt", "draft.docx"], "changed in the last day, newest first; not hidden folders");
        assert_eq!(names(&i.big), ["movie.mkv"], "files at least big_min, largest first");
        assert_eq!(names(&i.installers), ["setup.exe"], "installers in Downloads older than 30 days");
        assert_eq!(names(&i.screenshots), ["Screenshot 2.png", "Screenshot 1.png"], "newest screenshots first");
        assert!(!i.partial, "finished within the budget");
    }

    #[test]
    fn stops_at_the_budget() {
        let r = tmp("budget");
        for i in 0..50 {
            file(&r.join(format!("d{i}")).join("f.txt"), 1, 0.1);
        }
        let i = scan(&[r.clone()], None, None, Opts { big_min: u64::MAX, budget: Duration::ZERO });
        assert!(i.partial, "says it stopped early");
    }
}
