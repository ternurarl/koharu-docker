//! GET /events - Server-Sent Events stream.
//!
//! Frames carry no SSE "event:" name; the JSON "event" discriminator in the
//! payload identifies the type. Live frames use the monotonic seq as the SSE
//! "id:" field. A fresh (or reconnecting) client is seeded with a snapshot
//! before the live tail.

use async_stream::try_stream;
use axum::{
    Router,
    extract::State,
    http::HeaderMap,
    response::sse::{Event, KeepAlive, Sse},
    routing::get,
};
use futures::Stream;
use tokio_stream::{StreamExt as _, wrappers::BroadcastStream};

use crate::state::{AppEvent, AppState, SequencedEvent};

pub fn router() -> Router<AppState> {
    Router::new().route("/events", get(events))
}

fn snapshot_frame(app: &AppState, cursor: u64) -> Result<Event, axum::Error> {
    Event::default()
        .id(cursor.to_string())
        .json_data(AppEvent::Snapshot {
            jobs: app.jobs_snapshot(),
        })
        .map_err(axum::Error::new)
}

fn sequenced_frame(sequenced: &SequencedEvent) -> Result<Event, axum::Error> {
    let mut event = sequenced.event.clone();
    event.sanitize_external();
    Event::default()
        .id(sequenced.seq.to_string())
        .json_data(&event)
        .map_err(axum::Error::new)
}

fn last_event_id(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

/// Tracks the last sequence a stream has emitted.
///
/// A live event at or below the snapshot cursor is an old event published
/// before the snapshot and must not be replayed after it. Every accepted event
/// advances the cursor, so emitted ids are strictly increasing.
struct EventCursor {
    last_seq: u64,
}

impl EventCursor {
    fn new(last_seq: u64) -> Self {
        Self { last_seq }
    }

    fn accept(&mut self, event: SequencedEvent) -> Option<SequencedEvent> {
        if event.seq <= self.last_seq {
            return None;
        }
        self.last_seq = event.seq;
        Some(event)
    }

    /// Moves the cursor to the latest bus sequence for a replacement snapshot.
    fn resync(&mut self, current: u64) -> Option<u64> {
        if current <= self.last_seq {
            return None;
        }
        self.last_seq = current;
        Some(current)
    }
}

async fn events(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Sse<impl Stream<Item = Result<Event, axum::Error>>> {
    let _resume_from = last_event_id(&headers);
    // Subscription and cursor capture share the bus lock: any event already
    // published is at or below the cursor, and every later event is received.
    let (receiver, snapshot_cursor) = app.bus.subscribe_from_cursor();
    let mut receiver = BroadcastStream::new(receiver);
    let app_for_stream = app.clone();
    let mut stopping = app.shutdown_signal();

    let stream = try_stream! {
        // Reconnects are re-seeded with a snapshot; this headless port does
        // not retain a replay ring buffer, so Last-Event-ID only chooses the
        // seed-then-live behavior rather than a gap-free replay.
        let mut cursor = EventCursor::new(snapshot_cursor);
        yield snapshot_frame(&app_for_stream, snapshot_cursor)?;

        loop {
            // An idle subscriber would otherwise hold the graceful drain of a
            // stopping server open until the drain timeout expires.
            if *stopping.borrow_and_update() {
                break;
            }
            let message = tokio::select! {
                changed = stopping.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    continue;
                }
                message = receiver.next() => message,
            };
            let Some(message) = message else {
                break;
            };
            match message {
                Ok(sequenced) => {
                    if let Some(sequenced) = cursor.accept(sequenced) {
                        yield sequenced_frame(&sequenced)?;
                    }
                }
                Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(_)) => {
                    let latest = app_for_stream.bus.latest_seq();
                    if let Some(latest) = cursor.resync(latest) {
                        yield snapshot_frame(&app_for_stream, latest)?;
                    }
                }
            }
        }
    };

    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(seq: u64) -> SequencedEvent {
        SequencedEvent {
            seq,
            event: AppEvent::JobStarted {
                id: format!("op-{seq}"),
                kind: "pipeline".to_owned(),
            },
        }
    }

    #[test]
    fn cursor_discards_pre_snapshot_and_non_increasing_events() {
        let mut cursor = EventCursor::new(5);
        assert!(cursor.accept(event(5)).is_none());
        assert!(cursor.accept(event(4)).is_none());
        assert_eq!(cursor.accept(event(6)).unwrap().seq, 6);
        assert!(cursor.accept(event(6)).is_none());
        assert_eq!(cursor.accept(event(9)).unwrap().seq, 9);
    }

    #[test]
    fn resync_advances_snapshot_cursor_and_filters_stale_events() {
        let mut cursor = EventCursor::new(3);
        assert_eq!(cursor.resync(10), Some(10));
        assert_eq!(cursor.resync(8), None);
        assert!(cursor.accept(event(10)).is_none());
        assert!(cursor.accept(event(9)).is_none());
        assert_eq!(cursor.accept(event(11)).unwrap().seq, 11);
    }
}
