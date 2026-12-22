pub mod ax;
pub mod overlay;
pub mod tap;

use crate::config::Config;
use crate::rex_client::{BlockPathContext, FlatBlock, RexClient};
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const BLOCK_CACHE_TTL: Duration = Duration::from_secs(2);
const STALE_SERVE_MAX: Duration = Duration::from_secs(15);

#[derive(Debug, Default)]
struct CachedBlocks {
    blocks: Vec<FlatBlock>,
    fetched_at: Option<Instant>,
}

#[derive(Debug, Clone)]
pub struct CachedBlockContext {
    pub context: BlockPathContext,
    pub columns: Option<usize>,
}

#[derive(Debug, Clone)]
struct CachedContextEntry {
    entry: CachedBlockContext,
    fetched_at: Instant,
}

/// Short-TTL, stale-while-revalidate cache mapping Rex AX `(window_title, block_label)`
/// pairs to their resolved `BlockPathContext` and terminal column count, preventing `rex`
/// CLI calls from ever blocking macOS `CGEventTap` callbacks.
pub struct RexContextCache {
    client: RexClient,
    blocks: RwLock<CachedBlocks>,
    contexts: RwLock<HashMap<(String, String), CachedContextEntry>>,
    ttl: Duration,
    refreshing_blocks: AtomicBool,
}

impl RexContextCache {
    pub fn new(client: RexClient) -> Self {
        Self {
            client,
            blocks: RwLock::new(CachedBlocks::default()),
            contexts: RwLock::new(HashMap::new()),
            ttl: BLOCK_CACHE_TTL,
            refreshing_blocks: AtomicBool::new(false),
        }
    }

    /// Pre-warm the block list in the background so the first hover is fast.
    pub fn warm_async(self: &Arc<Self>) {
        self.trigger_block_refresh_async();
    }

    /// Strictly non-blocking cache lookup (never spawns a `rex` subprocess).
    /// Safe to call from latency-sensitive paths.
    pub fn get_cached_nonblocking(
        self: &Arc<Self>,
        window_title: Option<&str>,
        block_label: Option<&str>,
    ) -> Option<CachedBlockContext> {
        let matched = {
            let guard = self.blocks.read().ok()?;
            let is_stale = guard
                .fetched_at
                .map(|t| t.elapsed() > self.ttl)
                .unwrap_or(true);
            if is_stale {
                self.trigger_block_refresh_async();
            }
            match_block(&guard.blocks, window_title, block_label).cloned()
        }?;

        let key = (matched.session_id.clone(), matched.block_id.clone());
        let cached = self
            .contexts
            .read()
            .ok()
            .and_then(|map| map.get(&key).cloned());
        match cached {
            Some(item) => {
                if item.fetched_at.elapsed() > self.ttl {
                    self.trigger_context_refresh_async(key.0, key.1);
                }
                Some(item.entry)
            }
            None => {
                self.trigger_context_refresh_async(key.0, key.1);
                None
            }
        }
    }

    /// Lookup context for a hover probe (called from background hover worker).
    /// Serves fresh or recently-stale entries immediately while refreshing asynchronously;
    /// falls back to synchronous fetch only on a cold miss.
    pub fn get_context_for_hit(
        self: &Arc<Self>,
        window_title: Option<&str>,
        block_label: Option<&str>,
    ) -> Option<CachedBlockContext> {
        let matched = self.resolve_flat_block(window_title, block_label)?;
        let key = (matched.session_id.clone(), matched.block_id.clone());

        if let Some(item) = self
            .contexts
            .read()
            .ok()
            .and_then(|map| map.get(&key).cloned())
        {
            let age = item.fetched_at.elapsed();
            if age <= self.ttl {
                return Some(item.entry);
            }
            if age <= STALE_SERVE_MAX {
                self.trigger_context_refresh_async(key.0, key.1);
                return Some(item.entry);
            }
        }

        // Cold miss: fetch synchronously on the hover worker thread and populate cache.
        let context = self
            .client
            .resolve_block_context(&matched.session_id, &matched.block_id)
            .ok()?;
        let columns = self
            .client
            .terminal_size(&matched.session_id, &matched.block_id)
            .ok()
            .map(|s| s.columns as usize)
            .filter(|&c| c > 0);
        let entry = CachedBlockContext { context, columns };
        if let Ok(mut map) = self.contexts.write() {
            map.insert(
                key,
                CachedContextEntry {
                    entry: entry.clone(),
                    fetched_at: Instant::now(),
                },
            );
        }
        Some(entry)
    }

