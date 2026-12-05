//! Parity with the Go suite that used to live in `server/events_test.go`: the stream opens at the current position, a durable mutation
//! reaches the subscriber, an unchanged save wakes nobody, and the subscriber count is bounded.

mod common;

use std::time::Duration;

use common::test_server;
use nodrive_server::server::EVENT_MAX_SUBSCRIBERS;

#[tokio::test]
async fn events_streams_the_current_and_the_next_change() {
    let t = test_server();
    let current = *t.state.last_event.lock().unwrap();

    // The stream opens with the server's current position so a client that subscribed after a
    // change it has not fetched yet does not wait for the next mutation to learn about it.
    let mut stream = common::open_stream(&t.state, "/api/v1/events").await;
    assert_eq!(stream.status, 200);
    let content_type = stream.content_type.clone();
    assert!(
        content_type.starts_with("text/event-stream"),
        "content type = {content_type:?}"
    );
    let first = stream.next_event(Duration::from_secs(5)).await;
    assert_eq!(first, current.to_string(), "first event is the server position");

    // A durable mutation must reach the subscriber without any polling.
    let version = t.put_version("a.txt", "one").await;
    assert_eq!(version, "1");
    let next: i64 = stream
        .next_event(Duration::from_secs(5))
        .await
        .parse()
        .expect("decimal id");
    assert!(next > current, "event after mutation = {next}, want more than {current}");
}

#[tokio::test]
async fn events_rejects_a_mutation_that_does_not_advance_the_log() {
    let t = test_server();
    let mut subscriber = t.state.events.subscribe().expect("subscribe");
    // A save that changes nothing is routine (settings writes, purge passes) and must not wake
    // every device for a log that did not move.
    {
        let mut meta = t.state.meta.lock().unwrap();
        t.state.save_locked(&mut meta).expect("save");
    }
    let idle = tokio::time::timeout(Duration::from_millis(100), subscriber.rx.recv()).await;
    assert!(idle.is_err(), "unexpected event {:?} for an unchanged log", idle.ok());
}

#[tokio::test]
async fn events_bounds_subscribers() {
    let t = test_server();
    let mut held = Vec::new();
    for i in 0..EVENT_MAX_SUBSCRIBERS {
        held.push(
            t.state
                .events
                .subscribe()
                .unwrap_or_else(|| panic!("subscribe {i} refused below the limit")),
        );
    }
    assert!(
        t.state.events.subscribe().is_none(),
        "subscribe accepted a stream past the limit"
    );
    assert_eq!(t.state.events.count(), EVENT_MAX_SUBSCRIBERS);
}

#[tokio::test]
async fn events_requires_get() {
    let t = test_server();
    let reply = t.send("POST", "/api/v1/events", "").await;
    assert_eq!(reply.status, 405, "{}", reply.text());
}
