// Copyright © 2026 Manuel Koch
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

mod app;
mod config;
mod git;
mod ops;
mod state;
mod theme;
mod ui;
mod utils;
mod watcher;

use anyhow::Result;
use app::{App, AppMode, Focus, HistoryFilter};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers, MouseButton,
        MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ops::{spawn_op, OpRequest, OpResult};
use ratatui::{backend::CrosstermBackend, Terminal};
use ratatui_explorer::Input as ExplorerInput;
use std::{
    io,
    sync::{
        mpsc::{self, Receiver, TryRecvError},
        Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

pub(crate) static DEBUG_LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// Single point of control for writing a log line to the debug log file.
pub(crate) fn write_debug_log(line: &app::LogLine) {
    if let Ok(mut guard) = DEBUG_LOG.lock() {
        if let Some(f) = guard.as_mut() {
            use std::io::Write as _;
            let _ = writeln!(f, "{}", line.formatted());
        }
    }
}

#[macro_export]
macro_rules! dlog {
    ($($arg:tt)*) => {{
        $crate::write_debug_log(&$crate::app::LogLine::new_at(
            $crate::app::LogLevel::Debug,
            format!($($arg)*),
        ));
    }};
}

/// Like [`dlog!`] but recorded at `Warn` level — used for perf hotspots
/// (e.g. slow event-loop ticks) so they stand out when grepping the log.
#[macro_export]
macro_rules! dlog_warn {
    ($($arg:tt)*) => {{
        $crate::write_debug_log(&$crate::app::LogLine::new_at(
            $crate::app::LogLevel::Warn,
            format!($($arg)*),
        ));
    }};
}

/// Tick interval for the event loop (UI responsiveness).
const TICK: Duration = Duration::from_millis(200);

/// Threshold for "pre-input work" (draw + watcher-drain + ops-drain), i.e.
/// time spent BEFORE the loop even checks for new input. This is pure work
/// time — it never includes idle waiting — so any excess here directly
/// delays key/mouse handling and is worth flagging even at a small value.
const SLOW_PRE_POLL_WARN: Duration = Duration::from_millis(50);

/// Threshold for a full event-loop iteration (pre-input work + the
/// `event::poll(timeout)` wait + input dispatch). Unlike `SLOW_PRE_POLL_WARN`,
/// this naturally sits close to `TICK` (200ms) on any idle iteration, since
/// `event::poll` blocks up to `TICK` waiting for input. Set comfortably above
/// `TICK` so only genuinely slow iterations (extra time beyond the normal
/// idle wait — e.g. slow input dispatch, or pre-poll work pushing the total
/// past the timeout) are logged, instead of every idle tick.
const SLOW_TOTAL_TICK_WARN: Duration = Duration::from_millis(250);

/// Minimum extra wall-clock time (beyond monotonic time) over one poll wait
/// that is taken to mean the system slept. Trigger a full refresh to pick up
/// changes that happened while sleeping.
const WAKE_THRESHOLD: Duration = Duration::from_secs(5);

/// True if the wall clock advanced much more than the monotonic clock during one
/// `event::poll` wait. The monotonic clock does not advance during system sleep
/// on macOS, while the wall clock does. Busy work advances both equally.
fn poll_indicates_wake(wall_waited: Duration, monotonic_waited: Duration) -> bool {
    wall_waited.saturating_sub(monotonic_waited) > WAKE_THRESHOLD
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!(
            "gitover v{} (commit {}, built {})",
            env!("CARGO_PKG_VERSION"),
            env!("GIT_SHORT_HASH"),
            env!("BUILD_TIMESTAMP"),
        );
        return Ok(());
    }

    let config_override = parse_path_flag(&args, "--config");
    let state_override = parse_path_flag(&args, "--state");

    // Resolve debug-log path: CLI flag takes precedence over config file option.
    let config_for_log = config::Config::load_from(&config::find_config_path());
    let raw_log_path: Option<String> = args
        .windows(2)
        .find(|w| w[0] == "--debug-log")
        .map(|w| w[1].clone())
        .or_else(|| config_for_log.general.debug_log.clone());

    let log_path = raw_log_path
        .map(|s| {
            let (path, missing) = utils::expand_path(&s);
            if !missing.is_empty() {
                for name in &missing {
                    eprintln!("error: debug-log path: unknown variable ${{{name}}}");
                }
                Err(anyhow::anyhow!(
                    "debug-log path contains unresolvable variables"
                ))
            } else {
                Ok(path)
            }
        })
        .transpose()?;

    if let Some(ref log_path) = log_path {
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
        {
            Ok(f) => {
                if let Ok(mut guard) = DEBUG_LOG.lock() {
                    *guard = Some(f);
                }
                dlog!("gitover started");
            }
            Err(e) => eprintln!("warning: cannot open debug log {log_path:?}: {e}"),
        }
    }

    // Restore terminal state even if a thread panics so the shell isn't left
    // in raw mode with mouse capture enabled (which prints escape sequences as text).
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(
            std::io::stderr(),
            crossterm::terminal::LeaveAlternateScreen,
            crossterm::event::DisableMouseCapture,
        );
        default_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new_with_overrides(config_override, state_override);

    // On first launch (empty state), seed the repo list with CWD if it is a git repo.
    if !app.state.has_any_repos() {
        if let Ok(cwd) = std::env::current_dir() {
            if git2::Repository::open(&cwd).is_ok() {
                app.state.add_repo(&cwd.to_string_lossy());
                let _ = app.state.save();
            }
        }
    }

    // Channel for background git-operation results.
    let (op_tx, op_rx) = mpsc::channel::<OpResult>();

    refresh_repos(&mut app, &op_tx);
    app.reload_history_if_open(false);
    app.refresh_details();

    // Trigger initial release check
    if app.config.general.release_check_interval().is_some() {
        spawn_release_check(&op_tx);
    }

    let mut dirty_rx = watcher::start(app.repos.iter().map(|r| r.path.clone()).collect());

    let result = run_app(&mut terminal, &mut app, &mut dirty_rx, &op_tx, &op_rx);

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    if let Err(e) = result {
        eprintln!("Error: {e}");
    }

    Ok(())
}

fn run_app<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    dirty_rx: &mut std::sync::mpsc::Receiver<String>,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    op_rx: &Receiver<OpResult>,
) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    let mut wake_detected = false;

    loop {
        // Track where the time within this iteration goes so a slow tick can
        // be attributed to a specific stage (draw / watcher-drain / ops-drain
        // / input handling) instead of just "the UI froze".
        let tick_start = Instant::now();

        if app.take_full_repaint_request() {
            terminal.clear()?;
        }
        let draw_start = Instant::now();
        terminal.draw(|f| ui::draw(f, app))?;
        let draw_elapsed = draw_start.elapsed();

        // Drain watcher notifications.
        // NOTE: dirty paths are refreshed via spawn_refresh(), which offloads
        // git::get_repo_status() to a worker thread and reports back through
        // op_tx/op_rx (see handle_op_result()), same as manual refreshes.
        // This keeps the event loop free to keep handling key/mouse input
        // even when the watcher emits dirty signals frequently (e.g. once
        // per debounce window per repo across many repos).
        let dirty_drain_start = Instant::now();
        let mut dirty_drain_count: usize = 0;
        loop {
            match dirty_rx.try_recv() {
                Ok(dirty_path) => {
                    dirty_drain_count += 1;
                    spawn_refresh(app, op_tx, &dirty_path);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        let dirty_drain_elapsed = dirty_drain_start.elapsed();
        if dirty_drain_count > 0 {
            dlog!(
                "watcher-dirty: drained {} repo(s) in {:?} total",
                dirty_drain_count,
                dirty_drain_elapsed
            );
        }

        // Drain completed git-operation results. Per-result state is applied
        // immediately; the selected-repo UI refresh runs once after the drain.
        let ops_drain_start = Instant::now();
        let mut ops_drain_count: usize = 0;
        let mut changed_repo_paths: Vec<String> = Vec::new();
        loop {
            match op_rx.try_recv() {
                Ok(result) => {
                    ops_drain_count += 1;
                    if let Some(repo_path) = handle_op_result(app, result) {
                        changed_repo_paths.push(repo_path);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        if !changed_repo_paths.is_empty() {
            refresh_selected_repo_view(app, &changed_repo_paths);
        }
        let ops_drain_elapsed = ops_drain_start.elapsed();

        // Detect wake-from-sleep (flagged by the poll wait below, so that slow
        // work in this loop iteration is not mistaken for a suspended process)
        if wake_detected {
            refresh_repos(app, op_tx);
            app.request_full_repaint();
        }

        // Check if the automatic background fetch timer has fired.
        if app.is_auto_fetch_due() {
            app.reset_auto_fetch_timer();
            launch_all_fetch(app, op_tx);
        }

        // Check if the release check timer has fired.
        if app.is_release_check_due() {
            app.reset_release_check_timer();
            dlog!("release check timer fired, spawning check");
            spawn_release_check(op_tx);
        }

        // Check if popup message should auto-dismiss
        if matches!(app.mode, AppMode::PopupMessage) {
            app.check_popup_timeout();
        }
        app.tick_header_flash();
        let last_tick = Instant::now();
        app.spinner_tick = app.spinner_tick.wrapping_add(1);

        // Time spent this tick BEFORE we even check for new input — this is
        // the portion of a tick that delays key/mouse handling regardless of
        // whether an event is pending. Large values here (driven mostly by
        // dirty_drain_elapsed, since draw and ops-drain are normally cheap)
        // are the direct cause of perceived input lag.
        let pre_poll_elapsed = draw_elapsed + dirty_drain_elapsed + ops_drain_elapsed;
        if pre_poll_elapsed > SLOW_PRE_POLL_WARN {
            dlog_warn!(
                "slow tick: pre-input work took {:?} (draw={:?} watcher_drain={:?} [{} repo(s)] ops_drain={:?} [{} result(s)]) — input handling was delayed by this long",
                pre_poll_elapsed,
                draw_elapsed,
                dirty_drain_elapsed,
                dirty_drain_count,
                ops_drain_elapsed,
                ops_drain_count
            );
        }

        let timeout = TICK
            .checked_sub(last_tick.elapsed())
            .unwrap_or(Duration::ZERO);

        let poll_start_monotonic = Instant::now();
        let poll_start_wall = SystemTime::now();
        let input_ready = event::poll(timeout)?;
        let wall_waited = poll_start_wall.elapsed().unwrap_or(Duration::ZERO);
        wake_detected = poll_indicates_wake(wall_waited, poll_start_monotonic.elapsed());
        if input_ready {
            let ev = event::read()?;
            let ev =
                normalize_modified_enter_event(ev, matches!(app.mode, AppMode::CommitMessageInput));
            if let Event::Key(key) = &ev {
                dlog!(
                    "key: code={:?} modifiers={:?} mode={:?} pre_poll_stall={:?}",
                    key.code,
                    key.modifiers,
                    app.mode,
                    pre_poll_elapsed
                );
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    app.should_quit = true;
                    continue;
                }
                // Alt-f / Option-f: global shortcut — fetch all repos from any mode.
                // macOS Terminal sends ƒ (U+0192) with no modifier instead of ALT+'f'.
                let is_alt_f = (key.modifiers.contains(KeyModifiers::ALT)
                    && key.code == KeyCode::Char('f'))
                    || key.code == KeyCode::Char('ƒ');
                if is_alt_f {
                    dlog!("alt-f matched → launch_all_fetch");
                    app.reset_auto_fetch_timer();
                    launch_all_fetch(app, op_tx);
                    continue;
                }
                dlog!(
                    "alt-f NOT matched (modifiers={:?} code={:?})",
                    key.modifiers,
                    key.code
                );
            }

            // Handle mouse events (clicks for focus, wheel for scroll)
            // Skip while a modal overlay is open so the underlying panes don't scroll.
            if let Event::Mouse(mouse) = &ev {
                if matches!(app.mode, AppMode::HelpOverlay) {
                    match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            app.help_overlay_scroll = app.help_overlay_scroll.saturating_sub(1);
                        }
                        MouseEventKind::ScrollDown => {
                            app.help_overlay_scroll = app
                                .help_overlay_scroll
                                .saturating_add(1)
                                .min(app.help_overlay_max_scroll);
                        }
                        MouseEventKind::Down(MouseButton::Left) => {
                            let outside = app.help_overlay_area.is_none_or(|r| {
                                mouse.column < r.x
                                    || mouse.column >= r.x + r.width
                                    || mouse.row < r.y
                                    || mouse.row >= r.y + r.height
                            });
                            if outside {
                                app.help_overlay_scroll = 0;
                                app.restore_base_mode();
                            }
                        }
                        _ => {}
                    }
                } else {
                    handle_mouse_event(app, op_tx, mouse);
                }
            }

            // Ctrl-L: force a full screen repaint in any mode.
            if let Event::Key(key) = &ev {
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('l') {
                    app.request_full_repaint();
                    app.set_header_flash("⟳ redraw");
                    continue;
                }
            }

            match app.mode {
                AppMode::Normal | AppMode::History => {
                    if let Event::Key(key) = &ev {
                        handle_base_mode_key(app, op_tx, key.code, key.modifiers);
                    }
                }
                AppMode::FilePicker => handle_picker_event(app, dirty_rx, &ev),
                AppMode::ConfirmRemove => {
                    if let Event::Key(key) = &ev {
                        handle_confirm_remove_key(app, dirty_rx, op_tx, key.code);
                    }
                }
                AppMode::ActionMenu => {
                    if let Event::Key(key) = &ev {
                        handle_menu_key(app, dirty_rx, op_tx, key.code, key.modifiers);
                    }
                }
                AppMode::BranchSelect => {
                    if let Event::Key(key) = &ev {
                        handle_branch_select_key(app, op_tx, key.code);
                    }
                }
                AppMode::NewBranchInput => {
                    if let Event::Key(key) = &ev {
                        handle_new_branch_key(app, op_tx, key.code, key.modifiers);
                    }
                }
                AppMode::RenameBranchInput => {
                    if let Event::Key(key) = &ev {
                        handle_rename_branch_key(app, op_tx, key.code);
                    }
                }
                AppMode::CommitMessageInput => {
                    if let Event::Key(key) = &ev {
                        handle_commit_message_key(app, op_tx, *key);
                    }
                }
                AppMode::ConfirmForcePush => {
                    if let Event::Key(key) = &ev {
                        handle_confirm_force_push_key(app, op_tx, key.code);
                    }
                }

                AppMode::ConfirmForcePushBranch => {
                    if let Event::Key(key) = &ev {
                        handle_confirm_force_push_branch_key(app, op_tx, key.code);
                    }
                }

                AppMode::ConfirmDeleteLocalBranch => {
                    if let Event::Key(key) = &ev {
                        handle_confirm_delete_local_branch_key(app, op_tx, key.code);
                    }
                }
                AppMode::HistoryActionMenu => {
                    if let Event::Key(key) = &ev {
                        handle_history_menu_key(app, op_tx, key.code);
                    }
                }
                AppMode::LogActionMenu => {
                    if let Event::Key(key) = &ev {
                        handle_log_menu_key(app, op_tx, key.code);
                    }
                }
                AppMode::FileActionMenu => {
                    if let Event::Key(key) = &ev {
                        handle_file_menu_key(app, op_tx, key.code);
                    }
                }
                AppMode::BranchActionMenu => {
                    if let Event::Key(key) = &ev {
                        handle_branch_menu_key(app, op_tx, key.code, key.modifiers);
                    }
                }
                AppMode::PopupMessage => {
                    // Any key dismisses the popup immediately
                    if let Event::Key(_) = &ev {
                        app.popup_message = None;
                        app.popup_show_time = None;
                        app.restore_base_mode();
                    }
                }
                AppMode::HelpOverlay => {
                    if let Event::Key(key) = &ev {
                        match key.code {
                            KeyCode::Down => {
                                app.help_overlay_scroll = app
                                    .help_overlay_scroll
                                    .saturating_add(1)
                                    .min(app.help_overlay_max_scroll);
                            }
                            KeyCode::Up => {
                                app.help_overlay_scroll = app.help_overlay_scroll.saturating_sub(1);
                            }
                            KeyCode::PageDown => {
                                app.help_overlay_scroll = app
                                    .help_overlay_scroll
                                    .saturating_add(10)
                                    .min(app.help_overlay_max_scroll);
                            }
                            KeyCode::PageUp => {
                                app.help_overlay_scroll =
                                    app.help_overlay_scroll.saturating_sub(10);
                            }
                            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?') => {
                                app.help_overlay_scroll = 0;
                                app.restore_base_mode();
                            }
                            _ => {}
                        }
                    }
                }
                AppMode::SectionNameInput => {
                    if let Event::Key(key) = &ev {
                        handle_section_name_input_key(app, key.code);
                    }
                }
                AppMode::ConfirmRemoveSection => {
                    if let Event::Key(key) = &ev {
                        handle_confirm_remove_section_key(app, key.code);
                    }
                }
                AppMode::SectionSelect => {
                    if let Event::Key(key) = &ev {
                        handle_section_select_key(app, key.code);
                    }
                }
            }
        }

        let tick_elapsed = tick_start.elapsed();
        if tick_elapsed > SLOW_TOTAL_TICK_WARN {
            dlog_warn!(
                "slow tick: total={:?} draw={:?} watcher_drain={:?} ops_drain={:?}",
                tick_elapsed,
                draw_elapsed,
                dirty_drain_elapsed,
                ops_drain_elapsed
            );
        }

        if app.should_quit {
            break;
        }
    }

    Ok(())
}

/// Handle mouse events: clicks set pane focus, wheel scrolls the current pane.
fn handle_mouse_event(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    mouse: &MouseEvent,
) {
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            // ActionMenu mode:
            // - click on item executes it
            // - click outside closes menu
            if matches!(
                app.mode,
                AppMode::ActionMenu
                    | AppMode::HistoryActionMenu
                    | AppMode::FileActionMenu
                    | AppMode::BranchActionMenu
            ) {
                if let Some(item_idx) = menu_item_under_mouse(app, mouse) {
                    if let Some(item) = app.menu_items.get(item_idx).cloned() {
                        if !item.is_separator {
                            if matches!(app.mode, AppMode::FileActionMenu) {
                                dispatch_file_menu_action(app, op_tx, item.key);
                            } else if matches!(app.mode, AppMode::BranchActionMenu) {
                                dispatch_branch_menu_action(app, op_tx, item.key);
                            } else if matches!(app.mode, AppMode::HistoryActionMenu) {
                                dispatch_history_menu_action(app, op_tx, item.key);
                            } else {
                                activate_menu_item(app, op_tx, &item);
                            }
                        }
                    }
                } else {
                    app.close_menu();
                }
                return;
            }

            // BranchSelect popup: click on a branch entry to select and checkout.
            if matches!(app.mode, AppMode::BranchSelect) {
                // Determine the popup geometry similar to draw_branch_select.
                let term_area = app
                    .cached_pane_areas
                    .as_ref()
                    .map(|a| a.terminal)
                    .unwrap_or_default();
                // Height calculation matches UI.
                let height = (app.branch_items.len() as u16 + 4)
                    .clamp(ui::BRANCH_SELECT_MIN_HEIGHT, ui::BRANCH_SELECT_MAX_HEIGHT)
                    .min(term_area.height);
                let popup = ui::centered_rect(ui::BRANCH_SELECT_WIDTH_PCT, height, term_area);
                let inner = ratatui::widgets::Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title("")
                    .inner(popup);
                // If click inside the inner rect, determine which row.
                if mouse.column >= inner.x
                    && mouse.column < inner.x + inner.width
                    && mouse.row >= inner.y
                    && mouse.row < inner.y + inner.height
                {
                    let row_offset = (mouse.row - inner.y) as usize;
                    // Visible rows start at inner.y, no header.
                    // Determine start index as UI does.
                    let visible = inner.height as usize;
                    let start = if app.branch_selected >= visible {
                        app.branch_selected + 1 - visible
                    } else {
                        0
                    };
                    let idx = start + row_offset;
                    if idx < app.branch_items.len() {
                        app.branch_selected = idx;
                    }
                    // Perform checkout of the selected branch.
                    if let Some(item) = app.selected_branch_item().cloned() {
                        app.close_branch_select();
                        let (name, is_remote) = if item.is_remote {
                            (format!("origin/{}", item.name), true)
                        } else {
                            (item.name, false)
                        };
                        launch_op(app, op_tx, OpRequest::CheckoutBranch { name, is_remote });
                    }
                } else {
                    // Click outside popup just closes it.
                    app.close_branch_select();
                }
                return;
            }

            // Repos-divider drag: start drag when clicking on the bottom border
            // of the repos pane (only when optional panes are open below it).
            if matches!(app.mode, AppMode::Normal | AppMode::History)
                && is_repos_divider(app, mouse)
            {
                app.dragging_repos_divider = true;
                return;
            }

            // Details-divider drag: start drag when clicking on the left border
            // of the details pane.
            if matches!(app.mode, AppMode::Normal | AppMode::History)
                && is_details_divider(app, mouse)
            {
                app.dragging_details_divider = true;
                return;
            }

            let now = std::time::Instant::now();
            let pos = (mouse.column, mouse.row);
            let is_double_click = app
                .last_click_time
                .map(|t| now.duration_since(t) < std::time::Duration::from_millis(300))
                .unwrap_or(false)
                && app.last_click_pos == Some(pos);

            if is_double_click {
                if matches!(app.focus, Focus::Repos) {
                    app.open_repo_action_menu();
                } else if matches!(app.focus, Focus::FileStatus) {
                    app.open_file_action_menu();
                }
            } else {
                handle_mouse_click(app, mouse);
                app.reload_history_if_open(false);
                app.refresh_details();
            }

            app.last_click_time = Some(now);
            app.last_click_pos = Some(pos);
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if app.dragging_repos_divider {
                update_repos_height_from_drag(app, mouse);
            }
            if app.dragging_details_divider {
                update_details_width_from_drag(app, mouse);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if app.dragging_repos_divider {
                update_repos_height_from_drag(app, mouse);
                app.dragging_repos_divider = false;
            }
            if app.dragging_details_divider {
                update_details_width_from_drag(app, mouse);
                app.dragging_details_divider = false;
            }
        }
        // NOTE: Moved events (no button held) require the terminal to honour the
        // `?1003h` any-event mouse mode that crossterm requests via EnableMouseCapture.
        // ZED and kitty send them correctly; iTerm2 does not, so the hover indicator
        // on the repos divider is never triggered there. Drag (button-held motion) uses
        // `?1002h` which iTerm2 does support, so drag itself works fine in iTerm2.
        MouseEventKind::Moved => {
            let in_base_mode = matches!(app.mode, AppMode::Normal | AppMode::History);
            app.hover_repos_divider = in_base_mode && is_repos_divider(app, mouse);
            app.hover_details_divider = in_base_mode && is_details_divider(app, mouse);
        }
        MouseEventKind::ScrollUp => {
            if matches!(app.mode, AppMode::ActionMenu) {
                app.menu_previous();
            } else {
                focus_pane_under_mouse(app, mouse);
                app.previous();
                app.reload_history_if_open(false);
                app.refresh_details();
            }
        }
        MouseEventKind::ScrollDown => {
            if matches!(app.mode, AppMode::ActionMenu) {
                app.menu_next();
            } else {
                focus_pane_under_mouse(app, mouse);
                app.next();
                app.reload_history_if_open(false);
                app.refresh_details();
            }
        }
        _ => {}
    }
}

/// Returns true when the mouse is on the bottom border row of the repos pane
/// and at least one optional pane is visible below (making the divider draggable).
fn is_repos_divider(app: &App, mouse: &MouseEvent) -> bool {
    let Some(areas) = &app.cached_pane_areas else {
        return false;
    };
    let has_panes_below =
        areas.file_status.is_some() || areas.history.is_some() || areas.log.is_some();
    if !has_panes_below {
        return false;
    }
    mouse.row == areas.repos.y + areas.repos.height.saturating_sub(1)
}

/// Recompute `repos_height_override` so the bottom of the repos pane tracks the mouse row.
fn update_repos_height_from_drag(app: &mut App, mouse: &MouseEvent) {
    let Some(areas) = app.cached_pane_areas.clone() else {
        return;
    };
    let open_panes = [
        areas.file_status.is_some(),
        areas.history.is_some(),
        areas.log.is_some(),
    ]
    .into_iter()
    .filter(|&p| p)
    .count() as u16;
    if open_panes == 0 {
        return;
    }
    let total_available = (areas.terminal.y + areas.terminal.height).saturating_sub(areas.repos.y);
    let new_height = mouse.row.saturating_sub(areas.repos.y) + 1;
    const MIN_REPOS: u16 = 4;
    let max_h = total_available
        .saturating_sub(open_panes * 3)
        .max(MIN_REPOS);
    app.repos_height_override = Some(new_height.clamp(MIN_REPOS, max_h));
}

/// Returns true when the mouse is on the left border column of the details pane
/// (the vertical divider between the left panes and the details pane).
fn is_details_divider(app: &App, mouse: &MouseEvent) -> bool {
    let Some(areas) = &app.cached_pane_areas else {
        return false;
    };
    let Some(diff) = areas.diff else {
        return false;
    };
    mouse.column == diff.x && mouse.row >= diff.y && mouse.row < diff.y + diff.height
}

/// Recompute `details_width_override` so the left edge of the details pane tracks the mouse column.
fn update_details_width_from_drag(app: &mut App, mouse: &MouseEvent) {
    let Some(areas) = app.cached_pane_areas.clone() else {
        return;
    };
    let full_w = areas.terminal.width;
    const MIN_W: u16 = 15;
    let new_w = (areas.terminal.x + full_w).saturating_sub(mouse.column);
    app.details_width_override = Some(new_w.clamp(MIN_W, full_w.saturating_sub(MIN_W)));
}

/// Determine which pane a mouse click landed on and set focus accordingly.
/// Also updates the selection index if clicking in the repos table.
fn handle_mouse_click(app: &mut App, mouse: &MouseEvent) {
    // Only handle clicks in Normal or History mode (not during popups)
    if !matches!(app.mode, AppMode::Normal | AppMode::History) {
        return;
    }

    // Use the cached pane areas from the last draw call
    let Some(areas) = &app.cached_pane_areas else {
        return;
    };

    let click = (mouse.column, mouse.row);

    // Check each visible pane in priority order
    if let Some(file_status_area) = &areas.file_status {
        if in_rect(click, *file_status_area) {
            app.focus = Focus::FileStatus;
            // Also select the file under the mouse, if any
            if let Some(row) = file_status_row_under_mouse(app, mouse, *file_status_area) {
                app.file_status_selected = row;
            }
            app.refresh_details();
            return;
        }
    }

    if let Some(history_area) = &areas.history {
        if in_rect(click, *history_area) {
            app.focus = Focus::History;
            // Also select the commit/change under the mouse, if any
            if let Some(row) = history_row_under_mouse(app, mouse, *history_area) {
                app.history_selected = row;
            }
            app.refresh_details();
            return;
        }
    }

    if let Some(diff_area) = &areas.diff {
        if in_rect(click, *diff_area) {
            app.focus = Focus::Details;
            return;
        }
    }

    if let Some(log_area) = &areas.log {
        if in_rect(click, *log_area) {
            app.focus = Focus::Log;
            return;
        }
    }

    if let Some(branches_area) = &areas.branches {
        if in_rect(click, *branches_area) {
            app.focus = Focus::Branches;
            if let Some(row) = branches_row_under_mouse(app, mouse, *branches_area) {
                if row != app.branches_pane_selected {
                    app.branches_pane_selected = row;
                    app.reload_history_from_branches();
                }
            }
            return;
        }
    }

    if in_rect(click, areas.repos) {
        app.focus = Focus::Repos;
        if let Some(selected_row) = row_under_mouse(app, mouse, areas.repos) {
            if let Some(section_idx) =
                section_indicator_under_mouse(app, mouse, areas.repos, selected_row)
            {
                app.toggle_section_collapsed(section_idx);
                app.refresh_details();
                return;
            }
            if selected_row != app.selected {
                app.selected = selected_row;
                app.file_status_selected = 0;
                app.file_status_scroll = 0;
                app.reload_history_if_open(false);
                app.refresh_details();
            }
        }
    }
}

/// Set focus to whichever pane the mouse cursor is currently over.
/// Used by scroll events so scrolling an unfocused pane works intuitively.
fn focus_pane_under_mouse(app: &mut App, mouse: &MouseEvent) {
    if !matches!(app.mode, AppMode::Normal | AppMode::History) {
        return;
    }
    let Some(areas) = &app.cached_pane_areas else {
        return;
    };
    let pos = (mouse.column, mouse.row);
    if let Some(a) = areas.file_status {
        if in_rect(pos, a) {
            app.focus = Focus::FileStatus;
            return;
        }
    }
    if let Some(a) = areas.history {
        if in_rect(pos, a) {
            app.focus = Focus::History;
            return;
        }
    }
    if let Some(a) = areas.diff {
        if in_rect(pos, a) {
            app.focus = Focus::Details;
            return;
        }
    }
    if let Some(a) = areas.log {
        if in_rect(pos, a) {
            app.focus = Focus::Log;
            return;
        }
    }
    if let Some(a) = areas.branches {
        if in_rect(pos, a) {
            app.focus = Focus::Branches;
            return;
        }
    }
    if in_rect(pos, areas.repos) {
        app.focus = Focus::Repos;
    }
}

/// Returns true if (col, row) is inside the given rect.
fn in_rect((col, row): (u16, u16), rect: ratatui::layout::Rect) -> bool {
    col >= rect.x && col < rect.x + rect.width && row >= rect.y && row < rect.y + rect.height
}

/// Given a mouse click in the repos table area, return the row index (0-based)
/// that corresponds to the click, or None if the click is on a border/header.
fn row_under_mouse(
    app: &App,
    mouse: &MouseEvent,
    table_area: ratatui::layout::Rect,
) -> Option<usize> {
    // 1 top border + 1 header row = first data row at y + 2.
    let inner_top = table_area.y + 2;
    let inner_bottom = table_area.y + table_area.height - 1; // -1 for bottom border
    let row = mouse.row;

    if row < inner_top || row >= inner_bottom {
        return None;
    }

    let row_index = (row - inner_top) as usize;

    // Account for table_offset (scrolled rows)
    let offset_row = row_index + app.table_offset;

    // Clamp to visible rows (section title rows + repo rows).
    if offset_row < app.visible_rows().len() {
        Some(offset_row)
    } else {
        None
    }
}

/// If the clicked row is a named section-title row and the horizontal click
/// position lands inside the `▶`/`▼` indicator itself, return that section's
/// index.  Otherwise return `None`.  Clicks anywhere else on the title row
/// keep the normal select-only behaviour (no toggle).
fn section_indicator_under_mouse(
    app: &App,
    mouse: &MouseEvent,
    table_area: ratatui::layout::Rect,
    row_index: usize,
) -> Option<usize> {
    let app::VisibleRow::SectionTitle(section_idx) = *app.visible_rows().get(row_index)? else {
        return None;
    };
    if section_idx == 0 {
        return None;
    }

    // The indicator is the `▶` / `▼` glyph at the start of the title cell; a
    // trailing space separates it from the name and is treated as empty space
    // (not part of the click target).  Match the rendered glyph width.
    let glyph = if app.state.sections[section_idx].collapsed {
        "▶"
    } else {
        "▼"
    };
    let indicator_w = unicode_width::UnicodeWidthStr::width(glyph) as u16;
    if indicator_w == 0 {
        return None;
    }

    // Column 0 starts right after the `> ` highlight gutter and the borders.
    let inner_x = table_area.x + 1;
    let highlight_w: u16 = 2;
    let indicator_x0 = inner_x + highlight_w;
    let indicator_x1 = indicator_x0.saturating_add(indicator_w);
    if mouse.column >= indicator_x0 && mouse.column < indicator_x1 {
        Some(section_idx)
    } else {
        None
    }
}

/// Given a mouse click in the Branches pane, return the branch index under the mouse.
fn branches_row_under_mouse(
    app: &App,
    mouse: &MouseEvent,
    pane_area: ratatui::layout::Rect,
) -> Option<usize> {
    // 1 border + 1 header row = data starts at y + 2.
    let inner_top = pane_area.y + 2;
    let inner_bottom = pane_area.y + pane_area.height - 1;
    let row = mouse.row;
    if row < inner_top || row >= inner_bottom {
        return None;
    }
    let row_index = (row - inner_top) as usize;
    let offset_row = row_index + app.branches_pane_scroll;
    if offset_row < app.branch_info_list.len() {
        Some(offset_row)
    } else {
        None
    }
}

/// Given a mouse click in the File Status pane area, return the file index
/// (0-based in the full file list) under the mouse, or None.
fn file_status_row_under_mouse(
    app: &App,
    mouse: &MouseEvent,
    pane_area: ratatui::layout::Rect,
) -> Option<usize> {
    // The block has borders (1 on each side) and no header row.
    // Inner area starts at pane_area.y + 1 (top border).
    let inner_top = pane_area.y + 1;
    let inner_bottom = pane_area.y + pane_area.height - 1; // -1 for bottom border
    let row = mouse.row;

    if row < inner_top || row >= inner_bottom {
        return None;
    }

    let row_index = (row - inner_top) as usize;
    let files = app.selected_files();
    let offset_row = row_index + app.file_status_scroll;

    if offset_row < files.len() {
        Some(offset_row)
    } else {
        None
    }
}

/// Given a mouse click in the History pane area, return the flat row index
/// (0-based across commits + file sub-rows) under the mouse, or None.
fn history_row_under_mouse(
    app: &App,
    mouse: &MouseEvent,
    pane_area: ratatui::layout::Rect,
) -> Option<usize> {
    // The block has borders (1 on each side) and no header row.
    // Inner area starts at pane_area.y + 1 (top border).
    let inner_top = pane_area.y + 1;
    let inner_bottom = pane_area.y + pane_area.height - 1;
    let row = mouse.row;

    if row < inner_top || row >= inner_bottom {
        return None;
    }

    let row_index = (row - inner_top) as usize;
    let offset_row = row_index + app.history_scroll;

    if offset_row < app.history_row_count() {
        Some(offset_row)
    } else {
        None
    }
}

pub fn menu_item_under_mouse(app: &App, mouse: &MouseEvent) -> Option<usize> {
    let area = ui::action_menu_area(app);
    let (col, row) = (mouse.column, mouse.row);

    if col < area.x || col >= area.x + area.width || row < area.y || row >= area.y + area.height {
        return None;
    }

    let inner_top = area.y + 1;
    let inner_bottom = area.y + area.height - 1;

    if row < inner_top || row >= inner_bottom {
        return None;
    }

    let item_index = (row - inner_top) as usize + app.menu_scroll;
    if item_index >= app.menu_items.len() {
        return None;
    }

    Some(item_index)
}

/// Dispatch a base-mode key press (AppMode::Normal | AppMode::History) by the
/// focused pane. Each focus handler first consults `handle_global_key` and
/// returns early when it handled the key.
fn handle_base_mode_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    match app.focus {
        Focus::Repos => handle_repos_key(app, op_tx, key, modifiers),
        Focus::History => handle_history_key(app, op_tx, key, modifiers),
        Focus::Branches => handle_branches_key(app, op_tx, key, modifiers),
        Focus::FileStatus => handle_file_status_key(app, op_tx, key, modifiers),
        Focus::Log => handle_log_key(app, op_tx, key, modifiers),
        Focus::Details => handle_details_key(app, op_tx, key, modifiers),
    }
}

