package main

// Delta upload. A large file is cut into fixed blocks; the client sends only the block hashes, the
// server answers which ones it does not already hold, and only those are uploaded. Editing one page
// of a 200 MB document then costs one block instead of the whole file.
//
// The block store is a cache, not state: it holds content-addressed blocks that a client can always
// send again. Losing it costs bandwidth, never data, which is why it is pruned by age rather than
// kept in step with the version history.

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

// blockSize is the unit of deduplication. 4 MiB keeps the hash list short for a huge file (a
// 200 MB file is 50 hashes) while making an edit cost at most one block per changed region.
const blockSize = 4 << 20

// blockLifetime bounds a half-finished session. A client that gave up must not leave blocks on disk
// forever; the session window matches the resumable-upload one.
const blockLifetime = 24 * time.Hour

// blockStoreLifetime is how long an unreferenced block survives. It is generous on purpose: a
// document edited again tomorrow still finds its unchanged blocks and uploads only the change.
const blockStoreLifetime = 30 * 24 * time.Hour

type blockSession struct {
	Path      string    `json:"path"`
	Size      int64     `json:"size"`
	Hash      string    `json:"hash"`
	Blocks    []string  `json:"blocks"`
	CreatedAt time.Time `json:"created_at"`
}

func sessionDir(stateDir string) string { return filepath.Join(stateDir, "blocks") }
func storeDir(stateDir string) string   { return filepath.Join(stateDir, "blockstore") }

// blockCount is how many blocks a size needs, so a short last block still counts as one.
func blockCount(size int64) int {
	return int((size + blockSize - 1) / blockSize)
}

// blockLength is the byte length of one block: every block is full except the last.
func blockLength(size int64, index int) int {
	start := int64(index) * blockSize
	left := size - start
	if left > blockSize {
		return blockSize
	}
	return int(left)
}

// hasBlock reports whether the store already holds this block, refreshing its timestamp so a block
// still in use is not pruned as stale.
func hasBlock(stateDir, hash string) bool {
	path := filepath.Join(storeDir(stateDir), strings.ToLower(hash))
	if _, err := os.Stat(path); err != nil {
		return false
	}
	now := time.Now()
	_ = os.Chtimes(path, now, now)
	return true
}

// blocks opens a delta upload: it reports the index of every block the server still needs.
func (s *server) blocks(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		errorJSON(w, 405, "method_not_allowed", "POST required")
		return
	}
	var in blockSession
	if err := json.NewDecoder(io.LimitReader(r.Body, 1<<22)).Decode(&in); err != nil {
		errorJSON(w, 400, "invalid_json", "path, size, hash and blocks are required")
		return
	}
	path, err := cleanPath(in.Path)
	if err != nil || path == "" {
		errorJSON(w, 400, "invalid_path", "invalid path")
		return
	}
	path = s.canonical(path)
	if _, err := s.safePath(path, false); err != nil {
		errorJSON(w, 400, "invalid_path", "invalid path")
		return
	}
	if in.Size <= 0 || s.exceedsUpload(in.Size) {
		errorJSON(w, 413, "upload_too_large", "upload exceeds limit")
		return
	}
	if len(in.Blocks) != blockCount(in.Size) {
		errorJSON(w, 400, "invalid_blocks", "block list does not match size")
		return
	}
	for _, hash := range in.Blocks {
		if len(hash) != 64 {
			errorJSON(w, 400, "invalid_blocks", "each block needs a sha-256 hex digest")
			return
		}
	}
	dir := sessionDir(s.stateDir)
	if err := os.MkdirAll(dir, 0700); err != nil {
		errorJSON(w, 500, "storage_error", "cannot create block session")
		return
	}
	s.cleanupBlocks()
	id, err := newSessionID()
	if err != nil {
		errorJSON(w, 500, "storage_error", "cannot create block session")
		return
	}
	in.Path, in.CreatedAt = path, time.Now().UTC()
	meta, _ := json.Marshal(in)
	if err := os.WriteFile(filepath.Join(dir, id+".json"), meta, 0600); err != nil {
		errorJSON(w, 500, "storage_error", "cannot create block session")
		return
	}
	missing := []int{}
	for i, hash := range in.Blocks {
		if !hasBlock(s.stateDir, hash) {
			missing = append(missing, i)
		}
	}
	writeJSON(w, 201, map[string]any{"id": id, "size": in.Size, "block_size": blockSize, "missing": missing})
}

