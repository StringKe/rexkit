use anyhow::{Context, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// Pure debounce accumulator that coalesces rapid burst notifications for the same path.
#[derive(Debug, Default)]
pub struct Debouncer {
    window: Duration,
    pending: HashMap<PathBuf, Instant>,
}

impl Debouncer {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            pending: HashMap::new(),
        }
    }

    pub fn record(&mut self, path: PathBuf, now: Instant) {
        self.pending.insert(path, now + self.window);
    }

    pub fn poll_ready(&mut self, now: Instant) -> Vec<PathBuf> {
        let mut ready = Vec::new();
        self.pending.retain(|path, deadline| {
            if now >= *deadline {
                ready.push(path.clone());
                false
            } else {
                true
            }
        });
        ready.sort();
        ready
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

struct WatchRegistry {
    /// Canonical file path -> reference count of tabs watching it.
    files: HashMap<PathBuf, usize>,
    /// Parent directory -> set of canonical watched files inside it.
    dirs: HashMap<PathBuf, HashSet<PathBuf>>,
}

/// Hot-reload file watcher that watches parent directories (non-recursively) so both
/// in-place saves and atomic rename saves (Vim/Cursor/VS Code) trigger debounced reloads.
pub struct FileWatcher {
    watcher: Mutex<RecommendedWatcher>,
    registry: Arc<Mutex<WatchRegistry>>,
    stop_tx: Mutex<Option<mpsc::Sender<()>>>,
}

impl FileWatcher {
    pub fn new<F>(debounce: Duration, on_change: F) -> Result<Self>
    where
        F: Fn(PathBuf) + Send + 'static,
    {
        let registry = Arc::new(Mutex::new(WatchRegistry {
            files: HashMap::new(),
            dirs: HashMap::new(),
        }));
        let (event_tx, event_rx) = mpsc::channel::<PathBuf>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        let reg_for_notify = Arc::clone(&registry);
        let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(ev) = res else {
                return;
            };
            if !is_relevant_event(&ev.kind) {
                return;
            }
            let Ok(reg) = reg_for_notify.lock() else {
                return;
            };
            for raw_path in &ev.paths {
                if let Some(matched) = match_watched_path(raw_path, &reg.files) {
                    let _ = event_tx.send(matched);
                }
            }
        })
        .context("failed to initialize filesystem watcher")?;

        thread::Builder::new()
            .name("rexkit-preview-watcher".into())
            .spawn(move || {
                let mut debouncer = Debouncer::new(debounce);
                let tick = Duration::from_millis(25);
                loop {
                    if stop_rx.try_recv().is_ok() {
                        break;
                    }
                    match event_rx.recv_timeout(tick) {
                        Ok(path) => {
                            let now = Instant::now();
                            debouncer.record(path, now);
                            while let Ok(more) = event_rx.try_recv() {
                                debouncer.record(more, Instant::now());
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    for ready_path in debouncer.poll_ready(Instant::now()) {
                        on_change(ready_path);
                    }
                }
            })
            .context("failed to spawn preview watcher thread")?;

        Ok(Self {
            watcher: Mutex::new(watcher),
            registry,
            stop_tx: Mutex::new(Some(stop_tx)),
        })
    }

    pub fn watch(&self, path: &Path) -> Result<PathBuf> {
        let canonical = canonicalize_or_abs(path);
        let parent = canonical
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        let mut reg = self.registry.lock().unwrap();
        let entry = reg.files.entry(canonical.clone()).or_insert(0);
        *entry += 1;

        let dir_set = reg.dirs.entry(parent.clone()).or_default();
        let need_watch_dir = dir_set.is_empty();
        dir_set.insert(canonical.clone());
        drop(reg);

        if need_watch_dir {
            let mut w = self.watcher.lock().unwrap();
            w.watch(&parent, RecursiveMode::NonRecursive)
                .with_context(|| format!("failed to watch directory {}", parent.display()))?;
        }

        Ok(canonical)
    }

    pub fn unwatch(&self, path: &Path) {
        let canonical = canonicalize_or_abs(path);
        let parent = canonical
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        let mut should_unwatch_dir = false;
        {
            let mut reg = self.registry.lock().unwrap();
            if let Some(count) = reg.files.get_mut(&canonical) {
                if *count > 1 {
                    *count -= 1;
                    return;
                }
                reg.files.remove(&canonical);
            } else {
                return;
            }
            if let Some(set) = reg.dirs.get_mut(&parent) {
                set.remove(&canonical);
                if set.is_empty() {
                    reg.dirs.remove(&parent);
                    should_unwatch_dir = true;
                }
            }
        }

        if should_unwatch_dir {
            let mut w = self.watcher.lock().unwrap();
            let _ = w.unwatch(&parent);
        }
    }

    pub fn watched_count(&self) -> usize {
        self.registry.lock().unwrap().files.len()
    }
}

impl Drop for FileWatcher {
    fn drop(&mut self) {
        if let Ok(mut tx) = self.stop_tx.lock() {
            if let Some(sender) = tx.take() {
                let _ = sender.send(());
            }
        }
    }
}

fn is_relevant_event(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Any
    )
}

fn canonicalize_or_abs(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    if let Some(parent) = path.parent()
        && let Some(name) = path.file_name()
        && let Ok(cparent) = std::fs::canonicalize(parent)
    {
        return cparent.join(name);
    }
    path.to_path_buf()
}

fn match_watched_path(raw: &Path, watched: &HashMap<PathBuf, usize>) -> Option<PathBuf> {
    if watched.contains_key(raw) {
        return Some(raw.to_path_buf());
    }
    let canon = canonicalize_or_abs(raw);
    if watched.contains_key(&canon) {
        return Some(canon);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn debouncer_coalesces_burst_writes() {
        let mut deb = Debouncer::new(Duration::from_millis(100));
        let t0 = Instant::now();
        let p = PathBuf::from("/tmp/doc.md");

        deb.record(p.clone(), t0);
        deb.record(p.clone(), t0 + Duration::from_millis(40));
        deb.record(p.clone(), t0 + Duration::from_millis(80));

        // 150ms after t0 is only 70ms after the last write -> not ready yet
        assert!(deb.poll_ready(t0 + Duration::from_millis(150)).is_empty());
        // 185ms after t0 is 105ms after the last write -> emitted once
        let ready = deb.poll_ready(t0 + Duration::from_millis(185));
        assert_eq!(ready, vec![p]);
        assert!(deb.is_empty());
    }

    #[test]
    fn debouncer_tracks_independent_files_separately() {
        let mut deb = Debouncer::new(Duration::from_millis(100));
        let t0 = Instant::now();
        let a = PathBuf::from("/tmp/a.md");
        let b = PathBuf::from("/tmp/b.md");

        deb.record(a.clone(), t0);
        deb.record(b.clone(), t0 + Duration::from_millis(60));

        assert_eq!(deb.poll_ready(t0 + Duration::from_millis(110)), vec![a]);
        assert_eq!(deb.poll_ready(t0 + Duration::from_millis(170)), vec![b]);
    }

    #[test]
    fn file_watcher_detects_in_place_and_atomic_rename_saves() {
        let tmp = TempDir::new().unwrap();
        let doc = tmp.path().join("notes.md");
        fs::write(&doc, "# v1\n").unwrap();

        let (tx, rx) = mpsc::channel::<PathBuf>();
        let watcher = FileWatcher::new(Duration::from_millis(80), move |p| {
            let _ = tx.send(p);
        })
        .unwrap();

        let watched = watcher.watch(&doc).unwrap();
        assert_eq!(watcher.watched_count(), 1);

        // Give OS watcher a tiny moment to attach
        thread::sleep(Duration::from_millis(80));

        // Burst in-place writes should coalesce
        fs::write(&doc, "# v2\n").unwrap();
        fs::write(&doc, "# v3\n").unwrap();

        let hit = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("expected debounced change notification");
        assert_eq!(hit, watched);

        // Atomic rename save (write tmp + rename over target)
        let tmp_file = tmp.path().join("notes.md.tmp");
        fs::write(&tmp_file, "# v4 atomic\n").unwrap();
        fs::rename(&tmp_file, &doc).unwrap();

        let hit2 = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("expected atomic-rename notification");
        assert_eq!(hit2, watched);

        watcher.unwatch(&doc);
        assert_eq!(watcher.watched_count(), 0);
    }
}