/// Focus-independent key handling: same behaviour regardless of the focused
/// pane. Each focus handler calls this first; the return value tells it
/// whether the key was handled.
fn handle_global_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    modifiers: KeyModifiers,
) -> bool {
    match key {
        KeyCode::Tab => {
            app.cycle_focus();
            app.refresh_details();
            true
        }
        KeyCode::BackTab => {
            app.cycle_focus_reverse();
            app.refresh_details();
            true
        }
        KeyCode::Down
            if !(app.focus == Focus::History && modifiers.contains(KeyModifiers::SHIFT)) =>
        {
            app.next();
            if app.focus == Focus::Branches {
                app.reload_history_from_branches();
            } else {
                app.reload_history_if_open(false);
            }
            app.refresh_details();
            true
        }
        KeyCode::Up
            if !(app.focus == Focus::History && modifiers.contains(KeyModifiers::SHIFT)) =>
        {
            app.previous();
            if app.focus == Focus::Branches {
                app.reload_history_from_branches();
            } else {
                app.reload_history_if_open(false);
            }
            app.refresh_details();
            true
        }
        KeyCode::PageDown => {
            app.next_page();
            if app.focus == Focus::Branches {
                app.reload_history_from_branches();
            } else {
                app.reload_history_if_open(false);
            }
            app.refresh_details();
            true
        }
        KeyCode::PageUp => {
            app.previous_page();
            if app.focus == Focus::Branches {
                app.reload_history_from_branches();
            } else {
                app.reload_history_if_open(false);
            }
            app.refresh_details();
            true
        }
        // Section-aware refresh: a section-title row refreshes just that
        // section's repos, any other row refreshes all tracked repos.
        KeyCode::Char('r') => {
            if let Some(section_idx) = app.selected_section_title_idx() {
                refresh_section_repos(app, op_tx, section_idx);
            } else {
                refresh_repos(app, op_tx);
            }
            true
        }
        KeyCode::Char('s') => {
            app.toggle_file_status();
            true
        }
        KeyCode::Char('l') => {
            app.toggle_log();
            true
        }
        KeyCode::Char('d') => {
            app.toggle_details();
            true
        }
        KeyCode::Char('b') => {
            if app.show_branches {
                app.close_branches_pane();
            } else {
                app.open_branches_pane();
            }
            true
        }
        // Enter opens context-sensitive action menu
        KeyCode::Enter => {
            if app.focus == Focus::Branches {
                app.open_branch_action_menu();
            } else if app.focus == Focus::History && app.show_history {
                app.open_history_action_menu();
            } else if app.focus == Focus::Log && app.show_log {
                app.open_log_action_menu();
            } else if app.focus == Focus::FileStatus && app.show_file_status {
                app.open_file_action_menu();
            } else if app.focus != Focus::Details {
                // Repos-pane default; Details pane has no action menu.
                app.open_repo_action_menu();
            }
            true
        }
        // Direct shortcuts: repo-pane actions (`f`, `p`, `P`, `c`) are handled
        // by `handle_repos_key` / `handle_branches_key` — they do not fire from
        // other panes.
        // h toggles the History pane from any base-mode focus.
        KeyCode::Char('h') => {
            if app.show_history {
                app.close_history();
            } else {
                app.open_history(app::HistoryFilter::Full);
            }
            true
        }
        KeyCode::Char('T') => {
            app.next_theme();
            true
        }
        KeyCode::Char('?') => {
            app.mode = AppMode::HelpOverlay;
            true
        }
        KeyCode::Esc => {
            if app.focus == Focus::Branches {
                app.close_branches_pane();
            }
            true
        }
        _ => false,
    }
}

