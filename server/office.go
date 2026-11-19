package main

import (
	"crypto/rand"
	"crypto/subtle"
	"encoding/hex"
	"encoding/json"
	"encoding/xml"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"
)

const officeTokenTTL = 24 * time.Hour

var officeExtensions = map[string]bool{"docx": true, "xlsx": true, "pptx": true, "odt": true, "ods": true, "odp": true, "doc": true, "xls": true, "ppt": true}

type wopiAction struct {
	Name string `xml:"name,attr"`
	Ext  string `xml:"ext,attr"`
	URL  string `xml:"urlsrc,attr"`
}
type wopiDiscovery struct {
	XMLName xml.Name `xml:"wopi-discovery"`
	NetZone []struct {
		App []struct {
			Action []wopiAction `xml:"action"`
		} `xml:"app"`
	} `xml:"net-zone"`
}

func (s *server) officeOpen(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		errorJSON(w, http.StatusMethodNotAllowed, "method_not_allowed", "POST required")
		return
	}
	if !validHTTPSOrigin(s.collaboraURL) || !validHTTPSOrigin(strings.TrimSpace(os.Getenv("NODRIVE_PUBLIC_URL"))) {
		errorJSON(w, http.StatusServiceUnavailable, "office_disabled", "Office editing requires HTTPS origins")
		return
	}
	var in struct {
		Path string `json:"path"`
	}
	if err := jsonDecode(r, &in); err != nil {
		errorJSON(w, http.StatusBadRequest, "invalid_request", "path is required")
		return
	}
	path, err := cleanPath(in.Path)
	if err != nil || path == "" || !officeExtensions[strings.ToLower(strings.TrimPrefix(filepath.Ext(path), "."))] {
		errorJSON(w, http.StatusBadRequest, "unsupported_file", "file type is not supported by the Office editor")
		return
	}
	path = s.canonical(path)
	_, err = s.safePath(path, true)
	if err != nil {
		errorJSON(w, http.StatusNotFound, "not_found", "file not found")
		return
	}
	s.mu.Lock()
	st, ok := s.meta.Files[path]
	s.mu.Unlock()
	if !ok || st.Deleted {
		errorJSON(w, http.StatusNotFound, "not_found", "file not found")
		return
	}
	raw := make([]byte, 32)
	secret := make([]byte, 32)
	if _, err = rand.Read(raw); err != nil {
		errorJSON(w, 500, "token_error", "cannot create editor session")
		return
	}
	if _, err = rand.Read(secret); err != nil {
		errorJSON(w, 500, "token_error", "cannot create editor session")
		return
	}
	key, accessToken := hex.EncodeToString(raw), hex.EncodeToString(secret)
	expires := time.Now().Add(officeTokenTTL)
	s.officeMu.Lock()
	for existingKey, grant := range s.officeTokens {
		if time.Now().After(grant.ExpiresAt) {
			delete(s.officeTokens, existingKey)
		}
	}
	s.officeTokens[key] = officeGrant{Path: path, Version: st.Version, Token: accessToken, ExpiresAt: expires}
	s.officeMu.Unlock()
	baseURL := strings.TrimRight(strings.TrimSpace(os.Getenv("NODRIVE_PUBLIC_URL")), "/")
	if baseURL == "" {
		errorJSON(w, http.StatusServiceUnavailable, "office_disabled", "NODRIVE_PUBLIC_URL is required for Office editing")
		return
	}
	wopiSrc := baseURL + "/wopi/files/" + key
	editorURL, err := s.collaboraEditorURL(path, wopiSrc)
	if err != nil {
		s.officeMu.Lock()
		delete(s.officeTokens, key)
		s.officeMu.Unlock()
		errorJSON(w, 502, "editor_unavailable", "cannot read Office editor discovery")
		return
	}
	writeJSON(w, 200, map[string]any{"editor_url": editorURL, "wopi_src": wopiSrc, "access_token": accessToken, "access_token_ttl": expires.UnixMilli()})
}

func jsonDecode(r *http.Request, v any) error {
	defer r.Body.Close()
	return json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(v)
}

func validHTTPSOrigin(raw string) bool {
	u, err := url.Parse(raw)
	return err == nil && u.Scheme == "https" && u.Host != "" && u.User == nil && u.Path == "" && u.RawQuery == "" && u.Fragment == ""
}

func (s *server) collaboraEditorURL(path, wopiSrc string) (string, error) {
	return s.collaboraEditorURLWithClient(path, wopiSrc, &http.Client{Timeout: 5 * time.Second})
}

