package main

import (
	"archive/zip"
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"
)

func testServer(t *testing.T) (*server, string, string) {
	t.Helper()
	t.Setenv("NODRIVE_PASSWORD", "test-password")
	data, state := t.TempDir(), t.TempDir()
	s, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	return s, data, state
}

type failingReader struct{}

func (failingReader) Read([]byte) (int, error) { return 0, errors.New("read failed") }

func request(s *server, method, target string, body io.Reader, headers map[string]string) *httptest.ResponseRecorder {
	r := httptest.NewRequest(method, target, body)
	for k, v := range headers {
		r.Header.Set(k, v)
	}
	w := httptest.NewRecorder()
	s.v1File(w, r)
	return w
}

func TestCleanPath(t *testing.T) {
	for _, p := range []string{"../secret", "a/../../secret", `a\\b`} {
		if _, err := cleanPath(p); err == nil {
			t.Errorf("accepted unsafe path %q", p)
		}
	}
	if got, _ := cleanPath("/docs/a"); got != "docs/a" {
		t.Fatal(got)
	}
}

func TestPasswordHashAndLegacyVerification(t *testing.T) {
	hash, err := passwordHash("test-password")
	if err != nil || !strings.HasPrefix(hash, "pbkdf2-sha256$") || !verifyPassword([]byte(hash), "test-password") {
		t.Fatal("new password hash did not verify", err)
	}
	if verifyPassword([]byte(hash), "wrong-password") {
		t.Fatal("new password hash accepted wrong password")
	}
	if !verifyPassword(passwordDigest("test-password"), "test-password") {
		t.Fatal("legacy password digest did not verify")
	}
}

func TestLoginAndAuth(t *testing.T) {
	s, _, _ := testServer(t)
	r := httptest.NewRequest("POST", "/api/login", strings.NewReader(`{"password":"test-password"}`))
	w := httptest.NewRecorder()
	s.login(w, r)
	if w.Code != 200 {
		t.Fatal(w.Code, w.Body.String())
	}
	var v struct {
		Token string `json:"token"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &v); err != nil || !s.validToken(v.Token) {
		t.Fatal("token invalid", err)
	}
}

func TestLoopbackLoginNotRateLimited(t *testing.T) {
	s, _, _ := testServer(t)
	for i := 0; i < 8; i++ {
		r := httptest.NewRequest("POST", "/api/login", strings.NewReader(`{"password":"wrong"}`))
		r.RemoteAddr = "127.0.0.1:54321"
		w := httptest.NewRecorder()
		s.login(w, r)
		if w.Code != 401 {
			t.Fatalf("attempt %d: want 401, got %d %s", i+1, w.Code, w.Body.String())
		}
	}
	r := httptest.NewRequest("POST", "/api/login", strings.NewReader(`{"password":"test-password"}`))
	r.RemoteAddr = "127.0.0.1:54321"
	w := httptest.NewRecorder()
	s.login(w, r)
	if w.Code != 200 {
		t.Fatalf("loopback login blocked after failures: %d %s", w.Code, w.Body.String())
	}
}

func TestRemoteLoginRateLimited(t *testing.T) {
	s, _, _ := testServer(t)
	for i := 0; i < s.loginLimit; i++ {
		r := httptest.NewRequest("POST", "/api/login", strings.NewReader(`{"password":"wrong"}`))
		r.RemoteAddr = "203.0.113.7:44321"
		w := httptest.NewRecorder()
		s.login(w, r)
		if w.Code != 401 {
			t.Fatalf("attempt %d: want 401, got %d", i+1, w.Code)
		}
	}
	r := httptest.NewRequest("POST", "/api/login", strings.NewReader(`{"password":"test-password"}`))
	r.RemoteAddr = "203.0.113.7:44321"
	w := httptest.NewRecorder()
	s.login(w, r)
	if w.Code != 429 {
		t.Fatalf("remote client not rate limited: %d %s", w.Code, w.Body.String())
	}
}

func TestLoginRateLimitDisabled(t *testing.T) {
	t.Setenv("LOGIN_RATE_LIMIT", "0")
	s, _, _ := testServer(t)
	if s.loginLimit != 0 {
		t.Fatalf("loginLimit = %d, want 0", s.loginLimit)
	}
	for i := 0; i < 7; i++ {
		r := httptest.NewRequest("POST", "/api/login", strings.NewReader(`{"password":"wrong"}`))
		r.RemoteAddr = "203.0.113.9:44321"
		w := httptest.NewRecorder()
		s.login(w, r)
		if w.Code != 401 {
			t.Fatalf("attempt %d: want 401, got %d", i+1, w.Code)
		}
	}
}

func TestSecuritySettingsPersist(t *testing.T) {
	s, data, state := testServer(t)
	w := call(s.security, "POST", "/api/security", `{"login_rate_limit":0}`)
	if w.Code != 200 {
		t.Fatalf("disable failed: %d %s", w.Code, w.Body.String())
	}
	for i := 0; i < 7; i++ {
		r := httptest.NewRequest("POST", "/api/login", strings.NewReader(`{"password":"wrong"}`))
		r.RemoteAddr = "203.0.113.11:5000"
		rec := httptest.NewRecorder()
		s.login(rec, r)
		if rec.Code != 401 {
			t.Fatalf("attempt %d: want 401, got %d", i+1, rec.Code)
		}
	}
	restarted, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	if restarted.loginLimit != 0 {
		t.Fatalf("limit not persisted across restart: %d", restarted.loginLimit)
	}
	w = call(restarted.security, "POST", "/api/security", `{"login_rate_limit":5}`)
	if w.Code != 200 || restarted.loginLimit != 5 {
		t.Fatalf("re-enable failed: %d %s limit=%d", w.Code, w.Body.String(), restarted.loginLimit)
	}
	w = call(restarted.security, "POST", "/api/security", `{"login_rate_limit":-1}`)
	if w.Code != 400 {
		t.Fatalf("negative accepted: %d", w.Code)
	}
}

func TestBootstrapPasswordFromEnv(t *testing.T) {
	t.Setenv("NODRIVE_PASSWORD", "12345678")
	data, state := t.TempDir(), t.TempDir()
	s, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	w := call(s.login, "POST", "/api/login", `{"password":"12345678"}`)
	if w.Code != http.StatusOK {
		t.Fatalf("bootstrap password rejected: %d %s", w.Code, w.Body.String())
	}
}

func TestChangePasswordPersists(t *testing.T) {
	s, data, state := testServer(t)
	w := call(s.changePassword, "POST", "/api/password", `{"current_password":"wrong","new_password":"new-password"}`)
	if w.Code != http.StatusUnauthorized {
		t.Fatalf("wrong current password accepted: %d %s", w.Code, w.Body.String())
	}
	w = call(s.changePassword, "POST", "/api/password", `{"current_password":"test-password","new_password":"new-password"}`)
	if w.Code != http.StatusNoContent {
		t.Fatalf("password change failed: %d %s", w.Code, w.Body.String())
	}
	s2, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	w = call(s2.login, "POST", "/api/login", `{"password":"test-password"}`)
	if w.Code != http.StatusUnauthorized {
		t.Fatalf("old password accepted: %d", w.Code)
	}
	w = call(s2.login, "POST", "/api/login", `{"password":"new-password"}`)
	if w.Code != http.StatusOK {
		t.Fatalf("new password rejected: %d %s", w.Code, w.Body.String())
	}
}

func TestRestartKeepsMonotonicChangeIDs(t *testing.T) {
	s, data, state := testServer(t)
	w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	if w.Code != 200 {
		t.Fatal(w.Code, w.Body.String())
	}
	first, _ := strconv.ParseInt(strings.Trim(w.Header().Get("ETag"), `"`), 10, 64)
	s2, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	w = request(s2, "PUT", "/api/v1/files/b.txt", strings.NewReader("two"), map[string]string{"If-None-Match": "*"})
	second, _ := strconv.ParseInt(strings.Trim(w.Header().Get("ETag"), `"`), 10, 64)
	if w.Code != 200 || second <= first {
		t.Fatalf("IDs not monotonic: %d then %d (%s)", first, second, w.Body.String())
	}
}

func TestChangesCarryPerChangeCursorIDs(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/b.txt", strings.NewReader("two"), map[string]string{"If-None-Match": "*"})
	w := httptest.NewRecorder()
	s.changesV1(w, httptest.NewRequest("GET", "/api/v1/changes?after=0", nil))
	if w.Code != 200 {
		t.Fatal(w.Code, w.Body.String())
	}
	var resp struct {
		Changes []struct {
			ID    string `json:"change_id"`
			Path  string `json:"path"`
			Hash  string `json:"hash"`
			Value string `json:"version"`
		} `json:"changes"`
		ChangeID string `json:"change_id"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
		t.Fatal(err)
	}
	if len(resp.Changes) != 2 {
		t.Fatalf("expected two changes, got %d", len(resp.Changes))
	}
	// The client advances its cursor per applied change, so each entry needs its own id and it
	// must never exceed the cursor the response reports.
	last := int64(0)
	for _, c := range resp.Changes {
		id, err := strconv.ParseInt(c.ID, 10, 64)
		if err != nil || id == 0 || id <= last {
			t.Fatalf("change_id %q is not a usable cursor (%v)", c.ID, err)
		}
		if id > mustInt(t, resp.ChangeID) {
			t.Fatalf("change %q is ahead of the response cursor %q", c.ID, resp.ChangeID)
		}
		last = id
	}
	w = httptest.NewRecorder()
	s.changesV1(w, httptest.NewRequest("GET", "/api/v1/changes?after="+resp.Changes[0].ID, nil))
	if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
		t.Fatal(err)
	}
	if len(resp.Changes) != 1 || resp.Changes[0].Path != "b.txt" {
		t.Fatalf("after=%s replayed the wrong changes: %+v", resp.Changes, resp.Changes)
	}
}

func mustInt(t *testing.T, v string) int64 {
	t.Helper()
	n, err := strconv.ParseInt(v, 10, 64)
	if err != nil {
		t.Fatalf("not an integer: %q", v)
	}
	return n
}

func TestTombstoneAndRecreate(t *testing.T) {
	s, _, state := testServer(t)
	w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	v1 := w.Header().Get("ETag")
	w = request(s, "DELETE", "/api/v1/files/a.txt", nil, map[string]string{"If-Match": v1})
	if w.Code != 200 || !s.meta.Files["a.txt"].Deleted {
		t.Fatalf("missing tombstone: %d %s", w.Code, w.Body.String())
	}
	deletedVersion := s.meta.Files["a.txt"].Version
	w = request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("two"), map[string]string{"If-Match": quote(deletedVersion)})
	if w.Code != 200 || s.meta.Files["a.txt"].Deleted || s.meta.Files["a.txt"].Version == deletedVersion {
		t.Fatalf("recreate failed: %d %s", w.Code, w.Body.String())
	}
	b, err := os.ReadFile(filepath.Join(state, "state.json"))
	if err != nil || !bytes.Contains(b, []byte(`"action":"delete"`)) {
		t.Fatal("delete change was not persisted", err)
	}
}

func TestManifestIncludesTombstones(t *testing.T) {
	s, _, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	w = request(s, "DELETE", "/api/v1/files/a.txt", nil, map[string]string{"If-Match": w.Header().Get("ETag")})
	if w.Code != http.StatusOK {
		t.Fatal(w.Code, w.Body.String())
	}

	r := httptest.NewRequest("GET", "/api/v1/manifest", nil)
	w = httptest.NewRecorder()
	s.manifest(w, r)
	var manifest struct {
		Files map[string]fileState `json:"files"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &manifest); err != nil {
		t.Fatal(err)
	}
	if tombstone, ok := manifest.Files["a.txt"]; !ok || !tombstone.Deleted || tombstone.Version == "" {
		t.Fatalf("manifest tombstone missing or incomplete: %#v", manifest.Files["a.txt"])
	}
}

func TestDirectoryCreateDeleteAndPersistence(t *testing.T) {
	s, data, stateDir := testServer(t)
	w := call(s.v1Folder, http.MethodPost, "/api/v1/folders", `{"path":"empty/nested"}`)
	if w.Code != http.StatusCreated || w.Header().Get("ETag") == "" {
		t.Fatalf("folder create failed: %d %s", w.Code, w.Body.String())
	}
	created := s.meta.Directories["empty/nested"]
	if created.Version == "" || created.Deleted {
		t.Fatalf("missing directory state: %#v", created)
	}
	if info, err := os.Stat(filepath.Join(data, "empty", "nested")); err != nil || !info.IsDir() {
		t.Fatalf("physical directory missing: %v", err)
	}

	s, err := newServerWithState(data, stateDir)
	if err != nil {
		t.Fatal(err)
	}
	if got := s.meta.Directories["empty/nested"]; got != created {
		t.Fatalf("directory state did not persist: got %#v want %#v", got, created)
	}
	w = call(s.v1Folder, http.MethodDelete, "/api/v1/folders?path=empty/nested", "")
	if w.Code != http.StatusPreconditionRequired {
		t.Fatalf("delete without If-Match got %d: %s", w.Code, w.Body.String())
	}
	r := httptest.NewRequest(http.MethodDelete, "/api/v1/folders?path=empty/nested", nil)
	r.Header.Set("If-Match", quote(created.Version))
	w = httptest.NewRecorder()
	s.v1Folder(w, r)
	deleted := s.meta.Directories["empty/nested"]
	if w.Code != http.StatusOK || !deleted.Deleted || deleted.Version == created.Version {
		t.Fatalf("folder delete failed: %d %s %#v", w.Code, w.Body.String(), deleted)
	}
	if _, err := os.Stat(filepath.Join(data, "empty", "nested")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("physical directory still exists: %v", err)
	}

	s, err = newServerWithState(data, stateDir)
	if err != nil {
		t.Fatal(err)
	}
	manifest := call(s.manifest, http.MethodGet, "/api/v1/manifest", "")
	var body struct {
		Directories map[string]directoryState `json:"directories"`
	}
	if err := json.Unmarshal(manifest.Body.Bytes(), &body); err != nil {
		t.Fatal(err)
	}
	if got := body.Directories["empty/nested"]; !got.Deleted || got.Version != deleted.Version {
		t.Fatalf("directory tombstone did not persist in manifest: %#v", got)
	}
}

func TestConcurrentMutationsWithSameETag(t *testing.T) {
	s, _, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	etag := w.Header().Get("ETag")

	start := make(chan struct{})
	results := make(chan *httptest.ResponseRecorder, 2)
	var wg sync.WaitGroup
	for _, method := range []string{"PUT", "DELETE"} {
		wg.Add(1)
		go func(method string) {
			defer wg.Done()
			<-start
			var body io.Reader
			if method == "PUT" {
				body = strings.NewReader("two")
			}
			results <- request(s, method, "/api/v1/files/a.txt", body, map[string]string{"If-Match": etag})
		}(method)
	}
	close(start)
	wg.Wait()
	close(results)

	counts := map[int]int{}
	for result := range results {
		counts[result.Code]++
		if result.Code == http.StatusPreconditionFailed && !strings.Contains(result.Body.String(), `"version"`) {
			t.Fatalf("412 omitted current version: %s", result.Body.String())
		}
	}
	if counts[http.StatusOK] != 1 || counts[http.StatusPreconditionFailed] != 1 {
		t.Fatalf("wanted one success and one 412, got %#v", counts)
	}
}

func TestPutRequiresPrecondition(t *testing.T) {
	s, _, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), nil)
	if w.Code != http.StatusPreconditionRequired {
		t.Fatalf("got %d, want 428: %s", w.Code, w.Body.String())
	}
}

