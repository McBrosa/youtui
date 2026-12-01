use std::collections::VecDeque;
use std::io::IsTerminal;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender, TryRecvError},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use colored::Colorize;
use crossterm::event::{self, Event};

use crate::cleanup::{INTERRUPTED, ManagedTempDir};
use crate::config::clamp_results_per_page;
use crate::player_manager::PlayerManager;
use crate::search::{PaginatedSearch, SearchBatch};
use crate::ui::app::{AppAction, SearchPhase};
use crate::ui::{App, handle_key_event, layout::render_ui, terminal::Tui};

const TICK_RATE: Duration = Duration::from_millis(250);
const SEARCH_POLL_RATE: Duration = Duration::from_millis(50);
const SEARCH_CACHE_CAPACITY: usize = 8;
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Debug, Eq, PartialEq)]
struct SearchCacheKey {
    query: String,
    page_size: usize,
    filter_shorts: bool,
    sort_by_date: bool,
}

impl SearchCacheKey {
    fn new(query: &str, page_size: usize, filter_shorts: bool, sort_by_date: bool) -> Self {
        Self {
            // Preserve case: a search can be a case-sensitive video/channel ID.
            query: query.trim().to_string(),
            page_size: clamp_results_per_page(page_size),
            filter_shorts,
            sort_by_date,
        }
    }
}

struct SearchCacheEntry {
    key: SearchCacheKey,
    state: PaginatedSearch,
    fetched_at: Instant,
}

#[derive(Default)]
struct SearchCache {
    entries: VecDeque<SearchCacheEntry>,
}

impl SearchCache {
    fn insert(&mut self, state: &PaginatedSearch) {
        // A partial first page is not useful as an instant cache hit. It is
        // still retained by the active search state and can be cancelled safely.
        if state.results.len() < state.page_size && !state.exhausted {
            return;
        }

        self.remove_expired();
        let key = SearchCacheKey::new(
            state.query(),
            state.page_size,
            state.filter_shorts,
            state.sort_by_date,
        );
        let now = Instant::now();
        let fetched_at = self
            .entries
            .iter()
            .position(|entry| entry.key == key)
            .and_then(|index| self.entries.remove(index))
            .map_or(now, |previous| {
                if state.results.len() > previous.state.results.len()
                    || state.exhausted != previous.state.exhausted
                {
                    now
                } else {
                    previous.fetched_at
                }
            });
        self.entries.push_front(SearchCacheEntry {
            key,
            state: state.clone(),
            fetched_at,
        });
        self.entries.truncate(SEARCH_CACHE_CAPACITY);
    }

    fn get(
        &mut self,
        query: &str,
        page_size: usize,
        filter_shorts: bool,
        sort_by_date: bool,
    ) -> Option<PaginatedSearch> {
        self.remove_expired();
        let key = SearchCacheKey::new(query, page_size, filter_shorts, sort_by_date);
        let index = self.entries.iter().position(|entry| entry.key == key)?;
        let entry = self.entries.remove(index)?;
        let state = entry.state.clone();
        self.entries.push_front(entry);
        Some(state)
    }