func (s *server) collaboraEditorURLWithClient(path, wopiSrc string, client *http.Client) (string, error) {
	base, err := url.Parse(s.collaboraURL)
	if err != nil || !validHTTPSOrigin(s.collaboraURL) {
		return "", errors.New("COLLABORA_URL must be an HTTPS origin")
	}
	discoveryURL := base.String() + "/hosting/discovery"
	safeClient := *client
	safeClient.CheckRedirect = func(req *http.Request, via []*http.Request) error {
		if req.URL.Scheme != "https" || !strings.EqualFold(req.URL.Host, base.Host) {
			return errors.New("discovery redirect left the configured Collabora origin")
		}
		return http.ErrUseLastResponse
	}
	resp, err := safeClient.Get(discoveryURL)
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return "", fmt.Errorf("discovery status %d", resp.StatusCode)
	}
	var discovery wopiDiscovery
	if err = xml.NewDecoder(io.LimitReader(resp.Body, 2<<20)).Decode(&discovery); err != nil {
		return "", err
	}
	ext := strings.TrimPrefix(strings.ToLower(filepath.Ext(path)), ".")
	for _, zone := range discovery.NetZone {
		for _, app := range zone.App {
			for _, action := range app.Action {
				if strings.EqualFold(action.Ext, ext) && strings.EqualFold(action.Name, "edit") {
					u, err := url.Parse(strings.TrimSpace(action.URL))
					if err != nil || u.Scheme != "https" || u.Host == "" || u.User != nil || !strings.EqualFold(u.Host, base.Host) {
						return "", errors.New("invalid editor action URL")
					}

					q := u.Query()
					q.Set("WOPISrc", wopiSrc)
					u.RawQuery = q.Encode()
					return u.String(), nil
				}
			}
		}
	}
	return "", errors.New("editor action not found")
}

func (s *server) wopiGrant(r *http.Request, key string) (officeGrant, bool) {
	token := r.URL.Query().Get("access_token")
	if token == "" {
		token = r.FormValue("access_token")
	}
	if token == "" {
		return officeGrant{}, false
	}
	s.officeMu.Lock()
	defer s.officeMu.Unlock()
	grant, ok := s.officeTokens[key]
	if !ok || subtle.ConstantTimeCompare([]byte(token), []byte(grant.Token)) != 1 {
		return officeGrant{}, false
	}
	if time.Now().After(grant.ExpiresAt) {
		delete(s.officeTokens, key)
		return officeGrant{}, false
	}
	return grant, true
}

func (s *server) wopiFile(w http.ResponseWriter, r *http.Request) {
	key := strings.TrimPrefix(strings.TrimPrefix(r.URL.Path, "/wopi/files/"), "/wopi/files")
	key = strings.TrimPrefix(key, "/")
	key = strings.TrimSuffix(key, "/contents")
	if len(key) != 64 {
		http.NotFound(w, r)
		return
	}
	if _, err := hex.DecodeString(key); err != nil {
		http.NotFound(w, r)
		return
	}
	grant, ok := s.wopiGrant(r, key)
	if !ok {
		errorJSON(w, http.StatusUnauthorized, "unauthorized", "valid editor token required")
		return
	}
	path := s.canonical(grant.Path)
	isContents := strings.HasSuffix(r.URL.Path, "/contents")
	physical, err := s.safePath(path, true)
	if err != nil {
		errorJSON(w, 404, "not_found", "file not found")
		return
	}
	switch r.Method {
	case http.MethodGet:
		if isContents {
			if !s.wopiGrantCurrent(path, grant) {
				w.Header().Set("X-WOPI-ItemVersion", s.currentFileVersion(path))
				w.WriteHeader(http.StatusConflict)
				return
			}
			w.Header().Set("Content-Type", "application/octet-stream")
			http.ServeFile(w, r, physical)
			return
		}
		s.wopiCheckFileInfo(w, r, path, physical, grant)
	case http.MethodPost:
		if !s.wopiGrantCurrent(path, grant) {
			w.Header().Set("X-WOPI-ItemVersion", s.currentFileVersion(path))
			w.WriteHeader(http.StatusConflict)
			return
		}
		if isContents && strings.EqualFold(r.Header.Get("X-WOPI-Override"), "PUT") {

			s.wopiPutFile(w, r, key, path, physical, grant)
			return
		}
		s.wopiPost(w, r, key, path, physical, grant)
	default:
		w.Header().Set("Allow", "GET, POST")
		http.Error(w, "method not allowed", 405)
	}
}

func (s *server) currentFileVersion(path string) string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.meta.Files[path].Version
}

func (s *server) wopiGrantCurrent(path string, grant officeGrant) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	st, ok := s.meta.Files[path]
	return ok && !st.Deleted && st.Version == grant.Version
}