fn handle_repos_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    if handle_global_key(app, op_tx, key, modifiers) {
        return;
    }
    // Alt+Shift+P directly opens the force-push confirmation, mirroring the
    // action-menu behaviour. Handled before the plain `p`/`P` arms so the
    // modified chord is never shrunk to a normal pull/push.
    if is_alt_shift_p(modifiers, key) {
        app.confirm_force_push();
        return;
    }
    match key {
        // Collapse / expand repo sections.
        KeyCode::Left => app.collapse_current_section(),
        KeyCode::Right => app.expand_current_section(),
        KeyCode::Char('A') => app.enter_pick_mode(),
        KeyCode::Char('D') => app.request_remove_selected(),
        // Repo-pane direct shortcuts (bypass menu). These are repo-only actions
        // and therefore fire only while the Repositories pane has focus.
        KeyCode::Char('f') => {
            if let Some(section_idx) = app.selected_section_title_idx() {
                dlog!(
                    "key 'f': section title selected → launch_section_fetch (section_idx={}, repos_in_section={})",
                    section_idx,
                    app.state.sections.get(section_idx).map(|s| s.repos.len()).unwrap_or(0)
                );
                launch_section_fetch(app, op_tx, section_idx);
            } else {
                let selected_repo = app.selected_repo_idx();
                dlog!(
                    "key 'f': NO section title selected → fall through to single-repo fetch \
                     (app.selected={}, visible_rows={}, selected_repo={:?}, visible_row={:?})",
                    app.selected,
                    app.visible_rows().len(),
                    selected_repo,
                    app.visible_rows().get(app.selected)
                );
                launch_op(app, op_tx, OpRequest::Fetch);
            }
        }
        KeyCode::Char('p') => launch_op(app, op_tx, OpRequest::Pull),
        KeyCode::Char('P') => launch_op(app, op_tx, OpRequest::Push),
        KeyCode::Char('c') => app.open_branch_select(),
        _ => {}
    }
}

