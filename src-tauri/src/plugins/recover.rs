//! A plugin page that crashed or hung is turned off and on again by itself.
//!
//! The sign is the one the stall watchdog reads: every page answers the
//! meter's clock every 5 s (`a2.js`, `plugin_alive`). This runs with the
//! watchdog off too. Nothing is saved: the player's settings stay as they are.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tauri::Manager;

use super::{disabled, dock, host, open_window, widgets};
use crate::logging::watchdog as wd;

const CHECK_EVERY: Duration = Duration::from_secs(5);
/// A check this late: the PC slept or the meter was paused, not the pages.
const LATE: Duration = Duration::from_secs(10);
/// Silent this long, on two checks in a row, is crashed.
const SILENT_MS: u64 = 20_000;
/// A plugin that keeps crashing is left alone after this many restarts
/// within `WINDOW`.
const MAX_RESTARTS: usize = 3;
const WINDOW: Duration = Duration::from_secs(10 * 60);

/// Pages that reported a critical JavaScript error (`plugin_failed`), to
/// restart at the next round.
static FAILED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn failed(id: &str) {
    let mut f = FAILED.lock().unwrap_or_else(|p| p.into_inner());
    if !f.iter().any(|x| x == id) {
        f.push(id.to_string());
    }
}

#[derive(Default)]
pub(super) struct Recovery {
    checked: Option<Instant>,
    /// Silent on the last check.
    suspects: Vec<String>,
    restarts: HashMap<String, Vec<Instant>>,
}

impl Recovery {
    /// Counts a restart of `id` now, unless it has had MAX_RESTARTS in WINDOW.
    fn allow(&mut self, id: &str, now: Instant) -> bool {
        let at = self.restarts.entry(id.to_string()).or_default();
        at.retain(|t| now.duration_since(*t) < WINDOW);
        if at.len() >= MAX_RESTARTS {
            return false;
        }
        at.push(now);
        true
    }

    /// Which of the running pages (id, ms silent) to restart now.
    fn due(&mut self, silent: &[(String, u64)], now: Instant) -> Vec<String> {
        let quiet: Vec<String> = silent.iter().filter(|(_, ms)| *ms >= SILENT_MS).map(|(id, _)| id.clone()).collect();
        let mut due = Vec::new();
        let suspects = self.suspects.clone();
        for id in quiet.iter().filter(|id| suspects.contains(id)) {
            if self.allow(id, now) {
                due.push(id.clone());
            }
        }
        self.suspects = quiet.into_iter().filter(|id| !due.contains(id)).collect();
        due
    }

    /// Called from the plugin-events loop, after the clock has gone out.
    pub(super) fn tick(&mut self, app: &tauri::AppHandle) {
        let now = Instant::now();
        let taken = std::mem::take(&mut *FAILED.lock().unwrap_or_else(|p| p.into_inner()));
        let docked = dock::members(app);
        let failed: Vec<String> = taken
            .into_iter()
            .filter(|id| docked.contains(id) || app.get_webview_window(&format!("plugin-{id}")).is_some())
            .filter(|id| self.allow(id, now))
            .collect();
        if !failed.is_empty() {
            failed.iter().for_each(|id| wd::page_alive(id));
            let app = app.clone();
            std::thread::spawn(move || restart(&app, &failed, false));
        }
        let gap = self.checked.map(|at| now.duration_since(at));
        if gap.is_some_and(|g| g < CHECK_EVERY) {
            return;
        }
        self.checked = Some(now);
        let pages = wd::page_ages();
        if gap.is_some_and(|g| g >= LATE) {
            self.suspects.clear();
            pages.iter().for_each(|(id, _)| wd::page_alive(id));
            return;
        }
        let docked = dock::members(app);
        let dock_open = app.get_webview_window(dock::LABEL).is_some();
        let off = disabled(app);
        let running: Vec<(String, u64)> = pages
            .into_iter()
            .filter(|(id, _)| {
                !off.contains(id)
                    && ((dock_open && docked.contains(id)) || app.get_webview_window(&format!("plugin-{id}")).is_some())
            })
            .collect();
        let due = self.due(&running, now);
        if due.is_empty() {
            return;
        }
        // Every docked page silent: the dock's own window is gone too.
        let dock_dead = docked.iter().all(|m| running.iter().any(|(id, ms)| id == m && *ms >= SILENT_MS));
        // A new page has SILENT_MS to answer, else it is restarted again.
        due.iter().for_each(|id| wd::page_alive(id));
        let app = app.clone();
        std::thread::spawn(move || restart(&app, &due, dock_dead));
    }
}

/// Destroy a window (no close request: that is the player's ×) and wait for
/// its label to be free.
fn destroy(app: &tauri::AppHandle, label: &str) {
    let Some(window) = app.get_webview_window(label) else { return };
    if let Err(e) = window.destroy() {
        tracing::warn!("Plugins: {label} could not be destroyed: {e}");
    }
    for _ in 0..30 {
        if app.get_webview_window(label).is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn restart(app: &tauri::AppHandle, ids: &[String], dock_dead: bool) {
    let Ok(host) = host(app) else { return };
    let docked = dock::members(app);
    let (in_dock, own): (Vec<&String>, Vec<&String>) = ids.iter().partition(|id| docked.contains(id));
    for id in own {
        tracing::warn!("Plugins: {id} stopped answering, restarting it");
        let label = format!("plugin-{id}");
        let visible = app.get_webview_window(&label).is_some_and(|w| w.is_visible().unwrap_or(true));
        widgets::close_all(app, id);
        destroy(app, &label);
        if !disabled(app).contains(id) {
            if let Err(e) = open_window(app, id, visible) {
                tracing::warn!("Plugins: {id} did not restart: {e}");
            }
        }
    }
    if in_dock.is_empty() {
        return;
    }
    tracing::warn!("Plugins: {in_dock:?} stopped answering, restarting in the dock");
    in_dock.iter().for_each(|id| widgets::close_all(app, id));
    if dock_dead {
        destroy(app, dock::LABEL);
    } else {
        // Out of the dock and back: its frame is made anew.
        let mut closed = host.closed.lock().unwrap_or_else(|e| e.into_inner());
        in_dock.iter().for_each(|id| {
            closed.insert((*id).clone());
        });
        drop(closed);
        dock::sync(app, None);
        std::thread::sleep(Duration::from_secs(1));
        let mut closed = host.closed.lock().unwrap_or_else(|e| e.into_inner());
        in_dock.iter().for_each(|id| {
            closed.remove(*id);
        });
    }
    dock::sync(app, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarts_after_two_silent_checks_and_gives_up_on_a_crash_loop() {
        let mut r = Recovery::default();
        let now = Instant::now();
        let silent = vec![("a".to_string(), SILENT_MS), ("b".to_string(), 1_000)];
        for _ in 0..MAX_RESTARTS {
            assert!(r.due(&silent, now).is_empty());
            assert_eq!(r.due(&silent, now), ["a"]);
        }
        assert!(r.due(&silent, now).is_empty());
        assert!(r.due(&silent, now).is_empty());
        assert!(r.due(&silent, now + WINDOW).contains(&"a".to_string()));
    }
}