// blockRoute handles PUT /api/v1/blocks/<id>/<index> and POST /api/v1/blocks/<id>/commit.
func (s *server) blockRoute(w http.ResponseWriter, r *http.Request) {
	rest := strings.TrimPrefix(r.URL.Path, "/api/v1/blocks/")
	parts := strings.Split(rest, "/")
	if len(parts) != 2 || !validSessionID(parts[0]) {
		errorJSON(w, 404, "not_found", "block session not found")
		return
	}
	id, tail := parts[0], parts[1]
	dir := sessionDir(s.stateDir)
	b, err := os.ReadFile(filepath.Join(dir, id+".json"))
	var session blockSession
	if err != nil || json.Unmarshal(b, &session) != nil {
		errorJSON(w, 404, "not_found", "block session not found")
		return
	}
	if tail == "commit" {
		s.commitBlocks(w, r, id, &session)
		return
	}
	if r.Method != http.MethodPut {
		errorJSON(w, 405, "method_not_allowed", "PUT required")
		return
	}
	index, err := strconv.Atoi(tail)
	if err != nil || index < 0 || index >= len(session.Blocks) {
		errorJSON(w, 400, "invalid_block", "block index out of range")
		return
	}
	want := blockLength(session.Size, index)
	if r.ContentLength >= 0 && r.ContentLength != int64(want) {
		errorJSON(w, 400, "invalid_block", "block length does not match its position")
		return
	}
	tmp, err := os.CreateTemp(dir, ".block-")
	if err != nil {
		errorJSON(w, 500, "storage_error", "cannot store block")
		return
	}
	n, err := io.Copy(tmp, io.LimitReader(r.Body, int64(want)+1))
	if closeErr := tmp.Close(); err == nil {
		err = closeErr
	}
	if err == nil && n != int64(want) {
		err = io.ErrUnexpectedEOF
	}
	if err != nil {
		_ = os.Remove(tmp.Name())
		errorJSON(w, 400, "invalid_block", "cannot store complete block")
		return
	}
	// The bytes must hash to the digest the client promised: the assembled file is only accepted if
	// it matches the declared hash anyway, and a block that lies would fail there with no clue why.
	if got := fileHash(tmp.Name()); !strings.EqualFold(got, session.Blocks[index]) {
		_ = os.Remove(tmp.Name())
		errorJSON(w, 400, "block_mismatch", "block content does not match its hash")
		return
	}
	if err := os.MkdirAll(storeDir(s.stateDir), 0700); err != nil {
		_ = os.Remove(tmp.Name())
		errorJSON(w, 500, "storage_error", "cannot store block")
		return
	}
	if err := os.Rename(tmp.Name(), filepath.Join(storeDir(s.stateDir), strings.ToLower(session.Blocks[index]))); err != nil {
		_ = os.Remove(tmp.Name())
		errorJSON(w, 500, "storage_error", "cannot store block")
		return
	}
	writeJSON(w, 200, map[string]any{"index": index, "size": want})
}