fn handle_branches_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    if handle_global_key(app, op_tx, key, modifiers) {
        return;
    }
    match key {
        // Branch-pane direct actions. `p` fast-forward pulls the highlighted
        // branch, falling back to a plain repo pull when not applicable; `P`
        // pushes; `c` checks the highlighted branch out directly.
        KeyCode::Char('p') => {
            if let Some(op) = branch_pull_op(app) {
                launch_op(app, op_tx, op);
            } else {
                launch_op(app, op_tx, OpRequest::Pull);
            }
        }
        KeyCode::Char('P') => {
            launch_op(app, op_tx, OpRequest::Push);
        }
        KeyCode::Char('c') => {
            if let Some(b) = app.selected_branch_info().cloned() {
                if !b.is_current {
                    let (name, is_remote) = if b.is_remote_only {
                        (format!("origin/{}", b.name), true)
                    } else {
                        (b.name, false)
                    };
                    launch_op(app, op_tx, OpRequest::CheckoutBranch { name, is_remote });
                }
            }
        }
        _ => {}
    }
}

fn handle_file_status_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    handle_global_key(app, op_tx, key, modifiers);
}

fn handle_log_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    handle_global_key(app, op_tx, key, modifiers);
}

fn handle_details_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    handle_global_key(app, op_tx, key, modifiers);
}

/// Spawn a background thread to check the GitHub Releases API for a new version.
fn spawn_release_check(op_tx: &std::sync::mpsc::Sender<OpResult>) {
    spawn_op(
        None, // no repo path for app-wide check
        OpRequest::CheckRelease,
        None, // no git binary needed for release check
        op_tx.clone(),
        app::RepoOperation::Working,
    );
}

/// Fetch all tracked repos in parallel.
fn launch_all_fetch(app: &mut App, op_tx: &std::sync::mpsc::Sender<OpResult>) {
    let git_bin = app
        .config
        .general
        .git
        .clone()
        .unwrap_or_else(|| "git".to_string());

    let total = app.repos.len();
    let paths: Vec<String> = app.repos.iter().map(|r| r.path.clone()).collect();

    dlog!(
        "launch_all_fetch: total_repos={} fetchable={}",
        total,
        paths.len()
    );
    for r in &app.repos {
        dlog!("  repo path={:?} error={:?}", r.path, r.error);
    }

    if paths.is_empty() {
        app.log("no tracked repos to fetch");
        dlog!("launch_all_fetch: no tracked repos, noting it in the log");
        return;
    }

    app.set_header_flash(format!("↻ fetching {} repos…", paths.len()));
    app.log(format!("fetching all {} repos…", paths.len()));

    for path in paths {
        app.begin_operation(&path, app::RepoOperation::Fetching);
        spawn_op(
            Some(path),
            OpRequest::Fetch,
            Some(git_bin.clone()),
            op_tx.clone(),
            app::RepoOperation::Fetching,
        );
    }
}

fn launch_section_fetch(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    section_idx: usize,
) {
    let git_bin = app
        .config
        .general
        .git
        .clone()
        .unwrap_or_else(|| "git".to_string());

    let paths: Vec<String> = app.state.sections[section_idx].repos.clone();

    let section_name = app.state.sections[section_idx]
        .name
        .as_deref()
        .unwrap_or("default")
        .to_string();

    dlog!(
        "launch_section_fetch: section_idx={} name={:?} queuing {} paths: {:?}",
        section_idx,
        section_name,
        paths.len(),
        paths
    );

    app.set_header_flash(format!(
        "↻ fetching {} repos in {}…",
        paths.len(),
        section_name
    ));
    app.log(format!(
        "fetching {} repos in section '{}'…",
        paths.len(),
        section_name
    ));

    for path in paths {
        app.begin_operation(&path, app::RepoOperation::Fetching);
        spawn_op(
            Some(path),
            OpRequest::Fetch,
            Some(git_bin.clone()),
            op_tx.clone(),
            app::RepoOperation::Fetching,
        );
    }
}

/// Return a `PullBranch` op if the branches pane is focused and the selected branch
/// is a non-current branch that can be fast-forwarded, otherwise `None`.
fn branch_pull_op(app: &App) -> Option<OpRequest> {
    if app.focus != Focus::Branches {
        return None;
    }
    let b = app.selected_branch_info()?;
    if b.is_current {
        return None;
    }
    let up = b.upstream.as_ref()?;
    if up.behind == 0 || up.ahead != 0 {
        return None;
    }
    Some(OpRequest::PullBranch {
        name: b.name.clone(),
        upstream: up.branch.clone(),
    })
}

/// Compare two semver version strings (x.y.z) — returns true if `a` is strictly greater than `b`.
fn semver_gt(a: &str, b: &str) -> bool {
    let a_parts: Vec<u64> = a.split('.').filter_map(|s| s.parse().ok()).collect();
    let b_parts: Vec<u64> = b.split('.').filter_map(|s| s.parse().ok()).collect();
    a_parts > b_parts
}

/// Handle the result of a release check operation.
fn handle_release_check_result(app: &mut App, result: OpResult) {
    let Some(latest) = result.release_tag_name else {
        dlog!("release check completed with no tag (network error or no response)");
        return;
    };
    dlog!(
        "release check result: latest={latest}, current={}",
        env!("CARGO_PKG_VERSION")
    );

    // Strip leading 'v' for version comparison (e.g. "v0.9.0" vs "0.8.8")
    let latest_ver = latest.strip_prefix('v').unwrap_or(&latest);
    let current_ver = env!("CARGO_PKG_VERSION");
    let is_newer = semver_gt(latest_ver, current_ver);

    if is_newer {
        app.latest_release_version = Some(latest.clone());
        app.new_release_available = true;

        // Show popup on first detection (per-version dismissal).
        let is_dismissed = app
            .dismissed_release_version
            .as_ref()
            .map(|d| d == &latest)
            .unwrap_or(false);

        if !is_dismissed {
            app.dismissed_release_version = Some(latest.clone());
            app.state.last_notified_release_version = Some(latest.clone());
            let _ = app.state.save();
            let releases_url = crate::ops::github_releases_url();
            app.popup_message = Some(format!(
                "New release {latest} available!\nSee {releases_url}"
            ));
            app.popup_show_time = Some(Instant::now());
            app.mode = AppMode::PopupMessage;
        }
    } else {
        // No newer release — keep stale enabled flag so it persists across restarts
        // from state (user didn't install the new version yet).
    }
}

/// Dispatch a git operation for the currently selected repo.
fn launch_op(app: &mut App, op_tx: &std::sync::mpsc::Sender<OpResult>, request: OpRequest) {
    let repo_idx = match app.selected_repo_idx() {
        Some(i) => i,
        None => {
            dlog!(
                "launch_op: aborting '{}' — no repo selected (app.selected={}, visible_rows={}, visible_row={:?})",
                request.label(),
                app.selected,
                app.visible_rows().len(),
                app.visible_rows().get(app.selected)
            );
            return;
        }
    };
    let repo = &app.repos[repo_idx];
    let path = repo.path.clone();
    let git_bin = app
        .config
        .general
        .git
        .clone()
        .unwrap_or_else(|| "git".to_string());
    let label = request.label();
    let variant = match &request {
        OpRequest::Fetch => app::RepoOperation::Fetching,
        OpRequest::Pull | OpRequest::PullBranch { .. } => app::RepoOperation::Pulling,
        OpRequest::Push
        | OpRequest::ForcePush
        | OpRequest::PushBranch { .. }
        | OpRequest::ForcePushBranch { .. } => app::RepoOperation::Pushing,
        OpRequest::Commit { .. } => app::RepoOperation::Committing,
        OpRequest::UndoCommit => app::RepoOperation::Working,
        _ => app::RepoOperation::Working,
    };
    app.begin_operation(&path, variant);
    app.log(format!("run '{label}' in {path}"));
    spawn_op(Some(path), request, Some(git_bin), op_tx.clone(), variant);
}

/// Expand `${ROOT}` / `${BRANCH}` and env vars in a repo command string and spawn it.
fn launch_repo_cmd(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    name: &str,
    raw_cmd: &str,
    background: bool,
) {
    let repo_idx = match app.selected_repo_idx() {
        Some(i) => i,
        None => return,
    };
    let repo = &app.repos[repo_idx];
    if repo.error.is_some() {
        return;
    }
    let root = repo.path.clone();
    let branch = repo.branch.clone();

    // Step 1: replace repo-dependent vars (${ROOT}, ${BRANCH}).
    // Unresolved names are left as-is and will be tried as env vars in step 2.
    let (s1, _) = utils::expand_vars(raw_cmd, &[("ROOT", &root), ("BRANCH", &branch)]);

    // Step 2: replace remaining env vars (${HOME}, etc.).
    // Any name still unresolved at this point is a genuine error.
    let (cmd, missing) = utils::expand_env_vars(&s1);
    for var in &missing {
        app.log_error(format!(
            "repo command '{name}': unknown variable ${{{var}}}"
        ));
    }
    if !missing.is_empty() {
        return;
    }
    let name = name.to_string();
    let git_bin = app
        .config
        .general
        .git
        .clone()
        .unwrap_or_else(|| "git".to_string());
    app.log(format!("run '{name}' in {root}"));
    app.begin_operation(&root, app::RepoOperation::Working);
    spawn_op(
        Some(root),
        OpRequest::RunRepoCommand {
            name,
            cmd,
            background,
        },
        Some(git_bin),
        op_tx.clone(),
        app::RepoOperation::Working,
    );
}

/// Handle a completed op result: log output, clear busy indicator, refresh.
///
/// Returns the repo path whose status changed, or `None` for app-wide results.
/// The selected-repo UI refresh is left to `refresh_selected_repo_view()` so it
/// runs once per drain instead of once per result.
fn handle_op_result(app: &mut App, result: OpResult) -> Option<String> {
    // Handle release check result specially — it's app-wide, not per-repo.
    if result.op_variant == app::RepoOperation::Working && result.repo_path.is_empty() {
        handle_release_check_result(app, result);
        return None;
    }

    dlog!(
        "handle_op_result: repo_path={:?} op_variant={:?} success={} lines={}",
        result.repo_path,
        result.op_variant,
        result.success,
        result.lines.len()
    );

    app.finish_operation(&result.repo_path, result.op_variant);
    if !result.success {
        app.log_error(format!(
            "'{}' failed in {}",
            result.op_label, result.repo_path
        ));
    }
    for line in &result.lines {
        app.log(format!("  {line}"));
    }
    // Auto-show output log on failure so the user sees what went wrong.
    if !result.success && !app.show_log {
        app.open_log_without_focus();
    }
    // Refresh ops carry the new RepoStatus directly — apply it without a second git call.
    if let Some(fresh) = result.fresh_status {
        if let Some(repo) = app.repos.iter_mut().find(|r| r.path == fresh.path) {
            *repo = fresh;
        }
        app.last_refreshed = Some(Instant::now());
    } else {
        refresh_single_repo(app, &result.repo_path);
    }
    app.reselect_file_after_refresh(&result.repo_path);
    Some(result.repo_path)
}

/// Refresh the views that depend on the selected repo, once per op drain.
/// `changed_repo_paths` are the repos whose status was updated during the drain.
fn refresh_selected_repo_view(app: &mut App, changed_repo_paths: &[String]) {
    let selected_repo_path = app
        .selected_repo_idx()
        .and_then(|i| app.repos.get(i))
        .map(|r| r.path.clone());
    app.refresh_details();
    app.reload_history_if_open(true);
    if selected_branches_need_refresh(selected_repo_path.as_deref(), changed_repo_paths) {
        if let Some(path) = selected_repo_path {
            app.refresh_branches_for_repo(&path);
        }
    }
}