func TestPutReadFailureIsStorageError(t *testing.T) {
	s, _, _ := testServer(t)
	r := httptest.NewRequest(http.MethodPut, "/api/v1/files/a.txt", failingReader{})
	r.Header.Set("If-None-Match", "*")
	w := httptest.NewRecorder()
	s.v1File(w, r)
	if w.Code != http.StatusInternalServerError || !strings.Contains(w.Body.String(), `"storage_error"`) {
		t.Fatalf("got %d: %s", w.Code, w.Body.String())
	}
}

func TestConfigAdvertisesV1Capabilities(t *testing.T) {
	s, _, _ := testServer(t)
	r := httptest.NewRequest("GET", "/api/config", nil)
	w := httptest.NewRecorder()
	s.config(w, r)
	var config struct {
		AuthEnabled  bool   `json:"auth_enabled"`
		MaxUpload    int64  `json:"max_upload_bytes"`
		Version      string `json:"version"`
		Capabilities struct {
			SyncProtocol         string `json:"sync_protocol"`
			ManifestTombstones   bool   `json:"manifest_tombstones"`
			ConditionalMutations bool   `json:"conditional_mutations"`
		} `json:"capabilities"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &config); err != nil {
		t.Fatal(err)
	}
	if config.MaxUpload != s.maxUpload || config.Capabilities.SyncProtocol != "v1" || !config.Capabilities.ManifestTombstones || !config.Capabilities.ConditionalMutations {
		t.Fatalf("incomplete config capabilities: %#v", config)
	}
	if config.Version != buildVersion || config.Version == "" {
		t.Fatalf("config version = %q, want %q", config.Version, buildVersion)
	}
	if !regexp.MustCompile(`^\d+\.\d+\.\d+$`).MatchString(config.Version) {
		t.Fatalf("config version %q is not major.minor.patch", config.Version)
	}
}

// The bundled GridCraft editor is only offered when its static files were deployed next to index.html.
func TestConfigAdvertisesSpreadsheetEditorOnlyWhenDeployed(t *testing.T) {
	web := t.TempDir()
	t.Setenv("WEB_DIR", web)
	s, _, _ := testServer(t)
	capability := func() bool {
		w := httptest.NewRecorder()
		s.config(w, httptest.NewRequest("GET", "/api/config", nil))
		var config struct {
			Capabilities map[string]any `json:"capabilities"`
		}
		if err := json.Unmarshal(w.Body.Bytes(), &config); err != nil {
			t.Fatal(err)
		}
		on, _ := config.Capabilities["spreadsheet_editor"].(bool)
		return on
	}
	if capability() {
		t.Fatal("advertised without the editor files")
	}
	if err := os.MkdirAll(filepath.Join(web, "office", "gridcraft"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(web, "office", "gridcraft", "index.html"), []byte("<!doctype html>"), 0600); err != nil {
		t.Fatal(err)
	}
	if !capability() {
		t.Fatal("editor files present but not advertised")
	}
}

// The editor is framed by the app, so its own responses must not forbid framing while the rest of
// the server keeps refusing it.
func TestEditorAssetsMayBeFramedAndCached(t *testing.T) {
	web := t.TempDir()
	t.Setenv("WEB_DIR", web)
	editor := filepath.Join(web, "office", "gridcraft")
	if err := os.MkdirAll(editor, 0700); err != nil {
		t.Fatal(err)
	}
	for name, body := range map[string]string{"index.html": "<!doctype html>", "app-hash_bg.wasm": "wasm"} {
		if err := os.WriteFile(filepath.Join(editor, name), []byte(body), 0600); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(web, "index.html"), []byte("<!doctype html>"), 0600); err != nil {
		t.Fatal(err)
	}
	s, _, _ := testServer(t)
	mux := s.routes()
	get := func(target string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		mux.ServeHTTP(w, httptest.NewRequest("GET", target, nil))
		return w
	}
	page := get("/office/gridcraft/")
	if page.Code != 200 || page.Header().Get("X-Frame-Options") != "SAMEORIGIN" {
		t.Fatalf("editor page: %d %q", page.Code, page.Header().Get("X-Frame-Options"))
	}
	if !strings.Contains(page.Header().Get("Content-Security-Policy"), "wasm-unsafe-eval") {
		t.Fatalf("editor page CSP cannot run wasm: %q", page.Header().Get("Content-Security-Policy"))
	}
	if wasm := get("/office/gridcraft/app-hash_bg.wasm"); wasm.Code != 200 || wasm.Header().Get("Content-Type") != "application/wasm" || !strings.Contains(wasm.Header().Get("Cache-Control"), "immutable") {
		t.Fatalf("wasm: %d %q %q", wasm.Code, wasm.Header().Get("Content-Type"), wasm.Header().Get("Cache-Control"))
	}
	if root := get("/"); root.Header().Get("X-Frame-Options") != "DENY" {
		t.Fatalf("app page lost its frame denial: %q", root.Header().Get("X-Frame-Options"))
	}
	// The theme bootstrap in index.html runs inline; without its hash the page flashes the wrong
	// colours on every load.
	if csp := get("/").Header().Get("Content-Security-Policy"); !strings.Contains(csp, "sha256-4CSI9ceHsCVvXWdqHyWKwhX4BMK4HWAukkhiSB4WQvk=") {
		t.Fatalf("app page CSP does not allow the inline theme script: %q", csp)
	}
}

// Each editor gets its own capability flag, and a copy dropped into WEB_DIR (a vendored deploy) or
// into STATE_DIR (an install done from Settings) both count.
func TestConfigAdvertisesEachCraftEditor(t *testing.T) {
	web := t.TempDir()
	t.Setenv("WEB_DIR", web)
	s, _, state := testServer(t)
	flags := func() map[string]bool {
		w := httptest.NewRecorder()
		s.config(w, httptest.NewRequest("GET", "/api/config", nil))
		var config struct {
			Capabilities map[string]any `json:"capabilities"`
		}
		if err := json.Unmarshal(w.Body.Bytes(), &config); err != nil {
			t.Fatal(err)
		}
		out := map[string]bool{}
		for k, v := range map[string]string{
			"word_processor_editor": "wordcraft",
			"presentation_editor":   "deckcraft",
			"spreadsheet_editor":    "gridcraft",
		} {
			on, _ := config.Capabilities[k].(bool)
			out[v] = on
		}
		return out
	}
	for app, on := range flags() {
		if on {
			t.Fatalf("%s advertised without files", app)
		}
	}
	deploy := func(root, app string) {
		dir := filepath.Join(root, "office", app)
		if err := os.MkdirAll(dir, 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "index.html"), []byte("<!doctype html>"), 0600); err != nil {
			t.Fatal(err)
		}
	}
	deploy(web, "wordcraft")
	deploy(state, "deckcraft")
	deploy(state, "gridcraft")
	for app, on := range flags() {
		if !on {
			t.Fatalf("%s installed but not advertised", app)
		}
	}
	entries := map[string]map[string]any{}
	for _, e := range s.craftStatus() {
		entries[e["app"].(string)] = e
	}
	if !strings.HasPrefix(entries["deckcraft"]["location"].(string), state) {
		t.Fatalf("deckcraft location = %v", entries["deckcraft"]["location"])
	}
	if entries["wordcraft"]["vendored"] != true {
		t.Fatalf("wordcraft should be marked vendored")
	}
}

// installCraft must reject a bundle whose checksum does not match, and extraction must strip the
// release's top folder, write the marker and refuse paths that escape the target.
func TestInstallCraftVerifiesAndExtracts(t *testing.T) {
	web := t.TempDir()
	t.Setenv("WEB_DIR", web)
	s, _, state := testServer(t)
	archive := func(members map[string]string) string {
		file := filepath.Join(t.TempDir(), "bundle.zip")
		f, err := os.Create(file)
		if err != nil {
			t.Fatal(err)
		}
		zw := zip.NewWriter(f)
		for name, body := range members {
			w, err := zw.Create(name)
			if err != nil {
				t.Fatal(err)
			}
			if _, err := io.WriteString(w, body); err != nil {
				t.Fatal(err)
			}
		}
		if err := zw.Close(); err != nil {
			t.Fatal(err)
		}
		f.Close()
		return file
	}
	root := "wordcraft-web-0.19.1/"
	good := archive(map[string]string{
		root + "index.html":             "<!doctype html>",
		root + "assets/app-abc_bg.wasm": "wasm",
	})
	target := filepath.Join(state, "office", "wordcraft")
	if err := os.MkdirAll(filepath.Dir(target), 0700); err != nil {
		t.Fatal(err)
	}
	c := craftApp{App: "wordcraft", Name: "WordCraft", Version: "0.19.1"}
	if err := extractCraft(good, target, c); err != nil {
		t.Fatal(err)
	}
	for _, rel := range []string{"index.html", "assets/app-abc_bg.wasm"} {
		if _, err := os.Stat(filepath.Join(target, filepath.FromSlash(rel))); err != nil {
			t.Fatalf("%s missing: %v", rel, err)
		}
	}
	if m := s.craftMarker(target); m.Version != "0.19.1" || m.InstalledAt == "" {
		t.Fatalf("marker = %+v", m)
	}
	bad := archive(map[string]string{
		root + "index.html":       "<!doctype html>",
		root + "../../escape.txt": "no",
	})
	escapeTarget := filepath.Join(state, "office", "deckcraft")
	before := len(s.craftStatus())
	if err := extractCraft(bad, escapeTarget, craftApp{App: "deckcraft", Version: "0.20.0"}); err == nil {
		t.Fatal("accepted an archive that escapes the install directory")
	}
	if _, err := os.Stat(filepath.Join(filepath.Dir(escapeTarget), "escape.txt")); err == nil {
		t.Fatal("wrote outside the install directory")
	}
	if _, err := os.Stat(escapeTarget); err == nil {
		t.Fatal("failed install left a target behind")
	}
	if len(s.craftStatus()) != before {
		t.Fatal("failed install changed the reported editors")
	}
}

// A bundle installed at runtime is served from STATE_DIR under /office/<app>/ in the same shape the
// framed editor expects, and /api/craft/editors points Settings at the install directory.
func TestInstalledCraftIsServedAndReported(t *testing.T) {
	web := t.TempDir()
	t.Setenv("WEB_DIR", web)
	s, _, state := testServer(t)
	editor := filepath.Join(state, "office", "deckcraft")
	if err := os.MkdirAll(filepath.Join(editor, "assets"), 0700); err != nil {
		t.Fatal(err)
	}
	for name, body := range map[string]string{"index.html": "<!doctype html>", "assets/app-abc_bg.wasm": "wasm"} {
		if err := os.WriteFile(filepath.Join(editor, filepath.FromSlash(name)), []byte(body), 0600); err != nil {
			t.Fatal(err)
		}
	}
	mux := s.routes()
	get := func(target string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		mux.ServeHTTP(w, httptest.NewRequest("GET", target, nil))
		return w
	}
	if redirect := get("/office/deckcraft"); redirect.Code != http.StatusMovedPermanently {
		t.Fatalf("bare app path: %d", redirect.Code)
	}
	page := get("/office/deckcraft/")
	if page.Code != 200 || page.Header().Get("X-Frame-Options") != "SAMEORIGIN" {
		t.Fatalf("editor page: %d %q", page.Code, page.Header().Get("X-Frame-Options"))
	}
	wasm := get("/office/deckcraft/assets/app-abc_bg.wasm")
	if wasm.Code != 200 || wasm.Header().Get("Content-Type") != "application/wasm" || !strings.Contains(wasm.Header().Get("Cache-Control"), "immutable") {
		t.Fatalf("wasm: %d %q %q", wasm.Code, wasm.Header().Get("Content-Type"), wasm.Header().Get("Cache-Control"))
	}
	if missing := get("/office/wordcraft/"); missing.Code != 404 {
		t.Fatalf("uninstalled editor served: %d", missing.Code)
	}

	w := httptest.NewRecorder()
	s.craftEditors(w, httptest.NewRequest("GET", "/api/craft/editors", nil))
	var body struct {
		Editors []map[string]any `json:"editors"`
		State   string           `json:"state_dir"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &body); err != nil {
		t.Fatal(err)
	}
	if body.State != state {
		t.Fatalf("state_dir = %q, want %q", body.State, state)
	}
	for _, e := range body.Editors {
		installed := e["installed"].(bool)
		if e["app"] == "deckcraft" && (!installed || e["location"] != editor) {
			t.Fatalf("deckcraft status = %v", e)
		}
		if e["app"] != "deckcraft" && installed {
			t.Fatalf("%v reported installed", e["app"])
		}
	}
}

