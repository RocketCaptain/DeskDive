use std::io::{self, BufRead, IsTerminal, Write};

use deskdive::{
    control::{CommandOrigin, CommandOutcome, ControlError, ControlHandle, SessionEvent, SessionState},
    daemon::IpcRequest,
    host::{Host, IpcHost},
    i18n::{I18nCatalog, Locale, MsgKey::*},
    ui_copy::HINT_DOUBLE_ESC,
};
use tokio::sync::mpsc;

use super::Error;

// A pending Tokio stdin read can keep runtime shutdown waiting for Enter
// after Stop or double-Escape. The console reader owns no session resources.
fn console() -> io::Result<mpsc::Receiver<io::Result<String>>> {
    let (tx, rx) = mpsc::channel(8);
    std::thread::Builder::new()
        .name("deskdive-stdin".into())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                let failed = line.is_err();
                if tx.blocking_send(line).is_err() || failed {
                    break;
                }
            }
        })?;
    Ok(rx)
}

fn show(state: SessionState, cause: Option<deskdive::control::PauseCause>, locale: Locale) {
    let key = match state {
        SessionState::Ready => StatusReady,
        SessionState::Listening => StatusListening,
        SessionState::Running => StatusRunning,
        SessionState::Paused => cause.map_or(StatusPaused, |cause| cause.message_key()),
        SessionState::Editing => StatusEditing,
        SessionState::Reviewing => StatusReviewing,
        SessionState::Terminated => StatusStopped,
    };
    eprintln!("{}", I18nCatalog::new(locale).text(key));
}

// A piped command that was accepted but interrupted must not look successful.
fn incomplete_turn(state: SessionState, pending: bool, interactive: bool) -> bool {
    pending && !interactive && matches!(state, SessionState::Paused | SessionState::Terminated)
}

// The controller already reports terminal outcomes for IPC. Piped standalone
// commands must use the same receipt, not infer success from Ready/Listening.
fn terminal_result(outcome: CommandOutcome) -> Result<(), Error> {
    match outcome {
        CommandOutcome::Completed => Ok(()),
        CommandOutcome::Planned => {
            eprintln!("Planned (no input applied)");
            Ok(())
        }
        CommandOutcome::AppliedUnverified => Err("Command applied without verification".into()),
        CommandOutcome::Failed => Err("Command failed".into()),
        CommandOutcome::Cancelled | CommandOutcome::Stopped => Err("Command cancelled or stopped".into()),
    }
}

async fn piped_command(
    control: &ControlHandle,
    text: String,
    locale: Locale,
    events: &mut tokio::sync::broadcast::Receiver<SessionEvent>,
) -> Result<(), Error> {
    let command = control.command_with_origin(CommandOrigin::Cli, text);
    tokio::pin!(command);
    let mut writing = false;
    let result: Result<(), Error> = loop {
        tokio::select! {
            biased;
            event = events.recv() => match event? {
                SessionEvent::State(state) => {
                    if writing {
                        println!();
                        writing = false;
                    }
                    if state == SessionState::Paused {
                        let status = control.status().await?;
                        if status.state == state {
                            show(state, status.pause_cause, locale);
                        }
                    } else {
                        show(state, None, locale);
                    }
                    if matches!(state, SessionState::Paused | SessionState::Terminated) {
                        break Err("Command paused or stopped before completion.".into());
                    }
                }
                SessionEvent::Text(delta) => {
                    let mut stdout = io::stdout().lock();
                    stdout.write_all(delta.as_bytes())?;
                    stdout.flush()?;
                    writing = true;
                }
                SessionEvent::Error(reason) => break Err(reason.into()),
            },
            outcome = &mut command => break terminal_result(outcome?),
        }
    };
    if writing {
        println!();
    }
    result
}

