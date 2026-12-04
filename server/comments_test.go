package main

import (
	"encoding/json"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestCommentsCreateListResolveAndDelete(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/docs/a.txt", strings.NewReader("x"), map[string]string{"If-None-Match": "*"})

	add := func(body string) *httptest.ResponseRecorder {
		return call(s.comments, "POST", "/api/v1/comments", `{"path":"docs/a.txt","body":"`+body+`"}`)
	}
	if w := add("please check page 3"); w.Code != 201 {
		t.Fatalf("add: %d %s", w.Code, w.Body.String())
	}
	var created comment
	if json.Unmarshal(add("second").Body.Bytes(), &created) != nil {
		t.Fatal("bad create response")
	}

	list := func() []comment {
		w := call(s.comments, "GET", "/api/v1/comments?path=docs/a.txt", "")
		if w.Code != 200 {
			t.Fatalf("list: %d %s", w.Code, w.Body.String())
		}
		var out struct {
			Comments []comment `json:"comments"`
		}
		if err := json.Unmarshal(w.Body.Bytes(), &out); err != nil {
			t.Fatal(err)
		}
		return out.Comments
	}
	if got := list(); len(got) != 2 {
		t.Fatalf("comments = %d, want 2", len(got))
	}

	// Resolve keeps the note: it is a state change, not a deletion, so the discussion stays readable.
	w := call(s.commentRoute, "POST", "/api/v1/comments/"+created.ID+"/resolve", "")
	if w.Code != 200 {
		t.Fatalf("resolve: %d %s", w.Code, w.Body.String())
	}
	var resolved comment
	if json.Unmarshal(w.Body.Bytes(), &resolved) != nil || resolved.ResolvedAt == nil {
		t.Fatalf("resolve did not stamp a time: %+v", resolved)
	}
	if got := list(); len(got) != 2 {
		t.Fatalf("resolve removed the comment: %d left", len(got))
	}

	if w = call(s.commentRoute, "DELETE", "/api/v1/comments/"+created.ID, ""); w.Code != 200 {
		t.Fatalf("delete: %d %s", w.Code, w.Body.String())
	}
	// Deleting it twice must 404, so a retried request cannot remove a neighbour.
	if w = call(s.commentRoute, "DELETE", "/api/v1/comments/"+created.ID, ""); w.Code != 404 {
		t.Fatalf("second delete = %d, want 404", w.Code)
	}
	if got := list(); len(got) != 1 {
		t.Fatalf("comments after delete = %d, want 1", len(got))
	}
}

func TestCommentsRejectAnEmptyBodyOrMissingPath(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("x"), map[string]string{"If-None-Match": "*"})
	cases := map[string]string{
		"empty body":   `{"path":"a.txt","body":"   "}`,
		"missing file": `{"path":"nope.txt","body":"hi"}`,
		"no path":      `{"body":"hi"}`,
	}
	for name, body := range cases {
		if w := call(s.comments, "POST", "/api/v1/comments", body); w.Code < 400 {
			t.Fatalf("%s accepted: %d %s", name, w.Code, w.Body.String())
		}
	}
	// An oversized note is refused rather than truncated: a half-saved review note is worse than none.
	long := `{"path":"a.txt","body":"` + strings.Repeat("x", commentMaxBody+1) + `"}`
	if w := call(s.comments, "POST", "/api/v1/comments", long); w.Code != 413 {
		t.Fatalf("long note = %d, want 413", w.Code)
	}
}

func TestCommentsOutliveTrashButNotThePurge(t *testing.T) {
	s, data, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("x"), map[string]string{"If-None-Match": "*"})
	if w := call(s.comments, "POST", "/api/v1/comments", `{"path":"a.txt","body":"keep me"}`); w.Code != 201 {
		t.Fatalf("add: %d %s", w.Code, w.Body.String())
	}
	// Trashed: the note stays, because the file can come back.
	s.mu.Lock()
	st := s.meta.Files["a.txt"]
	st.Deleted, st.Recycled, st.Explicit = true, true, true
	s.meta.Files["a.txt"] = st
	s.mu.Unlock()
	if w := call(s.comments, "GET", "/api/v1/comments?path=a.txt", ""); w.Code != 200 {
		t.Fatalf("list while trashed: %d", w.Code)
	}
	s.mu.Lock()
	if len(s.meta.Comments["a.txt"]) != 1 {
		t.Fatalf("trashing dropped the comment")
	}
	// Purged: the bytes are gone, so the note goes with them.
	s.purgeSubtreeUnlocked("a.txt")
	left := len(s.meta.Comments["a.txt"])
	s.mu.Unlock()
	if left != 0 {
		t.Fatalf("purge left %d comments behind", left)
	}
	_ = data
}