func TestUninstallCraftRemovesEveryCopy(t *testing.T) {
	web := t.TempDir()
	t.Setenv("WEB_DIR", web)
	s, _, state := testServer(t)
	deploy := func(root, app string) string {
		dir := filepath.Join(root, "office", app)
		if err := os.MkdirAll(filepath.Join(dir, "assets"), 0700); err != nil {
			t.Fatal(err)
		}
		for name, body := range map[string]string{"index.html": "<!doctype html>", "assets/app-abc_bg.wasm": "wasm"} {
			if err := os.WriteFile(filepath.Join(dir, filepath.FromSlash(name)), []byte(body), 0600); err != nil {
				t.Fatal(err)
			}
		}
		return dir
	}
	// wordcraft sits in both roots, deckcraft only in STATE_DIR: the uninstall must not leave the
	// shadowed copy behind, and must not touch the other app.
	vendored := deploy(web, "wordcraft")
	runtime := deploy(state, "wordcraft")
	deck := deploy(state, "deckcraft")
	uninstall := func(app string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		s.craftUninstall(w, httptest.NewRequest("POST", "/api/craft/uninstall", strings.NewReader(`{"app":"`+app+`"}`)))
		return w
	}
	if w := uninstall("wordcraft"); w.Code != 200 || !strings.Contains(w.Body.String(), `"status":"uninstalled"`) {
		t.Fatalf("uninstall: %d %s", w.Code, w.Body.String())
	}
	for _, dir := range []string{vendored, runtime} {
		if _, err := os.Stat(dir); err == nil {
			t.Fatalf("%s survived the uninstall", dir)
		}
	}
	if _, err := os.Stat(deck); err != nil {
		t.Fatalf("uninstalling wordcraft deleted deckcraft: %v", err)
	}
	cw := httptest.NewRecorder()
	s.config(cw, httptest.NewRequest("GET", "/api/config", nil))
	var config struct {
		Capabilities map[string]any `json:"capabilities"`
	}
	if err := json.Unmarshal(cw.Body.Bytes(), &config); err != nil {
		t.Fatal(err)
	}
	if on, _ := config.Capabilities["word_processor_editor"].(bool); on {
		t.Fatal("word_processor_editor still advertised after uninstall")
	}
	if on, _ := config.Capabilities["presentation_editor"].(bool); !on {
		t.Fatal("uninstalling wordcraft dropped deckcraft's flag")
	}
	mux := s.routes()
	served := func(target string) int {
		w := httptest.NewRecorder()
		mux.ServeHTTP(w, httptest.NewRequest("GET", target, nil))
		return w.Code
	}
	if got := served("/office/deckcraft/"); got != 200 {
		t.Fatalf("deckcraft stopped serving: %d", got)
	}
	if got := served("/office/wordcraft/"); got != 404 {
		t.Fatalf("uninstalled wordcraft still served: %d", got)
	}
	if again := uninstall("wordcraft"); again.Code != 200 || !strings.Contains(again.Body.String(), `"status":"not_installed"`) {
		t.Fatalf("second uninstall: %d %s", again.Code, again.Body.String())
	}
	if bad := uninstall("nosuchapp"); bad.Code != 400 {
		t.Fatalf("unknown app: %d", bad.Code)
	}
	getW := httptest.NewRecorder()
	s.craftUninstall(getW, httptest.NewRequest("GET", "/api/craft/uninstall", nil))
	if getW.Code != 405 {
		t.Fatalf("GET uninstall: %d", getW.Code)
	}
}

func TestHealthReportsVersion(t *testing.T) {
	s, _, _ := testServer(t)
	w := httptest.NewRecorder()
	s.health(w, httptest.NewRequest("GET", "/api/health", nil))
	var body struct {
		Status  string `json:"status"`
		Version string `json:"version"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &body); err != nil {
		t.Fatal(err)
	}
	if w.Code != 200 || body.Status != "ok" || body.Version != buildVersion {
		t.Fatalf("health = %d %s", w.Code, w.Body.String())
	}
}

func TestStalePreconditions(t *testing.T) {
	s, _, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	v1 := w.Header().Get("ETag")
	w = request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("two"), map[string]string{"If-Match": v1})
	if w.Code != 200 {
		t.Fatal(w.Code, w.Body.String())
	}
	w = request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("stale"), map[string]string{"If-Match": v1})
	if w.Code != http.StatusPreconditionFailed {
		t.Fatalf("got %d, want 412", w.Code)
	}
}

func TestOversizedUploadRejectedNotTruncated(t *testing.T) {
	s, data, _ := testServer(t)
	s.maxUpload = 4
	w := request(s, "PUT", "/api/v1/files/large.bin", strings.NewReader("12345"), map[string]string{"If-None-Match": "*"})
	if w.Code != http.StatusRequestEntityTooLarge {
		t.Fatalf("got %d: %s", w.Code, w.Body.String())
	}
	if _, err := os.Stat(filepath.Join(data, "large.bin")); !os.IsNotExist(err) {
		t.Fatal("oversized upload was stored or truncated")
	}
}

func TestUnlimitedUploadByDefault(t *testing.T) {
	s, data, _ := testServer(t)
	if s.maxUpload != 0 {
		t.Fatalf("default cap is %d, want 0 (unlimited)", s.maxUpload)
	}
	body := strings.Repeat("x", 1<<20)
	w := request(s, "PUT", "/api/v1/files/big.bin", strings.NewReader(body), map[string]string{"If-None-Match": "*"})
	if w.Code != 200 {
		t.Fatalf("got %d: %s", w.Code, w.Body.String())
	}
	info, err := os.Stat(filepath.Join(data, "big.bin"))
	if err != nil || info.Size() != int64(len(body)) {
		t.Fatalf("stored %v, want %d bytes", err, len(body))
	}
	w = call(s.resumableUpload, "POST", "/api/v1/uploads", `{"path":"session.bin","size":536870912000}`)
	if w.Code != 201 {
		t.Fatalf("session got %d: %s", w.Code, w.Body.String())
	}
}

func TestStateFilesNotListed(t *testing.T) {
	s, data, state := testServer(t)
	if filepath.Dir(state) == filepath.Clean(data) || filepath.Clean(state) == filepath.Clean(data) {
		t.Fatal("test state must be outside data")
	}
	r := httptest.NewRequest("GET", "/api/files/list", nil)
	w := httptest.NewRecorder()
	s.list(w, r)
	if w.Code != 200 || strings.Contains(w.Body.String(), "state.json") || strings.Contains(w.Body.String(), "password") {
		t.Fatalf("internal state leaked in listing: %d %s", w.Code, w.Body.String())
	}
}

func TestImportExistingDataWhenStateAbsent(t *testing.T) {
	t.Setenv("NODRIVE_PASSWORD", "pw")
	data, state := t.TempDir(), t.TempDir()
	if err := os.WriteFile(filepath.Join(data, "existing.txt"), []byte("old"), 0600); err != nil {
		t.Fatal(err)
	}
	s, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	if st, ok := s.meta.Files["existing.txt"]; !ok || st.Deleted || st.Version == "" {
		t.Fatalf("existing file not imported: %#v", st)
	}
}

func TestConditionalDownloadNotModified(t *testing.T) {
	s, _, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	w = request(s, "GET", "/api/v1/files/a.txt", nil, map[string]string{"If-None-Match": w.Header().Get("ETag")})
	if w.Code != http.StatusNotModified {
		t.Fatalf("got %d, want 304", w.Code)
	}
}

func call(handler http.HandlerFunc, method, target, body string) *httptest.ResponseRecorder {
	w := httptest.NewRecorder()
	handler(w, httptest.NewRequest(method, target, strings.NewReader(body)))
	return w
}

func TestDownloadZip(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("hello"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/dir/b.txt", strings.NewReader("world"), map[string]string{"If-None-Match": "*"})
	w := call(s.downloadZip, "POST", "/api/files/download-zip", `{"paths":["a.txt","dir"]}`)
	if w.Code != 200 || w.Header().Get("Content-Type") != "application/zip" {
		t.Fatalf("zip failed: %d %s", w.Code, w.Body.String())
	}
	zr, err := zip.NewReader(bytes.NewReader(w.Body.Bytes()), int64(w.Body.Len()))
	if err != nil {
		t.Fatal("invalid zip", err)
	}
	names := map[string]string{}
	for _, f := range zr.File {
		rc, _ := f.Open()
		b, _ := io.ReadAll(rc)
		rc.Close()
		names[f.Name] = string(b)
	}
	if names["a.txt"] != "hello" || names["dir/b.txt"] != "world" {
		t.Fatalf("zip contents wrong: %#v", names)
	}
	w = call(s.downloadZip, "POST", "/api/files/download-zip", `{"paths":["missing.txt"]}`)
	if w.Code != 404 {
		t.Fatalf("expected 404, got %d", w.Code)
	}
}

func TestActivity(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/b.txt", strings.NewReader("two"), map[string]string{"If-None-Match": "*"})
	w := call(s.activity, "GET", "/api/activity?limit=1", "")
	if w.Code != 200 {
		t.Fatal(w.Code, w.Body.String())
	}
	var out struct {
		Changes []change `json:"changes"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &out); err != nil || len(out.Changes) != 1 {
		t.Fatalf("activity failed: %v %#v", err, out)
	}
	if out.Changes[0].Path != "b.txt" {
		t.Fatalf("expected newest first, got %q", out.Changes[0].Path)
	}
}

func TestRecycleAndVersionRestorePersist(t *testing.T) {
	s, data, state := testServer(t)
	w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	first := strings.Trim(w.Header().Get("ETag"), `"`)
	w = request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("two"), map[string]string{"If-Match": w.Header().Get("ETag")})
	w = request(s, "DELETE", "/api/v1/files/a.txt", nil, map[string]string{"If-Match": w.Header().Get("ETag")})
	if w.Code != 200 || !s.meta.Files["a.txt"].Recycled || len(s.meta.Versions["a.txt"]) != 2 {
		t.Fatalf("delete did not retain versions: %d %#v", w.Code, s.meta)
	}
	w = call(s.recycle, "GET", "/api/recycle", "")
	if w.Code != 200 || !strings.Contains(w.Body.String(), "a.txt") {
		t.Fatalf("recycle list failed: %d %s", w.Code, w.Body.String())
	}
	w = call(s.versions, "POST", "/api/versions", `{"path":"a.txt","version":"`+first+`"}`)
	content, _ := os.ReadFile(filepath.Join(data, "a.txt"))
	if w.Code != 200 || string(content) != "one" {
		t.Fatalf("version restore failed: %d %s %q", w.Code, w.Body.String(), content)
	}
	s2, err := newServerWithState(data, state)
	if err != nil || len(s2.meta.Versions["a.txt"]) < 2 {
		t.Fatalf("versions not persisted: %v %#v", err, s2.meta.Versions)
	}
}

