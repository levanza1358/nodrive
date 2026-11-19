package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestWOPIReadLockAndVersionedSave(t *testing.T) {
	s, data, _ := testServer(t)
	path := "report.docx"
	physical := filepath.Join(data, path)
	if err := os.WriteFile(physical, []byte("old"), 0600); err != nil {
		t.Fatal(err)
	}
	hash := sha256.Sum256([]byte("old"))
	s.mu.Lock()
	st, _, err := s.mutateUnlocked(path, "upload", hex.EncodeToString(hash[:]), 3)
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	key, access := strings.Repeat("a", 64), "secret-access-token"
	s.officeTokens[key] = officeGrant{Path: path, Version: st.Version, Token: access, ExpiresAt: time.Now().Add(time.Hour)}
	url := "/wopi/files/" + key
	call := func(method, suffix string, body string, headers map[string]string) *httptest.ResponseRecorder {
		r := httptest.NewRequest(method, url+suffix, strings.NewReader(body))
		for k, v := range headers {
			r.Header.Set(k, v)
		}
		w := httptest.NewRecorder()
		s.wopiFile(w, r)
		return w
	}
	bad := call("GET", "?access_token=wrong", "", nil)
	if bad.Code != 401 {
		t.Fatalf("bad token: %d", bad.Code)
	}
	info := call("GET", "?access_token="+access, "", nil)
	if info.Code != 200 {
		t.Fatalf("CheckFileInfo: %d %s", info.Code, info.Body.String())
	}
	var details map[string]any
	if err := json.Unmarshal(info.Body.Bytes(), &details); err != nil || details["Version"] != st.Version {
		t.Fatalf("bad file info: %v %v", details, err)
	}
	content := call("GET", "/contents?access_token="+access, "", nil)
	if content.Code != 200 || content.Body.String() != "old" {
		t.Fatalf("GetFile: %d %q", content.Code, content.Body.String())
	}
	locked := call("POST", "?access_token="+access, "", map[string]string{"X-WOPI-Override": "LOCK", "X-WOPI-Lock": "lock-1"})
	if locked.Code != 200 {
		t.Fatalf("LOCK: %d", locked.Code)
	}
	saved := call("POST", "/contents?access_token="+access, "new", map[string]string{"X-WOPI-Override": "PUT", "X-WOPI-Lock": "lock-1"})
	if saved.Code != 200 {
		t.Fatalf("PutFile: %d %s", saved.Code, saved.Body.String())
	}
	if got, _ := os.ReadFile(physical); string(got) != "new" {
		t.Fatalf("saved contents = %q", got)
	}
	if len(s.meta.Versions[path]) != 1 {
		t.Fatalf("version history has %d entries", len(s.meta.Versions[path]))
	}
	if got := s.officeTokens[key].Version; got == st.Version {
		t.Fatal("WOPI grant version was not advanced")
	}
	s.officeLocks[path] = officeLock{ID: "lock-1", ExpiresAt: time.Now().Add(-time.Second)}
	expiredLock := call("POST", "/contents?access_token="+access, "stale", map[string]string{"X-WOPI-Override": "PUT", "X-WOPI-Lock": "lock-1"})
	if expiredLock.Code != http.StatusConflict {
		t.Fatalf("PutFile with expired lock: %d", expiredLock.Code)
	}
}

func TestOfficeDiscoveryURL(t *testing.T) {
	srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/hosting/discovery" {
			t.Fatalf("unexpected request: %s", r.URL.Path)
		}
		io.WriteString(w, `<wopi-discovery><net-zone><app><action name="edit" ext="docx" urlsrc="https://`+r.Host+`/browser/abc/"/></app></net-zone></wopi-discovery>`)
	}))
	defer srv.Close()
	s := &server{collaboraURL: srv.URL}
	got, err := s.collaboraEditorURLWithClient("file.docx", "https://drive.example.com/wopi/files/abc", srv.Client())
	if err != nil || !strings.Contains(got, "WOPISrc=https%3A%2F%2Fdrive.example.com%2Fwopi%2Ffiles%2Fabc") {
		t.Fatalf("editor URL=%q err=%v", got, err)
	}
	s.collaboraURL = strings.Replace(srv.URL, "https://", "http://", 1)
	if _, err := s.collaboraEditorURLWithClient("file.docx", "https://drive.example.com/wopi/files/abc", srv.Client()); err == nil {
		t.Fatal("accepted insecure Collabora URL")
	}
}

func TestWOPIRejectsExpiredGrantAndStaleSave(t *testing.T) {
	s, data, _ := testServer(t)
	path := "report.xlsx"
	physical := filepath.Join(data, path)
	if err := os.WriteFile(physical, []byte("current"), 0600); err != nil {
		t.Fatal(err)
	}
	hash := sha256.Sum256([]byte("current"))
	s.mu.Lock()
	st, _, err := s.mutateUnlocked(path, "upload", hex.EncodeToString(hash[:]), 7)
	s.mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	key, access := strings.Repeat("b", 64), "secret"
	s.officeTokens[key] = officeGrant{Path: path, Version: st.Version, Token: access, ExpiresAt: time.Now().Add(-time.Second)}
	r := httptest.NewRequest("GET", "/wopi/files/"+key+"?access_token="+access, nil)
	w := httptest.NewRecorder()
	s.wopiFile(w, r)
	if w.Code != 401 {
		t.Fatalf("expired token status=%d", w.Code)
	}
}
