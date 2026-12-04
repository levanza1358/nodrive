package main

import (
	"bufio"
	"context"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
	"time"
)

// readEvent reads SSE lines until a complete `data:` payload arrives, so a keepalive comment or the
// retry line never confuses an assertion.
func readEvent(t *testing.T, br *bufio.Reader, deadline time.Duration) (string, error) {
	t.Helper()
	type result struct {
		data string
		err  error
	}
	done := make(chan result, 1)
	go func() {
		for {
			line, err := br.ReadString('\n')
			if err != nil {
				done <- result{err: err}
				return
			}
			if v, ok := strings.CutPrefix(strings.TrimSpace(line), "data: "); ok {
				done <- result{data: v}
				return
			}
		}
	}()
	select {
	case r := <-done:
		return r.data, r.err
	case <-time.After(deadline):
		t.Fatal("no event before the deadline")
		return "", nil
	}
}

func TestEventsStreamsTheCurrentAndTheNextChange(t *testing.T) {
	s, _, _ := testServer(t)
	ts := httptest.NewServer(http.HandlerFunc(s.events))
	defer ts.Close()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, "GET", ts.URL, nil)
	if err != nil {
		t.Fatal(err)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != 200 {
		t.Fatalf("status = %d, want 200", resp.StatusCode)
	}
	if ct := resp.Header.Get("Content-Type"); !strings.HasPrefix(ct, "text/event-stream") {
		t.Fatalf("content type = %q", ct)
	}
	br := bufio.NewReader(resp.Body)

	// The stream opens with the server's current position so a client that subscribes after a
	// change it has not fetched still learns about it.
	s.mu.Lock()
	want := s.meta.NextID
	s.mu.Unlock()
	first, err := readEvent(t, br, 5*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if first != strconv.FormatInt(int64(want), 10) {
		t.Fatalf("first event = %q, want %q", first, strconv.FormatInt(int64(want), 10))
	}

	// A durable mutation must reach the subscriber without any polling.
	s.mu.Lock()
	s.meta.NextID++
	err = s.saveMetaUnlocked()
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	next, err := readEvent(t, br, 5*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if next != strconv.FormatInt(int64(want+1), 10) {
		t.Fatalf("event after mutation = %q, want %q", next, strconv.FormatInt(int64(want+1), 10))
	}
}

func TestEventsRejectsAMutationThatDoesNotAdvanceTheLog(t *testing.T) {
	s, _, _ := testServer(t)
	ch, ok := s.eventsHub.subscribe()
	if !ok {
		t.Fatal("subscribe refused")
	}
	defer s.eventsHub.unsubscribe(ch)
	// A save that changes nothing is routine (settings writes, purge passes) and must not wake
	// every device for a log that did not move.
	if err := s.saveMeta(); err != nil {
		t.Fatal(err)
	}
	select {
	case id := <-ch:
		t.Fatalf("unexpected event %q for an unchanged log", id)
	case <-time.After(100 * time.Millisecond):
	}
}

func TestEventsBoundsSubscribers(t *testing.T) {
	s, _, _ := testServer(t)
	for i := 0; i < eventMaxSubscribers; i++ {
		if _, ok := s.eventsHub.subscribe(); !ok {
			t.Fatalf("subscribe %d refused below the limit", i)
		}
	}
	if _, ok := s.eventsHub.subscribe(); ok {
		t.Fatal("subscribe accepted a stream past the limit")
	}
	if n := s.eventsHub.count(); n != eventMaxSubscribers {
		t.Fatalf("count = %d, want %d", n, eventMaxSubscribers)
	}
}

func TestEventsRequiresGet(t *testing.T) {
	s, _, _ := testServer(t)
	w := call(s.events, "POST", "/api/v1/events", "")
	if w.Code != 405 {
		t.Fatalf("status = %d, want 405", w.Code)
	}
}