func TestRecycleRestoreAndPermanentDelete(t *testing.T) {
	s, _, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	request(s, "DELETE", "/api/v1/files/a.txt", nil, map[string]string{"If-Match": w.Header().Get("ETag")})
	w = call(s.recycle, "POST", "/api/recycle", `{"path":"a.txt"}`)
	if w.Code != 200 || s.meta.Files["a.txt"].Deleted {
		t.Fatalf("recycle restore failed: %d %s", w.Code, w.Body.String())
	}
	st := s.meta.Files["a.txt"]
	p, _ := s.safePath("a.txt", true)
	if _, _, err := s.commitV1Delete("a.txt", p, st.Version); err != nil {
		t.Fatal(err)
	}
	w = call(s.recycle, "DELETE", "/api/recycle?path=a.txt", "")
	if w.Code != 200 || s.meta.Files["a.txt"].Recycled || len(s.meta.Versions["a.txt"]) != 0 {
		t.Fatalf("permanent delete failed: %d %s", w.Code, w.Body.String())
	}
}

func TestRecycleListsArchivedSizeAfterDelete(t *testing.T) {
	s, _, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("hello"), map[string]string{"If-None-Match": "*"})
	request(s, "DELETE", "/api/v1/files/a.txt", nil, map[string]string{"If-Match": w.Header().Get("ETag")})
	var body struct {
		Files []recycleEntry `json:"files"`
	}
	w = call(s.recycle, "GET", "/api/recycle", "")
	if w.Code != 200 {
		t.Fatalf("recycle list failed: %d %s", w.Code, w.Body.String())
	}
	if err := json.Unmarshal(w.Body.Bytes(), &body); err != nil {
		t.Fatal(err)
	}
	if len(body.Files) != 1 || body.Files[0].Path != "a.txt" {
		t.Fatalf("unexpected recycle list: %#v", body.Files)
	}
	if body.Files[0].Size != 5 {
		t.Fatalf("recycle entry should report the archived size, got %d", body.Files[0].Size)
	}
	if body.Files[0].Version == "" {
		t.Fatal("recycle entry has no version")
	}
}

func TestFolderDeleteRecyclesContentsRecursively(t *testing.T) {
	s, data, _ := testServer(t)
	call(s.v1Folder, "POST", "/api/v1/folders", `{"path":"test"}`)
	call(s.v1Folder, "POST", "/api/v1/folders", `{"path":"test/inner"}`)
	request(s, "PUT", "/api/v1/files/test/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/test/inner/b.txt", strings.NewReader("two"), map[string]string{"If-None-Match": "*"})

	// an untracked file on disk must not block deletion
	if err := os.WriteFile(filepath.Join(data, "test", "untracked.txt"), []byte("three"), 0600); err != nil {
		t.Fatal(err)
	}

	version := s.meta.Directories["test"].Version
	w := httptest.NewRecorder()
	r := httptest.NewRequest("DELETE", "/api/v1/folders?path=test", nil)
	r.Header.Set("If-Match", `"`+version+`"`)
	s.v1Folder(w, r)
	if w.Code != 200 {
		t.Fatalf("folder delete failed: %d %s", w.Code, w.Body.String())
	}
	if _, err := os.Stat(filepath.Join(data, "test")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("folder still on disk: %v", err)
	}
	for _, p := range []string{"test/a.txt", "test/inner/b.txt", "test/untracked.txt"} {
		st, ok := s.meta.Files[p]
		if !ok || !st.Deleted || !st.Recycled {
			t.Fatalf("%s not recycled: %#v", p, st)
		}
		if len(s.meta.Versions[p]) == 0 {
			t.Fatalf("%s has no archived version", p)
		}
	}
	if !s.meta.Directories["test"].Deleted || !s.meta.Directories["test/inner"].Deleted {
		t.Fatal("directory tombstones missing")
	}

	w = call(s.recycle, "POST", "/api/recycle", `{"path":"test/inner/b.txt"}`)
	if w.Code != 200 {
		t.Fatalf("restore failed: %d %s", w.Code, w.Body.String())
	}
	content, err := os.ReadFile(filepath.Join(data, "test", "inner", "b.txt"))
	if err != nil || string(content) != "two" {
		t.Fatalf("restored content wrong: %v %q", err, content)
	}
	if s.meta.Directories["test"].Deleted || s.meta.Directories["test/inner"].Deleted {
		t.Fatal("ancestors still tombstoned after restore")
	}
}

func TestFolderDeleteKeepsTreeWhenArchiveFails(t *testing.T) {
	s, data, state := testServer(t)
	call(s.v1Folder, "POST", "/api/v1/folders", `{"path":"keep"}`)
	request(s, "PUT", "/api/v1/files/keep/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	if err := os.RemoveAll(filepath.Join(state, "versions")); err != nil {
		t.Fatal(err)
	}
	version := s.meta.Directories["keep"].Version
	w := httptest.NewRecorder()
	r := httptest.NewRequest("DELETE", "/api/v1/folders?path=keep", nil)
	r.Header.Set("If-Match", `"`+version+`"`)
	s.v1Folder(w, r)
	if w.Code != http.StatusInternalServerError {
		t.Fatalf("expected failure, got %d %s", w.Code, w.Body.String())
	}
	if _, err := os.Stat(filepath.Join(data, "keep", "a.txt")); err != nil {
		t.Fatalf("file lost after failed delete: %v", err)
	}
	if s.meta.Directories["keep"].Deleted || s.meta.Files["keep/a.txt"].Deleted {
		t.Fatal("state mutated despite failure")
	}
}

func TestTrashListsFolderNotItsContents(t *testing.T) {
	s, data, _ := testServer(t)
	call(s.v1Folder, "POST", "/api/v1/folders", `{"path":"test"}`)
	call(s.v1Folder, "POST", "/api/v1/folders", `{"path":"test/inner"}`)
	request(s, "PUT", "/api/v1/files/test/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/test/inner/b.txt", strings.NewReader("two"), map[string]string{"If-None-Match": "*"})
	w := request(s, "PUT", "/api/v1/files/loose.txt", strings.NewReader("three"), map[string]string{"If-None-Match": "*"})
	request(s, "DELETE", "/api/v1/files/loose.txt", nil, map[string]string{"If-Match": w.Header().Get("ETag")})

	version := s.meta.Directories["test"].Version
	w = httptest.NewRecorder()
	r := httptest.NewRequest("DELETE", "/api/v1/folders?path=test", nil)
	r.Header.Set("If-Match", `"`+version+`"`)
	s.v1Folder(w, r)
	if w.Code != 200 {
		t.Fatalf("folder delete failed: %d %s", w.Code, w.Body.String())
	}

	w = call(s.recycle, "GET", "/api/recycle", "")
	var out struct {
		Files []recycleEntry `json:"files"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &out); err != nil {
		t.Fatal(err)
	}
	if len(out.Files) != 2 {
		t.Fatalf("expected folder + loose file only, got %#v", out.Files)
	}
	if !out.Files[0].IsDirectory || out.Files[0].Path != "test" {
		t.Fatalf("folder must be listed first: %#v", out.Files)
	}
	if out.Files[1].Path != "loose.txt" || out.Files[1].IsDirectory {
		t.Fatalf("explicit file missing: %#v", out.Files)
	}

	w = call(s.recycle, "POST", "/api/recycle", `{"path":"test"}`)
	if w.Code != 200 || !strings.Contains(w.Body.String(), `"is_directory":true`) {
		t.Fatalf("folder restore failed: %d %s", w.Code, w.Body.String())
	}
	for path, want := range map[string]string{"test/a.txt": "one", "test/inner/b.txt": "two"} {
		content, err := os.ReadFile(filepath.Join(data, filepath.FromSlash(path)))
		if err != nil || string(content) != want {
			t.Fatalf("%s not restored: %v %q", path, err, content)
		}
	}
	if s.meta.Directories["test"].Deleted || s.meta.Directories["test/inner"].Deleted {
		t.Fatal("directories still tombstoned after restore")
	}
	w = call(s.recycle, "GET", "/api/recycle", "")
	if strings.Contains(w.Body.String(), `"test"`) {
		t.Fatalf("restored folder still in trash: %s", w.Body.String())
	}
}

func TestTrashPurgeFolderDropsSubtreeArchives(t *testing.T) {
	s, _, state := testServer(t)
	call(s.v1Folder, "POST", "/api/v1/folders", `{"path":"test"}`)
	request(s, "PUT", "/api/v1/files/test/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Directories["test"].Version
	w := httptest.NewRecorder()
	r := httptest.NewRequest("DELETE", "/api/v1/folders?path=test", nil)
	r.Header.Set("If-Match", `"`+version+`"`)
	s.v1Folder(w, r)

	w = call(s.recycle, "DELETE", "/api/recycle?path=test", "")
	if w.Code != 200 {
		t.Fatalf("purge failed: %d %s", w.Code, w.Body.String())
	}
	if len(s.meta.Versions["test/a.txt"]) != 0 || s.meta.Files["test/a.txt"].Recycled {
		t.Fatalf("subtree archives kept: %#v", s.meta)
	}
	if s.meta.Directories["test"].Recycled {
		t.Fatal("folder still recycled after purge")
	}
	entries, err := os.ReadDir(filepath.Join(state, "versions"))
	if err != nil || len(entries) != 0 {
		t.Fatalf("version blobs left behind: %v %d", err, len(entries))
	}
	w = call(s.recycle, "GET", "/api/recycle", "")
	if !strings.Contains(w.Body.String(), `"files":[]`) {
		t.Fatalf("trash not empty: %s", w.Body.String())
	}
}

// An emptied trash must stay empty. Startup migration used to read the tombstone a purge leaves
// behind ("deleted, not recycled") as an entry from before the recycle model existed, and put it
// back in the bin on every boot.
func TestTrashPurgeSurvivesRestart(t *testing.T) {
	s, data, state := testServer(t)
	call(s.v1Folder, "POST", "/api/v1/folders", `{"path":"test"}`)
	request(s, "PUT", "/api/v1/files/test/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	w := request(s, "PUT", "/api/v1/files/loose.txt", strings.NewReader("two"), map[string]string{"If-None-Match": "*"})

	version := s.meta.Directories["test"].Version
	r := httptest.NewRequest("DELETE", "/api/v1/folders?path=test", nil)
	r.Header.Set("If-Match", `"`+version+`"`)
	rec := httptest.NewRecorder()
	s.v1Folder(rec, r)
	if rec.Code != 200 {
		t.Fatalf("folder delete failed: %d %s", rec.Code, rec.Body.String())
	}
	request(s, "DELETE", "/api/v1/files/loose.txt", nil, map[string]string{"If-Match": w.Header().Get("ETag")})

	for _, path := range []string{"test", "loose.txt"} {
		w = call(s.recycle, "DELETE", "/api/recycle?path="+path, "")
		if w.Code != 200 {
			t.Fatalf("purge %s failed: %d %s", path, w.Code, w.Body.String())
		}
	}

	for i := 0; i < 2; i++ {
		s, err := newServerWithState(data, state)
		if err != nil {
			t.Fatal(err)
		}
		w = call(s.recycle, "GET", "/api/recycle", "")
		if !strings.Contains(w.Body.String(), `"files":[]`) {
			t.Fatalf("restart %d resurrected trash: %s", i+1, w.Body.String())
		}
	}
}

// A recycled root left without archived content cannot be restored, so startup must drop it from
// the bin instead of listing it forever.
func TestTrashDropsRootsWithoutArchives(t *testing.T) {
	t.Setenv("NODRIVE_PASSWORD", "test-password")
	data, state := t.TempDir(), t.TempDir()
	if err := os.MkdirAll(filepath.Join(data, "gone"), 0700); err != nil {
		t.Fatal(err)
	}
	now := time.Now().UTC()
	raw, err := json.Marshal(metadata{
		Files: map[string]fileState{
			"gone/a.txt": {Version: "3", Deleted: true, Recycled: true, ModifiedAt: now},
			"b.txt":      {Version: "4", Deleted: true, Recycled: true, Explicit: true, ModifiedAt: now},
		},
		Directories: map[string]directoryState{
			"gone": {Version: "2", Deleted: true, Recycled: true, Explicit: true, ModifiedAt: now},
		},
		Versions: map[string][]versionEntry{},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, "state.json"), raw, 0600); err != nil {
		t.Fatal(err)
	}

	s, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	if dir := s.meta.Directories["gone"]; dir.Recycled || dir.Explicit || !dir.Deleted {
		t.Fatalf("restorable-looking tombstone kept in bin: %#v", dir)
	}
	if st := s.meta.Files["b.txt"]; st.Recycled || st.Explicit || !st.Deleted {
		t.Fatalf("archive-less file kept in bin: %#v", st)
	}
	if w := call(s.recycle, "GET", "/api/recycle", ""); !strings.Contains(w.Body.String(), `"files":[]`) {
		t.Fatalf("trash not empty after migration: %s", w.Body.String())
	}
}

func TestLegacyFolderWithoutDirectoryEntryGetsVersion(t *testing.T) {
	t.Setenv("NODRIVE_PASSWORD", "test-password")
	data, state := t.TempDir(), t.TempDir()
	if err := os.MkdirAll(filepath.Join(data, "Legacy Folder", "nested"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(data, "Legacy Folder", "nested", "a.txt"), []byte("x"), 0600); err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(metadata{
		Files: map[string]fileState{
			"Legacy Folder/nested/a.txt": {Version: "5", Hash: "h", Size: 1, ModifiedAt: time.Now().UTC()},
		},
		Directories: map[string]directoryState{},
		NextID:      5,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, "state.json"), raw, 0600); err != nil {
		t.Fatal(err)
	}

	s, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{"Legacy Folder", "Legacy Folder/nested"} {
		dir, ok := s.meta.Directories[path]
		if !ok || dir.Version == "" || dir.Deleted {
			t.Fatalf("directory %q not registered with a live version: %+v", path, dir)
		}
	}

	w := httptest.NewRecorder()
	s.list(w, httptest.NewRequest("GET", "/api/files/list", nil))
	if w.Code != 200 {
		t.Fatalf("list status %d", w.Code)
	}
	var listing struct {
		Files []struct {
			Path        string `json:"path"`
			IsDirectory bool   `json:"is_directory"`
			Version     string `json:"version"`
		} `json:"files"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &listing); err != nil {
		t.Fatal(err)
	}
	found := false
	for _, f := range listing.Files {
		if f.Path == "Legacy Folder" {
			found = true
			if !f.IsDirectory || f.Version == "" {
				t.Fatalf("listing entry lacks a usable version: %+v", f)
			}
		}
	}
	if !found {
		t.Fatal("legacy folder missing from listing")
	}
	// A file that exists only in state must still be listed: deleting it from disk can fail after
	// the tombstone is saved, and hiding it then would make the dashboard and Files disagree.
	s.meta.Files["orphan.txt"] = fileState{Version: "900", Size: 12, ModifiedAt: time.Now().UTC()}
	w = httptest.NewRecorder()
	s.list(w, httptest.NewRequest("GET", "/api/files/list", nil))
	if err := json.Unmarshal(w.Body.Bytes(), &listing); err != nil {
		t.Fatal(err)
	}
	found = false
	for _, f := range listing.Files {
		if f.Path == "orphan.txt" {
			found = true
		}
	}
	if !found {
		t.Fatal("file kept in state is missing from the listing")
	}
}

