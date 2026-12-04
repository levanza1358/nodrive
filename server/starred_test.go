package main

import (
	"encoding/json"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestStarredIsIdempotentAndFilteredByDeletion(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/docs/a.txt", strings.NewReader("x"), map[string]string{"If-None-Match": "*"})

	star := func(method, path string) *httptest.ResponseRecorder {
		return call(s.starred, method, "/api/v1/starred", `{"path":"`+path+`"}`)
	}
	listed := func() []string {
		w := call(s.starred, "GET", "/api/v1/starred", "")
		if w.Code != 200 {
			t.Fatalf("list: %d %s", w.Code, w.Body.String())
		}
		var out struct {
			Paths []string `json:"paths"`
		}
		if err := json.Unmarshal(w.Body.Bytes(), &out); err != nil {
			t.Fatal(err)
		}
		return out.Paths
	}

	if w := star("POST", "docs/a.txt"); w.Code != 200 {
		t.Fatalf("star: %d %s", w.Code, w.Body.String())
	}
	// Starring twice must not duplicate the entry; the web client may send it more than once.
	star("POST", "docs/a.txt")
	if got := listed(); len(got) != 1 || got[0] != "docs/a.txt" {
		t.Fatalf("starred = %v", got)
	}

	// A deleted file keeps its star but is not listed, so a restore brings it back for free.
	s.mu.Lock()
	st := s.meta.Files["docs/a.txt"]
	st.Deleted = true
	s.meta.Files["docs/a.txt"] = st
	s.mu.Unlock()
	if got := listed(); len(got) != 0 {
		t.Fatalf("starred after delete = %v, want none", got)
	}

	s.mu.Lock()
	st = s.meta.Files["docs/a.txt"]
	st.Deleted = false
	s.meta.Files["docs/a.txt"] = st
	s.mu.Unlock()
	if got := listed(); len(got) != 1 {
		t.Fatalf("starred after restore = %v, want 1", got)
	}

	if w := star("DELETE", "docs/a.txt"); w.Code != 200 {
		t.Fatalf("unstar: %d %s", w.Code, w.Body.String())
	}
	// Unstarring something that was never starred is a no-op, not an error.
	if w := star("DELETE", "docs/a.txt"); w.Code != 200 {
		t.Fatalf("unstar twice: %d %s", w.Code, w.Body.String())
	}
	if got := listed(); len(got) != 0 {
		t.Fatalf("starred after unstar = %v", got)
	}
}

func TestStarredRejectsAnInvalidPath(t *testing.T) {
	s, _, _ := testServer(t)
	if w := call(s.starred, "POST", "/api/v1/starred", `{"path":"../escape.txt"}`); w.Code != 400 {
		t.Fatalf("status = %d, want 400", w.Code)
	}
	if w := call(s.starred, "POST", "/api/v1/starred", `{`); w.Code != 400 {
		t.Fatalf("bad json status = %d, want 400", w.Code)
	}
}

func TestRecentListsEachFileOnceNewestFirst(t *testing.T) {
	s, _, _ := testServer(t)
	put := func(path string) {
		version, header := "", "If-None-Match"
		value := "*"
		s.mu.Lock()
		if st, ok := s.meta.Files[path]; ok {
			version = st.Version
		}
		s.mu.Unlock()
		if version != "" {
			header, value = "If-Match", `"`+version+`"`
		}
		w := request(s, "PUT", "/api/v1/files/"+path, strings.NewReader("x"), map[string]string{header: value})
		if w.Code != 200 {
			t.Fatalf("put %s: %d %s", path, w.Code, w.Body.String())
		}
	}
	for _, path := range []string{"a.txt", "b.txt", "a.txt"} {
		put(path)
	}
	w := call(s.recent, "GET", "/api/v1/recent?limit=10", "")
	if w.Code != 200 {
		t.Fatalf("recent: %d %s", w.Code, w.Body.String())
	}
	var out struct {
		Files []struct {
			Path string `json:"path"`
			Name string `json:"name"`
		} `json:"files"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &out); err != nil {
		t.Fatal(err)
	}
	if len(out.Files) != 2 {
		t.Fatalf("recent = %v, want 2 unique files", out.Files)
	}
	// a.txt was written last, so it is the newest entry and appears once.
	if out.Files[0].Path != "a.txt" || out.Files[0].Name != "a.txt" {
		t.Fatalf("newest = %v", out.Files[0])
	}
}
