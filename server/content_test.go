package main

import (
	"archive/zip"
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func docxBytes(t *testing.T, body string) []byte {
	t.Helper()
	var buf bytes.Buffer
	z := zip.NewWriter(&buf)
	w, err := z.Create("word/document.xml")
	if err != nil {
		t.Fatal(err)
	}
	_, _ = w.Write([]byte(`<?xml version="1.0"?><w:document xmlns:w="w"><w:body><w:p><w:r><w:t>` + body + `</w:t></w:r></w:p></w:body></w:document>`))
	if err := z.Close(); err != nil {
		t.Fatal(err)
	}
	return buf.Bytes()
}

func TestContentSearchFindsTextInsideADocument(t *testing.T) {
	s, _, _ := testServer(t)
	body := docxBytes(t, "quarterly revenue grew in Lisbon")
	w := request(s, "PUT", "/api/v1/files/report.docx", bytes.NewReader(body), map[string]string{"If-None-Match": "*"})
	if w.Code != 200 {
		t.Fatalf("put: %d %s", w.Code, w.Body.String())
	}

	results := func(query string) []map[string]any {
		w := call(s.search, "GET", "/api/files/search?q="+query+"&content=1", "")
		if w.Code != 200 {
			t.Fatalf("search %q: %d %s", query, w.Code, w.Body.String())
		}
		var out struct {
			Files []map[string]any `json:"files"`
		}
		if err := json.Unmarshal(w.Body.Bytes(), &out); err != nil {
			t.Fatal(err)
		}
		return out.Files
	}

	// A word inside the document matches, and the result says why so the UI can label it.
	got := results("lisbon")
	if len(got) != 1 || got[0]["path"] != "report.docx" || got[0]["matched"] != "content" {
		t.Fatalf("content hit = %v", got)
	}
	// A word not in it matches nothing: the answer cannot be a blanket "everything matches".
	if got := results("reykjavik"); len(got) != 0 {
		t.Fatalf("false positive: %v", got)
	}
	// Name search still works and is not labelled as a content hit.
	got = results("report")
	if len(got) != 1 || got[0]["matched"] != nil {
		t.Fatalf("name hit = %v", got)
	}
	// Without content=1 the document body is never read.
	if got := results("quarterly"); len(got) != 1 {
		t.Fatalf("plain search = %v", got)
	}
	w = call(s.search, "GET", "/api/files/search?q=quarterly", "")
	var plain struct {
		Files []map[string]any `json:"files"`
	}
	_ = json.Unmarshal(w.Body.Bytes(), &plain)
	if len(plain.Files) != 0 {
		t.Fatalf("name-only search read the content: %v", plain.Files)
	}
}

func TestContentSearchRefreshesItsCacheOnANewVersion(t *testing.T) {
	s, _, _ := testServer(t)
	put := func(name string, body []byte, version string) {
		header := map[string]string{"If-None-Match": "*"}
		if version != "" {
			header = map[string]string{"If-Match": `"` + version + `"`}
		}
		w := request(s, "PUT", "/api/v1/files/"+name, bytes.NewReader(body), header)
		if w.Code != 200 {
			t.Fatalf("put: %d %s", w.Code, w.Body.String())
		}
	}
	hits := func(query string) int {
		w := call(s.search, "GET", "/api/files/search?q="+query+"&content=1", "")
		var out struct {
			Files []map[string]any `json:"files"`
		}
		_ = json.Unmarshal(w.Body.Bytes(), &out)
		return len(out.Files)
	}
	put("notes.txt", []byte("alpha content"), "")
	if hits("alpha") != 1 || hits("bravo") != 0 {
		t.Fatal("first version was not searched")
	}
	s.mu.Lock()
	version := s.meta.Files["notes.txt"].Version
	s.mu.Unlock()
	put("notes.txt", []byte("bravo content"), version)
	// The cache is keyed by version: a stale entry would keep the old body searchable forever.
	if hits("alpha") != 0 {
		t.Fatal("the old body is still searchable after an edit")
	}
	if hits("bravo") != 1 {
		t.Fatal("the new body is not searchable")
	}
}

func TestContentSearchSkipsAnOversizedFile(t *testing.T) {
	s, data, _ := testServer(t)
	// Written straight to disk and registered, because going through PUT would need a 2 MB body
	// through the test recorder for no extra coverage.
	big := bytes.Repeat([]byte("x"), searchMaxFile+1)
	if err := os.WriteFile(filepath.Join(data, "big.txt"), big, 0600); err != nil {
		t.Fatal(err)
	}
	body := []byte("just-a-name")
	w := request(s, "PUT", "/api/v1/files/small.txt", bytes.NewReader(body), map[string]string{"If-None-Match": "*"})
	if w.Code != 200 {
		t.Fatalf("put: %d", w.Code)
	}
	s.mu.Lock()
	s.meta.Files["big.txt"] = fileState{Version: "1", Hash: "h", Size: int64(len(big))}
	s.mu.Unlock()
	if text := s.contentText("big.txt", "1"); text != "" {
		t.Fatalf("read a file past the size limit (%d bytes)", len(text))
	}
	if !strings.Contains(s.contentText("small.txt", s.meta.Files["small.txt"].Version), "just-a-name") {
		t.Fatal("a small text file must still be indexed")
	}
}