/// True if the selected repo's status changed during the drain, so its branch list is stale.
fn selected_branches_need_refresh(
    selected_repo_path: Option<&str>,
    changed_repo_paths: &[String],
) -> bool {
    match selected_repo_path {
        Some(selected) => changed_repo_paths.iter().any(|p| p == selected),
        None => false,
    }
}

fn handle_menu_key(
    app: &mut App,
    _dirty_rx: &mut std::sync::mpsc::Receiver<String>,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    // Alt+Shift+P triggers force push in the repo action menu.
    if is_alt_shift_p(modifiers, key) {
        app.close_menu();
        app.confirm_force_push();
        return;
    }
    match key {
        KeyCode::Down => app.menu_next(),
        KeyCode::Up => app.menu_previous(),
        KeyCode::PageDown => app.menu_next_page(),
        KeyCode::PageUp => app.menu_previous_page(),
        KeyCode::Esc => app.close_menu(),
        KeyCode::Enter => {
            if let Some(item) = app.menu_items.get(app.menu_selected).cloned() {
                if !item.is_separator {
                    activate_menu_item(app, op_tx, &item);
                }
            }
        }
        k => {
            if let KeyCode::Char(c) = k {
                // Check for a repo-command with this key first; fall back to built-in dispatch.
                let rc = app
                    .menu_items
                    .iter()
                    .find(|i| !i.is_separator && i.key == c && i.repo_cmd.is_some())
                    .cloned();
                if let Some(item) = rc {
                    activate_menu_item(app, op_tx, &item);
                } else {
                    dispatch_menu_action(app, op_tx, c);
                }
            }
        }
    }
}

/// Execute the action for a non-separator menu item: repo command or built-in.
fn activate_menu_item(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    item: &app::MenuItem,
) {
    if let Some((raw_cmd, background)) = &item.repo_cmd {
        let name = item.label.clone();
        let cmd = raw_cmd.clone();
        let bg = *background;
        app.close_menu();
        launch_repo_cmd(app, op_tx, &name, &cmd, bg);
    } else {
        dispatch_menu_action(app, op_tx, item.key);
    }
}

/// Handle key events for the log action menu.
fn handle_history_menu_key(app: &mut App, op_tx: &std::sync::mpsc::Sender<OpResult>, key: KeyCode) {
    match key {
        KeyCode::Down => app.menu_next(),
        KeyCode::Up => app.menu_previous(),
        KeyCode::PageDown => app.menu_next_page(),
        KeyCode::PageUp => app.menu_previous_page(),
        KeyCode::Esc => app.close_menu(),
        KeyCode::Enter => {
            if let Some(item) = app.menu_items.get(app.menu_selected).cloned() {
                if !item.is_separator {
                    dispatch_history_menu_action(app, op_tx, item.key);
                }
            }
        }
        KeyCode::Char(c) => dispatch_history_menu_action(app, op_tx, c),
        _ => {}
    }
}

fn dispatch_history_menu_action(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: char,
) {
    if key == 'a' {
        app.close_menu();
        app.open_amend_input();
    } else if key == 'u' {
        app.close_menu();
        launch_op(app, op_tx, OpRequest::UndoCommit);
    }
}

fn handle_log_menu_key(app: &mut App, _op_tx: &std::sync::mpsc::Sender<OpResult>, key: KeyCode) {
    match key {
        KeyCode::Down => app.menu_next(),
        KeyCode::Up => app.menu_previous(),
        KeyCode::PageDown => app.menu_next_page(),
        KeyCode::PageUp => app.menu_previous_page(),
        KeyCode::Esc => app.close_menu(),
        KeyCode::Enter => {
            if let Some(item) = app.menu_items.get(app.menu_selected).cloned() {
                dispatch_log_menu_action(app, item.key);
            }
        }
        KeyCode::Char(character) => dispatch_log_menu_action(app, character),
        _ => {}
    }
}

fn dispatch_log_menu_action(app: &mut App, key: char) {
    match key {
        'c' => app.copy_log_to_clipboard(),
        'x' => {
            app.close_menu();
            app.clear_log();
        }
        _ => {}
    }
}

fn dispatch_menu_action(app: &mut App, op_tx: &std::sync::mpsc::Sender<OpResult>, key: char) {
    match key {
        'f' => {
            app.close_menu();
            launch_op(app, op_tx, OpRequest::Fetch);
        }
        'p' => {
            app.close_menu();
            launch_op(app, op_tx, OpRequest::Pull);
        }
        'P' => {
            app.close_menu();
            launch_op(app, op_tx, OpRequest::Push);
        }
        app::ALT_SHIFT_MENU_KEY => {
            app.close_menu();
            app.confirm_force_push();
        }
        'c' => {
            app.close_menu();
            app.open_branch_select();
        }
        'n' => {
            app.close_menu();
            app.open_new_branch_input();
        }
        'a' => {
            app.close_menu();
            app.open_amend_input();
        }

        'h' => {
            app.close_menu();
            app.open_history(app::HistoryFilter::Full);
        }
        'u' => {
            let branch = app
                .selected_repo_idx()
                .and_then(|i| app.repos.get(i))
                .and_then(|r| r.upstream.as_ref())
                .map(|u| u.branch.clone())
                .unwrap_or_default();
            app.close_menu();
            if !branch.is_empty() {
                app.open_history(app::HistoryFilter::AheadOf(branch));
            }
        }
        'U' => {
            let branch = app
                .selected_repo_idx()
                .and_then(|i| app.repos.get(i))
                .and_then(|r| r.upstream.as_ref())
                .map(|u| u.branch.clone())
                .unwrap_or_default();
            app.close_menu();
            if !branch.is_empty() {
                app.open_history(app::HistoryFilter::BehindOf(branch));
            }
        }
        't' => {
            let branch = app
                .selected_repo_idx()
                .and_then(|i| app.repos.get(i))
                .and_then(|r| r.trunk.as_ref())
                .map(|t| t.branch.clone())
                .unwrap_or_default();
            app.close_menu();
            if !branch.is_empty() {
                app.open_history(app::HistoryFilter::AheadOf(branch));
            }
        }
        'T' => {
            let branch = app
                .selected_repo_idx()
                .and_then(|i| app.repos.get(i))
                .and_then(|r| r.trunk.as_ref())
                .map(|t| t.branch.clone())
                .unwrap_or_default();
            app.close_menu();
            if !branch.is_empty() {
                app.open_history(app::HistoryFilter::BehindOf(branch));
            }
        }
        // Section management actions
        'N' => {
            app.close_menu();
            app.open_create_section_input();
        }
        'R' => {
            app.close_menu();
            app.open_rename_section_input();
        }
        'X' => {
            app.close_menu();
            app.open_confirm_remove_section();
        }
        'M' => {
            app.close_menu();
            app.open_move_repo_section_select();
        }
        'D' => {
            app.close_menu();
            app.request_remove_selected();
        }
        _ => {}
    }
}

fn handle_file_menu_key(app: &mut App, op_tx: &std::sync::mpsc::Sender<OpResult>, key: KeyCode) {
    match key {
        KeyCode::Down => app.menu_next(),
        KeyCode::Up => app.menu_previous(),
        KeyCode::PageDown => app.menu_next_page(),
        KeyCode::PageUp => app.menu_previous_page(),
        KeyCode::Esc => app.close_menu(),
        KeyCode::Enter => {
            if let Some(item) = app.menu_items.get(app.menu_selected).cloned() {
                dispatch_file_menu_action(app, op_tx, item.key);
            }
        }
        k => {
            if let KeyCode::Char(c) = k {
                dispatch_file_menu_action(app, op_tx, c);
            }
        }
    }
}

fn dispatch_file_menu_action(app: &mut App, op_tx: &std::sync::mpsc::Sender<OpResult>, key: char) {
    let files = app.selected_files().to_vec();
    let file = match files.get(app.file_status_selected) {
        Some(f) => f.clone(),
        None => {
            app.close_menu();
            return;
        }
    };

    match key {
        'c' => {
            app.close_menu();
            app.open_commit_input();
        }
        'a' => {
            app.close_menu();
            app.open_amend_input();
        }
        's' => {
            app.reselect_file_path = Some(file.path.clone());
            app.close_menu();
            launch_op(app, op_tx, OpRequest::StageFile(file.path));
        }
        'u' => {
            app.reselect_file_path = Some(file.path.clone());
            app.close_menu();
            launch_op(app, op_tx, OpRequest::UnstageFile(file.path));
        }
        'r' => {
            let is_conflict = file.status == git::FileStatusKind::Conflict;
            app.reselect_file_path = Some(file.path.clone());
            app.close_menu();
            launch_op(
                app,
                op_tx,
                OpRequest::RevertFile {
                    file_path: file.path,
                    is_conflict,
                },
            );
        }
        'd' => {
            app.reselect_file_path = Some(file.path.clone());
            app.close_menu();
            launch_op(app, op_tx, OpRequest::DiscardFile(file.path));
        }
        'p' => {
            app.reselect_file_path = Some(file.path.clone());
            app.close_menu();
            launch_op(
                app,
                op_tx,
                OpRequest::SavePatchAndRevert {
                    file_path: file.path,
                },
            );
        }
        'P' => {
            app.close_menu();
            launch_op(
                app,
                op_tx,
                OpRequest::ApplyPatch {
                    file_path: file.path,
                },
            );
        }
        _ => {}
    }
}

/// True when the key event is Alt+Shift+P. The app binds Force Push to this
/// combined chord (not to a bare Alt+P).
///
/// macOS Terminal sends ∏ (U+220F) with no modifier instead of ALT+Shift+P,
/// mirroring the `alt-f` → `ƒ` (U+0192) quirk handled for fetch-all.
fn is_alt_shift_p(modifiers: KeyModifiers, key: KeyCode) -> bool {
    (modifiers.contains(KeyModifiers::ALT)
        && modifiers.contains(KeyModifiers::SHIFT)
        && matches!(key, KeyCode::Char('p') | KeyCode::Char('P')))
        || key == KeyCode::Char('∏')
}

/// Guard helper for branch-menu dispatch: Force Push confirmation on the
/// currently selected branch.
fn dispatch_force_push_branch(app: &mut App) {
    let branch = match app
        .branch_info_list
        .get(app.branches_pane_selected)
        .cloned()
    {
        Some(b) => b,
        None => {
            app.close_menu();
            return;
        }
    };
    let name = branch.name.clone();
    app.close_menu();
    app.confirm_force_push_branch(name);
}

fn handle_branch_menu_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    // Alt+Shift+P triggers force push in the branch action menu.
    if is_alt_shift_p(modifiers, key) {
        dispatch_force_push_branch(app);
        return;
    }
    match key {
        KeyCode::Down => app.menu_next(),
        KeyCode::Up => app.menu_previous(),
        KeyCode::PageDown => app.menu_next_page(),
        KeyCode::PageUp => app.menu_previous_page(),
        KeyCode::Esc => app.close_menu(),
        KeyCode::Enter => {
            if let Some(item) = app.menu_items.get(app.menu_selected).cloned() {
                if !item.is_separator {
                    dispatch_branch_menu_action(app, op_tx, item.key);
                }
            }
        }
        k => {
            if let KeyCode::Char(c) = k {
                dispatch_branch_menu_action(app, op_tx, c);
            }
        }
    }
}

fn dispatch_branch_menu_action(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: char,
) {
    let branch = match app
        .branch_info_list
        .get(app.branches_pane_selected)
        .cloned()
    {
        Some(b) => b,
        None => {
            app.close_menu();
            return;
        }
    };

    match key {
        'c' => {
            app.close_menu();
            let (name, is_remote) = if branch.is_remote_only {
                (format!("origin/{}", branch.name), true)
            } else {
                (branch.name, false)
            };
            launch_op(app, op_tx, OpRequest::CheckoutBranch { name, is_remote });
        }
        'h' => {
            app.close_menu();
            app.open_history_for_branch(HistoryFilter::BranchFull(branch.name));
        }
        'u' => {
            let of = branch.upstream.map(|u| u.branch).unwrap_or_default();
            app.close_menu();
            if !of.is_empty() {
                app.open_history_for_branch(HistoryFilter::BranchAheadOf {
                    branch: branch.name,
                    of,
                });
            }
        }
        'U' => {
            let of = branch.upstream.map(|u| u.branch).unwrap_or_default();
            app.close_menu();
            if !of.is_empty() {
                app.open_history_for_branch(HistoryFilter::BranchBehindOf {
                    branch: branch.name,
                    of,
                });
            }
        }
        't' => {
            let of = branch.trunk.map(|t| t.branch).unwrap_or_default();
            app.close_menu();
            if !of.is_empty() {
                app.open_history_for_branch(HistoryFilter::BranchAheadOf {
                    branch: branch.name,
                    of,
                });
            }
        }
        'T' => {
            let of = branch.trunk.map(|t| t.branch).unwrap_or_default();
            app.close_menu();
            if !of.is_empty() {
                app.open_history_for_branch(HistoryFilter::BranchBehindOf {
                    branch: branch.name,
                    of,
                });
            }
        }
        'p' => {
            let upstream = branch
                .upstream
                .as_ref()
                .map(|u| u.branch.clone())
                .unwrap_or_else(|| format!("origin/{}", branch.name));
            app.close_menu();
            launch_op(
                app,
                op_tx,
                OpRequest::PullBranch {
                    name: branch.name,
                    upstream,
                },
            );
        }
        'P' => {
            let name = branch.name.clone();
            app.close_menu();
            launch_op(app, op_tx, OpRequest::PushBranch { name });
        }
        app::ALT_SHIFT_MENU_KEY => {
            let name = branch.name.clone();
            app.close_menu();
            app.confirm_force_push_branch(name);
        }
        'n' => {
            let base = branch.name.clone();
            app.close_menu();
            app.open_new_branch_from_input(base);
        }
        'r' => {
            app.close_menu();
            app.open_rename_branch_input();
        }
        'd' => {
            app.open_confirm_delete_local_branch();
        }
        _ => {}
    }
}