// commitBlocks assembles the file from the store, proves the whole-file hash, and commits through
// the same conditional path a whole-file PUT uses.
func (s *server) commitBlocks(w http.ResponseWriter, r *http.Request, id string, session *blockSession) {
	if r.Method != http.MethodPost {
		errorJSON(w, 405, "method_not_allowed", "POST required")
		return
	}
	missing := []int{}
	for i, hash := range session.Blocks {
		if !hasBlock(s.stateDir, hash) {
			missing = append(missing, i)
		}
	}
	if len(missing) > 0 {
		// Report, do not guess: the client uploads those blocks and commits again.
		writeJSON(w, 409, map[string]any{"code": 409, "error": "blocks_missing", "message": "some blocks were not uploaded", "missing": missing})
		return
	}
	destination, err := s.safePath(session.Path, false)
	if err != nil || os.MkdirAll(filepath.Dir(destination), 0700) != nil {
		errorJSON(w, 500, "storage_error", "cannot create destination directory")
		return
	}
	tmp, err := os.CreateTemp(filepath.Dir(destination), ".upload-")
	if err != nil {
		errorJSON(w, 500, "storage_error", "cannot assemble file")
		return
	}
	assembled := tmp.Name()
	defer os.Remove(assembled)
	for i, hash := range session.Blocks {
		if err := appendBlock(tmp, filepath.Join(storeDir(s.stateDir), strings.ToLower(hash)), int64(blockLength(session.Size, i))); err != nil {
			_ = tmp.Close()
			errorJSON(w, 500, "storage_error", "cannot assemble file")
			return
		}
	}
	if err := tmp.Close(); err != nil {
		errorJSON(w, 500, "storage_error", "cannot assemble file")
		return
	}
	hash := fileHash(assembled)
	if !strings.EqualFold(hash, session.Hash) {
		// Every block matched its own digest, so this means client and server disagree about what
		// file is being built. Refusing now is the only way to keep the version honest.
		errorJSON(w, 400, "hash_mismatch", "assembled file does not match the declared hash")
		return
	}
	ifMatch := r.Header.Get("If-Match")
	if ifMatch == "" && r.Header.Get("If-None-Match") != "*" {
		errorJSON(w, http.StatusPreconditionRequired, "precondition_required", "commit requires If-Match or If-None-Match: *")
		return
	}
	info, err := os.Stat(assembled)
	if err != nil {
		errorJSON(w, 500, "storage_error", "cannot assemble file")
		return
	}
	ns, current, err := s.commitV1Put(session.Path, destination, assembled, hash, info.Size(), ifMatch, r.Header.Get("If-None-Match"))
	if errors.Is(err, errPreconditionFailed) {
		preconditionErrorJSON(w, "condition does not match current state", current)
		return
	}
	if err != nil {
		errorJSON(w, 500, "storage_error", "cannot store file or persist state")
		return
	}
	// A committed session is finished; a retried commit therefore 404s instead of rebuilding and
	// overwriting a version the client has not seen.
	_ = os.Remove(filepath.Join(sessionDir(s.stateDir), id+".json"))
	w.Header().Set("ETag", quote(ns.Version))
	writeJSON(w, 200, map[string]any{"path": session.Path, "version": ns.Version, "size": info.Size(), "hash": hash})
}

// appendBlock copies exactly want bytes from a stored block. A short block is an error rather than a
// silently truncated file.
func appendBlock(dst *os.File, path string, want int64) error {
	src, err := os.Open(path)
	if err != nil {
		return err
	}
	defer src.Close()
	n, err := io.Copy(dst, io.LimitReader(src, want))
	if err != nil {
		return err
	}
	if n != want {
		return io.ErrUnexpectedEOF
	}
	return nil
}

// cleanupBlocks drops unfinished sessions and stale blocks. It is a cache eviction: every block it
// removes can be uploaded again by a client that still needs it.
func (s *server) cleanupBlocks() {
	for _, dir := range []string{sessionDir(s.stateDir), storeDir(s.stateDir)} {
		entries, err := os.ReadDir(dir)
		if err != nil {
			continue
		}
		cutoff := time.Now()
		if dir == sessionDir(s.stateDir) {
			cutoff = cutoff.Add(-blockLifetime)
		} else {
			cutoff = cutoff.Add(-blockStoreLifetime)
		}
		for _, entry := range entries {
			info, err := entry.Info()
			if err != nil || !info.ModTime().Before(cutoff) {
				continue
			}
			_ = os.Remove(filepath.Join(dir, entry.Name()))
		}
	}
}

func newSessionID() (string, error) {
	b := make([]byte, 16)
	if _, err := rand.Read(b); err != nil {
		return "", err
	}
	return hex.EncodeToString(b), nil
}

// validSessionID keeps a path from escaping the session directory: exactly 32 hex characters, which
// is what newSessionID produces.
func validSessionID(id string) bool {
	if len(id) != 32 {
		return false
	}
	_, err := hex.DecodeString(id)
	return err == nil
}