func TestUploadRegistersParentDirectories(t *testing.T) {
	s, _, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/fresh/deep/file.txt", strings.NewReader("payload"), map[string]string{"If-None-Match": "*"})
	if w.Code != 200 {
		t.Fatalf("upload status %d: %s", w.Code, w.Body.String())
	}
	for _, path := range []string{"fresh", "fresh/deep"} {
		dir, ok := s.meta.Directories[path]
		if !ok || dir.Version == "" || dir.Deleted {
			t.Fatalf("parent %q not registered after upload: %+v", path, dir)
		}
	}
}

func TestTrashMigrationMarksLegacyEntriesExplicit(t *testing.T) {
	_, data, state := testServer(t)
	legacy := metadata{
		Secret: "test-secret",
		NextID: 10,
		Files: map[string]fileState{
			"old/a.txt":    {Version: "2", Deleted: true, Recycled: true},
			"old/in/b.txt": {Version: "3", Deleted: true, Recycled: true},
			"loose.txt":    {Version: "4", Deleted: true, Recycled: true},
			"live.txt":     {Version: "5"},
		},
		Directories: map[string]directoryState{
			"old":    {Version: "6", Deleted: true},
			"old/in": {Version: "7", Deleted: true},
			"kept":   {Version: "8"},
		},
	}
	body, err := json.Marshal(legacy)
	if err != nil {
		t.Fatal(err)
	}
	if err = os.WriteFile(filepath.Join(state, "state.json"), body, 0600); err != nil {
		t.Fatal(err)
	}
	s, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	if dir := s.meta.Directories["old"]; !dir.Recycled || !dir.Explicit {
		t.Fatalf("root folder not explicit: %#v", dir)
	}
	if dir := s.meta.Directories["old/in"]; !dir.Recycled || dir.Explicit {
		t.Fatalf("nested folder must stay implicit: %#v", dir)
	}
	if dir := s.meta.Directories["kept"]; dir.Recycled || dir.Explicit {
		t.Fatalf("live folder touched: %#v", dir)
	}
	if st := s.meta.Files["old/a.txt"]; st.Explicit {
		t.Fatalf("file under recycled folder must stay implicit: %#v", st)
	}
	if st := s.meta.Files["loose.txt"]; !st.Explicit {
		t.Fatalf("standalone recycled file must become explicit: %#v", st)
	}
	// live.txt has no bytes on disk and none in history, so the metadata repair drops it; a row
	// claiming a file nobody can download is the mismatch this test previously enshrined.
	if st := s.meta.Files["live.txt"]; !st.Deleted || st.Explicit {
		t.Fatalf("orphan file NOT tombstoned: %#v", st)
	}
	w := call(s.recycle, "GET", "/api/recycle", "")
	var out struct {
		Files []recycleEntry `json:"files"`
	}
	if err = json.Unmarshal(w.Body.Bytes(), &out); err != nil {
		t.Fatal(err)
	}
	if len(out.Files) != 2 {
		t.Fatalf("expected folder + loose file, got %#v", out.Files)
	}
}

func TestSearchStatsAndBatchDelete(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/docs/Alpha.txt", strings.NewReader("123"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/beta.txt", strings.NewReader("12"), map[string]string{"If-None-Match": "*"})
	w := call(s.search, "GET", "/api/files/search?q=alpha", "")
	if w.Code != 200 || !strings.Contains(w.Body.String(), "Alpha.txt") || strings.Contains(w.Body.String(), "beta.txt") {
		t.Fatalf("search failed: %d %s", w.Code, w.Body.String())
	}
	w = call(s.storageStats, "GET", "/api/storage/stats", "")
	if w.Code != 200 || !strings.Contains(w.Body.String(), `"live_bytes":5`) {
		t.Fatalf("stats failed: %d %s", w.Code, w.Body.String())
	}
	w = call(s.batchDelete, "POST", "/api/files/batch-delete", `{"paths":["docs/Alpha.txt","beta.txt"]}`)
	if w.Code != 200 || !s.meta.Files["docs/Alpha.txt"].Deleted || !s.meta.Files["beta.txt"].Deleted {
		t.Fatalf("batch delete failed: %d %s", w.Code, w.Body.String())
	}
}

func TestStorageStatsBreakDownByTopLevelFolder(t *testing.T) {
	s, _, _ := testServer(t)
	for path, body := range map[string]string{
		"docs/a.txt":     "aaa",
		"docs/sub/b.txt": "bb",
		"photos/c.txt":   "c",
		"root.txt":       "dddd",
	} {
		w := request(s, "PUT", "/api/v1/files/"+path, strings.NewReader(body), map[string]string{"If-None-Match": "*"})
		if w.Code != 200 {
			t.Fatalf("put %s: %d %s", path, w.Code, w.Body.String())
		}
	}
	w := call(s.storageStats, "GET", "/api/storage/stats", "")
	if w.Code != 200 {
		t.Fatalf("stats: %d %s", w.Code, w.Body.String())
	}
	var out struct {
		Folders []struct {
			Path  string `json:"path"`
			Bytes int64  `json:"bytes"`
			Files int    `json:"files"`
		} `json:"folders"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &out); err != nil {
		t.Fatal(err)
	}
	got := map[string][2]int64{}
	for _, f := range out.Folders {
		got[f.Path] = [2]int64{f.Bytes, int64(f.Files)}
	}
	// A nested file counts toward its top-level folder, and a file at the root is its own bucket
	// with an empty path, so the numbers add up to the live total without double counting.
	for path, want := range map[string][2]int64{
		"docs":   {5, 2},
		"photos": {1, 1},
		"":       {4, 1},
	} {
		if got[path] != want {
			t.Fatalf("folder %q = %v, want %v (all: %v)", path, got[path], want, got)
		}
	}
	// Largest first, so the dashboard can show the top entries without sorting itself.
	if len(out.Folders) > 1 && out.Folders[0].Path != "docs" {
		t.Fatalf("folders not sorted by size: %v", out.Folders)
	}
}

func TestSearchIncludesDirectories(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/projects/Alpha.txt", strings.NewReader("1"), map[string]string{"If-None-Match": "*"})
	w := call(s.search, "GET", "/api/files/search?q=proj", "")
	if w.Code != 200 {
		t.Fatalf("search failed: %d %s", w.Code, w.Body.String())
	}
	var out struct {
		Files []struct {
			Path        string `json:"path"`
			Name        string `json:"name"`
			IsDirectory bool   `json:"is_directory"`
			Version     string `json:"version"`
		} `json:"files"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &out); err != nil {
		t.Fatalf("search body: %v %s", err, w.Body.String())
	}
	var dir *struct {
		Path        string `json:"path"`
		Name        string `json:"name"`
		IsDirectory bool   `json:"is_directory"`
		Version     string `json:"version"`
	}
	for i := range out.Files {
		if out.Files[i].Path == "projects" {
			dir = &out.Files[i]
		}
	}
	if dir == nil || !dir.IsDirectory || dir.Version == "" || dir.Name != "projects" {
		t.Fatalf("search did not return the folder: %s", w.Body.String())
	}
}

func TestBatchDeleteRollsBackOnStateFailure(t *testing.T) {
	s, data, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/b.txt", strings.NewReader("two"), map[string]string{"If-None-Match": "*"})
	before, _ := json.Marshal(s.meta)
	s.metaPath = filepath.Join(t.TempDir(), "missing", "state.json")
	w := call(s.batchDelete, "POST", "/api/files/batch-delete", `{"paths":["a.txt","b.txt"]}`)
	if w.Code != http.StatusInternalServerError {
		t.Fatalf("got %d: %s", w.Code, w.Body.String())
	}
	a, errA := os.ReadFile(filepath.Join(data, "a.txt"))
	b, errB := os.ReadFile(filepath.Join(data, "b.txt"))
	after, _ := json.Marshal(s.meta)
	if errA != nil || errB != nil || string(a) != "one" || string(b) != "two" {
		t.Fatalf("files not rolled back: %q %v, %q %v", a, errA, b, errB)
	}
	if !bytes.Equal(before, after) {
		t.Fatalf("state not rolled back\nbefore: %s\nafter: %s", before, after)
	}
}

func TestBatchDeleteValidatesAllPathsBeforeMutation(t *testing.T) {
	s, data, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	before := s.meta.Files["a.txt"]
	w := call(s.batchDelete, "POST", "/api/files/batch-delete", `{"paths":["a.txt","missing.txt"]}`)
	if w.Code != http.StatusNotFound {
		t.Fatalf("got %d: %s", w.Code, w.Body.String())
	}
	content, err := os.ReadFile(filepath.Join(data, "a.txt"))
	if err != nil || string(content) != "one" || s.meta.Files["a.txt"] != before || len(s.meta.Versions["a.txt"]) != 0 {
		t.Fatalf("validation failure mutated state: %q %v %#v", content, err, s.meta)
	}
}

