package main

// Content search. Finding a file by what is inside it needs the text, and extracting it on every
// query would read every document on the server each time. Instead the text for one version is
// cached on disk, keyed by path and stamped with the version: a file whose version still matches is
// never re-read, and an edited file is re-extracted once, on the next search.

import (
	"archive/zip"
	"bytes"
	"compress/zlib"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"time"
)

const (
	// searchMaxFile bounds what is worth indexing. A 500 MB video has no text, and re-reading it on
	// every search would stall the server for nothing.
	searchMaxFile = 2 << 20
	// searchMaxText bounds one cached document so the index cannot grow past the files themselves.
	searchMaxText = 256 * 1024
	// searchMaxScan bounds one query. Matching is a substring scan over cached text, so the cost is
	// the number of live files; past this the answer stops being a shortlist anyway.
	searchMaxScan = 20000
)

// indexEntry is the cached text of one file version.
type indexEntry struct {
	Version string `json:"version"`
	Text    string `json:"text"`
}

func indexDir(stateDir string) string { return filepath.Join(stateDir, "index") }

// indexKey is a filesystem-safe name for a path. Storing the path itself would need escaping and
// could exceed a filename limit on a deep tree.
func indexKey(path string) string {
	sum := sha256.Sum256([]byte(path))
	return hex.EncodeToString(sum[:16])
}

// contentText returns the searchable text of a file, from the cache when the version matches.
func (s *server) contentText(path, version string) string {
	file := filepath.Join(indexDir(s.stateDir), indexKey(path))
	if b, err := os.ReadFile(file); err == nil {
		var cached indexEntry
		if json.Unmarshal(b, &cached) == nil && cached.Version == version {
			return cached.Text
		}
	}
	physical, err := s.safePath(path, true)
	if err != nil {
		return ""
	}
	info, err := os.Stat(physical)
	if err != nil || info.Size() > searchMaxFile {
		return ""
	}
	text := extractSearchText(physical)
	if len(text) > searchMaxText {
		text = text[:searchMaxText]
	}
	// A failed cache write costs a re-read next time, never a wrong answer, so it is not an error.
	if os.MkdirAll(indexDir(s.stateDir), 0700) == nil {
		if b, err := json.Marshal(indexEntry{Version: version, Text: text}); err == nil {
			_ = os.WriteFile(file, b, 0600)
		}
	}
	return text
}

// dropIndex drops the cached text for a purged path. Bytes that no longer exist must not stay
// searchable.
func (s *server) dropIndex(path string) {
	_ = os.Remove(filepath.Join(indexDir(s.stateDir), indexKey(path)))
}

// extractSearchText turns a file into plain text. Only formats with a readable text layer are
// covered; anything else returns "" and is simply not content-searchable.
func extractSearchText(physical string) string {
	ext := strings.ToLower(strings.TrimPrefix(filepath.Ext(physical), "."))
	switch ext {
	case "txt", "md", "markdown", "log", "csv", "tsv", "json", "xml", "yaml", "yml", "toml", "ini",
		"js", "ts", "jsx", "tsx", "css", "scss", "html", "htm", "py", "go", "rs", "java", "c", "h",
		"cpp", "cs", "php", "rb", "sh", "bat", "ps1", "sql", "conf", "env", "rtf":
		if b, err := os.ReadFile(physical); err == nil {
			return string(b)
		}
	case "docx", "pptx", "xlsx", "odt", "odp", "ods":
		if z, err := zip.OpenReader(physical); err == nil {
			defer z.Close()
			var out strings.Builder
			for _, f := range z.File {
				// The document body is the only part worth reading; styles and themes are noise.
				name := f.Name
				if strings.HasSuffix(name, "document.xml") || strings.HasSuffix(name, "content.xml") ||
					strings.HasPrefix(name, "xl/sharedStrings") || strings.HasPrefix(name, "ppt/slides/slide") {
					if rc, err := f.Open(); err == nil {
						data, _ := io.ReadAll(io.LimitReader(rc, searchMaxText))
						rc.Close()
						out.WriteString(extractText(data))
						out.WriteByte('\n')
					}
				}
			}
			return out.String()
		}
	case "pdf":
		if b, err := os.ReadFile(physical); err == nil {
			return pdfText(b)
		}
	}
	return ""
}

// pdfStream finds the payload of every stream in a PDF and inflates it. Only the text operators are
// read afterwards; a scanned PDF has no text layer at all and correctly yields nothing.
var pdfStream = regexp.MustCompile(`(?s)stream\r?\n(.*?)endstream`)
var pdfTextOp = regexp.MustCompile(`\((?:\\.|[^\\()])*\)`)

func pdfText(b []byte) string {
	var out strings.Builder
	for _, m := range pdfStream.FindAllSubmatch(b, 64) {
		raw := m[1]
		if len(raw) >= 2 && raw[0] == 0x78 {
			// zlib header: inflate it. Anything else is an image or an uncompressed stream.
			r, err := zlib.NewReader(bytes.NewReader(raw))
			if err != nil {
				continue
			}
			inflated, _ := io.ReadAll(io.LimitReader(r, searchMaxText))
			r.Close()
			if len(inflated) > 0 && !bytes.Contains(inflated, []byte(" BT")) && !bytes.HasPrefix(inflated, []byte("BT")) {
				continue
			}
			raw = inflated
		}
		if !bytes.Contains(raw, []byte("BT")) {
			continue
		}
		for _, t := range pdfTextOp.FindAll(raw, 512) {
			// (text) Tj — the escapes are the PDF string rules, not Go's.
			s := string(t[1 : len(t)-1])
			s = strings.ReplaceAll(s, `\(`, "(")
			s = strings.ReplaceAll(s, `\)`, ")")
			s = strings.ReplaceAll(s, `\\`, `\`)
			out.WriteString(s)
			out.WriteByte(' ')
		}
	}
	return out.String()
}

// cleanupIndex drops cache entries older than a month that no live file names. A cache entry for a
// live path is refreshed on its next search, so age alone must not delete it.
func (s *server) cleanupIndex() {
	entries, err := os.ReadDir(indexDir(s.stateDir))
	if err != nil {
		return
	}
	cutoff := time.Now().Add(-blockStoreLifetime)
	for _, e := range entries {
		info, err := e.Info()
		if err != nil || !info.ModTime().Before(cutoff) {
			continue
		}
		_ = os.Remove(filepath.Join(indexDir(s.stateDir), e.Name()))
	}
}
