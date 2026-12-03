//! Refresh controls at lifecycle edges without polling at video-frame frequency.

use super::controls::Context;
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct Feed {
    token: Option<CancellationToken>,
}

impl Feed {
    pub fn stop(&mut self) {
        if let Some(token) = self.token.take() {
            token.cancel();
        }
    }
    pub fn sync(&mut self, active: bool, context: &Context) {
        if !active {
            self.stop();
            return;
        }
        if self.token.is_some() {
            return;
        }
        let token = context.cancellation.child_token();
        self.token = Some(token.clone());
        let client = context.client.clone();
        let wake = context.wake.clone();
        context.handle.spawn(async move {
            let config = WebSocketConfig::default().max_message_size(Some(64 * 1024)).max_frame_size(Some(64 * 1024));
            let mut failures = 0_u32;
            loop {
                let Ok(request) = client.events_request() else { return; };
                let result = tokio::select! {
                    _ = token.cancelled() => return,
                    result = tokio::time::timeout(Duration::from_secs(4), tokio_tungstenite::connect_async_with_config(request, Some(config), true)) => result,
                };
                if let Ok(Ok((mut socket, _))) = result {
                    failures = 0;
                    client.invalidate_metadata().await;
                    let _ = wake.try_send(());
                    loop {
                        let message = tokio::select! {
                            _ = token.cancelled() => return,
                            result = tokio::time::timeout(Duration::from_secs(45), socket.next()) => match result { Ok(message) => message, Err(_) => break },
                        };
                        match message {
                            Some(Ok(Message::Text(text))) if affects_controls(text.as_str()) => {
                                client.invalidate_metadata().await;
                                let _ = wake.try_send(());
                            }
                            Some(Ok(Message::Ping(bytes))) => {
                                let result = tokio::select! {
                                    _ = token.cancelled() => return,
                                    result = tokio::time::timeout(Duration::from_secs(2), socket.send(Message::Pong(bytes))) => result,
                                };
                                if !matches!(result, Ok(Ok(()))) { break; }
                            }
                            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                            _ => {},
                        }
                    }
                }
                failures = failures.saturating_add(1);
                tokio::select! {
                    _ = token.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs((1 << failures.min(5)).min(30))) => {},
                }
            }
        });
    }
}
impl Drop for Feed {
    fn drop(&mut self) {
        self.stop();
    }
}

fn affects_controls(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| {
            value
                .get("type")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        .is_some_and(|kind| {
            matches!(
                kind.as_str(),
                "device_snapshot" | "session_changed" | "script_started" | "script_stopped"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::affects_controls;
    #[test]
    fn only_lifecycle_events_invalidate_control_state() {
        assert!(affects_controls(r#"{"type":"script_started"}"#));
        assert!(affects_controls(
            r#"{"type":"script_stopped","error":"stopped"}"#
        ));
        assert!(affects_controls(r#"{"type":"device_snapshot"}"#));
        assert!(affects_controls(r#"{"type":"session_changed"}"#));
        assert!(!affects_controls(
            r#"{"type":"script_log","message":"frame"}"#
        ));
        assert!(!affects_controls("invalid json"));
    }
}