func TestResumableUpload(t *testing.T) {
	s, data, _ := testServer(t)
	w := call(s.resumableUpload, "POST", "/api/v1/uploads", `{"path":"docs/a.txt","size":6}`)
	if w.Code != http.StatusCreated {
		t.Fatalf("create: %d %s", w.Code, w.Body.String())
	}
	var created struct {
		ID string `json:"id"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &created); err != nil || created.ID == "" {
		t.Fatal("invalid session", err, w.Body.String())
	}
	chunk := func(body, contentRange string, headers map[string]string) *httptest.ResponseRecorder {
		r := httptest.NewRequest("PUT", "/api/v1/uploads/"+created.ID, strings.NewReader(body))
		r.Header.Set("Content-Range", contentRange)
		for key, value := range headers {
			r.Header.Set(key, value)
		}
		out := httptest.NewRecorder()
		s.resumableUpload(out, r)
		return out
	}
	w = chunk("abc", "bytes 0-2/6", nil)
	if w.Code != http.StatusOK || !strings.Contains(w.Body.String(), `"offset":3`) {
		t.Fatalf("first chunk: %d %s", w.Code, w.Body.String())
	}
	w = call(s.resumableUpload, "GET", "/api/v1/uploads/"+created.ID, "")
	if w.Code != http.StatusOK || !strings.Contains(w.Body.String(), `"offset":3`) {
		t.Fatalf("status: %d %s", w.Code, w.Body.String())
	}
	w = chunk("def", "bytes 3-5/6", map[string]string{"If-None-Match": "*"})
	content, err := os.ReadFile(filepath.Join(data, "docs", "a.txt"))
	if w.Code != http.StatusOK || err != nil || string(content) != "abcdef" || w.Header().Get("ETag") == "" {
		t.Fatalf("commit: %d %s %q %v", w.Code, w.Body.String(), content, err)
	}
	w = call(s.resumableUpload, "GET", "/api/v1/uploads/"+created.ID, "")
	if w.Code != http.StatusNotFound {
		t.Fatalf("completed session was not cleaned up: %d", w.Code)
	}
}

func TestResumableUploadRequiresCommitPrecondition(t *testing.T) {
	s, data, _ := testServer(t)
	w := call(s.resumableUpload, "POST", "/api/v1/uploads", `{"path":"a.txt","size":6}`)
	var created struct {
		ID string `json:"id"`
	}
	_ = json.Unmarshal(w.Body.Bytes(), &created)
	put := func(body, contentRange string, headers map[string]string) *httptest.ResponseRecorder {
		r := httptest.NewRequest("PUT", "/api/v1/uploads/"+created.ID, strings.NewReader(body))
		r.Header.Set("Content-Range", contentRange)
		for key, value := range headers {
			r.Header.Set(key, value)
		}
		out := httptest.NewRecorder()
		s.resumableUpload(out, r)
		return out
	}
	if w = put("abc", "bytes 0-2/6", nil); w.Code != http.StatusOK {
		t.Fatalf("first chunk: %d %s", w.Code, w.Body.String())
	}
	if w = put("def", "bytes 3-5/6", nil); w.Code != http.StatusPreconditionRequired {
		t.Fatalf("got %d: %s", w.Code, w.Body.String())
	}
	if _, err := os.Stat(filepath.Join(data, "a.txt")); !os.IsNotExist(err) {
		t.Fatal("upload committed without precondition")
	}
	if w = put("def", "bytes 3-5/6", map[string]string{"If-None-Match": "*"}); w.Code != http.StatusOK {
		t.Fatalf("retry: %d %s", w.Code, w.Body.String())
	}
}

func TestPutReusesExistingSpellingOfPath(t *testing.T) {
	s, data, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/Other.zip", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	if w.Code != 200 {
		t.Fatal(w.Code, w.Body.String())
	}
	version := w.Header().Get("ETag")
	w = request(s, "PUT", "/api/v1/files/other.zip", strings.NewReader("two"), map[string]string{"If-Match": version})
	if w.Code != 200 || !strings.Contains(w.Body.String(), `"path":"Other.zip"`) {
		t.Fatalf("put did not reuse the stored spelling: %d %s", w.Code, w.Body.String())
	}
	if _, ok := s.meta.Files["other.zip"]; ok {
		t.Fatal("a second spelling was created")
	}
	if entries, err := os.ReadDir(data); err != nil || len(entries) != 1 || entries[0].Name() != "Other.zip" {
		t.Fatalf("unexpected data directory: %v %v", entries, err)
	}
}

func TestDeleteAcceptsAnyCaseOfStoredPath(t *testing.T) {
	s, _, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/Other.zip", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	version := w.Header().Get("ETag")
	w = request(s, "DELETE", "/api/v1/files/other.zip", nil, map[string]string{"If-Match": version})
	if w.Code != 200 || !s.meta.Files["Other.zip"].Deleted {
		t.Fatalf("case-insensitive delete failed: %d %s", w.Code, w.Body.String())
	}
}

func TestCaseOnlyRenameMovesFileAndState(t *testing.T) {
	s, data, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/other.zip", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Files["other.zip"].Version
	w = call(s.v1Rename, "POST", "/api/v1/rename", `{"from":"other.zip","to":"Other.zip","version":"`+version+`"}`)
	if w.Code != 200 {
		t.Fatalf("case rename failed: %d %s", w.Code, w.Body.String())
	}
	if _, ok := s.meta.Files["other.zip"]; ok {
		t.Fatal("old spelling still present")
	}
	st, ok := s.meta.Files["Other.zip"]
	if !ok || st.Deleted || st.Version == version {
		t.Fatalf("renamed state is wrong: %#v", st)
	}
	if entries, err := os.ReadDir(data); err != nil || len(entries) != 1 || entries[0].Name() != "Other.zip" {
		t.Fatalf("unexpected data directory: %v %v", entries, err)
	}
	changes := s.meta.Changes[len(s.meta.Changes)-1]
	if changes.Action != "rename" || changes.From != "other.zip" || changes.Path != "Other.zip" {
		t.Fatalf("rename change is wrong: %#v", changes)
	}
}

func TestCaseOnlyFolderRenameMovesSubtree(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/box/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Directories["box"].Version
	w := call(s.v1Rename, "POST", "/api/v1/rename", `{"from":"box","to":"Box","version":"`+version+`"}`)
	if w.Code != 200 {
		t.Fatalf("folder case rename failed: %d %s", w.Code, w.Body.String())
	}
	if _, ok := s.meta.Directories["box"]; ok {
		t.Fatal("old folder spelling still present")
	}
	if _, ok := s.meta.Files["Box/a.txt"]; !ok {
		t.Fatalf("child not re-keyed: %v", s.meta.Files)
	}
	if _, ok := s.meta.Files["box/a.txt"]; ok {
		t.Fatal("old child key still present")
	}
}

func TestRenameRejectsDestinationHeldUnderAnotherCase(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/Taken.txt", strings.NewReader("two"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Files["a.txt"].Version
	w := call(s.v1Rename, "POST", "/api/v1/rename", `{"from":"a.txt","to":"taken.txt","version":"`+version+`"}`)
	if w.Code != http.StatusPreconditionFailed {
		t.Fatalf("case collision was accepted: %d %s", w.Code, w.Body.String())
	}
	if _, ok := s.meta.Files["a.txt"]; !ok {
		t.Fatal("source was moved despite the collision")
	}
}

func TestRenameKeepsStoredSpellingOfParentDirectories(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/Box/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Files["Box/a.txt"].Version
	w := call(s.v1Rename, "POST", "/api/v1/rename", `{"from":"box/a.txt","to":"box/b.txt","version":"`+version+`"}`)
	if w.Code != 200 {
		t.Fatalf("rename failed: %d %s", w.Code, w.Body.String())
	}
	if _, ok := s.meta.Files["Box/b.txt"]; !ok {
		t.Fatalf("destination did not reuse the stored parent spelling: %v", s.meta.Files)
	}
}

func TestFileMoveIsOneRenameChange(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Files["a.txt"].Version
	before := len(s.meta.Changes)
	w := call(s.v1Rename, "POST", "/api/v1/rename", `{"from":"a.txt","to":"Folder/a.txt","version":"`+version+`"}`)
	if w.Code != 200 {
		t.Fatalf("move failed: %d %s", w.Code, w.Body.String())
	}
	if st := s.meta.Files["Folder/a.txt"]; st.Version != version {
		t.Fatalf("the move rewrote the file version: %#v", st)
	}
	// The source keeps only a tombstone. It must not publish a delete row: another device applying
	// that row first would remove its copy, and the move row would then have nothing to move.
	for _, c := range s.meta.Changes[before:] {
		if c.Path == "a.txt" {
			t.Fatalf("the move published a change for its own source: %#v", c)
		}
	}
	// The move must echo the file's own version, the one the manifest reports. Handing back the move
	// id made the client store a version the server never lists, so its next delete was a 412.
	var moved map[string]any
	json.Unmarshal(w.Body.Bytes(), &moved)
	if moved["version"] != version {
		t.Fatalf("move returned %v instead of the file version %s", moved["version"], version)
	}
	// A delete using exactly what the move returned must succeed, not just match on paper.
	w = request(s, "DELETE", "/api/v1/files/Folder/a.txt", nil, map[string]string{"If-Match": `"` + version + `"`})
	if w.Code != 200 {
		t.Fatalf("delete after a move failed: %d %s", w.Code, w.Body.String())
	}
	var sawRename bool
	for _, c := range s.meta.Changes[before:] {
		if c.Action == "upload" {
			t.Fatalf("move was reported as an upload: %#v", s.meta.Changes[before:])
		}
		if c.Action == "rename" && c.From == "a.txt" && c.Path == "Folder/a.txt" {
			sawRename = true
		}
	}
	if !sawRename {
		t.Fatalf("move produced no rename change: %#v", s.meta.Changes[before:])
	}
}

func TestStartupDropsTombstoneThatOnlyDiffersInCase(t *testing.T) {
	s, data, state := testServer(t)
	request(s, "PUT", "/api/v1/files/Test/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	s.mu.Lock()
	// State written before path canonicalization could hold both spellings as tombstones.
	s.meta.Directories["test"] = directoryState{Version: "9000", Deleted: true}
	s.meta.Files["test/a.txt"] = fileState{Version: "9001", Deleted: true}
	err := s.saveMetaUnlocked()
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	s2, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	if _, ok := s2.meta.Directories["test"]; ok {
		t.Fatalf("stale directory tombstone survived: %v", s2.meta.Directories)
	}
	if _, ok := s2.meta.Files["test/a.txt"]; ok {
		t.Fatalf("stale file tombstone survived: %v", s2.meta.Files)
	}
	if _, ok := s2.meta.Directories["Test"]; !ok {
		t.Fatal("live directory was dropped")
	}
	if st, ok := s2.meta.Files["Test/a.txt"]; !ok || st.Deleted {
		t.Fatalf("live file was dropped: %#v", st)
	}
}

func TestStartupMergesLiveCaseDuplicateDirectories(t *testing.T) {
	s, data, state := testServer(t)
	request(s, "PUT", "/api/v1/files/Test/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	s.mu.Lock()
	// Legacy state could track one physical directory under two spellings, each with its own child.
	s.meta.Directories["test"] = directoryState{Version: "9000"}
	s.meta.Files["test/b.txt"] = fileState{Version: "9001", Hash: "deadbeef", Size: 3}
	if err := os.WriteFile(filepath.Join(data, "Test", "b.txt"), []byte("two"), 0600); err != nil {
		s.mu.Unlock()
		t.Fatal(err)
	}
	err := s.saveMetaUnlocked()
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	s2, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	if _, ok := s2.meta.Directories["test"]; ok {
		t.Fatalf("duplicate directory spelling survived: %v", s2.meta.Directories)
	}
	if _, ok := s2.meta.Directories["Test"]; !ok {
		t.Fatal("surviving directory was dropped")
	}
	if _, ok := s2.meta.Files["test/b.txt"]; ok {
		t.Fatal("child kept the redundant parent spelling")
	}
	if _, ok := s2.meta.Files["Test/b.txt"]; !ok {
		t.Fatalf("child was not moved to the surviving spelling: %v", s2.meta.Files)
	}
	if _, ok := s2.meta.Files["Test/a.txt"]; !ok {
		t.Fatal("existing child was lost")
	}
	// No tracked content may disappear during a merge.
	for _, name := range []string{"a.txt", "b.txt"} {
		if _, err := os.Stat(filepath.Join(data, "Test", name)); err != nil {
			t.Fatalf("%s missing on disk: %v", name, err)
		}
	}
}

func TestStartupDropsIdenticalCaseDuplicateFile(t *testing.T) {
	s, data, state := testServer(t)
	w := request(s, "PUT", "/api/v1/files/Note.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	if w.Code != 200 {
		t.Fatal(w.Code, w.Body.String())
	}
	s.mu.Lock()
	kept := s.meta.Files["Note.txt"]
	s.meta.Files["note.txt"] = fileState{Version: "9002", Hash: kept.Hash, Size: kept.Size}
	err := s.saveMetaUnlocked()
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	s2, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	if len(s2.meta.Files) != 1 {
		t.Fatalf("expected one entry, got %v", s2.meta.Files)
	}
	if _, ok := s2.meta.Files["Note.txt"]; !ok {
		t.Fatalf("wrong spelling survived: %v", s2.meta.Files)
	}
	body, err := os.ReadFile(filepath.Join(data, "Note.txt"))
	if err != nil || string(body) != "one" {
		t.Fatalf("content lost: %q %v", body, err)
	}
}

func TestStartupKeepsCaseDuplicatesWithDifferentContent(t *testing.T) {
	s, data, state := testServer(t)
	request(s, "PUT", "/api/v1/files/Note.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	s.mu.Lock()
	s.meta.Files["note.txt"] = fileState{Version: "9002", Hash: "0f0f0f", Size: 7}
	err := s.saveMetaUnlocked()
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	s2, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	if runtime.GOOS == "windows" {
		if _, ok := s2.meta.Files["Note.txt"]; !ok {
			t.Fatal("live entry was dropped")
		}
		if _, ok := s2.meta.Files["note.txt"]; ok {
			t.Fatalf("stale alias survived: %v", s2.meta.Files)
		}
		body, err := os.ReadFile(filepath.Join(data, "Note.txt"))
		if err != nil || string(body) != "one" {
			t.Fatalf("content lost: %q %v", body, err)
		}
		return
	}
	// The two spellings are distinct files on this volume and their content differs, so neither
	// may be discarded: both entries survive and the live bytes are untouched.
	for _, path := range []string{"Note.txt", "note.txt"} {
		if _, ok := s2.meta.Files[path]; !ok {
			t.Fatalf("%s was dropped: %v", path, s2.meta.Files)
		}
	}
	body, err := os.ReadFile(filepath.Join(data, "Note.txt"))
	if err != nil || string(body) != "one" {
		t.Fatalf("content lost: %q %v", body, err)
	}
	if got := s2.meta.Files["note.txt"].Hash; got != "0f0f0f" {
		t.Fatalf("conflicting alias was rewritten: %s", got)
	}
}

func TestStartupPrefersDiskSpellingWhenMergingTombstones(t *testing.T) {
	s, data, state := testServer(t)
	request(s, "PUT", "/api/v1/files/Report.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	s.mu.Lock()
	// A stale entry with a newer version must not win over the spelling actually on disk.
	kept := s.meta.Files["Report.txt"]
	s.meta.Files["report.txt"] = fileState{Version: "9500", Hash: kept.Hash, Size: kept.Size}
	err := s.saveMetaUnlocked()
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	s2, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	if _, ok := s2.meta.Files["Report.txt"]; !ok {
		t.Fatalf("disk spelling did not win: %v", s2.meta.Files)
	}
	if _, ok := s2.meta.Files["report.txt"]; ok {
		t.Fatalf("stale spelling survived: %v", s2.meta.Files)
	}
	entries, err := os.ReadDir(data)
	if err != nil || len(entries) != 1 || entries[0].Name() != "Report.txt" {
		t.Fatalf("unexpected data directory: %v %v", entries, err)
	}
}

func TestStartupMergesEveryCaseDuplicateKindAtOnce(t *testing.T) {
	s, data, state := testServer(t)
	request(s, "PUT", "/api/v1/files/Test/a.txt", strings.NewReader("alpha"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/Note.txt", strings.NewReader("same"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/Other.txt", strings.NewReader("conflict"), map[string]string{"If-None-Match": "*"})
	s.mu.Lock()
	note := s.meta.Files["Note.txt"]
	other := s.meta.Files["Other.txt"]
	s.meta.Directories["test"] = directoryState{Version: "9000"}
	s.meta.Files["test/b.txt"] = fileState{Version: "9001", Hash: "beef", Size: 5}
	s.meta.Files["note.txt"] = fileState{Version: "9002", Hash: note.Hash, Size: note.Size}
	// other.txt mirrors the real bytes on disk; the stale recorded hash is what startup must not trust.
	s.meta.Files["other.txt"] = fileState{Version: "9004", Hash: other.Hash + "-stale", Size: 4}
	if err := os.WriteFile(filepath.Join(data, "Test", "b.txt"), []byte("bravo"), 0600); err != nil {
		s.mu.Unlock()
		t.Fatal(err)
	}
	err := s.saveMetaUnlocked()
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	s2, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	for _, gone := range []string{"test/b.txt", "note.txt"} {
		if _, ok := s2.meta.Files[gone]; ok {
			t.Fatalf("%s survived: %v", gone, s2.meta.Files)
		}
	}
	for _, want := range []string{"Test/a.txt", "Test/b.txt", "Note.txt"} {
		if _, ok := s2.meta.Files[want]; !ok {
			t.Fatalf("%s missing: %v", want, s2.meta.Files)
		}
	}
	if _, ok := s2.meta.Directories["test"]; ok {
		t.Fatalf("duplicate directory survived: %v", s2.meta.Directories)
	}
	if _, ok := s2.meta.Directories["Test"]; !ok {
		t.Fatalf("surviving directory was dropped: %v", s2.meta.Directories)
	}
	for name, want := range map[string]string{"Test/a.txt": "alpha", "Test/b.txt": "bravo", "Note.txt": "same", "Other.txt": "conflict"} {
		body, err := os.ReadFile(filepath.Join(data, filepath.FromSlash(name)))
		if err != nil || string(body) != want {
			t.Fatalf("%s content: %q %v", name, body, err)
		}
	}
}

func TestSharePasswordExpiryLimitAndPersistence(t *testing.T) {
	s, data, state := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("secret"), map[string]string{"If-None-Match": "*"})
	w := call(s.shares, "POST", "/api/shares", `{"path":"a.txt","expires_in":60,"password":"pw","max_downloads":1}`)
	var sh share
	if err := json.Unmarshal(w.Body.Bytes(), &sh); err != nil || w.Code != 201 || len(sh.Token) < 40 {
		t.Fatalf("share creation failed: %d %s %v", w.Code, w.Body.String(), err)
	}
	if strings.Contains(w.Body.String(), "password") {
		t.Fatal("share response leaked password metadata")
	}
	w = call(s.shares, "GET", "/api/shares", "")
	if w.Code != 200 || !strings.Contains(w.Body.String(), sh.Token) || !strings.Contains(w.Body.String(), `"password_protected":true`) || strings.Contains(w.Body.String(), "password_hash") {
		t.Fatalf("share listing failed: %d %s", w.Code, w.Body.String())
	}
	s2, err := newServerWithState(data, state)
	if err != nil || s2.meta.Shares[sh.Token].Path != "a.txt" {
		t.Fatalf("share not persisted: %v", err)
	}
	w = call(s2.publicShare, "GET", "/api/public/share/"+sh.Token+"?password=bad", "")
	if w.Code != 404 {
		t.Fatalf("wrong password accepted: %d", w.Code)
	}
	w = call(s2.publicShare, "GET", "/api/public/share/"+sh.Token+"?password=pw", "")
	if w.Code != 200 || w.Body.String() != "secret" {
		t.Fatalf("share download failed: %d %q", w.Code, w.Body.String())
	}
	w = call(s2.publicShare, "GET", "/api/public/share/"+sh.Token+"?password=pw", "")
	if w.Code != 404 {
		t.Fatalf("download limit not enforced: %d", w.Code)
	}
	s2.mu.Lock()
	expired := s2.meta.Shares[sh.Token]
	expired.ExpiresAt = expired.ExpiresAt.Add(-120 * time.Second)
	expired.Downloads = 0
	s2.meta.Shares[sh.Token] = expired
	s2.mu.Unlock()
	w = call(s2.publicShare, "GET", "/api/public/share/"+sh.Token+"?password=pw", "")
	if w.Code != 404 {
		t.Fatalf("expired share accepted: %d", w.Code)
	}
}

func TestFolderRenamePublishesChildRows(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/box/sub/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	request(s, "PUT", "/api/v1/files/box/a.txt", strings.NewReader("two"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Directories["box"].Version
	s.mu.Lock()
	cursor := s.meta.NextID
	s.mu.Unlock()
	w := call(s.v1Rename, "POST", "/api/v1/rename", `{"from":"box","to":"crate","version":"`+version+`"}`)
	if w.Code != 200 {
		t.Fatalf("folder rename failed: %d %s", w.Code, w.Body.String())
	}

	var resp struct {
		Changes []change `json:"changes"`
	}
	feed := httptest.NewRecorder()
	s.changesV1(feed, httptest.NewRequest("GET", "/api/v1/changes?after="+strconv.FormatInt(cursor, 10), nil))
	if err := json.Unmarshal(feed.Body.Bytes(), &resp); err != nil {
		t.Fatal(err)
	}

	// A client that already had `box` only applies rows past its cursor, so the moved children must
	// be announced. Without these rows it keeps them under the old prefix forever while the server
	// reports the new one.
	seen := map[string]string{}
	for _, c := range resp.Changes {
		if c.Action == "rename" {
			seen[c.Path] = c.From
		}
	}
	for path, from := range map[string]string{
		"crate/a.txt":     "box/a.txt",
		"crate/sub":       "box/sub",
		"crate/sub/a.txt": "box/sub/a.txt",
	} {
		if seen[path] != from {
			t.Fatalf("missing rename row %q from %q: %v", path, from, seen)
		}
	}
	// The emptied source folder is announced last, after every child has moved out of it: a delete
	// row for a folder still holding children would let a second device empty it.
	var sourceDelete int
	for i, c := range resp.Changes {
		if c.Action == "delete" && c.Path == "box" {
			sourceDelete = i
		} else if c.Action == "delete" && strings.HasPrefix(c.Path, "box/") {
			t.Fatalf("a folder move must not publish a delete for %q", c.Path)
		}
	}
	if sourceDelete != len(resp.Changes)-1 {
		t.Fatalf("the source folder delete must come after its children: %#v", resp.Changes)
	}
	// The destination folder has exactly one mkdir row; a rename row onto itself would ask the
	// client to move a source that no longer exists.
	for _, c := range resp.Changes {
		if c.Action == "rename" && c.Path == "crate" {
			t.Fatal("destination folder must not appear as its own rename source")
		}
	}
	// Directories must arrive before the files inside them so each destination exists first.
	firstFile, lastDir := -1, -1
	for i, c := range resp.Changes {
		if c.Action != "rename" {
			continue
		}
		if c.IsDirectory {
			lastDir = i
		} else if firstFile < 0 {
			firstFile = i
		}
	}
	if lastDir > firstFile {
		t.Fatalf("file row precedes a directory row: dirs end at %d, files start at %d", lastDir, firstFile)
	}
}

func TestChangesReportTruncatedFeed(t *testing.T) {
	s, _, _ := testServer(t)
	for _, name := range []string{"a.txt", "b.txt", "c.txt"} {
		w := request(s, "PUT", "/api/v1/files/"+name, strings.NewReader("x"), map[string]string{"If-None-Match": "*"})
		if w.Code != 200 {
			t.Fatalf("setup upload failed: %d %s", w.Code, w.Body.String())
		}
	}
	// Drop the two oldest retained changes to emulate the capped log after a long absence.
	s.mu.Lock()
	trimmed := append([]change(nil), s.meta.Changes[2:]...)
	s.meta.Changes = trimmed
	oldest := trimmed[0].ID
	s.mu.Unlock()

	var resp struct {
		Changes      []change `json:"changes"`
		OldestChange string   `json:"oldest_change_id"`
		Truncated    bool     `json:"truncated"`
		ChangeID     string   `json:"change_id"`
	}
	w := httptest.NewRecorder()
	s.changesV1(w, httptest.NewRequest("GET", "/api/v1/changes?after=0", nil))
	if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
		t.Fatal(err)
	}
	// A cursor before the retained window must be told it missed changes; silently returning the
	// partial list would let the client advance past them.
	if !resp.Truncated || resp.OldestChange != oldest {
		t.Fatalf("gap not reported: truncated=%v oldest=%q want %q", resp.Truncated, resp.OldestChange, oldest)
	}
	if len(resp.Changes) != len(trimmed) {
		t.Fatalf("expected %d retained changes, got %d", len(trimmed), len(resp.Changes))
	}

	w = httptest.NewRecorder()
	s.changesV1(w, httptest.NewRequest("GET", "/api/v1/changes?after="+oldest, nil))
	if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
		t.Fatal(err)
	}
	if resp.Truncated {
		t.Fatal("a cursor inside the retained window must not be reported as truncated")
	}
	if len(resp.Changes) != len(trimmed)-1 {
		t.Fatalf("expected %d changes after the oldest, got %d", len(trimmed)-1, len(resp.Changes))
	}

	w = httptest.NewRecorder()
	s.changesV1(w, httptest.NewRequest("GET", "/api/v1/changes?after="+resp.ChangeID, nil))
	if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
		t.Fatal(err)
	}
	if resp.Truncated || len(resp.Changes) != 0 {
		t.Fatalf("up-to-date cursor must be quiet: truncated=%v changes=%d", resp.Truncated, len(resp.Changes))
	}
}

func TestEmptyChangeLogWithCursorIsTruncated(t *testing.T) {
	s, _, _ := testServer(t)
	s.mu.Lock()
	s.meta.NextID = 42
	s.meta.Changes = nil
	s.mu.Unlock()
	w := httptest.NewRecorder()
	s.changesV1(w, httptest.NewRequest("GET", "/api/v1/changes?after=7", nil))
	var resp struct {
		Truncated bool `json:"truncated"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
		t.Fatal(err)
	}
	if !resp.Truncated {
		t.Fatal("an emptied log must report the gap instead of an empty update")
	}
}