pub async fn run(
    control: &ControlHandle,
    prompt: Option<String>,
    locale: Locale,
) -> Result<(), Error> {
    let mut events = control.events().await?;
    let interactive = io::stdin().is_terminal();
    let mut lines = console()?;
    let initial = control.status().await?;
    let mut eof = false;
    let mut writing = false;
    let mut failed = false;
    let mut pending = false;
    eprintln!("Type a command, /resume or quit. {HINT_DOUBLE_ESC}.");
    show(initial.state, initial.pause_cause, locale);
    if initial.state == SessionState::Terminated {
        return Ok(());
    }
    if let Some(text) = prompt {
        if interactive {
            control.command(text).await?;
            pending = matches!(
                control.status().await?.state,
                SessionState::Running | SessionState::Reviewing
            );
        } else {
            piped_command(control, text, locale, &mut events).await?;
        }
    }
    // Drain a command already accepted from stdin or --prompt. Continuous
    // voice input alone must never keep a closed terminal session running.
    while !eof || pending {
        tokio::select! {
            biased;
            event = events.recv() => match event? {
                SessionEvent::State(state) => {
                    if writing {
                        println!();
                        writing = false;
                    }
                    if state == SessionState::Paused {
                        let status = control.status().await?;
                        if status.state == state {
                            show(state, status.pause_cause, locale);
                        }
                    } else {
                        show(state, None, locale);
                    }
                    if incomplete_turn(state, pending, interactive) {
                        return Err("Command paused or stopped before completion.".into());
                    }
                    if state == SessionState::Terminated {
                        break;
                    }
                    if !matches!(state, SessionState::Running | SessionState::Reviewing) {
                        pending = false;
                    }
                }
                SessionEvent::Text(delta) => {
                    let mut stdout = io::stdout().lock();
                    stdout.write_all(delta.as_bytes())?;
                    stdout.flush()?;
                    writing = true;
                }
                SessionEvent::Error(reason) if !interactive => {
                    if let Ok(status) = control.status().await
                        && status.state == SessionState::Paused && status.pause_cause.is_some() {
                        show(status.state, status.pause_cause, locale);
                    }
                    return Err(reason.into());
                }
                SessionEvent::Error(reason) => {
                    eprintln!("{reason}");
                    failed = true;
                }
            },
            line = lines.recv(), if !eof => {
                let Some(line) = line else {
                    eof = true;
                    continue;
                };
                let line = line?;
                let text = line.trim();
                if text.is_empty() {
                    continue;
                }
                if text.eq_ignore_ascii_case("quit") || matches!(text, "/quit" | "/stop") {
                    // The operator has already seen any recoverable error.
                    if interactive {
                        failed = false;
                    }
                    break;
                }
                let reconnect = text == "/reconnect";
                let resume = text == "/resume";
                if !interactive && !reconnect && !resume {
                    piped_command(control, line, locale, &mut events).await?;
                    continue;
                }
                let result = if reconnect {
                    control.reconnect_monitor().await
                } else if resume {
                    control.resume().await
                } else {
                    control.command(line).await
                };
                match result {
                    Ok(()) => {
                        if reconnect {
                            eprintln!("Physical input monitor reconnected. Press or move on desktop, then run /resume.");
                        } else {
                            if !resume {
                                pending = matches!(control.status().await?.state, SessionState::Running | SessionState::Reviewing);
                            }
                            failed = false;
                        }
                    }
                    Err(ControlError::Blocked(_)) if interactive => {
                        failed = true;
                        eprintln!("Use /reconnect if the monitor disconnected, /resume after a pause, or finish the current review.");
                    }
                    Err(ControlError::Model(deskdive::models::ModelError::Unavailable(reason))) if interactive => {
                        failed = true;
                        eprintln!("{reason}");
                    }
                    Err(ControlError::Desktop(e)) if interactive => {
                        failed = true;
                        eprintln!("{e}. Use /reconnect after restoring physical input.");
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    if writing {
        println!();
    }
    if failed {
        return Err("The command did not finish.".into());
    }
    Ok(())
}

async fn show_attached(host: &IpcHost) -> Result<(), Error> {
    let status = host.daemon_status().await?;
    show(
        status.session.state,
        status.session.pause_cause,
        status.settings.locale,
    );
    Ok(())
}

/// IPC v2 returns a terminal acknowledgement per prompt. Closing the console
/// detaches without stopping the resident session.
pub async fn attached(host: &IpcHost, prompt: Option<String>) -> Result<(), Error> {
    let mut lines = console()?;
    let mut first = prompt;
    show_attached(host).await?;
    loop {
        let line = match first.take() {
            Some(prompt) => prompt,
            None => match lines.recv().await {
                Some(line) => line?,
                None => return Ok(()),
            },
        };
        match line.trim() {
            "" => continue,
            "/quit" => return Ok(()),
            text if text.eq_ignore_ascii_case("quit") => return Ok(()),
            "/stop" => return Ok(host.stop().await?),
            "/pause" => host.pause().await?,
            "/resume" => host.resume().await?,
            "/reconnect" => return Err("Reconnect the monitor at the resident desktop".into()),
            _ => {
                let outcome = host.command(IpcRequest::Prompt { text: line }).await;
                let status = show_attached(host).await;
                match outcome? {
                    Some(CommandOutcome::Failed) => return Err("Command failed".into()),
                    Some(CommandOutcome::Cancelled | CommandOutcome::Stopped) => {
                        return Err("Command cancelled".into());
                    }
                    Some(CommandOutcome::Planned) => eprintln!("Planned"),
                    Some(CommandOutcome::AppliedUnverified) => {
                        eprintln!("Applied without verification")
                    }
                    Some(CommandOutcome::Completed) | None => {}
                }
                status?;
                continue;
            }
        }
        show_attached(host).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn piped_terminal_outcome_reports_failures_and_unverified_actions() {
        assert!(terminal_result(CommandOutcome::Completed).is_ok());
        assert!(terminal_result(CommandOutcome::Planned).is_ok());
        for outcome in [CommandOutcome::Failed, CommandOutcome::AppliedUnverified,
            CommandOutcome::Cancelled, CommandOutcome::Stopped] {
            assert!(terminal_result(outcome).is_err());
        }
    }

    #[test]
    fn piped_pending_turn_cannot_report_success_when_paused_or_stopped() {
        for state in [SessionState::Paused, SessionState::Terminated] {
            assert!(incomplete_turn(state, true, false));
            assert!(!incomplete_turn(state, false, false));
            assert!(!incomplete_turn(state, true, true));
        }
        for state in [SessionState::Ready, SessionState::Listening, SessionState::Running, SessionState::Reviewing] {
            assert!(!incomplete_turn(state, true, false));
        }
    }
}
