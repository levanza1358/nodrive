package main

// Comments. A comment is a note pinned to a path, not file content: it lives in the server state so
// it never syncs as a marker file, and it is keyed by path so a rename loses it rather than showing
// it on an unrelated file. Without accounts there is no author to record, which is why a comment
// carries only a body and a timestamp.

import (
	"encoding/json"
	"io"
	"net/http"
	"strings"
	"time"
)

const (
	// commentMaxBody bounds one note. Longer than this is a document, and it belongs in a file.
	commentMaxBody = 4000
	// commentMaxPerPath keeps state.json bounded: the file is re-marshalled on every mutation.
	commentMaxPerPath = 200
	// commentListMax bounds one response so a busy path cannot stall the preview panel.
	commentListMax = 200
)

type comment struct {
	ID        string     `json:"id"`
	Path      string     `json:"path"`
	Body      string     `json:"body"`
	CreatedAt time.Time  `json:"created_at"`
	ResolvedAt *time.Time `json:"resolved_at,omitempty"`
}

// comments answers GET (list for one path) and POST (add one).
func (s *server) comments(w http.ResponseWriter, r *http.Request) {
	switch r.Method {
	case http.MethodGet:
		path, err := cleanPath(r.URL.Query().Get("path"))
		if err != nil || path == "" {
			errorJSON(w, 400, "invalid_path", "path is required")
			return
		}
		path = s.canonical(path)
		s.mu.Lock()
		list := s.meta.Comments[path]
		out := make([]comment, 0, len(list))
		out = append(out, list...)
		s.mu.Unlock()
		if len(out) > commentListMax {
			out = out[len(out)-commentListMax:]
		}
		writeJSON(w, 200, map[string]any{"comments": out})
	case http.MethodPost:
		var in struct {
			Path string `json:"path"`
			Body string `json:"body"`
		}
		if json.NewDecoder(io.LimitReader(r.Body, 1<<16)).Decode(&in) != nil {
			errorJSON(w, 400, "invalid_json", "path and body are required")
			return
		}
		path, err := cleanPath(in.Path)
		if err != nil || path == "" {
			errorJSON(w, 400, "invalid_path", "invalid path")
			return
		}
		path = s.canonical(path)
		body := strings.TrimSpace(in.Body)
		if body == "" {
			errorJSON(w, 400, "invalid_body", "comment is empty")
			return
		}
		if len(body) > commentMaxBody {
			errorJSON(w, 413, "comment_too_long", "comment is too long")
			return
		}
		id, err := newSessionID()
		if err != nil {
			errorJSON(w, 500, "storage_error", "cannot create comment")
			return
		}
		c := comment{ID: id, Path: path, Body: body, CreatedAt: time.Now().UTC()}
		s.mu.Lock()
		// A comment is only allowed on something that exists; a typo must not leave an orphan list
		// nobody can open.
		st, hasFile := s.meta.Files[path]
		dir, hasDir := s.meta.Directories[path]
		if (!hasFile || st.Deleted) && (!hasDir || dir.Deleted) {
			s.mu.Unlock()
			errorJSON(w, 404, "not_found", "no such path")
			return
		}
		if len(s.meta.Comments[path]) >= commentMaxPerPath {
			s.mu.Unlock()
			errorJSON(w, 409, "too_many_comments", "this file has too many comments")
			return
		}
		if s.meta.Comments == nil {
			s.meta.Comments = map[string][]comment{}
		}
		s.meta.Comments[path] = append(s.meta.Comments[path], c)
		err = s.saveMetaUnlocked()
		s.mu.Unlock()
		if err != nil {
			errorJSON(w, 500, "storage_error", "cannot persist state")
			return
		}
		writeJSON(w, 201, c)
	default:
		errorJSON(w, 405, "method_not_allowed", "GET or POST required")
	}
}

// commentRoute handles POST /api/v1/comments/<id>/resolve and DELETE /api/v1/comments/<id>.
func (s *server) commentRoute(w http.ResponseWriter, r *http.Request) {
	rest := strings.TrimPrefix(r.URL.Path, "/api/v1/comments/")
	parts := strings.Split(rest, "/")
	if len(parts) == 0 || !validSessionID(parts[0]) {
		errorJSON(w, 404, "not_found", "comment not found")
		return
	}
	id := parts[0]
	resolve := len(parts) == 2 && parts[1] == "resolve"

	s.mu.Lock()
	path, index := "", -1
	for p, list := range s.meta.Comments {
		for i, c := range list {
			if c.ID == id {
				path, index = p, i
				break
			}
		}
		if index >= 0 {
			break
		}
	}
	if index < 0 {
		s.mu.Unlock()
		errorJSON(w, 404, "not_found", "comment not found")
		return
	}
	var out comment
	var saveErr error
	switch {
	case resolve && r.Method == http.MethodPost:
		now := time.Now().UTC()
		s.meta.Comments[path][index].ResolvedAt = &now
		out = s.meta.Comments[path][index]
		saveErr = s.saveMetaUnlocked()
	case !resolve && r.Method == http.MethodDelete:
		list := s.meta.Comments[path]
		kept := append(list[:index:index], list[index+1:]...)
		if len(kept) == 0 {
			delete(s.meta.Comments, path)
		} else {
			s.meta.Comments[path] = kept
		}
		saveErr = s.saveMetaUnlocked()
	default:
		s.mu.Unlock()
		errorJSON(w, 405, "method_not_allowed", "POST .../resolve or DELETE required")
		return
	}
	s.mu.Unlock()
	if saveErr != nil {
		errorJSON(w, 500, "storage_error", "cannot persist state")
		return
	}
	if resolve {
		writeJSON(w, 200, out)
		return
	}
	writeJSON(w, 200, map[string]any{"id": id, "deleted": true})
}

// dropCommentsUnlocked removes every comment for a purged subtree. Called only when the trash purge
// actually deletes the bytes: until then the file can still come back, so the comments wait with it.
func (s *server) dropCommentsUnlocked(root string) {
	for path := range s.meta.Comments {
		if path == root || strings.HasPrefix(path, root+"/") {
			delete(s.meta.Comments, path)
		}
	}
}