    fn remove_expired(&mut self) {
        self.entries
            .retain(|entry| entry.fetched_at.elapsed() <= SEARCH_CACHE_TTL);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchRequest {
    New,
    NextPage { target_page: usize },
    BackgroundPrefetch,
}

enum SearchMessage {
    Progress {
        generation: u64,
        request: SearchRequest,
        batch: SearchBatch,
    },
    Finished(SearchOutcome),
}

struct SearchOutcome {
    generation: u64,
    state: PaginatedSearch,
    result: Result<()>,
}

struct SearchWorker {
    cancelled: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct SearchRuntime {
    generation: u64,
    worker: Option<SearchWorker>,
    cache: SearchCache,
}

impl SearchWorker {
    fn cancel_and_join(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SearchWorker {
    fn drop(&mut self) {
        // Also cover early `?` returns from terminal/event processing.
        self.stop();
    }
}

pub fn run_app(
    terminal: &mut Tui,
    mut app: App,
    search: &mut PaginatedSearch,
    temp_dir: &mut ManagedTempDir,
) -> Result<()> {
    let terminal_fd = if std::io::stdin().is_terminal() {
        Some(libc::STDIN_FILENO)
    } else if std::io::stdout().is_terminal() {
        Some(libc::STDOUT_FILENO)
    } else {
        None
    };
    let (search_tx, search_rx) = mpsc::channel();
    let mut search_runtime = SearchRuntime::default();
    let mut last_tick = Instant::now();
    let mut last_player_poll = Instant::now();
    let mut dirty = true;
    let mut native_video_visible = false;
    let mut pixel_video_visible = false;

    loop {
        if app.should_quit
            || INTERRUPTED.load(Ordering::SeqCst)
            || terminal_fd.is_some_and(crate::ui::terminal::disconnected)
        {
            break;
        }

        if sync_runtime_settings(&mut app, search, temp_dir) {
            dirty = true;
        }

        if process_pending_action(
            terminal,
            &mut app,
            search,
            temp_dir,
            &search_tx,
            &mut search_runtime,
        )? {
            dirty = true;
        }

        if drain_search_results(
            &search_rx,
            search_runtime.generation,
            &mut app,
            search,
            &mut search_runtime.cache,
        )? {
            dirty = true;
        }

        if dirty {
            // Clear the old text before mpv places its image. Kitty graphics
            // are an overlay and do not erase the underlying Ratatui cells,
            // which otherwise makes a failed/late first frame look as though
            // the toggle did nothing.
            let entering_native =
                app.video_view && app.native_kitty_video_active() && !native_video_visible;
            if entering_native && let Some(player) = app.player_manager.as_mut() {
                let _ = player.take_kitty_output();
            }

            // Apply a video-mode toggle before drawing either surface.
            let terminal_size = terminal.size()?;
            sync_video(&mut app, (terminal_size.width, terminal_size.height));
            let native_video_active = app.video_view && app.native_kitty_video_active();
            crate::ui::terminal::draw_synchronized(terminal, |terminal| {
                if entering_native
                    || (pixel_video_visible && !app.video_view)
                    || (native_video_visible && !native_video_active)
                {
                    // Resizing the full-screen viewport also resets Ratatui's diff buffer.
                    terminal.resize(terminal_size.into())?;
                }
                if native_video_active {
                    crate::ui::terminal::resync_cursor(terminal)?;
                }
                terminal.draw(|frame| render_ui(frame, &app))?;

                let kitty_output = app
                    .player_manager
                    .as_mut()
                    .map_or_else(Vec::new, PlayerManager::take_kitty_output);
                if native_video_active && !kitty_output.is_empty() {
                    crate::ui::terminal::write_raw(terminal, &kitty_output)?;
                }
                Ok(())
            })?;
            native_video_visible = native_video_active;
            pixel_video_visible = app.video_view
                && matches!(
                    app.video.render_state(),
                    crate::video::VideoDisplay::Pixels(..) | crate::video::VideoDisplay::Kitty(..)
                );
            dirty = false;
        }

        // The video view repaints on the tick, so 250ms would cap it at 4fps;
        // tighten the tick to keep frame delivery close to the pipeline rate.
        let tick_rate = if app.video_view {
            app.video
                .tick_rate(app.config.video_render, app.native_kitty_video_active())
        } else {
            TICK_RATE
        };
        let timeout =
            event_poll_timeout(tick_rate.saturating_sub(last_tick.elapsed()), app.loading);
        if event::poll(timeout)? {
            match event::read()? {
                Event::Key(key) => {
                    handle_key_event(&mut app, key);
                    dirty = true;
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        }

        if last_tick.elapsed() >= tick_rate {
            let poll_status = last_player_poll.elapsed() >= TICK_RATE;
            if poll_player(&mut app, poll_status) {
                dirty = true;
            }
            if poll_status {
                app.update_audio_buffer(Instant::now());
                last_player_poll = Instant::now();
            }
            last_tick = Instant::now();
        }
    }

    if let Some(worker) = search_runtime.worker {
        worker.cancel_and_join();
    }

    Ok(())
}

fn event_poll_timeout(until_tick: Duration, search_active: bool) -> Duration {
    if search_active {
        until_tick.min(SEARCH_POLL_RATE)
    } else {
        until_tick
    }
}

fn process_pending_action(
    terminal: &mut Tui,
    app: &mut App,
    search: &mut PaginatedSearch,
    temp_dir: &ManagedTempDir,
    search_tx: &Sender<SearchMessage>,
    search_runtime: &mut SearchRuntime,
) -> Result<bool> {
    match std::mem::replace(&mut app.pending_action, AppAction::None) {
        AppAction::Play(index) => play_result(terminal, app, index, temp_dir),
        AppAction::NewSearch(query) => {
            search_runtime.cache.insert(search);
            app.results.clear();
            app.total_results = 0;
            app.exhausted = false;
            app.page = 0;
            app.selected_index = 0;
            app.loading = true;
            app.search_phase = Some(SearchPhase::Initial);
            app.status_message = None;

            if let Some(cached) = search_runtime.cache.get(
                &query,
                app.page_size,
                !app.config.include_shorts,
                app.config.sort_by_date,
            ) {
                search_runtime.generation = search_runtime.generation.wrapping_add(1);
                if let Some(worker) = search_runtime.worker.take() {
                    worker.cancel_and_join();
                }
                apply_cached_search(cached, app, search);
                return Ok(true);
            }

            *search = PaginatedSearch::new(&query, app.page_size, !app.config.include_shorts);
            search.sort_by_date = app.config.sort_by_date;
            spawn_search(
                search.clone(),
                0,
                SearchRequest::New,
                search_tx,
                &mut search_runtime.generation,
                &mut search_runtime.worker,
                app,
            );
            Ok(true)
        }
        AppAction::FetchNextPage(target_page) => {
            app.loading = true;
            app.search_phase = Some(SearchPhase::RequestedPage { target_page });
            app.status_message = None;
            let request = SearchRequest::NextPage { target_page };
            spawn_search(
                search.clone(),
                target_page,
                request,
                search_tx,
                &mut search_runtime.generation,
                &mut search_runtime.worker,
                app,
            );
            Ok(true)
        }
        AppAction::PrefetchNextPage(from_page) => {
            let target_page = from_page.saturating_add(1);
            app.loading = true;
            app.search_phase = Some(SearchPhase::Prefetch { target_page });
            app.status_message = None;
            spawn_search(
                search.clone(),
                from_page,
                SearchRequest::BackgroundPrefetch,
                search_tx,
                &mut search_runtime.generation,
                &mut search_runtime.worker,
                app,
            );
            Ok(true)
        }
        AppAction::CancelSearch => {
            search_runtime.generation = search_runtime.generation.wrapping_add(1);
            if let Some(worker) = search_runtime.worker.take() {
                worker.cancel_and_join();
            }
            app.loading = false;
            app.search_phase = None;
            search_runtime.cache.insert(search);
            Ok(true)
        }
        AppAction::None => Ok(false),
    }
}

fn spawn_search(
    mut state: PaginatedSearch,
    page: usize,
    request: SearchRequest,
    tx: &Sender<SearchMessage>,
    generation: &mut u64,
    active_worker: &mut Option<SearchWorker>,
    app: &mut App,
) {
    *generation = generation.wrapping_add(1);
    let current_generation = *generation;
    if let Some(worker) = active_worker.take() {
        worker.cancel_and_join();
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let tx = tx.clone();
    let spawn_result = thread::Builder::new()
        .name(format!("youtui-search-{current_generation}"))
        .spawn(move || {
            let mut first_unsent = state.results.len();
            let result = state
                .ensure_page_with_cancel_and_progress(page, &worker_cancelled, |progress| {
                    let _ = tx.send(SearchMessage::Progress {
                        generation: current_generation,
                        request,
                        batch: progress.batch_since(first_unsent),
                    });
                    first_unsent = progress.results.len();
                })
                .map(|_| ());
            let _ = tx.send(SearchMessage::Finished(SearchOutcome {
                generation: current_generation,
                state,
                result,
            }));
        });

    match spawn_result {
        Ok(handle) => {
            *active_worker = Some(SearchWorker {
                cancelled,
                handle: Some(handle),
            });
        }
        Err(error) => {
            app.loading = false;
            app.search_phase = None;
            app.status_message = Some(format!("Could not start search: {error}"));
        }
    }
}

fn drain_search_results(
    rx: &Receiver<SearchMessage>,
    active_generation: u64,
    app: &mut App,
    search: &mut PaginatedSearch,
    search_cache: &mut SearchCache,
) -> Result<bool> {
    let mut changed = false;
    loop {
        match rx.try_recv() {
            Ok(SearchMessage::Progress {
                generation,
                request,
                batch,
            }) => {
                if generation == active_generation {
                    apply_search_progress(request, batch, app, search);
                    changed = true;
                }
            }
            Ok(SearchMessage::Finished(outcome)) => {
                if outcome.generation == active_generation {
                    let cacheable = outcome.result.is_ok() || !outcome.state.results.is_empty();
                    apply_search_outcome(outcome, app, search);
                    if cacheable {
                        search_cache.insert(search);
                    }
                    changed = true;
                }
            }
            Err(TryRecvError::Empty) => return Ok(changed),
            Err(TryRecvError::Disconnected) => return Ok(changed),
        }
    }
}

fn apply_cached_search(state: PaginatedSearch, app: &mut App, search: &mut PaginatedSearch) {
    *search = state;
    app.results.clone_from(&search.results);
    app.total_results = search.results.len();
    app.exhausted = search.exhausted;
    app.page = 0;
    app.selected_index = 0;
    app.loading = false;
    app.search_phase = None;
    app.status_message = None;
    app.schedule_page_prefetch();
}

fn apply_search_progress(
    request: SearchRequest,
    batch: SearchBatch,
    app: &mut App,
    search: &mut PaginatedSearch,
) {
    app.results.extend_from_slice(search.append_batch(batch));
    app.total_results = search.results.len();
    app.exhausted = search.exhausted;

    let requested_page = match app.search_phase {
        Some(SearchPhase::RequestedPage { target_page }) => Some(target_page),
        Some(SearchPhase::Initial) => match request {
            SearchRequest::New => Some(0),
            SearchRequest::NextPage { target_page } => Some(target_page),
            SearchRequest::BackgroundPrefetch => None,
        },
        // A prefetch is intentionally invisible to page selection. Keep its
        // declared target stable even once that page is complete: the worker
        // was only asked to fill this target, so advertising another page here
        // would briefly claim work that is not in flight.
        Some(SearchPhase::Prefetch { .. }) => None,
        None => None,
    };

    let Some(target_page) = requested_page else {
        return;
    };
    let page_size = app.page_size.max(1);
    let target_start = target_page.saturating_mul(page_size);
    let target_end = target_page.saturating_add(1).saturating_mul(page_size);
    let target_has_results = target_start < app.results.len();
    let target_is_complete = target_end <= app.results.len() || app.exhausted;

    if target_has_results && app.page != target_page {
        app.page = target_page;
        app.selected_index = 0;
    }

    app.search_phase = if target_is_complete && !app.exhausted {
        Some(SearchPhase::Prefetch {
            target_page: target_page.saturating_add(1),
        })
    } else if target_page == 0 {
        Some(SearchPhase::Initial)
    } else {
        Some(SearchPhase::RequestedPage { target_page })
    };
}

fn apply_search_outcome(outcome: SearchOutcome, app: &mut App, search: &mut PaginatedSearch) {
    let requested_page = match app.search_phase {
        Some(SearchPhase::RequestedPage { target_page }) => Some(target_page),
        _ => None,
    };
    app.loading = false;
    app.search_phase = None;
    *search = outcome.state;
    // Active-generation batches arrive in order. Only a final unpublished tail needs copying.
    app.results
        .extend_from_slice(&search.results[app.results.len()..]);
    app.total_results = search.results.len();
    app.exhausted = search.exhausted;

    match outcome.result {
        Ok(()) => {
            app.status_message = None;

            if let Some(target_page) = requested_page {
                let target_start = target_page.saturating_mul(app.page_size.max(1));
                if target_start < app.results.len() {
                    app.page = target_page;
                }
            }
            app.selected_index = app
                .selected_index
                .min(app.current_page_results().len().saturating_sub(1));
            app.schedule_page_prefetch();
        }
        Err(error) => {
            app.status_message = Some(format!("Search failed: {error}"));
        }
    }
}

fn play_result(
    terminal: &mut Tui,
    app: &mut App,
    index: usize,
    temp_dir: &ManagedTempDir,
) -> Result<bool> {
    let Some(result) = app.results.get(index).cloned() else {
        return Ok(false);
    };

    let background_playback =
        crate::player::supports_background_playback(app.config.player) && !app.config.download_mode;
    if background_playback {
        app.queue.push_back(result);
        start_queue_if_idle(app);
        return Ok(true);
    }

    crate::ui::terminal::restore_terminal(terminal)?;
    let action = if app.config.download_mode {
        "Downloading:"
    } else {
        "Playing:"
    };
    println!("{} {}", action.green(), result.title);
    if !app.config.download_mode {
        crate::display::show_controls(app.config.player);
    }

    let playback_result = crate::player::play_video(
        &app.config,
        &result.id,
        &result.title,
        &result.safe_title(),
        temp_dir.path(),
    );
    *terminal = crate::ui::terminal::init_terminal()?;

    if let Err(error) = playback_result {
        app.status_message = Some(format!("Playback failed: {error}"));
    }
    Ok(true)
}

fn start_queue_if_idle(app: &mut App) {
    if app
        .player_manager
        .as_ref()
        .is_none_or(|player| player.current_video_id.is_none())
    {
        app.play_queue_front();
    }
}

fn poll_player(app: &mut App, poll_status: bool) -> bool {
    if app.player_manager.is_none() {
        return false;
    }

    let (update_error, finished) = if poll_status {
        let player = app.player_manager.as_mut().expect("checked above");
        (player.update_status().err(), player.is_eof())
    } else {
        (None, false)
    };

    if let Some(error) = update_error {
        // Consume EOF before dropping the broken manager so the current queue
        // item advances exactly once. If core did not mark EOF, retain the item
        // so Enter can retry it.
        app.player_manager = None;
        app.status_message = Some(format!("Playback connection lost: {error}"));
    }

    if finished {
        app.handle_next_video(false);
    }

    poll_status || app.video_view
}

/// Drive the terminal video pipeline from the latest mpv status snapshot.
/// Metadata is refreshed independently at `TICK_RATE`; frame delivery runs at
/// the selected renderer's higher cadence.
/// Video failures never touch `app.player_manager` or `app.status_message`;
/// they are surfaced only inside the video pane (see `video::VideoState`).
fn sync_video(app: &mut App, (width, height): (u16, u16)) {
    let has_player = app.player_manager.is_some();
    let (cols, rows) = crate::ui::layout::video_pane_size(has_player, width, height);

    if app.native_kitty_video_active()
        && let Some(geometry) = app.video.mpv_kitty_geometry(cols, rows)
        && let Some(player) = app.player_manager.as_mut()
    {
        if let Err(error) = player.set_kitty_video(app.video_view, geometry) {
            app.status_message = Some(format!("Could not switch terminal video: {error}"));
            app.video_view = false;
        }
        app.video.stop();
        return;
    }

    if let Some(player) = app.player_manager.as_mut()
        && let Some(geometry) = app.video.mpv_kitty_geometry(cols, rows)
    {
        // Returning to Blocks or to the normal TUI must remove mpv's Kitty
        // image before youtui's own renderer paints those cells.
        if let Err(error) = player.set_kitty_video(false, geometry) {
            app.status_message = Some(format!("Could not hide terminal video: {error}"));
        }
    }

    let Some(player) = app.player_manager.as_ref() else {
        app.video.stop();
        return;
    };
    if app.config.audio_only {
        app.video_view = false;
        app.video.stop();
        return;
    }
    if !app.video_view {
        app.video.hide(
            &player.status,
            player.current_video_id.as_deref(),
            app.config.pixel_video_quality,
        );
        return;
    }
    app.video.sync(
        &player.status,
        player.current_video_id.as_deref(),
        Some(player.ipc_socket_path()),
        (cols, rows),
        app.config.video_render,
        app.config.pixel_video_quality,
    );
}

fn sync_runtime_settings(
    app: &mut App,
    search: &mut PaginatedSearch,
    temp_dir: &mut ManagedTempDir,
) -> bool {
    let page_size = clamp_results_per_page(app.config.results_per_page);
    app.config.results_per_page = page_size;
    temp_dir.set_keep(app.config.keep_temp);

    let page_size_changed = app.page_size != page_size || search.page_size != page_size;
    let shorts_filter = !app.config.include_shorts;
    let filter_changed = search.filter_shorts != shorts_filter;
    let sort_changed = search.sort_by_date != app.config.sort_by_date;
    if !page_size_changed && !filter_changed && !sort_changed {
        return false;
    }

    app.page_size = page_size;
    app.page = 0;
    app.selected_index = 0;

    if !app.query.trim().is_empty() {
        // Keep the existing state's settings intact until NewSearch caches it.
        // Relabelling old results here would allow them to hit a cache lookup
        // for a new page size or Shorts policy.
        app.loading = true;
        app.search_phase = Some(SearchPhase::Initial);
        app.pending_action = AppAction::NewSearch(app.query.clone());
    } else {
        search.page_size = page_size;
        search.filter_shorts = shorts_filter;
        search.sort_by_date = app.config.sort_by_date;
    }
    true
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

    use super::*;
    use crate::config::Config;
    use crate::search::SearchResult;

    fn result(id: &str) -> SearchResult {
        SearchResult {
            id: id.to_string(),
            title: format!("Track {id}"),
            duration: "1:00".to_string(),
            channel: "Channel".to_string(),
            views: "1".to_string(),
            published: String::new(),
        }
    }

    #[test]
    fn successful_search_completion_clears_loading_and_updates_results() {
        let mut app = App::new("query".to_string(), 10, Config::default());
        app.loading = true;
        app.status_message = Some("old error".to_string());
        let mut search = PaginatedSearch::new("query", 10, false);
        let mut completed = search.clone();
        completed.results.push(result("1"));

        apply_search_outcome(
            SearchOutcome {
                generation: 1,
                state: completed,
                result: Ok(()),
            },
            &mut app,
            &mut search,
        );

        assert!(!app.loading);
        assert_eq!(app.results.len(), 1);
        assert_eq!(app.total_results, 1);
        assert!(app.status_message.is_none());
    }

    #[test]
    fn failed_next_page_keeps_the_visible_page_and_partial_state() {
        let mut app = App::new("query".to_string(), 10, Config::default());
        app.results = (0..10).map(|index| result(&index.to_string())).collect();
        app.total_results = 10;
        app.page = 0;
        app.loading = true;
        app.search_phase = Some(SearchPhase::RequestedPage { target_page: 1 });
        let mut search = PaginatedSearch::new("query", 10, false);
        search.results.clone_from(&app.results);

        apply_search_outcome(
            SearchOutcome {
                generation: 1,
                state: search.clone(),
                result: Err(anyhow!("network unavailable")),
            },
            &mut app,
            &mut search,
        );

        assert!(!app.loading);
        assert_eq!(app.page, 0);
        assert_eq!(app.results.len(), 10);
        assert_eq!(app.pending_action, AppAction::None);
        assert!(app.status_message.as_deref().unwrap().contains("network"));
    }

    #[test]
    fn progress_publishes_partial_initial_results_without_ending_loading() {
        let mut app = App::new("query".to_string(), 10, Config::default());
        app.loading = true;
        app.search_phase = Some(SearchPhase::Initial);
        let mut search = PaginatedSearch::new("query", 10, false);
        let mut progress = search.clone();
        progress.results = (0..5).map(|index| result(&index.to_string())).collect();

        apply_search_progress(
            SearchRequest::New,
            progress.batch_since(search.results.len()),
            &mut app,
            &mut search,
        );

        assert!(app.loading);
        assert_eq!(app.results.len(), 5);
        assert_eq!(app.page, 0);
        assert_eq!(app.search_phase, Some(SearchPhase::Initial));
    }

    #[test]
    fn requested_page_stays_visible_until_partial_results_arrive() {
        let mut app = App::new("query".to_string(), 10, Config::default());
        app.results = (0..10).map(|index| result(&index.to_string())).collect();
        app.total_results = 10;
        app.loading = true;
        app.search_phase = Some(SearchPhase::RequestedPage { target_page: 1 });
        let mut search = PaginatedSearch::new("query", 10, false);
        search.results.clone_from(&app.results);

        assert_eq!(app.page, 0);
        assert_eq!(app.current_page_results().len(), 10);

        let mut progress = search.clone();
        progress
            .results
            .extend((10..15).map(|index| result(&index.to_string())));
        apply_search_progress(
            SearchRequest::NextPage { target_page: 1 },
            progress.batch_since(search.results.len()),
            &mut app,
            &mut search,
        );

        assert_eq!(app.page, 1);
        assert_eq!(app.current_page_results().len(), 5);
        assert_eq!(
            app.search_phase,
            Some(SearchPhase::RequestedPage { target_page: 1 })
        );
    }

    #[test]
    fn completed_requested_page_transitions_to_prefetch_progress() {
        let mut app = App::new("query".to_string(), 10, Config::default());
        app.loading = true;
        app.search_phase = Some(SearchPhase::RequestedPage { target_page: 1 });
        let mut search = PaginatedSearch::new("query", 10, false);
        let mut progress = search.clone();
        progress.results = (0..20).map(|index| result(&index.to_string())).collect();

        apply_search_progress(
            SearchRequest::NextPage { target_page: 1 },
            progress.batch_since(search.results.len()),
            &mut app,
            &mut search,
        );

        assert_eq!(app.page, 1);
        assert_eq!(
            app.search_phase,
            Some(SearchPhase::Prefetch { target_page: 2 })
        );
    }

    #[test]
    fn prefetch_progress_does_not_override_manual_page_navigation() {
        let mut app = App::new("query".to_string(), 10, Config::default());
        app.page = 0;
        app.loading = true;
        app.search_phase = Some(SearchPhase::Prefetch { target_page: 1 });
        let mut search = PaginatedSearch::new("query", 10, false);
        let mut progress = search.clone();
        progress.results = (0..20).map(|index| result(&index.to_string())).collect();

        apply_search_progress(
            SearchRequest::BackgroundPrefetch,
            progress.batch_since(search.results.len()),
            &mut app,
            &mut search,
        );

        assert_eq!(app.page, 0);
        assert_eq!(
            app.search_phase,
            Some(SearchPhase::Prefetch { target_page: 1 })
        );
    }

    #[test]
    fn successful_outcome_schedules_prefetch_for_the_viewed_pages_missing_successor() {
        let mut app = App::new("query".to_string(), 10, Config::default());
        app.page = 1;
        app.loading = true;
        app.search_phase = Some(SearchPhase::RequestedPage { target_page: 1 });
        let mut search = PaginatedSearch::new("query", 10, false);
        let mut completed = search.clone();
        completed.results = (0..20).map(|index| result(&index.to_string())).collect();

        apply_search_outcome(
            SearchOutcome {
                generation: 1,
                state: completed,
                result: Ok(()),
            },
            &mut app,
            &mut search,
        );

        assert_eq!(app.page, 1);
        assert_eq!(app.pending_action, AppAction::PrefetchNextPage(1));
    }

    #[test]
    fn successful_outcome_finishes_a_partial_viewed_page_before_prefetching() {
        let mut app = App::new("query".to_string(), 10, Config::default());
        app.page = 1;
        app.loading = true;
        app.search_phase = Some(SearchPhase::RequestedPage { target_page: 1 });
        let mut search = PaginatedSearch::new("query", 10, false);
        let mut completed = search.clone();
        completed.results = (0..15).map(|index| result(&index.to_string())).collect();

        apply_search_outcome(
            SearchOutcome {
                generation: 1,
                state: completed,
                result: Ok(()),
            },
            &mut app,
            &mut search,
        );

        assert_eq!(app.page, 1);
        assert_eq!(app.pending_action, AppAction::FetchNextPage(1));
    }

    #[test]
    fn completed_background_prefetch_keeps_the_viewed_page_and_does_not_run_ahead() {
        let mut app = App::new("query".to_string(), 10, Config::default());
        app.results = (0..20).map(|index| result(&index.to_string())).collect();
        app.total_results = 20;
        app.page = 1;
        app.loading = true;
        app.search_phase = Some(SearchPhase::Prefetch { target_page: 2 });
        let mut search = PaginatedSearch::new("query", 10, false);
        let mut completed = search.clone();
        completed.results = (0..30).map(|index| result(&index.to_string())).collect();

        apply_search_outcome(
            SearchOutcome {
                generation: 1,
                state: completed,
                result: Ok(()),
            },
            &mut app,
            &mut search,
        );

        assert_eq!(app.page, 1);
        assert_eq!(app.pending_action, AppAction::None);
        assert!(!app.loading);
        assert!(app.search_phase.is_none());
    }

    #[test]
    fn active_search_caps_event_polling_at_fifty_milliseconds() {
        assert_eq!(
            event_poll_timeout(Duration::from_millis(200), true),
            SEARCH_POLL_RATE
        );
        assert_eq!(
            event_poll_timeout(Duration::from_millis(20), true),
            Duration::from_millis(20)
        );
        assert_eq!(
            event_poll_timeout(Duration::from_millis(200), false),
            Duration::from_millis(200)
        );
    }

    #[test]
    fn search_cache_trims_queries_preserves_case_and_separates_filter_settings() {
        let mut cache = SearchCache::default();
        let mut state = PaginatedSearch::new("  Jubal SHOW ", 2, true);
        state.results = vec![result("1"), result("2")];
        cache.insert(&state);

        let cached = cache.get("Jubal SHOW", 2, true, false).unwrap();
        assert_eq!(cached.results.len(), 2);
        assert_eq!(cached.query(), "  Jubal SHOW ");
        assert!(cache.get("jubal show", 2, true, false).is_none());
        assert!(cache.get("Jubal SHOW", 2, false, false).is_none());
        assert!(cache.get("Jubal SHOW", 3, true, false).is_none());
    }

    #[test]
    fn search_cache_is_bounded_expires_entries_and_ignores_unusable_partials() {
        let mut cache = SearchCache::default();
        let mut partial = PaginatedSearch::new("partial", 2, false);
        partial.results.push(result("partial"));
        cache.insert(&partial);
        assert!(cache.entries.is_empty());

        for index in 0..=SEARCH_CACHE_CAPACITY {
            let query = format!("query {index}");
            let mut state = PaginatedSearch::new(&query, 1, false);
            state.results.push(result(&index.to_string()));
            cache.insert(&state);
        }

        assert_eq!(cache.entries.len(), SEARCH_CACHE_CAPACITY);
        assert!(cache.get("query 0", 1, false, false).is_none());
        let cached = cache.get("query 8", 1, false, false).unwrap();

        let original_fetch = Instant::now() - Duration::from_secs(60);
        cache.entries.front_mut().unwrap().fetched_at = original_fetch;
        cache.insert(&cached);
        assert_eq!(cache.entries.front().unwrap().fetched_at, original_fetch);

        cache.entries.front_mut().unwrap().fetched_at =
            Instant::now() - SEARCH_CACHE_TTL - Duration::from_secs(1);
        assert!(cache.get("query 8", 1, false, false).is_none());
    }

    #[test]
    fn applying_cached_search_restores_results_without_a_loading_state() {
        let mut app = App::new("cached".to_string(), 2, Config::default());
        app.loading = true;
        app.search_phase = Some(SearchPhase::Initial);
        let mut search = PaginatedSearch::new("old", 2, false);
        let mut cached = PaginatedSearch::new("cached", 2, false);
        cached.results = vec![result("1"), result("2")];

        apply_cached_search(cached, &mut app, &mut search);

        assert_eq!(search.query(), "cached");
        assert_eq!(app.results.len(), 2);
        assert!(!app.loading);
        assert!(app.search_phase.is_none());
        assert_eq!(app.pending_action, AppAction::PrefetchNextPage(0));
    }

    #[test]
    fn settings_sync_does_not_relabel_old_results_before_they_are_cached() {
        let config = Config {
            include_shorts: true,
            results_per_page: 20,
            ..Config::default()
        };
        let mut app = App::new("query".to_string(), 10, config);
        let mut search = PaginatedSearch::new("query", 10, true);
        search.results = (0..10).map(|index| result(&index.to_string())).collect();
        let mut temp_dir = ManagedTempDir::new(false).unwrap();

        assert!(sync_runtime_settings(&mut app, &mut search, &mut temp_dir));

        assert_eq!(app.page_size, 20);
        assert!(app.config.include_shorts);
        assert_eq!(search.page_size, 10);
        assert!(search.filter_shorts);
        assert_eq!(search.results.len(), 10);
        assert_eq!(
            app.pending_action,
            AppAction::NewSearch("query".to_string())
        );
    }
}