fn handle_confirm_delete_local_branch_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
) {
    match key {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
            let name = app.branch_to_delete.clone();
            app.restore_base_mode();
            launch_op(app, op_tx, OpRequest::DeleteBranch(name));
        }
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
            app.restore_base_mode();
        }
        _ => {}
    }
}

fn handle_branch_select_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
) {
    match key {
        KeyCode::Down => app.branch_select_next(),
        KeyCode::Up => app.branch_select_previous(),
        KeyCode::Esc => app.close_branch_select(),
        KeyCode::Enter => {
            if let Some(item) = app.selected_branch_item().cloned() {
                app.close_branch_select();
                let (name, is_remote) = if item.is_remote {
                    (format!("origin/{}", item.name), true)
                } else {
                    (item.name, false)
                };
                launch_op(app, op_tx, OpRequest::CheckoutBranch { name, is_remote });
            }
        }
        _ => {}
    }
}

fn handle_new_branch_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    _modifiers: KeyModifiers,
) {
    match key {
        KeyCode::Esc => app.close_new_branch_input(),
        KeyCode::Enter => {
            let name = app.sanitised_branch_name();
            if !name.is_empty() {
                let base = app.branch_input_base.clone();
                app.close_new_branch_input();
                if base.is_empty() {
                    launch_op(app, op_tx, OpRequest::CreateBranch(name));
                } else {
                    launch_op(app, op_tx, OpRequest::CreateBranchFrom { name, base });
                }
            }
        }
        KeyCode::Backspace => {
            app.branch_input.pop();
        }
        KeyCode::Char(c) => app.branch_input.push(c),
        _ => {}
    }
}

fn handle_rename_branch_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
) {
    match key {
        KeyCode::Esc => {
            app.branch_input.clear();
            app.restore_base_mode();
        }
        KeyCode::Enter => {
            let new_name = app.sanitised_branch_name();
            let old_name = app.branch_to_rename.clone();
            if !new_name.is_empty() && new_name != old_name {
                let upstream_new_ref = app
                    .branch_info_list
                    .iter()
                    .find(|b| b.name == old_name)
                    .and_then(|b| b.upstream.as_ref())
                    .map(|u| {
                        let base = u.branch.rfind('/').map_or("", |i| &u.branch[..=i]);
                        format!("{base}{new_name}")
                    });
                app.branch_input.clear();
                app.restore_base_mode();
                launch_op(
                    app,
                    op_tx,
                    OpRequest::RenameBranch {
                        old_name,
                        new_name,
                        upstream_new_ref,
                    },
                );
            }
        }
        KeyCode::Backspace => {
            app.branch_input.pop();
        }
        KeyCode::Char(c) => app.branch_input.push(c),
        _ => {}
    }
}

/// Normalize terminal encodings used for Shift-Enter while editing multiline
/// text. Zed sends LF as Ctrl+J in raw mode. Restrict normalization to text
/// editors so Ctrl+J retains its original meaning elsewhere.
fn normalize_modified_enter_event(event: Event, editing_multiline_text: bool) -> Event {
    if !editing_multiline_text {
        return event;
    }
    let Event::Key(mut key) = event else {
        return event;
    };

    if key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL {
        key.code = KeyCode::Enter;
        key.modifiers = KeyModifiers::SHIFT;
    } else if key.code == KeyCode::Char('\n') && key.modifiers.contains(KeyModifiers::SHIFT) {
        key.code = KeyCode::Enter;
    }

    Event::Key(key)
}

fn handle_commit_message_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: crossterm::event::KeyEvent,
) {
    match key.code {
        KeyCode::Esc => {
            let input_text = app.theme().input_text;
            app.commit_textarea = App::new_commit_textarea(input_text);
            app.restore_base_mode();
        }
        KeyCode::Enter
            if !key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT | KeyModifiers::CONTROL) =>
        {
            let message = app.commit_message_text().trim().to_string();
            if !message.is_empty() {
                let amend = app.commit_is_amend;
                let input_text = app.theme().input_text;
                app.commit_textarea = App::new_commit_textarea(input_text);
                app.restore_base_mode();
                launch_op(app, op_tx, OpRequest::Commit { message, amend });
            }
        }
        KeyCode::Enter => {
            app.commit_textarea.insert_newline();
        }
        _ => {
            app.commit_textarea.input(tui_textarea::Input::from(key));
        }
    }
}

fn handle_confirm_force_push_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
) {
    match key {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
            app.restore_base_mode();
            launch_op(app, op_tx, OpRequest::ForcePush);
        }
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
            app.restore_base_mode();
        }
        _ => {}
    }
}

fn handle_confirm_force_push_branch_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
) {
    match key {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
            let name = app.branch_to_force_push.clone();
            app.restore_base_mode();
            launch_op(app, op_tx, OpRequest::ForcePushBranch { name });
        }
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
            app.restore_base_mode();
        }
        _ => {}
    }
}

fn handle_confirm_remove_key(
    app: &mut App,
    dirty_rx: &mut std::sync::mpsc::Receiver<String>,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
) {
    match key {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
            if let Some(removed) = app.remove_selected() {
                app.log(format!("removed repo {removed}"));
                refresh_repos(app, op_tx);
                *dirty_rx = watcher::start(app.repos.iter().map(|r| r.path.clone()).collect());
            }
        }
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
            app.cancel_remove();
        }
        _ => {}
    }
}

fn handle_picker_event(
    app: &mut App,
    dirty_rx: &mut std::sync::mpsc::Receiver<String>,
    ev: &Event,
) {
    if let Event::Key(key) = ev {
        match key.code {
            // Esc cancels
            KeyCode::Esc => {
                app.cancel_pick();
            }

            // Enter: always navigate into the directory
            KeyCode::Enter => {
                if let Some(explorer) = app.file_explorer.as_mut() {
                    let _ = explorer.handle(ExplorerInput::Right);
                }
            }

            // Space: add the current directory as a repo, keep picker open
            KeyCode::Char(' ') => {
                if let Some(path) = app.picker_selected_path() {
                    match app.add_repo_path(&path) {
                        Ok(Some(new_path)) => {
                            add_repo_to_app(app, &new_path, dirty_rx);
                        }
                        Ok(None) => {
                            // Already tracked — stay open so user can navigate further
                        }
                        Err(_e) => {
                            // Not a valid git repo — stay open
                        }
                    }
                }
            }

            // Navigate down
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(e) = app.file_explorer.as_mut() {
                    let _ = e.handle(ExplorerInput::Down);
                }
            }
            // Navigate up
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(e) = app.file_explorer.as_mut() {
                    let _ = e.handle(ExplorerInput::Up);
                }
            }
            // Go into dir
            KeyCode::Right | KeyCode::Char('l') => {
                if let Some(e) = app.file_explorer.as_mut() {
                    let _ = e.handle(ExplorerInput::Right);
                }
            }
            // Go to parent
            KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => {
                if let Some(e) = app.file_explorer.as_mut() {
                    let _ = e.handle(ExplorerInput::Left);
                }
            }
            KeyCode::Home => {
                if let Some(e) = app.file_explorer.as_mut() {
                    let _ = e.handle(ExplorerInput::Home);
                }
            }
            KeyCode::End => {
                if let Some(e) = app.file_explorer.as_mut() {
                    let _ = e.handle(ExplorerInput::End);
                }
            }
            KeyCode::PageUp => {
                if let Some(e) = app.file_explorer.as_mut() {
                    let _ = e.handle(ExplorerInput::PageUp);
                }
            }
            KeyCode::PageDown => {
                if let Some(e) = app.file_explorer.as_mut() {
                    let _ = e.handle(ExplorerInput::PageDown);
                }
            }
            _ => {}
        }
    }
}

/// Load the git status for a newly added path, discover submodules, restart watcher.
fn add_repo_to_app(
    app: &mut App,
    new_path: &str,
    dirty_rx: &mut std::sync::mpsc::Receiver<String>,
) {
    let case_sensitive_sort = app.config.general.case_sensitive_path_sorting;
    if let Ok(status) = git::get_repo_status(new_path, case_sensitive_sort) {
        app.repos.push(status);
        app.reorder_repos_to_match_sections();

        // Select the newly added repo in the Repositories pane.
        let new_row = app
            .visible_rows()
            .iter()
            .enumerate()
            .find(|(_, r)| {
                if let app::VisibleRow::Repo(idx) = r {
                    app.repos.get(*idx).map(|r| r.path.as_str()) == Some(new_path)
                } else {
                    false
                }
            })
            .map(|(pos, _)| pos);
        if let Some(pos) = new_row {
            app.selected = pos;
        }

        // Discover and add submodules (into the same section as the parent repo).
        if let Ok(repo) = git2::Repository::open(new_path) {
            let section_idx = app.state.section_idx_for_path(new_path).unwrap_or(0);
            if let Ok(submodules) = repo.submodules() {
                for sub in submodules {
                    if let Some(sub_path) = sub.path().to_str() {
                        let full = format!("{}/{}", new_path, sub_path);
                        if app.state.add_repo_to_section(&full, section_idx) {
                            if let Ok(s) = git::get_repo_status(&full, case_sensitive_sort) {
                                app.repos.push(s);
                            }
                        }
                    }
                }
                app.reorder_repos_to_match_sections();
                let _ = app.state.save();
            }
        }

        *dirty_rx = watcher::start(app.repos.iter().map(|r| r.path.clone()).collect());
    }
}

/// Mark `path` as scanning and spawn a background thread to re-read its repo status.
fn spawn_refresh(app: &mut App, op_tx: &std::sync::mpsc::Sender<OpResult>, path: &str) {
    let case_sensitive_sort = app.config.general.case_sensitive_path_sorting;
    let git_bin = app
        .config
        .general
        .git
        .clone()
        .unwrap_or_else(|| "git".to_string());
    app.begin_operation(path, app::RepoOperation::Scanning);
    spawn_op(
        Some(path.to_string()),
        OpRequest::Refresh {
            case_sensitive_sort,
        },
        Some(git_bin),
        op_tx.clone(),
        app::RepoOperation::Scanning,
    );
}

fn refresh_repos(app: &mut App, op_tx: &std::sync::mpsc::Sender<OpResult>) {
    let paths = app.tracked_paths();
    if paths.is_empty() {
        return;
    }
    app.log(format!("scanning {} repo(s)…", paths.len()));

    // Sync: drop repos no longer tracked; insert placeholder for newly-tracked paths.
    app.repos.retain(|r| paths.contains(&r.path));
    for path in &paths {
        if !app.repos.iter().any(|r| r.path == *path) {
            app.repos.push(git::RepoStatus::error_entry(path, "…"));
        }
    }
    app.reorder_repos_to_match_sections();

    let visible_count = app.visible_rows().len();
    if visible_count > 0 && app.selected >= visible_count {
        app.selected = visible_count - 1;
    }

    for path in paths {
        spawn_refresh(app, op_tx, &path);
    }
}

/// Return the value after `flag` in `args`, or `None` if not present / no value follows.
fn parse_path_flag(args: &[String], flag: &str) -> Option<std::path::PathBuf> {
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == flag {
            return iter.next().map(std::path::PathBuf::from);
        }
    }
    None
}

fn handle_section_name_input_key(app: &mut App, key: KeyCode) {
    match key {
        KeyCode::Esc => app.restore_base_mode(),
        KeyCode::Enter => app.confirm_section_name_input(),
        KeyCode::Backspace => {
            app.section_input.pop();
        }
        KeyCode::Char(c) => app.section_input.push(c),
        _ => {}
    }
}

fn handle_confirm_remove_section_key(app: &mut App, key: KeyCode) {
    match key {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
            app.confirm_remove_section();
        }
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
            app.section_to_remove_idx = None;
            app.restore_base_mode();
        }
        _ => {}
    }
}

fn handle_section_select_key(app: &mut App, key: KeyCode) {
    match key {
        KeyCode::Down => app.section_select_next(),
        KeyCode::Up => app.section_select_previous(),
        KeyCode::Esc => app.restore_base_mode(),
        KeyCode::Enter => app.execute_move_repo(),
        _ => {}
    }
}

fn refresh_single_repo(app: &mut App, path: &str) {
    let case_sensitive_sort = app.config.general.case_sensitive_path_sorting;
    if let Some(repo) = app.repos.iter_mut().find(|r| r.path == path) {
        match git::get_repo_status(path, case_sensitive_sort) {
            Ok(fresh) => *repo = fresh,
            Err(e) => *repo = git::RepoStatus::error_entry(path, format!("{e}")),
        }
    }
    app.last_refreshed = Some(Instant::now());
}

