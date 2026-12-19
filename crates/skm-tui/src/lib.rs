pub mod app;
pub mod ui;
pub mod worker;

pub use app::{App, ModalState, Tab};

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as CrosstermEvent, EventStream, KeyEventKind,
};
use futures_util::StreamExt;
use skm_core::config::{AppPaths, find_workspace_root};
use skm_core::ledger::LedgerScope;
use std::time::{Duration, Instant};
use worker::Worker;

fn parse_initial_scope(raw: Option<&str>, has_workspace: bool) -> Option<LedgerScope> {
    match raw {
        Some("global") => Some(LedgerScope::Global),
        Some("project") => Some(LedgerScope::Project),
        Some("all") => Some(if has_workspace {
            LedgerScope::Project
        } else {
            LedgerScope::Global
        }),
        _ => None,
    }
}

/// Launches the interactive Ratatui dashboard (caller must verify stdout/stdin are TTYs).
pub async fn run_tui(paths: &AppPaths, scope: Option<&str>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let workspace_root = find_workspace_root(&cwd);
    let initial_scope = parse_initial_scope(scope, workspace_root.is_some());
    let mut app = App::with_cwd(paths.clone(), cwd, workspace_root, initial_scope);
    let mut worker = Worker::spawn(paths.clone());
    let mut terminal = ratatui::try_init()
        .map_err(|e| anyhow::anyhow!("failed to initialize terminal UI: {e}"))?;
    // Issue each command separately: legacy Windows consoles can reject bracketed paste
    // with `Unsupported`, and that must not prevent mouse capture from being enabled.
    let _ = crossterm::execute!(std::io::stdout(), EnableBracketedPaste);
    let mouse_enabled = app.mouse_enabled;
    if mouse_enabled {
        let _ = crossterm::execute!(std::io::stdout(), EnableMouseCapture);
    }
    let previous_hook = std::sync::Arc::new(std::sync::Mutex::new(Some(std::panic::take_hook())));
    let hook_slot = std::sync::Arc::clone(&previous_hook);
    std::panic::set_hook(Box::new(move |info| {
        if mouse_enabled {
            let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
        }
        let _ = crossterm::execute!(std::io::stdout(), DisableBracketedPaste);
        if let Ok(slot) = hook_slot.lock()
            && let Some(previous) = slot.as_ref()
        {
            previous(info);
        }
    }));
    let result = run_event_loop(&mut terminal, &mut app, &mut worker).await;
    if mouse_enabled {
        let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    }
    let _ = crossterm::execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    if let Some(previous) = previous_hook.lock().ok().and_then(|mut slot| slot.take()) {
        std::panic::set_hook(previous);
    }
    result
}

async fn run_event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    worker: &mut Worker,
) -> Result<()> {
    let mut events = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(16));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut worker_open = true;

    loop {
        flush_commands(app, worker);
        let completed = terminal.draw(|frame| ui::render(frame, app))?;
        app.terminal_too_small = ui::is_too_small(completed.area);

        tokio::select! {
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(CrosstermEvent::Key(key))) => {
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                            app.handle_key(key);
                        }
                    }
                    Some(Ok(CrosstermEvent::Paste(text))) => app.handle_paste(&text),
                    Some(Ok(CrosstermEvent::Mouse(mouse))) => app.handle_mouse(mouse),
                    Some(Ok(CrosstermEvent::Resize(_, _))) => {}
                    Some(Ok(_)) => {}
                    Some(Err(e)) => app.toast_error(format!("terminal input error: {e}")),
                    None => app.should_quit = true,
                }
            }
            maybe_worker_event = worker.recv(), if worker_open => {
                match maybe_worker_event {
                    Some(event) => app.handle_event(event),
                    None => worker_open = false,
                }
            }
            _ = ticker.tick() => {
                app.on_tick_at(Instant::now());
            }
        }

        if app.should_quit {
            break;
        }
    }
    Ok(())
}

fn flush_commands(app: &mut App, worker: &Worker) {
    let pending = app.take_commands();
    for (idx, cmd) in pending.iter().cloned().enumerate() {
        if worker.try_send(cmd).is_err() {
            app.prepend_commands(pending[idx..].to_vec());
            break;
        }
    }
}