    fn resolve_flat_block(
        self: &Arc<Self>,
        window_title: Option<&str>,
        block_label: Option<&str>,
    ) -> Option<FlatBlock> {
        let (cached_match, needs_sync_fetch, needs_async_refresh) = {
            let guard = self.blocks.read().ok()?;
            let age = guard.fetched_at.map(|t| t.elapsed());
            let found = match_block(&guard.blocks, window_title, block_label).cloned();
            match (found, age) {
                (Some(b), Some(a)) if a <= self.ttl => (Some(b), false, false),
                (Some(b), Some(a)) if a <= STALE_SERVE_MAX => (Some(b), false, true),
                _ => (None, true, false),
            }
        };

        if needs_async_refresh {
            self.trigger_block_refresh_async();
        }
        if let Some(b) = cached_match {
            return Some(b);
        }
        if !needs_sync_fetch {
            return None;
        }

        if let Ok(fresh_blocks) = self.client.list_all_blocks() {
            let found = match_block(&fresh_blocks, window_title, block_label).cloned();
            if let Ok(mut guard) = self.blocks.write() {
                guard.blocks = fresh_blocks;
                guard.fetched_at = Some(Instant::now());
            }
            return found;
        }
        None
    }

    fn trigger_block_refresh_async(self: &Arc<Self>) {
        if self
            .refreshing_blocks
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let this = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("rexkit-companion-refresh".into())
            .spawn(move || {
                if let Ok(fresh) = this.client.list_all_blocks() {
                    if let Ok(mut guard) = this.blocks.write() {
                        guard.blocks = fresh;
                        guard.fetched_at = Some(Instant::now());
                    }
                }
                this.refreshing_blocks.store(false, Ordering::SeqCst);
            });
    }

    fn trigger_context_refresh_async(self: &Arc<Self>, session_id: String, block_id: String) {
        let this = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("rexkit-companion-ctx".into())
            .spawn(move || {
                if let Ok(context) = this.client.resolve_block_context(&session_id, &block_id) {
                    let columns = this
                        .client
                        .terminal_size(&session_id, &block_id)
                        .ok()
                        .map(|s| s.columns as usize)
                        .filter(|&c| c > 0);
                    if let Ok(mut map) = this.contexts.write() {
                        map.insert(
                            (session_id, block_id),
                            CachedContextEntry {
                                entry: CachedBlockContext { context, columns },
                                fetched_at: Instant::now(),
                            },
                        );
                    }
                }
            });
    }
}

/// Disambiguate a hovered Rex terminal pane among all blocks across all sessions using
/// the AXWindow title (`"<window_label> - <session_label>"`) and parent AXGroup `block_label`.
pub fn match_block<'a>(
    blocks: &'a [FlatBlock],
    window_title: Option<&str>,
    block_label: Option<&str>,
) -> Option<&'a FlatBlock> {
    if blocks.is_empty() {
        return None;
    }

    let win_title = window_title.map(str::trim).filter(|s| !s.is_empty());
    let blk_label = block_label.map(str::trim).filter(|s| !s.is_empty());

    // Rex formats window titles as "<tab_label> - <session_label>".
    // Because either side may itself contain " - ", collect all candidate splits.
    let mut title_splits: Vec<(&str, &str)> = Vec::new();
    if let Some(t) = win_title {
        for (idx, _) in t.match_indices(" - ") {
            let left = t[..idx].trim();
            let right = t[idx + 3..].trim();
            if !left.is_empty() && !right.is_empty() {
                title_splits.push((left, right));
            }
        }
    }

    let mut best: Option<(i32, &'a FlatBlock)> = None;

    for b in blocks {
        let mut score: i32 = 0;

        if let Some(lbl) = blk_label {
            if b.block_label == lbl {
                score += 100;
            }
        }

        if let Some(t) = win_title {
            if title_splits
                .iter()
                .any(|&(tab, sess)| tab == b.window_label && sess == b.session_label)
            {
                score += 70;
            } else {
                let sess_match = b.session_label == t
                    || title_splits.iter().any(|&(_, sess)| sess == b.session_label);
                let win_match = b.window_label == t
                    || title_splits.iter().any(|&(tab, _)| tab == b.window_label);
                if sess_match {
                    score += 30;
                }
                if win_match {
                    score += 30;
                }
            }
        }

        if b.is_active_window {
            score += 4;
        }
        if b.is_focused {
            score += 2;
        }

        match best {
            None => best = Some((score, b)),
            Some((best_score, _)) if score > best_score => best = Some((score, b)),
            _ => {}
        }
    }

    best.map(|(_, b)| b)
}