fn refresh_section_repos(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    section_idx: usize,
) {
    let paths: Vec<String> = app.state.sections[section_idx].repos.clone();
    if paths.is_empty() {
        return;
    }
    let section_name = app.state.sections[section_idx]
        .name
        .as_deref()
        .unwrap_or("default")
        .to_string();
    app.log(format!(
        "scanning {} repo(s) in section '{}'…",
        paths.len(),
        section_name
    ));
    for path in paths {
        spawn_refresh(app, op_tx, &path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn shift_enter_line_feed_encoding_normalizes_to_shift_enter() {
        for key in [
            crossterm::event::KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
            crossterm::event::KeyEvent::new(KeyCode::Char('\n'), KeyModifiers::SHIFT),
        ] {
            let Event::Key(normalized_key) = normalize_modified_enter_event(Event::Key(key), true)
            else {
                panic!("key event should remain a key event");
            };
            assert_eq!(normalized_key.code, KeyCode::Enter);
            assert_eq!(normalized_key.modifiers, KeyModifiers::SHIFT);
        }
    }

    #[test]
    fn alt_enter_is_not_changed_by_shift_enter_normalization() {
        let key = crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
        let normalized_event = normalize_modified_enter_event(Event::Key(key), true);
        assert_eq!(normalized_event, Event::Key(key));
    }

    #[test]
    fn ctrl_j_is_unchanged_outside_multiline_text_editing() {
        let key = crossterm::event::KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
        let normalized_event = normalize_modified_enter_event(Event::Key(key), false);
        assert_eq!(normalized_event, Event::Key(key));
    }

    #[test]
    fn ordinary_enter_is_not_changed_by_modified_enter_normalization() {
        let key = crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let normalized_event = normalize_modified_enter_event(Event::Key(key), true);
        assert_eq!(normalized_event, Event::Key(key));
    }

    #[test]
    fn wall_clock_ahead_of_monotonic_is_detected_as_wake() {
        let monotonic = Duration::from_millis(100);
        assert!(poll_indicates_wake(
            monotonic + WAKE_THRESHOLD + Duration::from_millis(1),
            monotonic
        ));
    }

    #[test]
    fn busy_stall_advancing_both_clocks_is_not_a_wake() {
        let long_stall = Duration::from_secs(30);
        assert!(!poll_indicates_wake(long_stall, long_stall));
    }

    #[test]
    fn small_wall_clock_drift_is_not_a_wake() {
        let monotonic = Duration::from_millis(100);
        assert!(!poll_indicates_wake(
            monotonic + Duration::from_millis(500),
            monotonic
        ));
        assert!(!poll_indicates_wake(
            monotonic,
            monotonic + Duration::from_secs(1)
        ));
    }

    #[test]
    fn branches_refresh_only_when_selected_repo_changed() {
        let changed = vec!["/a".to_string(), "/b".to_string()];
        assert!(selected_branches_need_refresh(Some("/b"), &changed));
        assert!(!selected_branches_need_refresh(Some("/c"), &changed));
        assert!(!selected_branches_need_refresh(None, &changed));
        assert!(!selected_branches_need_refresh(Some("/a"), &[]));
    }

    #[test]
    fn parse_path_flag_returns_value_after_flag() {
        let args = &[
            "gitover".to_string(),
            "--config".to_string(),
            "/etc/my.yaml".to_string(),
        ];
        assert_eq!(
            parse_path_flag(args, "--config"),
            Some(PathBuf::from("/etc/my.yaml"))
        );
    }

    #[test]
    fn parse_path_flag_not_present_returns_none() {
        let args = &["gitover".to_string(), "--version".to_string()];
        assert_eq!(parse_path_flag(args, "--config"), None);
        assert_eq!(parse_path_flag(args, "--state"), None);
    }

    #[test]
    fn parse_path_flag_missing_value_returns_none() {
        // Flag is the last arg — no value follows it.
        let args = &["gitover".to_string(), "--config".to_string()];
        assert_eq!(parse_path_flag(args, "--config"), None);
    }

    #[test]
    fn parse_path_flag_both_flags_present() {
        let args = &[
            "gitover".to_string(),
            "--config".to_string(),
            "/cfg.yaml".to_string(),
            "--state".to_string(),
            "/state.yaml".to_string(),
        ];
        assert_eq!(
            parse_path_flag(args, "--config"),
            Some(PathBuf::from("/cfg.yaml"))
        );
        assert_eq!(
            parse_path_flag(args, "--state"),
            Some(PathBuf::from("/state.yaml"))
        );
    }

    #[test]
    fn parse_path_flag_returns_first_occurrence() {
        // Only the first occurrence of the flag is used.
        let args = &[
            "gitover".to_string(),
            "--config".to_string(),
            "/first.yaml".to_string(),
            "--config".to_string(),
            "/second.yaml".to_string(),
        ];
        assert_eq!(
            parse_path_flag(args, "--config"),
            Some(PathBuf::from("/first.yaml"))
        );
    }

    #[test]
    fn refresh_repos_drops_stale_and_adds_placeholders_for_new_paths() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        // Track paths A and B in the default section.
        let path_a = "/fake/repo-a".to_string();
        let path_b = "/fake/repo-b".to_string();
        let path_stale = "/fake/stale-repo".to_string();
        app.state.sections[0].repos.push(path_a.clone());
        app.state.sections[0].repos.push(path_b.clone());

        // app.repos has B and a stale entry not in state.
        app.repos = vec![
            git::RepoStatus::error_entry(&path_b, ""),
            git::RepoStatus::error_entry(&path_stale, ""),
        ];

        let (tx, _rx) = std::sync::mpsc::channel::<OpResult>();
        refresh_repos(&mut app, &tx);

        assert!(
            app.repos.iter().all(|r| r.path != path_stale),
            "stale repo must be removed"
        );
        assert!(
            app.repos.iter().any(|r| r.path == path_a),
            "new tracked repo must appear as placeholder"
        );
        assert!(
            app.repos.iter().any(|r| r.path == path_b),
            "existing tracked repo must be retained"
        );
        assert_eq!(
            app.operations.get(&path_a),
            Some(&vec![app::RepoOperation::Scanning]),
            "new repo must be marked Scanning"
        );
        assert_eq!(
            app.operations.get(&path_b),
            Some(&vec![app::RepoOperation::Scanning]),
            "existing repo must be marked Scanning"
        );
    }

    #[test]
    fn launch_section_fetch_fetches_repos_even_with_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        app.state.add_section("Work".to_string()).unwrap();
        let path_good = "/fake/good-repo".to_string();
        let path_errored = "/fake/errored-repo".to_string();
        app.state.sections[1].repos.push(path_good.clone());
        app.state.sections[1].repos.push(path_errored.clone());

        let mut good_status = git::RepoStatus::error_entry(&path_good, "");
        good_status.error = None;
        app.repos = vec![
            good_status,
            git::RepoStatus::error_entry(&path_errored, "some error"),
        ];

        let (tx, _rx) = std::sync::mpsc::channel::<OpResult>();
        launch_section_fetch(&mut app, &tx, 1);

        assert_eq!(
            app.operations.get(&path_good),
            Some(&vec![app::RepoOperation::Fetching]),
            "non-errored repo must be marked Fetching"
        );
        assert_eq!(
            app.operations.get(&path_errored),
            Some(&vec![app::RepoOperation::Fetching]),
            "errored repo must be queued for fetch (retry semantics)"
        );
    }

    #[test]
    fn f_on_section_title_fetches_all_repos_in_section() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        // Empty default section → first visible row is the named section's title.
        app.state.add_section("Work".to_string()).unwrap();
        let path_a = "/fake/w1".to_string();
        let path_b = "/fake/w2".to_string();
        let path_errored = "/fake/w3".to_string();
        let mut status_a = git::RepoStatus::error_entry(&path_a, "");
        status_a.error = None;
        let mut status_b = git::RepoStatus::error_entry(&path_b, "");
        status_b.error = None;
        let status_errored = git::RepoStatus::error_entry(&path_errored, "some error");
        app.state.sections[1].repos.push(path_a.clone());
        app.state.sections[1].repos.push(path_b.clone());
        app.state.sections[1].repos.push(path_errored.clone());
        app.repos = vec![status_a, status_b, status_errored];

        app.selected = 0; // SectionTitle row.
        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        app.focus = Focus::Repos;
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('f'), KeyModifiers::NONE);

        assert_eq!(
            app.operations.get(&path_a),
            Some(&vec![app::RepoOperation::Fetching]),
            "all repos in the section must be queued for fetch"
        );
        assert_eq!(
            app.operations.get(&path_b),
            Some(&vec![app::RepoOperation::Fetching]),
            "all repos in the section must be queued for fetch"
        );
        assert_eq!(
            app.operations.get(&path_errored),
            Some(&vec![app::RepoOperation::Fetching]),
            "errored repo in the section must be queued for fetch (retry semantics)"
        );
    }

    #[test]
    fn f_on_repo_row_fetches_only_selected_repo() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        app.state.add_section("Work".to_string()).unwrap();
        let path_a = "/fake/w1".to_string();
        let path_b = "/fake/w2".to_string();
        let status_a = git::RepoStatus::error_entry(&path_a, "some error");
        let mut status_b = git::RepoStatus::error_entry(&path_b, "");
        status_b.error = None;
        app.state.sections[1].repos.push(path_a.clone());
        app.state.sections[1].repos.push(path_b.clone());
        app.repos = vec![status_a, status_b];

        app.selected = 1; // First repo row within the section.
        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        app.focus = Focus::Repos;
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('f'), KeyModifiers::NONE);

        assert_eq!(
            app.operations.get(&path_a),
            Some(&vec![app::RepoOperation::Fetching]),
            "errored selected repo must be queued for fetch (retry semantics)"
        );
        assert_eq!(
            app.operations.get(&path_b),
            None,
            "only the selected repo may be fetched, not its sibling"
        );
    }

    #[test]
    fn pull_on_errored_repo_row_proceeds() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        app.state.add_section("Work".to_string()).unwrap();
        let path_errored = "/fake/errored-repo".to_string();
        app.state.sections[1].repos.push(path_errored.clone());
        app.repos = vec![git::RepoStatus::error_entry(&path_errored, "some error")];

        app.selected = 1; // First repo row within the section.
        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        app.focus = Focus::Repos;
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('p'), KeyModifiers::NONE);

        assert_eq!(
            app.operations.get(&path_errored),
            Some(&vec![app::RepoOperation::Pulling]),
            "errored repo row must still dispatch a pull (retry semantics)"
        );
    }

    #[test]
    fn f_on_section_title_when_history_pane_is_open_dispatches_section_fetch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        // Regression scenario: History pane open (AppMode::History), focus on
        // the Repos pane, cursor on a section-title row.
        app.mode = AppMode::History;
        app.show_history = true;
        app.focus = Focus::Repos;

        app.state.add_section("Work".to_string()).unwrap();
        let path_a = "/fake/w1".to_string();
        let path_b = "/fake/w2".to_string();
        let path_errored = "/fake/w3".to_string();
        let mut status_a = git::RepoStatus::error_entry(&path_a, "");
        status_a.error = None;
        let mut status_b = git::RepoStatus::error_entry(&path_b, "");
        status_b.error = None;
        let status_errored = git::RepoStatus::error_entry(&path_errored, "some error");
        app.state.sections[1].repos.push(path_a.clone());
        app.state.sections[1].repos.push(path_b.clone());
        app.state.sections[1].repos.push(path_errored.clone());
        app.repos = vec![status_a, status_b, status_errored];

        app.selected = 0; // SectionTitle row.
        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('f'), KeyModifiers::NONE);

        assert_eq!(
            app.operations.get(&path_a),
            Some(&vec![app::RepoOperation::Fetching]),
            "section fetch must dispatch in History mode (section b)"
        );
        assert_eq!(
            app.operations.get(&path_b),
            Some(&vec![app::RepoOperation::Fetching]),
            "section fetch must dispatch in History mode (section c)"
        );
        assert_eq!(
            app.operations.get(&path_errored),
            Some(&vec![app::RepoOperation::Fetching]),
            "errored repo in the section must be queued (retry semantics)"
        );
    }

    #[test]
    fn r_on_section_title_unified_under_either_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        app.mode = AppMode::History;
        app.show_history = true;
        app.focus = Focus::Repos;

        app.state.add_section("Work".to_string()).unwrap();
        let path_a = "/fake/w1".to_string();
        let path_b = "/fake/w2".to_string();
        app.state.sections[1].repos.push(path_a.clone());
        app.state.sections[1].repos.push(path_b.clone());
        app.repos = vec![
            git::RepoStatus::error_entry(&path_a, ""),
            git::RepoStatus::error_entry(&path_b, ""),
        ];

        app.selected = 0; // SectionTitle row.
        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('r'), KeyModifiers::NONE);

        assert_eq!(
            app.operations.get(&path_a),
            Some(&vec![app::RepoOperation::Scanning]),
            "section refresh must dispatch in History mode for repo a"
        );
        assert_eq!(
            app.operations.get(&path_b),
            Some(&vec![app::RepoOperation::Scanning]),
            "section refresh must dispatch in History mode for repo b"
        );
    }

    #[test]
    fn a_outside_repos_focus_does_not_trigger_pick_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        app.mode = AppMode::History;
        app.focus = Focus::History;
        app.selected = 0;

        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('A'), KeyModifiers::NONE);

        assert!(
            !matches!(app.mode, AppMode::FilePicker),
            "pick mode must not open when focus is not on the Repos pane"
        );
        assert!(
            app.file_explorer.is_none(),
            "file explorer must stay closed when focus is not on the Repos pane"
        );
    }

    #[test]
    fn d_outside_repos_focus_does_not_request_remove() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        app.state.add_section("Work".to_string()).unwrap();
        let path_a = "/fake/w1".to_string();
        app.state.sections[1].repos.push(path_a.clone());
        app.repos = vec![git::RepoStatus::error_entry(&path_a, "")];

        app.mode = AppMode::History;
        app.focus = Focus::History;
        app.selected = 1; // Repo row.

        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('D'), KeyModifiers::NONE);

        assert!(
            !matches!(app.mode, AppMode::ConfirmRemove),
            "remove confirmation must not open when focus is not on the Repos pane"
        );
        assert_eq!(
            app.section_to_remove_idx, None,
            "no section must be staged for removal when focus is not on the Repos pane"
        );
    }

    #[test]
    fn f_does_not_fire_from_file_status_or_history_or_log_focus() {
        for focus in [
            Focus::FileStatus,
            Focus::History,
            Focus::Log,
            Focus::Details,
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let state_file = tmp.path().join("state.yaml");
            let mut app = App::new_with_overrides(None, Some(state_file));

            app.state.add_section("Work".to_string()).unwrap();
            let path_a = "/fake/w1".to_string();
            app.state.sections[1].repos.push(path_a.clone());
            app.repos = vec![git::RepoStatus::error_entry(&path_a, "")];

            app.mode = AppMode::History;
            app.focus = focus;
            app.selected = 1; // Repo row within the section.

            let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
            handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('f'), KeyModifiers::NONE);

            assert_eq!(
                app.operations.get(&path_a),
                None,
                "fetch must not fire from {:?} focus — it is a repo-only action",
                focus
            );
        }
    }

    #[test]
    fn pull_does_not_fire_from_history_focus() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        app.state.add_section("Work".to_string()).unwrap();
        let path_a = "/fake/w1".to_string();
        app.state.sections[1].repos.push(path_a.clone());
        app.repos = vec![git::RepoStatus::error_entry(&path_a, "")];

        // History pane open, focus on the History pane → `p` must do nothing.
        app.mode = AppMode::History;
        app.focus = Focus::History;
        app.show_history = true;
        app.selected = 1; // Repo row within the section.

        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('p'), KeyModifiers::NONE);

        assert_eq!(
            app.operations.get(&path_a),
            None,
            "pull must not fire when the History pane has focus — it is a repo-only action"
        );
    }

    #[test]
    fn push_does_not_fire_from_file_status_focus() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        app.state.add_section("Work".to_string()).unwrap();
        let path_a = "/fake/w1".to_string();
        app.state.sections[1].repos.push(path_a.clone());
        app.repos = vec![git::RepoStatus::error_entry(&path_a, "")];

        app.focus = Focus::FileStatus;
        app.selected = 1; // Repo row within the section.

        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('P'), KeyModifiers::NONE);

        assert_eq!(
            app.operations.get(&path_a),
            None,
            "push must not fire from File Status focus — it is a repo-only action"
        );
    }

    #[test]
    fn checkout_does_not_open_branch_select_from_log_focus() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        app.state.add_section("Work".to_string()).unwrap();
        let path_a = "/fake/w1".to_string();
        app.state.sections[1].repos.push(path_a.clone());
        app.repos = vec![git::RepoStatus::error_entry(&path_a, "")];

        app.focus = Focus::Log;
        app.selected = 1; // Repo row within the section.

        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('c'), KeyModifiers::NONE);

        assert!(
            !matches!(app.mode, AppMode::BranchSelect),
            "branch select must not open from Log focus — 'c' is a repo-only action"
        );
        assert!(
            app.branch_items.is_empty(),
            "branch select list must stay empty when 'c' is pressed from Log focus"
        );
    }

    #[test]
    fn launch_all_fetch_fetches_repos_even_with_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));

        let path_good = "/fake/good-repo".to_string();
        let path_errored = "/fake/errored-repo".to_string();
        let mut good_status = git::RepoStatus::error_entry(&path_good, "");
        good_status.error = None;
        app.repos = vec![
            good_status,
            git::RepoStatus::error_entry(&path_errored, "some error"),
        ];

        let (tx, _rx) = std::sync::mpsc::channel::<OpResult>();
        launch_all_fetch(&mut app, &tx);

        assert_eq!(
            app.operations.get(&path_good),
            Some(&vec![app::RepoOperation::Fetching]),
            "non-errored repo must be marked Fetching"
        );
        assert_eq!(
            app.operations.get(&path_errored),
            Some(&vec![app::RepoOperation::Fetching]),
            "errored repo must be fetched by fetch-all (retry semantics)"
        );
    }

    #[test]
    fn semver_gt_returns_false_when_current_is_newer() {
        assert!(!semver_gt("0.7.17", "0.8.8"));
    }

    #[test]
    fn semver_gt_returns_true_when_latest_is_newer() {
        assert!(semver_gt("0.10.0", "0.9.9"));
    }

    #[test]
    fn semver_gt_returns_false_for_equal_versions() {
        assert!(!semver_gt("0.8.8", "0.8.8"));
    }

    #[test]
    fn semver_gt_handles_major_version_bump() {
        assert!(semver_gt("1.0.0", "0.9.9"));
    }

    #[test]
    fn semver_gt_handles_patch_version() {
        assert!(semver_gt("0.8.9", "0.8.8"));
    }

    #[test]
    fn semver_gt_returns_false_for_lower_patch() {
        assert!(!semver_gt("0.8.7", "0.8.8"));
    }

    #[test]
    fn alt_shift_p_in_repo_menu_enters_force_push_confirmation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let _path_a = "/fake/w1".to_string();

        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        let (_dirty_tx, mut dirty_rx) = std::sync::mpsc::channel::<String>();

        // alt-shift-p must open the force-push confirmation.
        for code in [KeyCode::Char('p'), KeyCode::Char('P')] {
            let mut app = App::new_with_overrides(None, Some(state_file.clone()));
            app.mode = AppMode::ActionMenu;
            app.menu_items = vec![
                app::MenuItem::item("Push Branch", 'P'),
                app::MenuItem::item_alt_shift("Force Push Branch", 'p'),
            ];
            handle_menu_key(
                &mut app,
                &mut dirty_rx,
                &op_tx,
                code,
                KeyModifiers::ALT | KeyModifiers::SHIFT,
            );
            assert!(
                matches!(app.mode, AppMode::ConfirmForcePush),
                "alt-shift-p must enter Force Push confirmation (code={code:?})"
            );
        }

        // A bare Alt+P (no Shift) must NOT trigger Force Push.
        for alt_only_code in [KeyCode::Char('p'), KeyCode::Char('P')] {
            let mut app = App::new_with_overrides(None, Some(state_file.clone()));
            app.mode = AppMode::ActionMenu;
            app.menu_items = vec![
                app::MenuItem::item("Push", 'P'),
                app::MenuItem::item_alt_shift("Force Push Branch", 'p'),
            ];
            handle_menu_key(
                &mut app,
                &mut dirty_rx,
                &op_tx,
                alt_only_code,
                KeyModifiers::ALT,
            );
            assert!(
                !matches!(app.mode, AppMode::ConfirmForcePush),
                "bare Alt + {alt_only_code:?} must not force push — alt-shift-p is required"
            );
        }

        // Plain 'p' must NOT force push — it stays a normal menu key dispatch.
        let mut app = App::new_with_overrides(None, Some(state_file.clone()));
        app.mode = AppMode::ActionMenu;
        app.menu_items = vec![
            app::MenuItem::item("Push", 'P'),
            app::MenuItem::item_alt_shift("Force Push Branch", 'p'),
        ];
        handle_menu_key(
            &mut app,
            &mut dirty_rx,
            &op_tx,
            KeyCode::Char('p'),
            KeyModifiers::NONE,
        );
        assert!(
            !matches!(app.mode, AppMode::ConfirmForcePush),
            "plain 'p' must not trigger force push"
        );
    }

    #[test]
    fn alt_shift_p_on_repos_pane_opens_force_push_confirmation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let path_a = "/fake/w1".to_string();
        let status_a = git::RepoStatus::error_entry(&path_a, "");
        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();

        for code in [KeyCode::Char('p'), KeyCode::Char('P')] {
            let mut app = App::new_with_overrides(None, Some(state_file.clone()));
            app.state.sections[0].repos.push(path_a.clone());
            app.repos = vec![status_a.clone()];
            app.focus = Focus::Repos;
            app.selected = 0;

            handle_base_mode_key(
                &mut app,
                &op_tx,
                code,
                KeyModifiers::ALT | KeyModifiers::SHIFT,
            );

            assert!(
                matches!(app.mode, AppMode::ConfirmForcePush),
                "alt-shift-p on the repos pane must open Force Push confirmation (code={code:?})"
            );
        }
    }

    #[test]
    fn alt_shift_p_on_repos_pane_does_not_trigger_plain_pull_push() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let path_a = "/fake/w1".to_string();
        let mut app = App::new_with_overrides(None, Some(state_file));
        app.state.sections[0].repos.push(path_a.clone());
        app.repos = vec![git::RepoStatus::error_entry(&path_a, "")];
        app.focus = Focus::Repos;
        app.selected = 0;

        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        handle_base_mode_key(
            &mut app,
            &op_tx,
            KeyCode::Char('P'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        );

        assert!(
            matches!(app.mode, AppMode::ConfirmForcePush),
            "alt-shift-p must not be shrunken to a plain push"
        );
    }

    #[test]
    fn alt_shift_p_macos_pi_char_opens_force_push_confirmation() {
        // macOS Terminal sends U+220F (∏) with no modifier instead of
        // ALT+Shift+P — mirroring the alt-f → ƒ quirk. Force push must fire
        // both from the repos pane and from the action menu.
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let path_a = "/fake/w1".to_string();
        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();

        // Repos pane (base mode).
        let mut app = App::new_with_overrides(None, Some(state_file.clone()));
        app.state.sections[0].repos.push(path_a.clone());
        app.repos = vec![git::RepoStatus::error_entry(&path_a, "")];
        app.focus = Focus::Repos;
        app.selected = 0;
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Char('∏'), KeyModifiers::NONE);
        assert!(
            matches!(app.mode, AppMode::ConfirmForcePush),
            "∏ (macOS alt-shift-p) must open Force Push confirmation from the repos pane"
        );

        // Action menu.
        let mut app = App::new_with_overrides(None, Some(state_file.clone()));
        app.state.sections[0].repos.push(path_a.clone());
        app.repos = vec![git::RepoStatus::error_entry(&path_a, "")];
        app.focus = Focus::Repos;
        app.selected = 0;
        app.mode = AppMode::ActionMenu;
        app.menu_items = vec![app::MenuItem::item_alt_shift("Force Push Branch", 'p')];
        let (_dirty_tx, mut dirty_rx) = std::sync::mpsc::channel::<String>();
        handle_menu_key(
            &mut app,
            &mut dirty_rx,
            &op_tx,
            KeyCode::Char('∏'),
            KeyModifiers::NONE,
        );
        assert!(
            matches!(app.mode, AppMode::ConfirmForcePush),
            "∏ (macOS alt-shift-p) must open Force Push confirmation from the action menu"
        );
    }

    #[test]
    fn enter_on_details_focus_does_not_open_repo_action_menu() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_file = tmp.path().join("state.yaml");
        let mut app = App::new_with_overrides(None, Some(state_file));
        app.focus = Focus::Details;
        app.show_details = true;

        let (op_tx, _op_rx) = std::sync::mpsc::channel::<OpResult>();
        handle_base_mode_key(&mut app, &op_tx, KeyCode::Enter, KeyModifiers::NONE);

        assert!(
            !matches!(app.mode, AppMode::ActionMenu),
            "Enter on the Details pane must not open the repo action menu"
        );
        assert!(app.menu_items.is_empty(), "Details pane has no action menu");
    }
}

/// Focus-specific keys for the History pane. The global handler runs first
/// (and owns all cross-pane keys); this function only adds commit navigation.
fn handle_history_key(
    app: &mut App,
    op_tx: &std::sync::mpsc::Sender<OpResult>,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    if handle_global_key(app, op_tx, key, modifiers) {
        return;
    }
    match key {
        KeyCode::Down if modifiers.contains(KeyModifiers::SHIFT) => {
            app.next_commit();
            app.refresh_details();
        }
        KeyCode::Up if modifiers.contains(KeyModifiers::SHIFT) => {
            app.previous_commit();
            app.refresh_details();
        }
        // Alternative bindings for terminals that intercept Shift+Arrow (e.g. Zed).
        KeyCode::Char('.') => {
            app.next_commit();
            app.refresh_details();
        }
        KeyCode::Char(',') => {
            app.previous_commit();
            app.refresh_details();
        }
        _ => {}
    }
}
