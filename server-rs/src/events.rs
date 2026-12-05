//! Server-sent change notifications. Clients poll `/api/v1/changes` with a cursor; this stream
//! removes the wait after a server-side edit. The poll stays as the fallback for a proxy that
//! buffers the stream, so a missed event costs a delayed cycle and nothing more.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request};
use axum::response::{IntoResponse, Response};
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::stream::{self, Stream};
use futures_util::StreamExt;

use crate::http::error_json;
use crate::server::AppState;

/// Short enough that an idle connection survives a typical proxy timeout, long enough to cost
/// nothing.
const EVENT_KEEPALIVE: Duration = Duration::from_secs(20);

pub async fn events(state: Arc<AppState>, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let Some(subscriber) = state.events.subscribe() else {
        return error_json(503, "too_many_streams", "too many open event streams");
    };
    let count = state.events.count();
    let current = state.meta.lock().unwrap().next_change_id;
    let _hub = state.clone();

    // Announce the current position once, so a client that subscribed after a change it has not
    // fetched yet does not wait for the next mutation to learn about it.
    let initial = stream::iter(vec![
        Ok::<Event, Infallible>(Event::default().retry(Duration::from_millis(3000))),
        Ok(Event::default().comment(format!("connected {count} stream(s)"))),
        Ok(Event::default().event("change").data(current.to_string())),
    ]);

    // The subscriber owns the channel and the slot in the hub, so it must live exactly as long as
    // the stream does: moving it into the unfold state is what keeps the slot taken until the client
    // disconnects.
    let following = stream::unfold(subscriber, |mut sub| async move {
        let event = loop {
            match sub.rx.recv().await {
                Ok(id) => break Event::default().event("change").data(id),
                // A lagged subscriber only needs to know the log moved; it still asks with its own
                // cursor, so re-announcing the last seen id is enough.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        };
        Some((Ok::<Event, Infallible>(event), sub))
    });

    let combined: std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> =
        Box::pin(initial.chain(following));
    let sse = Sse::new(combined)
        .keep_alive(KeepAlive::new().interval(EVENT_KEEPALIVE).text("keepalive"));
    let response = sse.into_response();
    let mut response = response;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    headers.insert(header::CONNECTION, "keep-alive".parse().unwrap());
    headers.insert("x-accel-buffering", "no".parse().unwrap());
    response
}