/// Probe macOS Accessibility permissions and Rex.app `AXTextArea` capabilities.
#[cfg(target_os = "macos")]
pub fn probe_rex_ax() -> Result<Value> {
    ax::probe_rex_ax()
}

/// Non-macOS stub for `probe_rex_ax`.
#[cfg(not(target_os = "macos"))]
pub fn probe_rex_ax() -> Result<Value> {
    Ok(serde_json::json!({
        "platform": std::env::consts::OS,
        "supported": false,
        "accessibility_trusted": false,
        "ax_trusted": false,
        "rex_running": false,
        "rex_pid": null,
        "ok": false,
        "reason": "Accessibility companion is only supported on macOS"
    }))
}

/// Run the foreground macOS `Cmd+Hover` / `Cmd+Click` companion process.
#[cfg(target_os = "macos")]
pub fn run_companion(cfg: Config) -> Result<()> {
    if !ax::is_process_trusted() {
        return Err(anyhow::anyhow!(
            "macOS Accessibility permission is required for `rexkit companion`. \
             Enable it in System Settings -> Privacy & Security -> Accessibility."
        ));
    }

    let cache = Arc::new(RexContextCache::new(RexClient::new()));
    cache.warm_async();
    tap::run_event_loop(cfg, cache)
}

/// Non-macOS stub for `run_companion`.
#[cfg(not(target_os = "macos"))]
pub fn run_companion(_cfg: Config) -> Result<()> {
    Err(anyhow::anyhow!(
        "`rexkit companion` is only supported on macOS"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_block(
        session_id: &str,
        session_label: &str,
        window_id: &str,
        window_label: &str,
        block_id: &str,
        block_label: &str,
        is_active_window: bool,
        is_focused: bool,
    ) -> FlatBlock {
        FlatBlock {
            session_id: session_id.into(),
            session_label: session_label.into(),
            window_id: window_id.into(),
            window_label: window_label.into(),
            block_id: block_id.into(),
            block_label: block_label.into(),
            flavor: "com.superlogical.terminal.shell".into(),
            is_active_window,
            is_focused,
        }
    }

    #[test]
    fn match_block_disambiguates_duplicate_block_labels_across_sessions() {
        let blocks = vec![
            mk_block("s1", "work", "w1", "api", "b1", "shell", true, true),
            mk_block("s2", "personal", "w2", "docs", "b2", "shell", false, false),
        ];

        let hit = match_block(&blocks, Some("docs - personal"), Some("shell")).unwrap();
        assert_eq!(hit.block_id, "b2");
        assert_eq!(hit.session_id, "s2");
    }

    #[test]
    fn match_block_disambiguates_split_panes_in_same_window() {
        let blocks = vec![
            mk_block("s1", "dev", "w1", "backend", "b1", "server", true, true),
            mk_block("s1", "dev", "w1", "backend", "b2", "logs", true, false),
        ];

        // Hovering the unfocused split pane must still match "logs" instead of focused "server".
        let hit = match_block(&blocks, Some("backend - dev"), Some("logs")).unwrap();
        assert_eq!(hit.block_id, "b2");
    }

    #[test]
    fn match_block_handles_hyphenated_window_and_session_names() {
        let blocks = vec![
            mk_block("s1", "team - main", "w1", "app - frontend", "b1", "editor", false, false),
            mk_block("s2", "main", "w2", "app", "b2", "editor", true, true),
        ];

        let hit = match_block(&blocks, Some("app - frontend - team - main"), Some("editor")).unwrap();
        assert_eq!(hit.block_id, "b1");
    }

    #[test]
    fn match_block_falls_back_to_active_focused_when_ax_labels_missing() {
        let blocks = vec![
            mk_block("s1", "dev", "w1", "tab1", "b1", "a", false, false),
            mk_block("s1", "dev", "w2", "tab2", "b2", "b", true, true),
        ];

        let hit = match_block(&blocks, None, None).unwrap();
        assert_eq!(hit.block_id, "b2");
    }
}