func (s *server) wopiCheckFileInfo(w http.ResponseWriter, r *http.Request, path, physical string, grant officeGrant) {
	info, err := os.Stat(physical)
	if err != nil {
		errorJSON(w, 404, "not_found", "file not found")
		return
	}
	s.mu.Lock()
	current := s.meta.Files[path]
	s.mu.Unlock()
	if current.Deleted {
		errorJSON(w, 404, "not_found", "file not found")
		return
	}
	if current.Version != grant.Version {
		w.Header().Set("X-WOPI-ItemVersion", current.Version)
		w.WriteHeader(http.StatusConflict)
		return
	}
	writeJSON(w, 200, map[string]any{"BaseFileName": filepath.Base(path), "OwnerId": "nodrive", "Size": info.Size(), "UserId": "nodrive", "Version": current.Version, "UserFriendlyName": "NoDrive user", "UserCanWrite": true, "ReadOnly": false, "SupportsLocks": true, "SupportsUpdate": false, "UserCanNotWriteRelative": true})
}

func (s *server) wopiPost(w http.ResponseWriter, r *http.Request, key, path, physical string, grant officeGrant) {
	override := strings.ToUpper(r.Header.Get("X-WOPI-Override"))
	lockID := r.Header.Get("X-WOPI-Lock")
	s.officeMu.Lock()
	lock := s.officeLocks[path]
	now := time.Now()
	if !lock.ExpiresAt.IsZero() && now.After(lock.ExpiresAt) {
		delete(s.officeLocks, path)
		lock = officeLock{}
	}
	s.officeMu.Unlock()
	switch override {
	case "GET_LOCK":
		if lock.ID != "" {
			w.Header().Set("X-WOPI-Lock", lock.ID)
		}
		w.WriteHeader(200)
	case "LOCK", "REFRESH_LOCK", "UNLOCK", "UNLOCK_AND_RELOAD":
		if lockID == "" {
			w.Header().Set("X-WOPI-Lock", lock.ID)
			w.WriteHeader(http.StatusConflict)
			return
		}
		s.officeMu.Lock()
		defer s.officeMu.Unlock()
		lock = s.officeLocks[path]
		if !lock.ExpiresAt.IsZero() && now.After(lock.ExpiresAt) {
			delete(s.officeLocks, path)
			lock = officeLock{}
		}
		switch override {
		case "LOCK":
			oldLock := r.Header.Get("X-WOPI-OldLock")
			if lock.ID != "" && lock.ID != lockID && lock.ID != oldLock {
				w.Header().Set("X-WOPI-Lock", lock.ID)
				w.WriteHeader(409)
				return
			}
			s.officeLocks[path] = officeLock{ID: lockID, ExpiresAt: now.Add(30 * time.Minute)}

		case "REFRESH_LOCK":
			if lock.ID != lockID {
				w.Header().Set("X-WOPI-Lock", lock.ID)
				w.WriteHeader(409)
				return
			}
			lock.ExpiresAt = now.Add(30 * time.Minute)
			s.officeLocks[path] = lock
		case "UNLOCK", "UNLOCK_AND_RELOAD":
			if lock.ID != lockID {
				w.Header().Set("X-WOPI-Lock", lock.ID)
				w.WriteHeader(409)
				return
			}
			delete(s.officeLocks, path)
		}
		w.WriteHeader(200)
	case "RENAME":
		errorJSON(w, 501, "unsupported_operation", "rename through editor is not supported")
	default:
		errorJSON(w, 501, "unsupported_operation", "unsupported WOPI operation")
	}
}

func (s *server) wopiPutFile(w http.ResponseWriter, r *http.Request, key, path, physical string, grant officeGrant) {
	if s.exceedsUpload(r.ContentLength) {
		errorJSON(w, 413, "upload_too_large", "upload exceeds limit")
		return
	}
	dir := filepath.Dir(physical)
	tmp, err := os.CreateTemp(dir, ".wopi-")
	if err != nil {
		errorJSON(w, 500, "storage_error", "cannot save file")
		return
	}
	defer os.Remove(tmp.Name())
	n, err := io.Copy(tmp, s.uploadReader(r.Body))
	closeErr := tmp.Close()
	if err == nil {
		err = closeErr
	}
	if err != nil || s.exceedsUpload(n) {
		errorJSON(w, 413, "upload_too_large", "upload exceeds limit")
		return
	}
	s.officeMu.Lock()
	defer s.officeMu.Unlock()
	lock := s.officeLocks[path]
	if !lock.ExpiresAt.IsZero() && time.Now().After(lock.ExpiresAt) {
		delete(s.officeLocks, path)
		lock = officeLock{}
	}
	if lock.ID == "" || lock.ID != r.Header.Get("X-WOPI-Lock") {
		w.Header().Set("X-WOPI-Lock", lock.ID)
		w.WriteHeader(409)
		return
	}
	hash := fileHash(tmp.Name())
	st, _, err := s.commitV1Put(path, physical, tmp.Name(), hash, n, "\""+grant.Version+"\"", "")
	if err != nil {
		errorJSON(w, 409, "save_conflict", "file changed during editing")
		return
	}
	g := s.officeTokens[key]
	g.Version = st.Version
	s.officeTokens[key] = g
	w.Header().Set("X-WOPI-ItemVersion", st.Version)
	w.WriteHeader(200)
}
