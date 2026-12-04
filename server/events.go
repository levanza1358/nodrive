package main

// Push notification channel. Clients poll /api/v1/changes with a cursor, so a server-side edit is
// only seen on the next poll. This stream removes that wait: whenever the change log advances the
// server writes the new change id to every subscriber, and the client runs its incremental cycle
// immediately. The poll stays as the fallback for a proxy that buffers the stream.

import (
	"net/http"
	"strconv"
	"sync"
	"time"
)

// eventKeepalive is short enough that an idle connection survives a typical reverse-proxy timeout
// and long enough that it costs nothing.
const eventKeepalive = 20 * time.Second

// eventMaxSubscribers bounds concurrency: an abandoned tab must not be able to leak goroutines, and
// a personal server has no reason to hold more streams than a handful of devices.
const eventMaxSubscribers = 8

type eventHub struct {
	mu   sync.Mutex
	subs map[chan string]struct{}
}

func newEventHub() *eventHub { return &eventHub{subs: map[chan string]struct{}{}} }

// subscribe registers a one-slot buffered channel. The slot size is deliberate: a client that is
// busy already knows the log advanced, so a second notification before it reads the first is
// redundant and must never block the writer.
func (h *eventHub) subscribe() (chan string, bool) {
	h.mu.Lock()
	defer h.mu.Unlock()
	if len(h.subs) >= eventMaxSubscribers {
		return nil, false
	}
	ch := make(chan string, 1)
	h.subs[ch] = struct{}{}
	return ch, true
}

func (h *eventHub) unsubscribe(ch chan string) {
	h.mu.Lock()
	defer h.mu.Unlock()
	delete(h.subs, ch)
}

// broadcast never blocks: a full slot means the subscriber has an unread notification already.
func (h *eventHub) broadcast(changeID int64) {
	h.mu.Lock()
	defer h.mu.Unlock()
	id := strconv.FormatInt(changeID, 10)
	for ch := range h.subs {
		select {
		case ch <- id:
		default:
		}
	}
}

func (h *eventHub) count() int {
	h.mu.Lock()
	defer h.mu.Unlock()
	return len(h.subs)
}

// events streams change notifications. Each event carries the newest change id, which the client
// uses only as a nudge: it still asks /api/v1/changes with its own cursor, so a missed event costs
// nothing more than a delayed cycle.
func (s *server) events(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	flusher, ok := w.(http.Flusher)
	if !ok {
		errorJSON(w, 500, "streaming_unsupported", "response cannot be streamed")
		return
	}
	ch, ok := s.eventsHub.subscribe()
	if !ok {
		errorJSON(w, 503, "too_many_streams", "too many open event streams")
		return
	}
	defer s.eventsHub.unsubscribe(ch)

	h := w.Header()
	h.Set("Content-Type", "text/event-stream")
	h.Set("Cache-Control", "no-cache")
	h.Set("Connection", "keep-alive")
	// A proxy that reads a whole body before forwarding would stall the stream, so explicitly ask
	// it not to buffer. Harmless when the response goes straight to the client.
	h.Set("X-Accel-Buffering", "no")
	w.WriteHeader(200)
	// Retry tells a dropped EventSource-style client how long to wait before reconnecting.
	_, _ = w.Write([]byte("retry: 3000\n"))
	_, _ = w.Write([]byte(": connected " + strconv.Itoa(s.eventsHub.count()) + " stream(s)\n\n"))
	flusher.Flush()
	// Announce the current position once, so a client that subscribed after a change it has not
	// fetched yet does not wait for the next mutation to learn about it.
	s.mu.Lock()
	current := s.meta.NextID
	s.mu.Unlock()
	_, _ = w.Write([]byte("event: change\ndata: " + strconv.FormatInt(current, 10) + "\n\n"))
	flusher.Flush()

	ticker := time.NewTicker(eventKeepalive)
	defer ticker.Stop()
	for {
		select {
		case <-r.Context().Done():
			return
		case id := <-ch:
			if _, err := w.Write([]byte("event: change\ndata: " + id + "\n\n")); err != nil {
				return
			}
			flusher.Flush()
		case <-ticker.C:
			if _, err := w.Write([]byte(": keepalive\n\n")); err != nil {
				return
			}
			flusher.Flush()
		}
	}
}