func TestCursorAheadOfServerIsTruncated(t *testing.T) {
	s, _, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	w := httptest.NewRecorder()
	// Restoring an older backup leaves the client holding a cursor this server never issued.
	s.changesV1(w, httptest.NewRequest("GET", "/api/v1/changes?after=999", nil))
	var resp struct {
		Truncated bool `json:"truncated"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
		t.Fatal(err)
	}
	if !resp.Truncated {
		t.Fatal("a cursor ahead of the server must force a rebuild")
	}
}

func TestVersionHistoryIsCapped(t *testing.T) {
	s, _, state := testServer(t)
	s.maxVersions = 2
	etag := ""
	for i, body := range []string{"one", "two", "three", "four"} {
		headers := map[string]string{"If-None-Match": "*"}
		if i > 0 {
			headers = map[string]string{"If-Match": etag}
		}
		w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader(body), headers)
		if w.Code != 200 {
			t.Fatalf("upload %d failed: %d %s", i, w.Code, w.Body.String())
		}
		etag = w.Header().Get("ETag")
	}
	s.mu.Lock()
	versions := append([]versionEntry(nil), s.meta.Versions["a.txt"]...)
	s.mu.Unlock()
	if len(versions) != 2 {
		t.Fatalf("expected history capped at 2, got %d", len(versions))
	}
	// The dropped entries must not leave their blobs behind, or the cap would not reclaim disk.
	entries, err := os.ReadDir(filepath.Join(state, "versions"))
	if err != nil {
		t.Fatal(err)
	}
	live := map[string]bool{}
	for _, v := range versions {
		live[v.Blob] = true
	}
	for _, entry := range entries {
		if !live[entry.Name()] {
			t.Fatalf("orphaned version blob %q still on disk", entry.Name())
		}
	}
}

func TestVersionHistoryCanBeUnlimited(t *testing.T) {
	t.Setenv("NODRIVE_PASSWORD", "test-password")
	t.Setenv("MAX_VERSIONS_PER_FILE", "0")
	data, state := t.TempDir(), t.TempDir()
	s, err := newServerWithState(data, state)
	if err != nil {
		t.Fatal(err)
	}
	etag := ""
	for i := 0; i < 4; i++ {
		headers := map[string]string{"If-None-Match": "*"}
		if i > 0 {
			headers = map[string]string{"If-Match": etag}
		}
		w := request(s, "PUT", "/api/v1/files/a.txt", strings.NewReader("v"), headers)
		if w.Code != 200 {
			t.Fatalf("upload %d failed: %d %s", i, w.Code, w.Body.String())
		}
		etag = w.Header().Get("ETag")
	}
	if len(s.meta.Versions["a.txt"]) != 3 {
		t.Fatalf("MAX_VERSIONS_PER_FILE=0 must keep every version, got %d", len(s.meta.Versions["a.txt"]))
	}
}

func TestIndexReferencesHashedAssets(t *testing.T) {
	s, _, _ := testServer(t)
	web := t.TempDir()
	if err := os.WriteFile(filepath.Join(web, "index.html"), []byte(`<link rel="stylesheet" href="/styles.css"><script src="/app.js"></script>`), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(web, "app.js"), []byte("console.log(1)"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(web, "styles.css"), []byte("body{}"), 0600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("WEB_DIR", web)
	w := httptest.NewRecorder()
	s.routes().ServeHTTP(w, httptest.NewRequest("GET", "/", nil))
	body := w.Body.String()
	// A CDN may keep an unhashed /app.js for hours. Changing the URL on deploy makes the stale
	// copy unreachable instead of pairing old JavaScript with a new page.
	if !strings.Contains(body, `/app.js?v=`) || !strings.Contains(body, `/styles.css?v=`) {
		t.Fatalf("asset versions missing: %s", body)
	}
	if strings.Contains(body, `href="/styles.css"`) || strings.Contains(body, `src="/app.js"`) {
		t.Fatalf("unversioned asset reference left in place: %s", body)
	}
}

func TestStaticAssetsAreRevalidated(t *testing.T) {
	s, _, _ := testServer(t)
	web := t.TempDir()
	if err := os.WriteFile(filepath.Join(web, "index.html"), []byte("<!doctype html>"), 0600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("WEB_DIR", web)
	mux := s.routes()
	w := httptest.NewRecorder()
	mux.ServeHTTP(w, httptest.NewRequest("GET", "/", nil))
	if w.Code != 200 {
		t.Fatalf("static file not served: %d %s", w.Code, w.Body.String())
	}
	// Without this, a CDN in front of the server can keep old JavaScript for hours after an
	// upgrade and pair it with a freshly deployed index.html.
	if got := w.Header().Get("Cache-Control"); got != "no-cache" {
		t.Fatalf("Cache-Control = %q, want no-cache", got)
	}
}

// A cached body is what makes an edit look synced while every download still returns old bytes.
func TestFileDownloadsAreRevalidated(t *testing.T) {
	s, _, _ := testServer(t)
	if w := request(s, "PUT", "/api/v1/files/report.txt", strings.NewReader("v2"), map[string]string{"If-None-Match": "*"}); w.Code != 200 {
		t.Fatalf("upload status %d: %s", w.Code, w.Body.String())
	}
	got := httptest.NewRecorder()
	s.download(got, httptest.NewRequest("GET", "/api/files/download?path=report.txt", nil))
	if cc := got.Header().Get("Cache-Control"); cc != "no-cache" {
		t.Fatalf("Cache-Control = %q, want no-cache", cc)
	}
	if got.Body.String() != "v2" {
		t.Fatalf("body = %q, want the current bytes", got.Body.String())
	}
}

func TestReconcileRestoresFileFromVersionBlob(t *testing.T) {
	s, data, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/report.txt", strings.NewReader("payload"), map[string]string{"If-None-Match": "*"})
	if w.Code != 200 {
		t.Fatalf("upload status %d: %s", w.Code, w.Body.String())
	}
	s.mu.Lock()
	s.archiveUnlocked("report.txt", filepath.Join(data, "report.txt"), s.meta.Files["report.txt"])
	s.mu.Unlock()
	if err := os.Remove(filepath.Join(data, "report.txt")); err != nil {
		t.Fatal(err)
	}
	s.mu.Lock()
	err := s.reconcileDiskUnlocked()
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	if st := s.meta.Files["report.txt"]; st.Deleted {
		t.Fatalf("file with content in history was not restored: %#v", st)
	}
	body, err := os.ReadFile(filepath.Join(data, "report.txt"))
	if err != nil || string(body) != "payload" {
		t.Fatalf("restored bytes %q: %v", body, err)
	}
}

func TestReconcileDropsFileWithNoContentAnywhere(t *testing.T) {
	s, data, _ := testServer(t)
	w := request(s, "PUT", "/api/v1/files/gone.txt", strings.NewReader("payload"), map[string]string{"If-None-Match": "*"})
	if w.Code != 200 {
		t.Fatalf("upload status %d: %s", w.Code, w.Body.String())
	}
	if err := os.Remove(filepath.Join(data, "gone.txt")); err != nil {
		t.Fatal(err)
	}
	s.mu.Lock()
	err := s.reconcileDiskUnlocked()
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	if st := s.meta.Files["gone.txt"]; !st.Deleted {
		t.Fatalf("file with no bytes anywhere is still listed as live: %#v", st)
	}
}

func TestMovingIntoAPreviouslyDeletedFolderIsAllowed(t *testing.T) {
	s, data, _ := testServer(t)
	// A deleted folder the client still lists as a destination: its name is free again.
	if err := os.MkdirAll(filepath.Join(data, "old"), 0700); err != nil {
		t.Fatal(err)
	}
	s.meta.Directories["old"] = directoryState{Version: "900", Deleted: true}
	request(s, "PUT", "/api/v1/files/new/b.txt", strings.NewReader("two"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Directories["new"].Version
	w := call(s.v1Rename, "POST", "/api/v1/rename", `{"from":"new","to":"old","version":"`+version+`"}`)
	if w.Code != 200 {
		t.Fatalf("move into a deleted folder was refused: %d %s", w.Code, w.Body.String())
	}
	s.mu.Lock()
	dir := s.meta.Directories["old"]
	s.mu.Unlock()
	if dir.Deleted {
		t.Fatalf("destination folder left deleted: %#v", dir)
	}
}

// A row whose bytes and blobs are both gone cannot be read, but it must still be deletable:
// refusing left the entry live forever (GET 404, DELETE 404, PUT 500) and no client could ever
// settle it. Nothing is lost by retiring it, since no content exists anywhere.
func TestDeletingARowWhoseBytesAreGoneRetiresIt(t *testing.T) {
	s, data, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/lost.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Files["lost.txt"].Version
	if err := os.Remove(filepath.Join(data, "lost.txt")); err != nil {
		t.Fatal(err)
	}
	s.mu.Lock()
	// No version history either, the state a file leaves behind when it vanished outside NoDrive.
	delete(s.meta.Versions, "lost.txt")
	s.mu.Unlock()
	w := request(s, "DELETE", "/api/v1/files/lost.txt", nil, map[string]string{"If-Match": `"` + version + `"`})
	if w.Code != 200 {
		t.Fatalf("delete of a vanished file failed: %d %s", w.Code, w.Body.String())
	}
	s.mu.Lock()
	st := s.meta.Files["lost.txt"]
	s.mu.Unlock()
	if !st.Deleted {
		t.Fatalf("vanished row is still live: %#v", st)
	}
}

// Uploading over a live row whose bytes vanished must work, not answer 500 forever. The content is
// genuinely gone, so there is nothing to archive and the new bytes win.
func TestUploadingOverARowWhoseBytesAreGoneSucceeds(t *testing.T) {
	s, data, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/ghost.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Files["ghost.txt"].Version
	if err := os.Remove(filepath.Join(data, "ghost.txt")); err != nil {
		t.Fatal(err)
	}
	s.mu.Lock()
	delete(s.meta.Versions, "ghost.txt")
	s.mu.Unlock()
	w := request(s, "PUT", "/api/v1/files/ghost.txt", strings.NewReader("two"), map[string]string{"If-Match": `"` + version + `"`})
	if w.Code != 200 {
		t.Fatalf("upload over a vanished file failed: %d %s", w.Code, w.Body.String())
	}
	body, err := os.ReadFile(filepath.Join(data, "ghost.txt"))
	if err != nil || string(body) != "two" {
		t.Fatalf("new bytes were not stored: %q %v", body, err)
	}
}

// A folder whose directory is already missing must still be deletable, both its own row and the
// child rows the state still carries. Returning 404 left a live folder nobody could remove.
func TestDeletingAFolderWhoseDirectoryIsGoneRetiresItsRows(t *testing.T) {
	s, data, _ := testServer(t)
	request(s, "PUT", "/api/v1/files/pack/a.txt", strings.NewReader("one"), map[string]string{"If-None-Match": "*"})
	version := s.meta.Directories["pack"].Version
	// Levels the walk cannot reach, plus a child row the disk no longer has.
	if err := os.MkdirAll(filepath.Join(data, "pack/deep"), 0700); err != nil {
		t.Fatal(err)
	}
	s.mu.Lock()
	s.meta.Directories["pack/deep"] = directoryState{Version: "901"}
	s.meta.Files["pack/gone.txt"] = fileState{Version: "902", Hash: "deadbeef", Size: 4}
	s.mu.Unlock()
	if err := os.RemoveAll(filepath.Join(data, "pack")); err != nil {
		t.Fatal(err)
	}
	w := httptest.NewRecorder()
	req := httptest.NewRequest("DELETE", "/api/v1/folders?path=pack", nil)
	req.Header.Set("If-Match", `"`+version+`"`)
	s.v1Folder(w, req)
	if w.Code != 200 {
		t.Fatalf("folder delete with a missing directory failed: %d %s", w.Code, w.Body.String())
	}
	s.mu.Lock()
	folder, file, deep := s.meta.Directories["pack"], s.meta.Files["pack/a.txt"], s.meta.Directories["pack/deep"]
	gone := s.meta.Files["pack/gone.txt"]
	s.mu.Unlock()
	if !folder.Deleted || !file.Deleted || !deep.Deleted || !gone.Deleted {
		t.Fatalf("rows under a deleted folder left live: %#v %#v %#v %#v", folder, file, deep, gone)
	}
}

func TestPruningTombstonesKeepsWhatAClientStillNeeds(t *testing.T) {
	s, _, _ := testServer(t)
	old := time.Now().UTC().Add(-48 * time.Hour)
	// Announced: a retained change row still names this path, so a replaying client needs the row.
	s.meta.Files["announced.txt"] = fileState{Version: "2", Deleted: true, ModifiedAt: old}
	s.meta.Changes = append(s.meta.Changes, change{ID: "2", Path: "announced.txt", Action: "delete", Version: "2"})
	// Restorable: a version blob holds its content, so the recycle bin can bring it back.
	s.meta.Files["restorable.txt"] = fileState{Version: "3", Deleted: true, Recycled: true, Explicit: true, ModifiedAt: old}
	s.meta.Versions["restorable.txt"] = []versionEntry{{Blob: "3-x", Version: "3"}}
	// Recent: a delete from the last day stays, so a client that is a little behind still learns it.
	s.meta.Files["recent.txt"] = fileState{Version: "4", Deleted: true, ModifiedAt: time.Now().UTC()}
	// Dead: nothing announces it, nothing can restore it, it is two days old.
	s.meta.Files["dead.txt"] = fileState{Version: "5", Deleted: true, ModifiedAt: old}
	s.meta.Directories["dead-dir"] = directoryState{Version: "6", Deleted: true, ModifiedAt: old}
	s.meta.Directories["live-dir"] = directoryState{Version: "7", ModifiedAt: time.Now().UTC()}

	s.mu.Lock()
	s.pruneMetaUnlocked()
	s.mu.Unlock()

	for _, path := range []string{"announced.txt", "restorable.txt", "recent.txt"} {
		if _, ok := s.meta.Files[path]; !ok {
			t.Fatalf("%s was pruned but a client or the recycle bin still needs it", path)
		}
	}
	if _, ok := s.meta.Files["dead.txt"]; ok {
		t.Fatal("a tombstone nothing can use was kept")
	}
	if _, ok := s.meta.Directories["dead-dir"]; ok {
		t.Fatal("a dead folder tombstone was kept")
	}
	if _, ok := s.meta.Directories["live-dir"]; !ok {
		t.Fatal("a live folder was pruned")
	}
}

func TestPruningKeepsAFolderWhoseLeftoverIsStillOnDisk(t *testing.T) {
	s, data, _ := testServer(t)
	if err := os.MkdirAll(filepath.Join(data, "leftover"), 0700); err != nil {
		t.Fatal(err)
	}
	// The row has to survive: it is what tells a move that this name is free, and removing it
	// would leave the directory on disk with no way to reuse the path.
	s.meta.Directories["leftover"] = directoryState{Version: "8", Deleted: true, ModifiedAt: time.Now().UTC().Add(-48 * time.Hour)}
	s.mu.Lock()
	s.pruneMetaUnlocked()
	s.mu.Unlock()
	if _, ok := s.meta.Directories["leftover"]; !ok {
		t.Fatal("a folder tombstone was pruned while its directory is still on disk")
	}
}
