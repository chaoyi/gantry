use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use futures::{SinkExt, StreamExt};
use tokio::sync::broadcast::{self, error::RecvError};

use super::view::View;
use crate::api::AppState;
use crate::events::Event;

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>) {
    let (mut sender, mut receiver) = socket.split();
    let (snapshot, mut events) = subscribe(&state).await;
    if sender.send(Message::Text(snapshot.into())).await.is_err() {
        return;
    }

    loop {
        let event = tokio::select! {
            received = receiver.next() => match received {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                _ => continue,
            },
            event = events.recv() => event,
        };
        let payload = match event {
            Ok(event) => match serde_json::to_string(&event.to_ws_event()) {
                Ok(message) => message,
                Err(_) => continue,
            },
            // A client that fell behind starts over from a fresh snapshot.
            Err(RecvError::Lagged(_)) => {
                let (snapshot, resubscribed) = subscribe(&state).await;
                events = resubscribed;
                snapshot
            }
            Err(RecvError::Closed) => break,
        };
        if sender.send(Message::Text(payload.into())).await.is_err() {
            break;
        }
    }
}

/// The snapshot a client starts from and the live events that follow it.
/// The snapshot's `events` and the receiver meet without overlap or gap.
/// The state is read after subscribing, so a change racing the snapshot
/// arrives again as an event rather than being lost.
pub(super) async fn subscribe(state: &AppState) -> (String, broadcast::Receiver<Event>) {
    let (replay, events) = state.events.subscribe_with_history();
    let view = View::read(state).await;
    let snapshot =
        serde_json::to_string(&view.snapshot(replay)).expect("the snapshot is plain data");
    (snapshot, events)
}
