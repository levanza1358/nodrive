package main

// Starred files and the recent list. A star is a personal marker, not file content, so it lives in
// the server state next to the shares rather than as a hidden file in the data directory: it must
// never sync to a client or appear in the file list.

import (
	"encoding/json"
	"io"
	"net/http"
	"strconv"
	"strings"
)

// starLimit bounds the list. A starred set larger than this is not a shortlist any more, and the
// state file is written on every mutation.
const starLimit = 500

func (s *server) starred(w http.ResponseWriter, r *http.Request) {
	switch r.Method {
	case "GET":
		s.mu.Lock()
		out := make([]string, 0, len(s.meta.Starred))
		// A star on a deleted path is left alone rather than removed: the file may come back from
		// the trash, and the star with it. It is simply not listed while the file is gone.
		for _, path := range s.meta.Starred {
			if st, ok := s.meta.Files[path]; ok && !st.Deleted {
				out = append(out, path)
			} else if dir, ok := s.meta.Directories[path]; ok && !dir.Deleted {
				out = append(out, path)
			}
		}
		s.mu.Unlock()
		writeJSON(w, 200, map[string]any{"paths": out})
	case "POST", "DELETE":
		var in struct {
			Path string `json:"path"`
		}
		if json.NewDecoder(io.LimitReader(r.Body, 1<<16)).Decode(&in) != nil {
			errorJSON(w, 400, "invalid_json", "request must be JSON")
			return
		}
		path, err := cleanPath(in.Path)
		if err != nil || path == "" {
			errorJSON(w, 400, "invalid_path", "invalid path")
			return
		}
		path = s.canonical(path)
		s.mu.Lock()
		changed := false
		switch {
		case r.Method == "POST" && containsPath(s.meta.Starred, path):
			// Already starred: the request is idempotent, so a double click costs nothing.
		case r.Method == "POST" && len(s.meta.Starred) >= starLimit:
			s.mu.Unlock()
			errorJSON(w, 409, "too_many_starred", "too many starred paths")
			return
		case r.Method == "POST":
			s.meta.Starred = append(s.meta.Starred, path)
			changed = true
		case containsPath(s.meta.Starred, path):
			kept := make([]string, 0, len(s.meta.Starred))
			for _, p := range s.meta.Starred {
				if p != path {
					kept = append(kept, p)
				}
			}
			s.meta.Starred = kept
			changed = true
		}
		var saveErr error
		if changed {
			saveErr = s.saveMetaUnlocked()
		}
		s.mu.Unlock()
		if saveErr != nil {
			errorJSON(w, 500, "storage_error", "cannot persist state")
			return
		}
		writeJSON(w, 200, map[string]any{"path": path, "starred": r.Method == "POST"})
	default:
		errorJSON(w, 405, "method_not_allowed", "GET, POST or DELETE required")
	}
}

func containsPath(list []string, path string) bool {
	for _, p := range list {
		if p == path {
			return true
		}
	}
	return false
}

// recent answers "what did I touch last" from the change log, newest first, without the client
// keeping a history of its own. Deletions are skipped: the list is for opening a file again.
func (s *server) recent(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	limit := 20
	if n, err := strconv.Atoi(r.URL.Query().Get("limit")); err == nil && n > 0 && n <= 100 {
		limit = n
	}
	s.mu.Lock()
	seen := map[string]bool{}
	items := make([]map[string]any, 0, limit)
	for i := len(s.meta.Changes) - 1; i >= 0 && len(items) < limit; i-- {
		c := s.meta.Changes[i]
		if strings.HasPrefix(c.Action, "delete") || seen[c.Path] {
			continue
		}
		st, ok := s.meta.Files[c.Path]
		if !ok || st.Deleted {
			continue
		}
		seen[c.Path] = true
		items = append(items, map[string]any{
			"path":         c.Path,
			"name":         pathBase(c.Path),
			"is_directory": false,
			"size":         st.Size,
			"version":      st.Version,
			"modified_at":  st.ModifiedAt,
		})
	}
	s.mu.Unlock()
	writeJSON(w, 200, map[string]any{"files": items})
}

func pathBase(p string) string {
	if i := strings.LastIndexByte(p, '/'); i >= 0 {
		return p[i+1:]
	}
	return p
}
