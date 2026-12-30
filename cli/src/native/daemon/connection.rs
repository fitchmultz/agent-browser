use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{watch, Mutex, Notify};
use tokio::task::{JoinError, JoinSet};

use super::super::actions::{execute_command, DaemonState};
use super::super::stream::IdleActivity;
use super::{DaemonFiles, DaemonListener};
use crate::connection::INTERNAL_DAEMON_SHUTDOWN_ACTION;

pub(super) const MAX_REQUEST_BYTES: u64 = 64 * 1024 * 1024;

/// The listener and session files must be gone before any completed `close`
/// is acknowledged. The next command can then start a fresh daemon (#2134).
pub(super) struct CloseHandshake {
    requested: watch::Sender<bool>,
    listener_closed: watch::Sender<bool>,
    disconnected: watch::Sender<bool>,
}

impl Default for CloseHandshake {
    fn default() -> Self {
        Self {
            requested: watch::channel(false).0,
            listener_closed: watch::channel(false).0,
            disconnected: watch::channel(false).0,
        }
    }
}

impl CloseHandshake {
    const REPLY_TIMEOUT: Duration = Duration::from_secs(1);

    pub(super) async fn wait_requested(&self) {
        let _ = self
            .requested
            .subscribe()
            .wait_for(|&requested| requested)
            .await;
    }

    pub(super) async fn finish(
        &self,
        listener: DaemonListener,
        files: &mut DaemonFiles<'_>,
        connections: &mut JoinSet<()>,
    ) -> Result<(), String> {
        let removed = files.remove_owned_files();
        drop(listener);
        if let Err(error) = removed {
            connections.shutdown().await;
            return Err(error);
        }
        self.drain(connections).await;
        Ok(())
    }

    /// Idle and queued connections stop immediately. Let all completed commands
    /// send their replies, without waiting forever for clients that stop reading.
    pub(super) async fn drain(&self, connections: &mut JoinSet<()>) {
        self.listener_closed.send_replace(true);
        self.disconnected.send_replace(true);
        let joined = async {
            while let Some(result) = connections.join_next().await {
                report_connection_result(result);
            }
        };
        if tokio::time::timeout(Self::REPLY_TIMEOUT, joined)
            .await
            .is_err()
        {
            connections.abort_all();
            while let Some(result) = connections.join_next().await {
                report_connection_result(result);
            }
        }
    }
}

pub(super) fn report_connection_result(result: Result<(), JoinError>) {
    if let Err(error) = result {
        if !error.is_cancelled() {
            let _ = writeln!(io::stderr(), "Daemon connection task failed: {error}");
        }
    }
}

pub(super) async fn handle_connection<S>(
    stream: S,
    state: Arc<Mutex<DaemonState>>,
    idle_activity: Arc<IdleActivity>,
    close: Arc<CloseHandshake>,
    browser_changed: Arc<Notify>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut disconnect = close.disconnected.subscribe();
    let disconnected = disconnect.wait_for(|&closed| closed);
    tokio::pin!(disconnected);

    loop {
        line.clear();
        let mut frame = (&mut reader).take(MAX_REQUEST_BYTES + 1);
        let read = tokio::select! {
            biased;
            _ = &mut disconnected => break,
            read = frame.read_until(b'\n', &mut line) => read,
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) if frame.limit() == 0 && !line.ends_with(b"\n") => {
                let response = serde_json::json!({
                    "success": false,
                    "error": format!("Request exceeds the {MAX_REQUEST_BYTES}-byte limit"),
                });
                if let Err(error) = write_response(&mut writer, &response).await {
                    let _ = writeln!(io::stderr(), "Failed to reject oversized request: {error}");
                }
                break;
            }
            Ok(_) => {}
        }
        let Ok(line) = std::str::from_utf8(&line) else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if looks_like_http(trimmed) {
            break;
        }
        let cmd: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                let response = serde_json::json!({
                    "success": false,
                    "error": format!("Invalid JSON: {error}"),
                });
                if write_response(&mut writer, &response).await.is_err() {
                    break;
                }
                continue;
            }
        };

        idle_activity.mark();
        let action = cmd
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let response = {
            let mut state = tokio::select! {
                biased;
                _ = &mut disconnected => break,
                state = state.lock() => state,
            };
            let response = execute_command(&cmd, &mut state).await;
            // Reply delivery cannot re-lock state while disconnect drains it.
            if response.get("code").and_then(Value::as_str) == Some("page_wedged") {
                if let Some(id) = response.get("id").and_then(Value::as_str) {
                    state.wedge_report_delivered(id);
                }
            }
            // Mark activity before releasing the lock so an idle timer
            // waiting for this command observes the updated clock.
            idle_activity.mark();
            response
        };
        browser_changed.notify_waiters();

        let closing = close_completed_response(action, &response);
        if closing {
            close.requested.send_replace(true);
            let _ = close
                .listener_closed
                .subscribe()
                .wait_for(|&closed| closed)
                .await;
        }
        if write_response(&mut writer, &response).await.is_err() {
            break;
        }
        if closing {
            if let Err(error) = writer.flush().await {
                let _ = writeln!(io::stderr(), "Failed to flush daemon close reply: {error}");
            }
            break;
        }
    }
}

async fn write_response(
    writer: &mut (impl AsyncWrite + Unpin),
    response: &Value,
) -> io::Result<()> {
    let mut line = serde_json::to_string(response).map_err(io::Error::other)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await
}

fn looks_like_http(line: &str) -> bool {
    let prefixes = [
        "GET ", "POST ", "PUT ", "DELETE ", "PATCH ", "HEAD ", "OPTIONS ", "CONNECT ", "TRACE ",
    ];
    prefixes.iter().any(|prefix| line.starts_with(prefix))
}

pub(super) fn close_completed_response(action: &str, response: &Value) -> bool {
    let result = match action {
        "close" | INTERNAL_DAEMON_SHUTDOWN_ACTION => Some(response),
        "confirm" if response.get("success").and_then(Value::as_bool) == Some(true) => response
            .get("data")
            .filter(|data| data.get("action").and_then(Value::as_str) == Some("close"))
            .and_then(|data| data.get("result")),
        _ => None,
    };
    result.is_some_and(|result| {
        result.get("success").and_then(Value::as_bool) == Some(true)
            && result
                .get("data")
                .and_then(|data| data.get("closed"))
                .and_then(Value::as_bool)
                == Some(true)
    })
}
