package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// blockOf builds one block's worth of content and its digest, so a test can claim exact hashes.
func blockOf(fill byte, size int) ([]byte, string) {
	data := bytes.Repeat([]byte{fill}, size)
	sum := sha256.Sum256(data)
	return data, hex.EncodeToString(sum[:])
}

// blockRequest calls one block handler with headers, which `call` cannot do.
func blockRequest(h http.HandlerFunc, method, target, body string, headers map[string]string) *httptest.ResponseRecorder {
	r := httptest.NewRequest(method, target, strings.NewReader(body))
	for k, v := range headers {
		r.Header.Set(k, v)
	}
	w := httptest.NewRecorder()
	h(w, r)
	return w
}

func TestDeltaUploadSendsOnlyMissingBlocks(t *testing.T) {
	s, data, _ := testServer(t)
	// Two blocks keep the test small while still proving position and order.
	size := int64(blockSize) + 1024
	first, firstHash := blockOf('a', blockSize)
	last, lastHash := blockOf('b', 1024)
	full := append(append([]byte{}, first...), last...)
	fullSum := sha256.Sum256(full)
	fullHash := hex.EncodeToString(fullSum[:])

	open := func(hash string, blocks []string) *httptest.ResponseRecorder {
		body, _ := json.Marshal(map[string]any{
			"path": "big.bin", "size": size, "hash": hash, "blocks": blocks,
		})
		return blockRequest(s.blocks, "POST", "/api/v1/blocks", string(body), nil)
	}
	// A path the server has never seen: every block is needed.
	w := open(fullHash, []string{firstHash, lastHash})
	if w.Code != 201 {
		t.Fatalf("open: %d %s", w.Code, w.Body.String())
	}
	var created struct {
		ID      string `json:"id"`
		Missing []int  `json:"missing"`
	}
	if json.Unmarshal(w.Body.Bytes(), &created) != nil {
		t.Fatal("bad open response")
	}
	if len(created.Missing) != 2 {
		t.Fatalf("missing = %v, want both blocks", created.Missing)
	}

	put := func(index int, body []byte) *httptest.ResponseRecorder {
		return blockRequest(s.blockRoute, "PUT", fmt.Sprintf("/api/v1/blocks/%s/%d", created.ID, index), string(body), nil)
	}
	commit := func() *httptest.ResponseRecorder {
		return blockRequest(s.blockRoute, "POST", "/api/v1/blocks/"+created.ID+"/commit", "", map[string]string{"If-None-Match": "*"})
	}

	// A commit before the blocks arrive must say which are missing, not fail obscurely.
	w = commit()
	if w.Code != 409 || !strings.Contains(w.Body.String(), "blocks_missing") {
		t.Fatalf("early commit: %d %s", w.Code, w.Body.String())
	}
	// A block whose bytes do not match its promised digest is refused.
	bogus, _ := blockOf('z', blockSize)
	if w = put(0, bogus); w.Code != 400 {
		t.Fatalf("wrong block accepted: %d %s", w.Code, w.Body.String())
	}
	if w = put(0, first); w.Code != 200 {
		t.Fatalf("block 0: %d %s", w.Code, w.Body.String())
	}
	if w = put(1, last); w.Code != 200 {
		t.Fatalf("block 1: %d %s", w.Code, w.Body.String())
	}
	if w = commit(); w.Code != 200 {
		t.Fatalf("commit: %d %s", w.Code, w.Body.String())
	}
	stored, err := os.ReadFile(filepath.Join(data, "big.bin"))
	if err != nil || !bytes.Equal(stored, full) {
		t.Fatalf("stored bytes differ (err %v, len %d)", err, len(stored))
	}

	// The same file again, unchanged: the server holds every block, so nothing is needed.
	w = open(fullHash, []string{firstHash, lastHash})
	var again struct {
		Missing []int `json:"missing"`
	}
	if json.Unmarshal(w.Body.Bytes(), &again) != nil {
		t.Fatal("bad second open response")
	}
	if len(again.Missing) != 0 {
		t.Fatalf("missing on an identical file = %v, want none", again.Missing)
	}

	// Edit the tail only: exactly one block is missing, which is the whole bandwidth claim. The
	// edited data must not be the same bytes, or nothing changed and the count proves nothing.
	edited, editedHash := blockOf('c', 1024)
	_ = edited
	if editedHash == lastHash {
		t.Fatal("the edited block is byte-identical, so the assertion below cannot hold")
	}
	w = open(fullHash, []string{firstHash, editedHash})
	var delta struct {
		Missing []int `json:"missing"`
	}
	if json.Unmarshal(w.Body.Bytes(), &delta) != nil {
		t.Fatal("bad delta response")
	}
	if len(delta.Missing) != 1 || delta.Missing[0] != 1 {
		t.Fatalf("missing after a tail edit = %v, want [1]", delta.Missing)
	}
}

func TestDeltaUploadRejectsAMismatchedFile(t *testing.T) {
	s, _, _ := testServer(t)
	block, hash := blockOf('a', blockSize)
	// The declared whole-file hash does not belong to this block content, so commit must refuse it
	// rather than storing bytes under a hash the client did not ask for.
	body, _ := json.Marshal(map[string]any{
		"path": "x.bin", "size": blockSize, "hash": strings.Repeat("0", 64), "blocks": []string{hash},
	})
	w := blockRequest(s.blocks, "POST", "/api/v1/blocks", string(body), nil)
	var created struct {
		ID string `json:"id"`
	}
	if w.Code != 201 || json.Unmarshal(w.Body.Bytes(), &created) != nil {
		t.Fatalf("open: %d %s", w.Code, w.Body.String())
	}
	if w = blockRequest(s.blockRoute, "PUT", "/api/v1/blocks/"+created.ID+"/0", string(block), nil); w.Code != 200 {
		t.Fatalf("block: %d %s", w.Code, w.Body.String())
	}
	w = blockRequest(s.blockRoute, "POST", "/api/v1/blocks/"+created.ID+"/commit", "", map[string]string{"If-None-Match": "*"})
	if w.Code != 400 {
		t.Fatalf("commit accepted a wrong hash: %d %s", w.Code, w.Body.String())
	}
}

func TestDeltaUploadRejectsABadBlockList(t *testing.T) {
	s, _, _ := testServer(t)
	cases := map[string]map[string]any{
		"wrong count":  {"path": "a.bin", "size": blockSize + 1, "hash": "h", "blocks": []string{"a"}},
		"short digest": {"path": "a.bin", "size": 1, "hash": "h", "blocks": []string{"abc"}},
		"traversal":    {"path": "../x", "size": 1, "hash": "h", "blocks": []string{strings.Repeat("a", 64)}},
		"zero size":    {"path": "a.bin", "size": 0, "hash": "h", "blocks": []string{}},
	}
	for name, payload := range cases {
		body, _ := json.Marshal(payload)
		if w := blockRequest(s.blocks, "POST", "/api/v1/blocks", string(body), nil); w.Code == 201 || w.Code == 200 {
			t.Fatalf("%s accepted: %d %s", name, w.Code, w.Body.String())
		}
	}
}
