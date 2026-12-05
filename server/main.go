package main

import (
	"archive/zip"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	_ "embed"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
)

const tokenLifetime = 24 * time.Hour
const passwordIterations = 100000

//go:embed VERSION
var versionFile string

// buildVersion is the release reported by /api/health and /api/config. It is read from the VERSION
// file in this directory, which scripts/bump-version.mjs keeps equal to the client version, so the
// number moves with every release instead of sitting on a hardcoded constant.
var buildVersion = strings.TrimSpace(versionFile)

// 0 means no upload size limit. MAX_UPLOAD_BYTES can set a positive cap.
const defaultMaxUpload int64 = 0
const defaultLoginLimit = 5

const sharePasswordLimit = 10
const trashRetention = 30 * 24 * time.Hour

// defaultMaxVersionsPerFile bounds version history per path so heavy editing cannot fill the
// server disk. Oldest entries and their blobs are dropped first; MAX_VERSIONS_PER_FILE (0 means
// unlimited) overrides it.
const defaultMaxVersionsPerFile = 100

type change struct {
	ID          string    `json:"change_id"`
	Path        string    `json:"path"`
	From        string    `json:"from,omitempty"`
	Action      string    `json:"action"`
	Version     string    `json:"version"`
	Hash        string    `json:"hash,omitempty"`
	IsDirectory bool      `json:"is_directory,omitempty"`
	Timestamp   time.Time `json:"timestamp"`
}
type fileState struct {
	Version    string    `json:"version"`
	Hash       string    `json:"hash,omitempty"`
	Size       int64     `json:"size,omitempty"`
	Deleted    bool      `json:"deleted,omitempty"`
	Recycled   bool      `json:"recycled,omitempty"`
	Explicit   bool      `json:"explicitly_trashed,omitempty"`
	ModifiedAt time.Time `json:"modified_at"`
}
type directoryState struct {
	Version    string    `json:"version"`
	Deleted    bool      `json:"deleted,omitempty"`
	Recycled   bool      `json:"recycled,omitempty"`
	Explicit   bool      `json:"explicitly_trashed,omitempty"`
	ModifiedAt time.Time `json:"modified_at"`
}
type versionEntry struct {
	Version   string    `json:"version"`
	Hash      string    `json:"hash"`
	Size      int64     `json:"size"`
	Blob      string    `json:"blob"`
	CreatedAt time.Time `json:"created_at"`
}
type share struct {
	Token        string    `json:"token"`
	Path         string    `json:"path"`
	ExpiresAt    time.Time `json:"expires_at"`
	PasswordSalt string    `json:"password_salt,omitempty"`
	PasswordHash string    `json:"password_hash,omitempty"`
	MaxDownloads int       `json:"max_downloads,omitempty"`
	Downloads    int       `json:"downloads"`
}
type uploadSession struct {
	Path      string    `json:"path"`
	Size      int64     `json:"size"`
	CreatedAt time.Time `json:"created_at"`
}
type metadata struct {
	Secret      string                    `json:"secret"`
	NextID      int64                     `json:"next_change_id"`
	Changes     []change                  `json:"changes"`
	Files       map[string]fileState      `json:"files"`
	Directories map[string]directoryState `json:"directories,omitempty"`
	Versions    map[string][]versionEntry `json:"versions,omitempty"`
	Shares      map[string]share          `json:"shares,omitempty"`
	// Starred is a list of paths the user marked, newest last. It is server state, not synced
	// content: starring a file on one device must not create a marker file on another.
	Starred []string `json:"starred,omitempty"`
	// Comments is per-path notes. Server state like Starred: a comment is a review note on a file,
	// not content, so it must never sync as a marker file.
	Comments map[string][]comment `json:"comments,omitempty"`
	// LoginRateLimit overrides LOGIN_RATE_LIMIT when set. 0 disables the block.
	LoginRateLimit *int `json:"login_rate_limit,omitempty"`
}
type server struct {
	root, stateDir, metaPath string
	password                 []byte
	meta                     metadata
	maxUpload                int64
	maxVersions              int
	collaboraURL             string
	officeMu                 sync.Mutex
	officeTokens             map[string]officeGrant
	officeLocks              map[string]officeLock
	mu                       sync.Mutex
	uploadMu                 sync.Mutex
	loginMu                  sync.Mutex
	passwordMu               sync.RWMutex
	loginFails               map[string]rateState
	loginLimit               int
	shareFails               map[string]shareState
	// eventsHub pushes a change id to every open /api/v1/events stream. lastEvent is the id already
	// announced, so a write that does not advance the log costs no broadcast.
	eventsHub *eventHub
	lastEvent int64
}

func isLoopback(host string) bool {
	if host == "localhost" || host == "::1" {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

type rateState struct {
	Count int
	Until time.Time
}

type shareState struct {
	Count int
	Until time.Time
}

type officeGrant struct {
	Path      string
	Version   string
	Token     string
	ExpiresAt time.Time
}

type officeLock struct {
	ID        string
	ExpiresAt time.Time
}

func main() {
	root := getenv("DATA_DIR", "./data")
	state := getenv("STATE_DIR", root+"-state")
	if filepath.Clean(root) == filepath.Clean(state) {
		log.Fatal("STATE_DIR must differ from DATA_DIR")
	}
	if err := os.MkdirAll(root, 0700); err != nil {
		log.Fatal(err)
	}
	s, err := newServerWithState(root, state)
	if err != nil {
		log.Fatal(err)
	}
	addr := getenv("LISTEN_ADDR", "localhost:1325")
	log.Printf("NoDrive listening on http://%s (data: %s, state: %s)", addr, root, state)
	go func() {
		for {
			time.Sleep(time.Hour)
			s.uploadMu.Lock()
			s.cleanupUploads(filepath.Join(s.stateDir, "uploads"))
			s.uploadMu.Unlock()
			// Both are cache sweeps: they touch only their own directories, never the metadata, so
			// they must not hold the write lock that every upload waits on.
			s.cleanupBlocks()
			s.cleanupIndex()
		}
	}()
	httpServer := &http.Server{
		Addr:              addr,
		Handler:           s.routes(),
		ReadHeaderTimeout: 10 * time.Second,
		ReadTimeout:       5 * time.Minute,
		// Uploads arrive in 1 MiB chunks, so the read budget above only has to cover one chunk;
		// the write budget has to cover a whole download on a slow link, which two minutes did not.
		WriteTimeout: 15 * time.Minute,
		IdleTimeout:  2 * time.Minute,
	}
	log.Fatal(httpServer.ListenAndServe())
}

func newServer(root string) (*server, error) {
	return newServerWithState(root, root+"-state")
}
func newServerWithState(root, state string) (*server, error) {
	dataAbs, err := filepath.Abs(root)
	if err != nil {
		return nil, err
	}
	stateAbs, err := filepath.Abs(state)
	if err != nil {
		return nil, err
	}
	if stateAbs == dataAbs || strings.HasPrefix(stateAbs, dataAbs+string(os.PathSeparator)) {
		return nil, errors.New("STATE_DIR must be outside DATA_DIR")
	}
	if err := os.MkdirAll(state, 0700); err != nil {
		return nil, err
	}
	s := &server{root: root, stateDir: state, metaPath: filepath.Join(state, "state.json"), maxUpload: defaultMaxUpload, maxVersions: defaultMaxVersionsPerFile, collaboraURL: strings.TrimRight(strings.TrimSpace(os.Getenv("COLLABORA_URL")), "/"), officeTokens: map[string]officeGrant{}, officeLocks: map[string]officeLock{}, loginFails: map[string]rateState{}, loginLimit: defaultLoginLimit, shareFails: map[string]shareState{}, eventsHub: newEventHub()}
	if v := os.Getenv("MAX_VERSIONS_PER_FILE"); v != "" {
		if n, e := strconv.Atoi(v); e == nil && n >= 0 {
			s.maxVersions = n
		}
	}
	if v := os.Getenv("LOGIN_RATE_LIMIT"); v != "" {
		if n, e := strconv.Atoi(v); e == nil && n >= 0 {
			s.loginLimit = n
		}
	}
	if v := os.Getenv("MAX_UPLOAD_BYTES"); v != "" {
		if n, e := strconv.ParseInt(v, 10, 64); e == nil && n >= 0 {
			s.maxUpload = n
		}
	}
	present := false
	if b, e := os.ReadFile(s.metaPath); e == nil {
		present = true
		if json.Unmarshal(b, &s.meta) != nil {
			return nil, errors.New("invalid metadata file")
		}
	}
	if s.meta.Files == nil {
		s.meta.Files = map[string]fileState{}
	}
	if s.meta.Directories == nil {
		s.meta.Directories = map[string]directoryState{}
	}
	if s.meta.Versions == nil {
		s.meta.Versions = map[string][]versionEntry{}
	}
	if s.meta.Shares == nil {
		s.meta.Shares = map[string]share{}
	}
	if s.meta.LoginRateLimit != nil && *s.meta.LoginRateLimit >= 0 {
		s.loginLimit = *s.meta.LoginRateLimit
	}
	if err := os.MkdirAll(filepath.Join(state, "versions"), 0700); err != nil {
		return nil, err
	}
	if s.meta.Secret == "" {
		b := make([]byte, 32)
		if _, e := rand.Read(b); e != nil {
			return nil, e
		}
		s.meta.Secret = base64.RawURLEncoding.EncodeToString(b)
	}
	if !present {
		if err := s.importFiles(); err != nil {
			return nil, err
		}
	}
	s.migrateTrashUnlocked()
	s.collapseCaseDuplicatesUnlocked()
	s.registerMissingDirectoriesUnlocked()
	if e := s.saveMeta(); e != nil {
		return nil, e
	}
	s.mu.Lock()
	s.purgeExpiredTrashUnlocked(time.Now())
	s.pruneMetaUnlocked()
	err = s.saveMetaUnlocked()
	if err == nil {
		err = s.reconcileDiskUnlocked()
	}
	s.mu.Unlock()
	if err != nil {
		return nil, err
	}
	pf := filepath.Join(state, "password")
	if b, e := os.ReadFile(pf); e == nil {
		s.password = []byte(strings.TrimSpace(string(b)))
	} else if !errors.Is(e, os.ErrNotExist) {
		return nil, e
	} else if p := os.Getenv("NODRIVE_PASSWORD"); p != "" {
		hash, e := passwordHash(p)
		if e != nil {
			return nil, e
		}
		s.password = []byte(hash)
		if e := os.WriteFile(filepath.Join(s.stateDir, "password"), s.password, 0600); e != nil {
			return nil, e
		}
	} else {
		return nil, errors.New("password setup required; set NODRIVE_PASSWORD")
	}
	return s, nil
}
func (s *server) importFiles() error {
	return filepath.Walk(s.root, func(p string, i os.FileInfo, e error) error {
		if e != nil {
			return e
		}
		if i.IsDir() {
			if filepath.Clean(p) == filepath.Clean(s.stateDir) {
				return filepath.SkipDir
			}
			return nil
		}
		rel, _ := filepath.Rel(s.root, p)
		path := filepath.ToSlash(rel)
		if strings.HasPrefix(filepath.ToSlash(path), ".nodrive-") {
			return nil
		}
		h := fileHash(p)
		s.meta.NextID++
		v := strconv.FormatInt(s.meta.NextID, 10)
		s.meta.Files[path] = fileState{Version: v, Hash: h, Size: i.Size(), ModifiedAt: i.ModTime().UTC()}
		s.meta.Changes = append(s.meta.Changes, change{ID: v, Path: path, Action: "upload", Version: v, Hash: h, Timestamp: time.Now().UTC()})
		return nil
	})
}
func passwordDigest(p string) []byte {
	h := sha256.Sum256([]byte(p))
	return []byte(hex.EncodeToString(h[:]))
}

func derivePassword(password string, salt []byte, iterations int) []byte {
	mac := hmac.New(sha256.New, []byte(password))
	mac.Write(salt)
	var counter [4]byte
	binary.BigEndian.PutUint32(counter[:], 1)
	mac.Write(counter[:])
	result := mac.Sum(nil)
	block := append([]byte(nil), result...)
	for i := 1; i < iterations; i++ {
		mac = hmac.New(sha256.New, []byte(password))
		mac.Write(block)
		block = mac.Sum(nil)
		for j := range result {
			result[j] ^= block[j]
		}
	}
	return result
}

func passwordHash(password string) (string, error) {
	salt := make([]byte, 16)
	if _, err := rand.Read(salt); err != nil {
		return "", err
	}
	return "pbkdf2-sha256$" + strconv.Itoa(passwordIterations) + "$" +
		base64.RawStdEncoding.EncodeToString(salt) + "$" +
		base64.RawStdEncoding.EncodeToString(derivePassword(password, salt, passwordIterations)), nil
}

func verifyPassword(stored []byte, password string) bool {
	parts := strings.Split(string(stored), "$")
	if len(parts) == 4 && parts[0] == "pbkdf2-sha256" {
		iterations, err := strconv.Atoi(parts[1])
		if err != nil || iterations < 1 {
			return false
		}
		salt, err := base64.RawStdEncoding.DecodeString(parts[2])
		if err != nil {
			return false
		}
		expected, err := base64.RawStdEncoding.DecodeString(parts[3])
		if err != nil {
			return false
		}
		return subtle.ConstantTimeCompare(derivePassword(password, salt, iterations), expected) == 1
	}
	return subtle.ConstantTimeCompare(passwordDigest(password), stored) == 1
}
func getenv(k, f string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return f
}
func (s *server) saveMeta() error { s.mu.Lock(); defer s.mu.Unlock(); return s.saveMetaUnlocked() }
func (s *server) saveMetaUnlocked() error {
	// Bound the log on every write, not just at startup: a long-running server otherwise grows
	// state.json without limit and the oldest rows a client still needs get pushed out.
	s.pruneMetaUnlocked()
	// Compact JSON: this runs on every mutation while the write lock is held, and indentation cost
	// most of the marshal time on an 8 MB state (81 ms indented vs 34 ms compact). Nobody reads
	// state.json by hand; jq handles it either way.
	b, e := json.Marshal(s.meta)
	if e != nil {
		return e
	}
	tmp := s.metaPath + ".tmp"
	if e = os.WriteFile(tmp, b, 0600); e == nil {
		e = os.Rename(tmp, s.metaPath)
	}
	// Notify the open event streams only after the change is durable. lastEvent is read under the
	// same lock the mutation holds, so two writers cannot announce the same id twice.
	if e == nil && s.meta.NextID != s.lastEvent {
		s.lastEvent = s.meta.NextID
		s.eventsHub.broadcast(s.lastEvent)
	}
	return e
}

func (s *server) routes() http.Handler {
	m := http.NewServeMux()
	m.HandleFunc("/api/login", s.login)
	m.HandleFunc("/api/password", s.auth(s.changePassword))
	m.HandleFunc("/api/security", s.auth(s.security))
	m.HandleFunc("/api/health", s.health)
	m.HandleFunc("/api/v1/meta", s.auth(s.metaEndpoint))
	m.HandleFunc("/api/v1/manifest", s.auth(s.manifest))
	m.HandleFunc("/api/v1/changes", s.auth(s.changesV1))
	m.HandleFunc("/api/v1/events", s.auth(s.events))
	m.HandleFunc("/api/v1/files/", s.auth(s.v1File))
	m.HandleFunc("/api/v1/preview/", s.auth(s.previewEndpoint))
	m.HandleFunc("/api/office/open", s.auth(s.officeOpen))
	m.HandleFunc("/wopi/files/", s.wopiFile)
	m.HandleFunc("/wopi/files", s.wopiFile)
	m.HandleFunc("/api/v1/uploads", s.auth(s.resumableUpload))
	m.HandleFunc("/api/v1/uploads/", s.auth(s.resumableUpload))
	m.HandleFunc("/api/v1/blocks", s.auth(s.blocks))
	m.HandleFunc("/api/v1/blocks/", s.auth(s.blockRoute))
	m.HandleFunc("/api/v1/rename", s.auth(s.v1Rename))
	m.HandleFunc("/api/v1/folders", s.auth(s.v1Folder))
	m.HandleFunc("/api/v1/starred", s.auth(s.starred))
	m.HandleFunc("/api/v1/recent", s.auth(s.recent))
	m.HandleFunc("/api/v1/comments", s.auth(s.comments))
	m.HandleFunc("/api/v1/comments/", s.auth(s.commentRoute))
	m.HandleFunc("/api/files/list", s.auth(s.list))
	m.HandleFunc("/api/files/upload", s.auth(s.upload))
	m.HandleFunc("/api/files/download", s.auth(s.download))
	m.HandleFunc("/api/files/download-zip", s.auth(s.downloadZip))
	m.HandleFunc("/api/files/delete", s.auth(s.delete))
	m.HandleFunc("/api/files/batch-delete", s.auth(s.batchDelete))
	m.HandleFunc("/api/files/search", s.auth(s.search))
	m.HandleFunc("/api/recycle", s.auth(s.recycle))
	m.HandleFunc("/api/versions", s.auth(s.versions))
	m.HandleFunc("/api/shares", s.auth(s.shares))
	m.HandleFunc("/api/storage/stats", s.auth(s.storageStats))
	m.HandleFunc("/api/activity", s.auth(s.activity))
	m.HandleFunc("/api/public/share/", s.publicShare)
	m.HandleFunc("/api/sync/changes", s.auth(s.changes))
	m.HandleFunc("/api/config", s.config)
	m.HandleFunc("/api/craft/editors", s.auth(s.craftEditors))
	m.HandleFunc("/api/craft/install", s.auth(s.craftInstall))
	m.HandleFunc("/api/craft/uninstall", s.auth(s.craftUninstall))
	// A bundled editor may be vendored in WEB_DIR or installed into STATE_DIR at runtime, so it is
	// served from its own handler instead of the web UI's static tree.
	craft := s.craftAssets()
	m.Handle("/office/", craft)
	m.Handle("/office", craft)
	web := getenv("WEB_DIR", "../web")
	if _, e := os.Stat(filepath.Join(web, "index.html")); e == nil {
		m.Handle("/", noStaleStatic(webUI(web)))
	}
	return s.headers(s.cors(m))
}

// webUI serves the static client and rewrites the asset query strings in index.html with a hash of
// each file's content. The filenames themselves carry no hash, so an edge cache could otherwise hold
// an old app.js for hours and pair it with a freshly deployed page. With a content hash in the URL,
// an upgrade changes the URL and the cached copy is simply never requested again.
func webUI(dir string) http.Handler {
	files := http.FileServer(http.Dir(dir))
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		clean := path.Clean("/" + r.URL.Path)
		if clean != "/" && clean != "/index.html" {
			serveEditorAsset(w, r, clean, files)
			return
		}
		page, err := os.ReadFile(filepath.Join(dir, "index.html"))
		if err != nil {
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		_, _ = w.Write([]byte(withAssetVersions(string(page), dir)))
	})
}

// withAssetVersions appends "?v=<content hash>" to the local script and stylesheet references.
// Missing files keep their plain reference rather than breaking the page.
func withAssetVersions(page, dir string) string {
	for _, asset := range []string{"/app.js", "/styles.css"} {
		tag := `"` + asset + `"`
		if !strings.Contains(page, tag) {
			continue
		}
		file := filepath.Join(dir, strings.TrimPrefix(asset, "/"))
		content, err := os.ReadFile(file)
		if err != nil {
			continue
		}
		version := fmt.Sprintf("%x", sha256.Sum256(content))[:12]
		page = strings.ReplaceAll(page, tag, `"`+asset+"?v="+version+`"`)
	}
	return page
}

// noStaleStatic keeps a browser or CDN from serving an old web UI after an upgrade. The client
// files carry no content hash in their names, so a shared cache that keeps app.js for hours would
// pair a fresh index.html with stale JavaScript. Page and script/style responses are revalidated
// instead, which still costs only a 304 when nothing changed.
func noStaleStatic(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Cache-Control", "no-cache")
		next.ServeHTTP(w, r)
	})
}

// serveEditorAsset serves the bundled Craft editor's hashed bundles. Their names already carry a
// content hash, so they may be cached forever instead of revalidated on every visit; index.html
// keeps the page-wide no-cache rule.
func serveEditorAsset(w http.ResponseWriter, r *http.Request, clean string, files http.Handler) {
	if !strings.HasPrefix(clean, "/office/") {
		files.ServeHTTP(w, r)
		return
	}
	if strings.HasSuffix(clean, ".wasm") || strings.HasSuffix(clean, ".js") {
		w.Header().Set("Cache-Control", "public, max-age=31536000, immutable")
	}
	files.ServeHTTP(w, r)
}

// headers sets baseline browser protections on every response. The bundled Craft editors under
// /office/ are framed by the app itself and carry their own inline bootstrap script, so they opt
// out of the frame and script rules; they are our own same-origin files, as trusted as app.js.
func (s *server) headers(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("X-Content-Type-Options", "nosniff")
		if strings.HasPrefix(path.Clean("/"+r.URL.Path), "/office/") || r.URL.Path == "/office" {
			// The bundled Craft editors are framed by the app itself, run their own inline bootstrap
			// script and compile their wasm. They are the same same-origin files as app.js.
			w.Header().Set("X-Frame-Options", "SAMEORIGIN")
			w.Header().Set("Referrer-Policy", "no-referrer")
			w.Header().Set("Content-Security-Policy", "default-src 'self'; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'self'")
			next.ServeHTTP(w, r)
			return
		}
		w.Header().Set("X-Frame-Options", "DENY")
		w.Header().Set("Referrer-Policy", "no-referrer")
		frameSrc := "'self' blob:"
		formAction := "'self'"
		if validHTTPSOrigin(s.collaboraURL) {
			u, _ := url.Parse(s.collaboraURL)
			origin := u.Scheme + "://" + u.Host
			frameSrc += " " + origin
			formAction += " " + origin
		}
		// The theme bootstrap is inline so the page does not flash the wrong colours before app.js
		// runs; pinning its hash keeps that while still refusing any other inline script.
		w.Header().Set("Content-Security-Policy", "default-src 'self'; img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; script-src 'self' 'sha256-4CSI9ceHsCVvXWdqHyWKwhX4BMK4HWAukkhiSB4WQvk='; frame-src "+frameSrc+"; form-action "+formAction+"; frame-ancestors 'none'")
		next.ServeHTTP(w, r)
	})
}

// exceedsUpload reports whether n is over the configured cap. A cap of 0 means unlimited.
func (s *server) exceedsUpload(n int64) bool { return s.maxUpload > 0 && n > s.maxUpload }

// uploadReader limits the body to the cap plus one byte so an oversized upload is detected
// without being silently truncated. An unlimited cap reads the body in full.
func (s *server) uploadReader(r io.Reader) io.Reader {
	if s.maxUpload <= 0 {
		return r
	}
	return io.LimitReader(r, s.maxUpload+1)
}

func (s *server) health(w http.ResponseWriter, r *http.Request) {
	if r.Method != "GET" {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	writeJSON(w, 200, map[string]string{"status": "ok", "version": buildVersion})
}
func (s *server) config(w http.ResponseWriter, r *http.Request) {
	if r.Method != "GET" {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	apps := s.craftApps()
	writeJSON(w, 200, map[string]any{
		"auth_enabled":     !strings.EqualFold(os.Getenv("AUTH_ENABLED"), "false"),
		"max_upload_bytes": s.maxUpload,
		"version":          buildVersion,
		"capabilities": map[string]any{
			"sync_protocol":         "v1",
			"manifest_tombstones":   true,
			"conditional_mutations": true,
			"recycle_bin":           true,
			"version_history":       true,
			"search":                true,
			"storage_stats":         true,
			"share_links":           true,
			"batch_delete":          true,
			"resumable_upload":      true,
			"delta_upload":          true,
			"security_settings":     true,
			"change_events":         true,
			"office_editor":         validHTTPSOrigin(s.collaboraURL) && validHTTPSOrigin(strings.TrimSpace(os.Getenv("NODRIVE_PUBLIC_URL"))),
			"spreadsheet_editor":    apps["gridcraft"],
			"word_processor_editor": apps["wordcraft"],
			"presentation_editor":   apps["deckcraft"],
		},
	})
}

func (s *server) security(w http.ResponseWriter, r *http.Request) {
	switch r.Method {
	case "GET":
		s.loginMu.Lock()
		limit := s.loginLimit
		s.loginMu.Unlock()
		writeJSON(w, 200, map[string]any{"login_rate_limit": limit, "default_login_rate_limit": defaultLoginLimit})
	case "POST":
		var in struct {
			LoginRateLimit *int `json:"login_rate_limit"`
		}
		if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil {
			errorJSON(w, 400, "invalid_json", "request must be JSON")
			return
		}
		if in.LoginRateLimit == nil || *in.LoginRateLimit < 0 {
			errorJSON(w, 400, "invalid_value", "login_rate_limit must be 0 or greater")
			return
		}
		limit := *in.LoginRateLimit
		s.loginMu.Lock()
		s.loginLimit = limit
		s.loginFails = map[string]rateState{}
		s.loginMu.Unlock()
		s.mu.Lock()
		s.meta.LoginRateLimit = &limit
		err := s.saveMetaUnlocked()
		s.mu.Unlock()
		if err != nil {
			errorJSON(w, 500, "storage_error", "cannot persist state")
			return
		}
		writeJSON(w, 200, map[string]any{"login_rate_limit": limit})
	default:
		errorJSON(w, 405, "method_not_allowed", "GET or POST required")
	}
}
func (s *server) cors(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		o := r.Header.Get("Origin")
		if localOrigin(o) {
			w.Header().Set("Access-Control-Allow-Origin", o)
			w.Header().Set("Vary", "Origin")
			w.Header().Set("Access-Control-Allow-Headers", "Authorization, Content-Type, Content-Range, If-Match, If-None-Match")
			w.Header().Set("Access-Control-Allow-Methods", "GET, PUT, POST, DELETE, OPTIONS")
		}
		if r.Method == "OPTIONS" {
			w.WriteHeader(204)
			return
		}
		next.ServeHTTP(w, r)
	})
}
func localOrigin(origin string) bool {
	u, err := url.Parse(origin)
	return err == nil && u.Scheme == "http" && u.User == nil && (u.Hostname() == "localhost" || u.Hostname() == "127.0.0.1")
}
func (s *server) auth(next http.HandlerFunc) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		if strings.EqualFold(os.Getenv("AUTH_ENABLED"), "false") {
			next(w, r)
			return
		}
		v := r.Header.Get("Authorization")
		if !strings.HasPrefix(v, "Bearer ") || !s.validToken(strings.TrimPrefix(v, "Bearer ")) {
			errorJSON(w, 401, "unauthorized", "valid bearer token required")
			return
		}
		next(w, r)
	}
}
func (s *server) validToken(t string) bool {
	p := strings.Split(t, ".")
	if len(p) != 3 {
		return false
	}
	exp, e := strconv.ParseInt(p[1], 10, 64)
	if e != nil || time.Now().Unix() > exp {
		return false
	}
	s.mu.Lock()
	secret := s.meta.Secret
	s.mu.Unlock()
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write([]byte(p[0] + "." + p[1]))
	sig, e := base64.RawURLEncoding.DecodeString(p[2])
	return e == nil && hmac.Equal(sig, mac.Sum(nil))
}

func clientIP(r *http.Request) string {
	host, _, err := net.SplitHostPort(r.RemoteAddr)
	if err != nil {
		host = r.RemoteAddr
	}
	if isLoopback(host) {
		// Behind a local reverse proxy the hop list ends with the address that proxy appended, so the
		// last entry is the one it vouches for. Taking the first let a client prepend its own value
		// and get a fresh login budget on every request.
		parts := strings.Split(r.Header.Get("X-Forwarded-For"), ",")
		for i := len(parts) - 1; i >= 0; i-- {
			if forwarded := strings.TrimSpace(parts[i]); net.ParseIP(forwarded) != nil {
				return forwarded
			}
		}
	}
	return host
}

func (s *server) login(w http.ResponseWriter, r *http.Request) {
	if r.Method != "POST" {
		errorJSON(w, 405, "method_not_allowed", "POST required")
		return
	}
	ip := clientIP(r)
	s.loginMu.Lock()
	limit := s.loginLimit
	s.loginMu.Unlock()
	limited := limit > 0 && !isLoopback(ip)
	if limited {
		s.loginMu.Lock()
		rs := s.loginFails[ip]
		if time.Now().Before(rs.Until) {
			s.loginMu.Unlock()
			errorJSON(w, 429, "rate_limited", "too many login failures")
			return
		}
		s.loginMu.Unlock()
	}
	var in struct {
		Password string `json:"password"`
	}
	if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil {
		errorJSON(w, 400, "invalid_json", "request must be JSON")
		return
	}
	s.passwordMu.RLock()
	valid := verifyPassword(s.password, in.Password)
	s.passwordMu.RUnlock()
	if !valid {
		if limited {
			s.loginMu.Lock()
			rs := s.loginFails[ip]
			rs.Count++
			if rs.Count >= limit {
				rs.Until = time.Now().Add(time.Minute)
				rs.Count = 0
			}
			s.loginFails[ip] = rs
			s.loginMu.Unlock()
		}
		errorJSON(w, 401, "invalid_password", "password is incorrect")
		return
	}
	s.loginMu.Lock()
	delete(s.loginFails, ip)
	s.loginMu.Unlock()
	exp := time.Now().Add(tokenLifetime).Unix()
	head := base64.RawURLEncoding.EncodeToString([]byte("nodrive"))
	body := strconv.FormatInt(exp, 10)
	s.mu.Lock()
	secret := s.meta.Secret
	s.mu.Unlock()
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write([]byte(head + "." + body))
	writeJSON(w, 200, map[string]any{"token": head + "." + body + "." + base64.RawURLEncoding.EncodeToString(mac.Sum(nil)), "expires_in": int(tokenLifetime.Seconds())})
}
func (s *server) changePassword(w http.ResponseWriter, r *http.Request) {
	if r.Method != "POST" {
		errorJSON(w, 405, "method_not_allowed", "POST required")
		return
	}
	var in struct {
		Current string `json:"current_password"`
		New     string `json:"new_password"`
	}
	if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil {
		errorJSON(w, 400, "invalid_json", "request must be JSON")
		return
	}
	if in.New == "" {
		errorJSON(w, 400, "invalid_password", "new password is required")
		return
	}
	s.passwordMu.Lock()
	defer s.passwordMu.Unlock()
	if !verifyPassword(s.password, in.Current) {
		errorJSON(w, 401, "invalid_password", "current password is incorrect")
		return
	}
	hash, err := passwordHash(in.New)
	if err != nil {
		errorJSON(w, 500, "password_error", "cannot update password")
		return
	}
	digest := []byte(hash)
	secret := make([]byte, 32)
	if _, err := rand.Read(secret); err != nil {
		errorJSON(w, 500, "random_failed", "cannot revoke existing sessions")
		return
	}
	passwordPath := filepath.Join(s.stateDir, "password")
	if err := os.WriteFile(passwordPath, digest, 0600); err != nil {
		errorJSON(w, 500, "storage_error", "cannot save password")
		return
	}
	s.mu.Lock()
	oldSecret := s.meta.Secret
	s.meta.Secret = base64.RawURLEncoding.EncodeToString(secret)
	if err := s.saveMetaUnlocked(); err != nil {
		s.meta.Secret = oldSecret
		s.mu.Unlock()
		_ = os.WriteFile(passwordPath, s.password, 0600)
		errorJSON(w, 500, "storage_error", "cannot revoke existing sessions")
		return
	}
	s.mu.Unlock()
	s.password = digest
	w.WriteHeader(http.StatusNoContent)
}

func cleanPath(p string) (string, error) {
	p = strings.TrimPrefix(strings.TrimSpace(p), "/")
	if p == "" {
		return "", nil
	}
	if strings.Contains(p, "\\") || filepath.IsAbs(p) {
		return "", errors.New("invalid path")
	}
	c := filepath.ToSlash(filepath.Clean(p))
	if c == ".." || strings.HasPrefix(c, "../") {
		return "", errors.New("path traversal")
	}
	if strings.HasPrefix(filepath.Base(c), ".") && strings.HasPrefix(strings.ToLower(filepath.Base(c)), ".nodrive") {
		return "", errors.New("reserved path")
	}
	return c, nil
}
func (s *server) safePath(p string, exist bool) (string, error) {
	c, e := cleanPath(p)
	if e != nil {
		return "", e
	}
	full := filepath.Join(s.root, filepath.FromSlash(c))
	base, _ := filepath.Abs(s.root)
	abs, _ := filepath.Abs(full)
	if abs != base && !strings.HasPrefix(abs, base+string(os.PathSeparator)) {
		return "", errors.New("path outside data root")
	}
	if exist {
		real, e := filepath.EvalSymlinks(full)
		if e != nil {
			return "", e
		}
		real, _ = filepath.Abs(real)
		if real != base && !strings.HasPrefix(real, base+string(os.PathSeparator)) {
			return "", errors.New("path outside data root")
		}
		return real, nil
	}
	current := base
	rel, _ := filepath.Rel(base, abs)
	for _, part := range strings.Split(rel, string(os.PathSeparator)) {
		current = filepath.Join(current, part)
		info, statErr := os.Lstat(current)
		if errors.Is(statErr, os.ErrNotExist) {
			break
		}
		if statErr != nil {
			return "", statErr
		}
		if info.Mode()&os.ModeSymlink != 0 {
			return "", errors.New("symlinks are not allowed")
		}
	}
	return full, nil
}

// canonical returns the spelling the state already uses for a path that differs only by letter
// case. Windows clients cannot hold two names that differ only by case, so every request is
// funnelled to the existing entry instead of creating a second one.
func (s *server) canonical(p string) string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.canonicalUnlocked(p, true)
}

// canonicalDir is canonical for paths that must resolve to a directory.
func (s *server) canonicalDir(p string) string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.canonicalUnlocked(p, false)
}

// canonicalUnlocked walks each segment and swaps in the spelling already stored in state when it
// differs only by letter case.
func (s *server) canonicalUnlocked(p string, leafMayBeFile bool) string {
	if p == "" {
		return p
	}
	parts := strings.Split(p, "/")
	out := ""
	for i, part := range parts {
		candidate := part
		if out != "" {
			candidate = out + "/" + part
		}
		if k := s.caseVariantUnlocked(candidate, leafMayBeFile && i == len(parts)-1); k != "" {
			candidate = k
		}
		out = candidate
	}
	return out
}

// caseVariantUnlocked reports the live path stored under p ignoring letter case. An exact live
// match wins; a tombstone never shadows a live entry spelled differently.
func (s *server) caseVariantUnlocked(p string, allowFile bool) string {
	if st, ok := s.meta.Directories[p]; ok && !st.Deleted {
		return p
	}
	if allowFile {
		if st, ok := s.meta.Files[p]; ok && !st.Deleted {
			return p
		}
	}
	if k := s.caseCollisionUnlocked(p, allowFile); k != "" {
		return k
	}
	if _, ok := s.meta.Directories[p]; ok {
		return p
	}
	if allowFile {
		if _, ok := s.meta.Files[p]; ok {
			return p
		}
	}
	return ""
}

// caseCollisionUnlocked reports a live entry stored under a different spelling of p.
func (s *server) caseCollisionUnlocked(p string, includeFiles bool) string {
	lower := strings.ToLower(p)
	for k, st := range s.meta.Directories {
		if k != p && !st.Deleted && strings.ToLower(k) == lower {
			return k
		}
	}
	if includeFiles {
		for k, st := range s.meta.Files {
			if k != p && !st.Deleted && strings.ToLower(k) == lower {
				return k
			}
		}
	}
	return ""
}

// recaseUnlocked changes only the letter case of a path. Keys and physical names move together so
// the server never keeps two spellings of the same object.
func (s *server) recaseUnlocked(from, to, fromPhysical, toPhysical, ifMatch string) (*fileState, string, error) {
	if st, ok := s.meta.Files[from]; ok && !st.Deleted {
		if !match(ifMatch, st.Version) {
			return &st, "", errPreconditionFailed
		}
		if err := os.Rename(fromPhysical, toPhysical); err != nil {
			return nil, "", err
		}
		s.meta.NextID++
		version := strconv.FormatInt(s.meta.NextID, 10)
		st.Version, st.ModifiedAt = version, time.Now().UTC()
		delete(s.meta.Files, from)
		s.meta.Files[to] = st
		if v, ok := s.meta.Versions[from]; ok {
			delete(s.meta.Versions, from)
			s.meta.Versions[to] = v
		}
		s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: to, From: from, Action: "rename", Version: version, Hash: st.Hash, Timestamp: st.ModifiedAt})
		return nil, version, s.saveMetaUnlocked()
	}
	dir, ok := s.meta.Directories[from]
	if !ok || dir.Deleted {
		if fi, err := os.Stat(fromPhysical); err != nil || !fi.IsDir() {
			return nil, "", os.ErrNotExist
		}
		dir = directoryState{}
	} else if !match(ifMatch, dir.Version) {
		return nil, "", errPreconditionFailed
	}
	if err := os.Rename(fromPhysical, toPhysical); err != nil {
		return nil, "", err
	}
	rekey(s.meta.Files, from, to)
	rekey(s.meta.Directories, from, to)
	rekey(s.meta.Versions, from, to)
	s.meta.NextID++
	version := strconv.FormatInt(s.meta.NextID, 10)
	dir.Version, dir.ModifiedAt = version, time.Now().UTC()
	delete(s.meta.Directories, from)
	s.meta.Directories[to] = dir
	s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: to, From: from, Action: "rename", Version: version, IsDirectory: true, Timestamp: dir.ModifiedAt})
	return nil, version, s.saveMetaUnlocked()
}

// rekey moves every entry below from/ to to/ inside m.
func rekey[V any](m map[string]V, from, to string) {
	prefix := from + "/"
	for k, v := range m {
		if strings.HasPrefix(k, prefix) {
			delete(m, k)
			m[to+"/"+k[len(prefix):]] = v
		}
	}
}

// collapseCaseDuplicatesUnlocked reduces every case-folded path to a single spelling. State written
// before path canonicalization can hold two spellings of one object; leaving them would let a stale
// spelling resurface in canonical lookups and would keep a client that cannot tell them apart from
// ever reaching a settled state.
//
// It only ever removes redundancy: tombstones that shadow another entry, live directories that are
// merged into the surviving spelling, and live files whose content hash is identical. A live file
// whose content genuinely differs is left untouched and reported, because deciding which bytes to
// discard is the user's call.
func (s *server) collapseCaseDuplicatesUnlocked() {
	s.mergeCaseDirectoriesUnlocked()
	s.mergeCaseFilesUnlocked()
	pruneCaseDuplicates(s.meta.Files, fileDeleted, fileVersion)
	pruneCaseDuplicates(s.meta.Directories, dirDeleted, dirVersion)
}

// mergeCaseDirectoriesUnlocked moves the children of a redundant directory spelling onto the
// surviving one and drops the empty directory.
func (s *server) mergeCaseDirectoriesUnlocked() {
	for _, keys := range caseGroups(s.meta.Directories, dirDeleted, dirVersion) {
		if !s.meta.Directories[keys[0]].Deleted {
			s.preferPhysicalSpelling(keys)
		}
		keep := keys[0]
		if s.meta.Directories[keep].Deleted {
			continue
		}
		for _, drop := range keys[1:] {
			if s.meta.Directories[drop].Deleted {
				continue
			}
			if err := s.mergeTreeUnlocked(drop, keep); err != nil {
				log.Printf("case merge: cannot merge %s into %s: %v", drop, keep, err)
				continue
			}
			delete(s.meta.Directories, drop)
			log.Printf("case merge: merged directory %s into %s", drop, keep)
		}
	}
}

// mergeCaseFilesUnlocked drops a redundant file spelling when both hold the same content.
func (s *server) mergeCaseFilesUnlocked() {
	for _, keys := range caseGroups(s.meta.Files, fileDeleted, fileVersion) {
		if !s.meta.Files[keys[0]].Deleted {
			s.preferPhysicalSpelling(keys)
		}
		keep := keys[0]
		kept := s.meta.Files[keep]
		if kept.Deleted {
			continue
		}
		for _, drop := range keys[1:] {
			other := s.meta.Files[drop]
			if other.Deleted {
				continue
			}
			if !samePhysical(s, keep, drop) && s.fileHashState(keep) != s.fileHashState(drop) {
				log.Printf("case conflict: %s and %s differ in content; keeping both", keep, drop)
				continue
			}
			// On a case-insensitive data volume both keys already name one file, so removing the
			// duplicate would delete the survivor. Only the state entry is redundant there.
			if !samePhysical(s, keep, drop) {
				if physical, err := s.safePath(drop, false); err == nil {
					if err := os.Remove(physical); err != nil && !errors.Is(err, os.ErrNotExist) {
						log.Printf("case merge: cannot remove duplicate %s: %v", drop, err)
						continue
					}
				}
			}
			delete(s.meta.Files, drop)
			log.Printf("case merge: dropped duplicate %s in favour of %s", drop, keep)
		}
	}
}

// samePhysical reports whether two paths resolve to one file on disk, which is what happens on a
// case-insensitive volume.
func samePhysical(s *server, a, b string) bool {
	pa, err := s.safePath(a, false)
	if err != nil {
		return false
	}
	pb, err := s.safePath(b, false)
	if err != nil {
		return false
	}
	ia, err := os.Stat(pa)
	if err != nil {
		return false
	}
	ib, err := os.Stat(pb)
	if err != nil {
		return false
	}
	return os.SameFile(ia, ib)
}

// mergeTreeUnlocked moves every entry and file below from into to, skipping paths that already exist
// under the destination with the same content. On a case-insensitive volume the two trees are one
// directory already, so only the state keys move.
func (s *server) mergeTreeUnlocked(from, to string) error {
	fromPhysical, err := s.safePath(from, false)
	if err != nil {
		return err
	}
	toPhysical, err := s.safePath(to, false)
	if err != nil {
		return err
	}
	shared := samePhysical(s, from, to)
	if !shared {
		if err := os.MkdirAll(toPhysical, 0700); err != nil {
			return err
		}
	}
	prefix := from + "/"
	conflicts := []string{}
	for key, st := range s.meta.Files {
		if !strings.HasPrefix(key, prefix) {
			continue
		}
		target := to + "/" + key[len(prefix):]
		existing, taken := s.meta.Files[target]
		if taken && !existing.Deleted && !st.Deleted {
			// Trust bytes on disk, not the possibly stale state hash, before dropping anything.
			if !samePhysical(s, target, key) && s.fileHashState(target) != s.fileHashState(key) {
				log.Printf("case conflict: %s and %s differ in content; keeping both", target, key)
				conflicts = append(conflicts, key)
				continue
			}
			if !shared {
				if source, e := s.safePath(key, false); e == nil {
					if e := os.Remove(source); e != nil && !errors.Is(e, os.ErrNotExist) {
						return e
					}
				}
			}
			delete(s.meta.Files, key)
			continue
		}
		if !st.Deleted && !shared {
			source, e := s.safePath(key, false)
			if e != nil {
				return e
			}
			destination, e := s.safePath(target, false)
			if e != nil {
				return e
			}
			if e := os.MkdirAll(filepath.Dir(destination), 0700); e != nil {
				return e
			}
			if e := os.Rename(source, destination); e != nil && !errors.Is(e, os.ErrNotExist) {
				return e
			}
		}
		delete(s.meta.Files, key)
		s.meta.Files[target] = st
		if v, ok := s.meta.Versions[key]; ok {
			delete(s.meta.Versions, key)
			s.meta.Versions[target] = append(s.meta.Versions[target], v...)
		}
	}
	for key, st := range s.meta.Directories {
		if !strings.HasPrefix(key, prefix) {
			continue
		}
		target := to + "/" + key[len(prefix):]
		delete(s.meta.Directories, key)
		if _, taken := s.meta.Directories[target]; !taken {
			s.meta.Directories[target] = st
		}
	}
	if shared {
		return nil
	}
	// Conflicting files were deliberately kept, so their tree must survive.
	for _, key := range conflicts {
		if physical, e := s.safePath(key, false); e == nil {
			if _, e := os.Stat(physical); e == nil {
				return fmt.Errorf("merge %s: source kept for conflicting content", from)
			}
		}
	}
	// The source tree holds no tracked files now; RemoveAll tolerates leftover empty subdirectories.
	if err := os.RemoveAll(fromPhysical); err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	return nil
}

// physicalSpelling reports how the filesystem actually spells a path, resolving each segment
// case-insensitively. The disk is the authority for a name, so a merge keeps the state key that
// matches it.
func (s *server) physicalSpelling(p string) (string, bool) {
	current := s.root
	out := ""
	for _, part := range strings.Split(p, "/") {
		entries, err := os.ReadDir(current)
		if err != nil {
			return "", false
		}
		found := ""
		for _, e := range entries {
			if e.Name() == part {
				found = e.Name()
				break
			}
			if strings.EqualFold(e.Name(), part) && found == "" {
				found = e.Name()
			}
		}
		if found == "" {
			return "", false
		}
		current = filepath.Join(current, found)
		if out == "" {
			out = found
		} else {
			out = out + "/" + found
		}
	}
	return out, true
}

// preferPhysicalSpelling stable-sorts keys so the spelling the filesystem uses comes first.
func (s *server) preferPhysicalSpelling(keys []string) {
	real, ok := s.physicalSpelling(keys[0])
	if !ok {
		if real, ok = s.physicalSpelling(strings.ToLower(keys[0])); !ok {
			return
		}
	}
	sort.SliceStable(keys, func(i, j int) bool {
		return keys[i] == real && keys[j] != real
	})
}

// caseGroups returns the key groups that share a case-folded spelling, each ordered with the entry
// to keep first: a live entry beats a tombstone, then the newest version wins.
func caseGroups[V any](m map[string]V, deleted func(V) bool, version func(V) string) [][]string {
	groups := map[string][]string{}
	for k := range m {
		lower := strings.ToLower(k)
		groups[lower] = append(groups[lower], k)
	}
	out := [][]string{}
	for _, keys := range groups {
		if len(keys) < 2 {
			continue
		}
		sort.Slice(keys, func(i, j int) bool {
			di, dj := deleted(m[keys[i]]), deleted(m[keys[j]])
			if di != dj {
				return !di
			}
			vi, _ := strconv.ParseInt(version(m[keys[i]]), 10, 64)
			vj, _ := strconv.ParseInt(version(m[keys[j]]), 10, 64)
			if vi != vj {
				return vi > vj
			}
			return keys[i] < keys[j]
		})
		out = append(out, keys)
	}
	sort.Slice(out, func(i, j int) bool { return out[i][0] < out[j][0] })
	return out
}

func fileDeleted(st fileState) bool       { return st.Deleted }
func fileVersion(st fileState) string     { return st.Version }
func dirDeleted(st directoryState) bool   { return st.Deleted }
func dirVersion(st directoryState) string { return st.Version }

// pruneCaseDuplicates keeps one entry per case-folded path and deletes the remaining tombstones.
func pruneCaseDuplicates[V any](m map[string]V, deleted func(V) bool, version func(V) string) {
	for _, keys := range caseGroups(m, deleted, version) {
		for _, k := range keys[1:] {
			if deleted(m[k]) {
				delete(m, k)
			}
		}
	}
}

func fileHash(path string) string {
	f, e := os.Open(path)
	if e != nil {
		return ""
	}
	defer f.Close()
	h := sha256.New()
	_, _ = io.Copy(h, f)
	return hex.EncodeToString(h.Sum(nil))
}

// fileHashState hashes the live bytes behind a state key, falling back to the recorded
// hash when the file is not on disk. Merge decisions must never trust a stale record.
func (s *server) fileHashState(path string) string {
	if p, err := s.safePath(path, false); err == nil {
		if h := fileHash(p); h != "" {
			return h
		}
	}
	return s.meta.Files[path].Hash
}

func (s *server) mutate(path, action, hash string, size int64) (fileState, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	st, _, err := s.mutateUnlocked(path, action, hash, size)
	return st, err
}
func (s *server) manifest(w http.ResponseWriter, r *http.Request) {
	if r.Method != "GET" {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	files := map[string]fileState{}
	for p, v := range s.meta.Files {
		files[p] = v
	}
	directories := map[string]directoryState{}
	for p, v := range s.meta.Directories {
		directories[p] = v
	}
	writeJSON(w, 200, map[string]any{"change_id": strconv.FormatInt(s.meta.NextID, 10), "files": files, "directories": directories})
}
func (s *server) metaEndpoint(w http.ResponseWriter, r *http.Request) {
	if r.Method != "GET" {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	writeJSON(w, 200, map[string]any{"change_id": strconv.FormatInt(s.meta.NextID, 10), "protocol": "v1", "max_upload_bytes": s.maxUpload})
}
func (s *server) changesV1(w http.ResponseWriter, r *http.Request) {
	if r.Method != "GET" {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	after, e := strconv.ParseInt(r.URL.Query().Get("after"), 10, 64)
	if r.URL.Query().Get("after") == "" {
		after = 0
	}
	if e != nil {
		errorJSON(w, 400, "invalid_after", "after must be an integer change_id")
		return
	}
	s.mu.Lock()
	out := []change{}
	for _, c := range s.meta.Changes {
		id, _ := strconv.ParseInt(c.ID, 10, 64)
		if id > after {
			out = append(out, c)
		}
	}
	current := s.meta.NextID
	// The change log is capped, so a client that has been away can ask for a cursor older than the
	// oldest retained change. Answering with an empty list would let it advance its cursor past
	// changes it never saw, silently losing them; report the gap instead so the client rebuilds
	// from a full manifest.
	oldest := current
	if len(s.meta.Changes) > 0 {
		oldest, _ = strconv.ParseInt(s.meta.Changes[0].ID, 10, 64)
	}
	truncated := after+1 < oldest && after < current
	if len(s.meta.Changes) == 0 {
		truncated = after < current
	}
	// A cursor ahead of the current id means this server no longer holds the history that cursor
	// came from, typically after restoring an older backup. It cannot replay the gap, so ask the
	// client for a full rebuild instead of confirming a position it never reached.
	if after > current {
		truncated = true
	}
	s.mu.Unlock()
	writeJSON(w, 200, map[string]any{"changes": out, "change_id": strconv.FormatInt(current, 10), "oldest_change_id": strconv.FormatInt(oldest, 10), "truncated": truncated})
}

func (s *server) v1File(w http.ResponseWriter, r *http.Request) {
	path, e := cleanPath(strings.TrimPrefix(r.URL.Path, "/api/v1/files/"))
	if e != nil || path == "" {
		errorJSON(w, 400, "invalid_path", "invalid path")
		return
	}
	path = s.canonical(path)
	p, pathErr := s.safePath(path, false)
	if pathErr != nil {
		errorJSON(w, 400, "invalid_path", "invalid path")
		return
	}
	switch r.Method {
	case "GET":
		s.mu.Lock()
		st, ok := s.meta.Files[path]
		s.mu.Unlock()
		if !ok || st.Deleted {
			errorJSON(w, 404, "not_found", "file not found")
			return
		}
		if h := r.Header.Get("If-Match"); h != "" && !match(h, st.Version) {
			preconditionErrorJSON(w, "condition does not match current state", &st)
			return
		}
		w.Header().Set("ETag", quote(st.Version))
		// A browser would otherwise reuse the previous bytes from its own cache after an update.
		w.Header().Set("Cache-Control", "no-cache")
		if match(r.Header.Get("If-None-Match"), st.Version) {
			w.WriteHeader(http.StatusNotModified)
			return
		}
		http.ServeFile(w, r, p)
	case "PUT":
		if r.Header.Get("If-Match") == "" && r.Header.Get("If-None-Match") != "*" {
			errorJSON(w, http.StatusPreconditionRequired, "precondition_required", "If-Match or If-None-Match: * is required")
			return
		}
		if s.exceedsUpload(r.ContentLength) {
			errorJSON(w, 413, "upload_too_large", "upload exceeds limit")
			return
		}
		dir := filepath.Dir(p)
		if e = os.MkdirAll(dir, 0700); e != nil {
			errorJSON(w, 500, "storage_error", "cannot create directory")
			return
		}
		tmp, e := os.CreateTemp(dir, ".upload-")
		if e != nil {
			errorJSON(w, 500, "storage_error", "cannot create temporary file")
			return
		}
		n, e := io.Copy(tmp, s.uploadReader(r.Body))
		tmp.Close()
		defer os.Remove(tmp.Name())
		if e != nil {
			errorJSON(w, 500, "storage_error", "cannot store upload")
			return
		}
		if s.exceedsUpload(n) {
			errorJSON(w, 413, "upload_too_large", "upload exceeds limit")
			return
		}
		h := fileHash(tmp.Name())
		ns, current, e := s.commitV1Put(path, p, tmp.Name(), h, n, r.Header.Get("If-Match"), r.Header.Get("If-None-Match"))
		if errors.Is(e, errPreconditionFailed) {
			preconditionErrorJSON(w, "condition does not match current state", current)
			return
		}
		if e != nil {
			errorJSON(w, 500, "storage_error", "cannot store file or persist state")
			return
		}
		w.Header().Set("ETag", quote(ns.Version))
		writeJSON(w, 200, map[string]any{"path": path, "version": ns.Version, "size": n, "hash": h})
	case "DELETE":
		if r.Header.Get("If-Match") == "" {
			errorJSON(w, http.StatusPreconditionRequired, "precondition_required", "If-Match is required")
			return
		}
		ns, current, e := s.commitV1Delete(path, p, r.Header.Get("If-Match"))
		if errors.Is(e, errPreconditionFailed) {
			preconditionErrorJSON(w, "If-Match does not match current state", current)
			return
		}
		if errors.Is(e, os.ErrNotExist) {
			errorJSON(w, 404, "not_found", "file not found")
			return
		}
		if e != nil {
			errorJSON(w, 500, "delete_failed", "cannot delete file or persist state")
			return
		}
		writeJSON(w, 200, map[string]any{"success": true, "version": ns.Version})
	default:
		errorJSON(w, 405, "method_not_allowed", "GET, PUT, or DELETE required")
	}
}

func (s *server) resumableUpload(w http.ResponseWriter, r *http.Request) {
	s.uploadMu.Lock()
	defer s.uploadMu.Unlock()
	dir := filepath.Join(s.stateDir, "uploads")
	if err := os.MkdirAll(dir, 0700); err != nil {
		errorJSON(w, 500, "storage_error", "cannot access upload sessions")
		return
	}
	s.cleanupUploads(dir)
	id := strings.TrimPrefix(r.URL.Path, "/api/v1/uploads/")
	if r.URL.Path == "/api/v1/uploads" {
		id = ""
	}
	if id == "" {
		if r.Method != http.MethodPost {
			errorJSON(w, 405, "method_not_allowed", "POST required")
			return
		}
		var in uploadSession
		if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil {
			errorJSON(w, 400, "invalid_json", "path and size required")
			return
		}
		path, err := cleanPath(in.Path)
		if err != nil || path == "" {
			errorJSON(w, 400, "invalid_path", "invalid path")
			return
		}
		path = s.canonical(path)
		if _, err = s.safePath(path, false); err != nil {
			errorJSON(w, 400, "invalid_path", "invalid path")
			return
		}
		if in.Size <= 0 || s.exceedsUpload(in.Size) {
			errorJSON(w, 413, "upload_too_large", "upload exceeds limit")
			return
		}
		b := make([]byte, 16)
		if _, err = rand.Read(b); err != nil {
			errorJSON(w, 500, "storage_error", "cannot create upload session")
			return
		}
		id = hex.EncodeToString(b)
		in.Path, in.CreatedAt = path, time.Now().UTC()
		meta, _ := json.Marshal(in)
		if err = os.WriteFile(filepath.Join(dir, id+".json"), meta, 0600); err == nil {
			err = os.WriteFile(filepath.Join(dir, id+".data"), nil, 0600)
		}
		if err != nil {
			os.Remove(filepath.Join(dir, id+".json"))
			errorJSON(w, 500, "storage_error", "cannot create upload session")
			return
		}
		writeJSON(w, 201, map[string]any{"id": id, "path": path, "size": in.Size, "offset": 0})
		return
	}
	if len(id) != 32 {
		errorJSON(w, 404, "not_found", "upload session not found")
		return
	}
	if _, err := hex.DecodeString(id); err != nil {
		errorJSON(w, 404, "not_found", "upload session not found")
		return
	}
	metaPath, dataPath := filepath.Join(dir, id+".json"), filepath.Join(dir, id+".data")
	b, err := os.ReadFile(metaPath)
	var session uploadSession
	if err != nil || json.Unmarshal(b, &session) != nil {
		errorJSON(w, 404, "not_found", "upload session not found")
		return
	}
	info, err := os.Stat(dataPath)
	if err != nil {
		errorJSON(w, 404, "not_found", "upload session not found")
		return
	}
	if r.Method == http.MethodDelete {
		os.Remove(metaPath)
		os.Remove(dataPath)
		w.WriteHeader(http.StatusNoContent)
		return
	}
	if r.Method == http.MethodGet {
		writeJSON(w, 200, map[string]any{"id": id, "path": session.Path, "size": session.Size, "offset": info.Size()})
		return
	}
	if r.Method != http.MethodPut {
		errorJSON(w, 405, "method_not_allowed", "GET, PUT, or DELETE required")
		return
	}
	if info.Size() < session.Size {
		start, end, total, ok := parseContentRange(r.Header.Get("Content-Range"))
		if !ok || start != info.Size() || total != session.Size || end < start || end >= total {
			errorJSON(w, 409, "invalid_range", "chunk must start at current offset and match session size")
			return
		}
		want := end - start + 1
		if r.ContentLength >= 0 && r.ContentLength != want {
			errorJSON(w, 400, "invalid_range", "chunk length does not match Content-Range")
			return
		}
		if end+1 == total && r.Header.Get("If-Match") == "" && r.Header.Get("If-None-Match") != "*" {
			errorJSON(w, http.StatusPreconditionRequired, "precondition_required", "commit requires If-Match or If-None-Match: *")
			return
		}
		f, err := os.OpenFile(dataPath, os.O_WRONLY|os.O_APPEND, 0600)
		if err == nil {
			var n int64
			n, err = io.Copy(f, io.LimitReader(r.Body, want+1))
			if closeErr := f.Close(); err == nil {
				err = closeErr
			}
			if err == nil && n != want {
				err = io.ErrUnexpectedEOF
			}
		}
		if err != nil {
			_ = os.Truncate(dataPath, start)
			errorJSON(w, 400, "invalid_chunk", "cannot store complete chunk")
			return
		}
		if end+1 < total {
			writeJSON(w, 200, map[string]any{"id": id, "offset": end + 1, "size": total})
			return
		}
	} else if info.Size() != session.Size {
		errorJSON(w, 409, "invalid_range", "upload session exceeds declared size")
		return
	} else if r.Header.Get("If-Match") == "" && r.Header.Get("If-None-Match") != "*" {
		errorJSON(w, http.StatusPreconditionRequired, "precondition_required", "commit requires If-Match or If-None-Match: *")
		return
	}
	destination, err := s.safePath(session.Path, false)
	if err != nil || os.MkdirAll(filepath.Dir(destination), 0700) != nil {
		errorJSON(w, 500, "storage_error", "cannot create destination directory")
		return
	}
	tmp, err := os.CreateTemp(filepath.Dir(destination), ".upload-")
	if err == nil {
		var source *os.File
		source, err = os.Open(dataPath)
		if err == nil {
			_, err = io.Copy(tmp, source)
			source.Close()
		}
		if closeErr := tmp.Close(); err == nil {
			err = closeErr
		}
	}
	if err != nil {
		if tmp != nil {
			os.Remove(tmp.Name())
		}
		errorJSON(w, 500, "storage_error", "cannot prepare upload")
		return
	}
	defer os.Remove(tmp.Name())
	hash := fileHash(dataPath)
	st, current, err := s.commitV1Put(session.Path, destination, tmp.Name(), hash, session.Size, r.Header.Get("If-Match"), r.Header.Get("If-None-Match"))
	if errors.Is(err, errPreconditionFailed) {
		preconditionErrorJSON(w, "condition does not match current state", current)
		return
	}
	if err != nil {
		errorJSON(w, 500, "storage_error", "cannot store file or persist state")
		return
	}
	os.Remove(metaPath)
	os.Remove(dataPath)
	w.Header().Set("ETag", quote(st.Version))
	writeJSON(w, 200, map[string]any{"path": session.Path, "version": st.Version, "size": session.Size, "hash": hash})
}

func parseContentRange(value string) (int64, int64, int64, bool) {
	var start, end, total int64
	_, err := fmt.Sscanf(value, "bytes %d-%d/%d", &start, &end, &total)
	return start, end, total, err == nil && start >= 0 && total > 0
}

func (s *server) cleanupUploads(dir string) {
	entries, _ := os.ReadDir(dir)
	cutoff := time.Now().Add(-24 * time.Hour)
	for _, entry := range entries {
		info, err := entry.Info()
		if err == nil && info.ModTime().Before(cutoff) {
			_ = os.Remove(filepath.Join(dir, entry.Name()))
		}
	}
}

func (s *server) v1Rename(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		w.Header().Set("Allow", "POST")
		errorJSON(w, 405, "method_not_allowed", "POST required")
		return
	}
	var in struct {
		From    string `json:"from"`
		To      string `json:"to"`
		Version string `json:"version"`
	}
	if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil {
		errorJSON(w, 400, "invalid_json", "rename body is invalid")
		return
	}
	from, e1 := cleanPath(in.From)
	to, e2 := cleanPath(in.To)
	if e1 != nil || e2 != nil || from == "" || to == "" || from == to {
		errorJSON(w, 400, "invalid_path", "from and to must be different safe paths")
		return
	}
	from = s.canonical(from)
	// Only the leaf of the destination is taken literally: its parents must reuse the stored
	// spelling so a rename cannot fork a second directory that differs only by case.
	if i := strings.LastIndex(to, "/"); i > 0 {
		to = s.canonicalDir(to[:i]) + to[i:]
	}
	fromPhysical, e1 := s.safePath(from, false)
	toPhysical, e2 := s.safePath(to, false)
	if e1 != nil || e2 != nil {
		errorJSON(w, 400, "invalid_path", "invalid rename path")
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	if from == to {
		st, ok := s.meta.Files[to]
		if !ok {
			if dir, isDir := s.meta.Directories[to]; isDir {
				writeJSON(w, 200, map[string]any{"from": from, "to": to, "from_version": dir.Version, "version": dir.Version})
				return
			}
			errorJSON(w, 404, "not_found", "path not found")
			return
		}
		writeJSON(w, 200, map[string]any{"from": from, "to": to, "from_version": st.Version, "version": st.Version, "hash": st.Hash})
		return
	}
	// A rename that only changes letter case keeps its own entry as the destination; any other
	// spelling already in use would collide on a case-insensitive client filesystem.
	if collision := s.caseCollisionUnlocked(to, true); collision != "" && collision != from {
		preconditionErrorJSON(w, "destination already exists under a different case", nil)
		return
	}
	if strings.EqualFold(from, to) {
		st, version, e := s.recaseUnlocked(from, to, fromPhysical, toPhysical, in.Version)
		if errors.Is(e, errPreconditionFailed) {
			preconditionErrorJSON(w, "source version does not match", st)
			return
		}
		if errors.Is(e, os.ErrNotExist) {
			errorJSON(w, 404, "not_found", "path not found")
			return
		}
		if e != nil {
			errorJSON(w, 500, "rename_failed", "cannot change path case")
			return
		}
		writeJSON(w, 200, map[string]any{"from": from, "to": to, "from_version": version, "version": version})
		return
	}

	// Check if source is a directory
	if dir, isDir := s.meta.Directories[from]; isDir {
		if dir.Deleted || !match(in.Version, dir.Version) {
			preconditionErrorJSON(w, "source version does not match", nil)
			return
		}
	} else if fi, e := os.Stat(fromPhysical); e == nil && fi.IsDir() {
		// Folder exists physically but not in state — create state entry
		s.meta.NextID++
		ver := strconv.FormatInt(s.meta.NextID, 10)
		s.meta.Directories[from] = directoryState{Version: ver, Deleted: false, ModifiedAt: time.Now().UTC()}
		dir = s.meta.Directories[from]
	} else {
		// File rename
		old, ok := s.meta.Files[from]
		target, targetOK := s.meta.Files[to]
		if !ok || old.Deleted || !match(in.Version, old.Version) {
			preconditionErrorJSON(w, "source version does not match", statePointer(old, ok))
			return
		}
		if targetOK && !target.Deleted {
			preconditionErrorJSON(w, "destination already exists", &target)
			return
		}
		if e := os.MkdirAll(filepath.Dir(toPhysical), 0700); e != nil {
			errorJSON(w, 500, "storage_error", "cannot create destination directory")
			return
		}
		if e := os.Rename(fromPhysical, toPhysical); e != nil {
			errorJSON(w, 500, "rename_failed", "cannot rename file")
			return
		}
		// One move row says exactly what happened. A delete row for the source would reach another
		// device first and remove the file there, leaving the move row with nothing to move: the file
		// stayed gone until a full reconcile pulled it back. The source keeps its tombstone state (so
		// the name is free and re-creatable) but publishes no change of its own.
		s.meta.NextID++
		tombstone := strconv.FormatInt(s.meta.NextID, 10)
		s.meta.Files[from] = fileState{Version: tombstone, Hash: old.Hash, Size: old.Size, Deleted: true, ModifiedAt: time.Now().UTC()}
		s.meta.Files[to] = old
		s.meta.NextID++
		id := strconv.FormatInt(s.meta.NextID, 10)
		s.meta.Changes = append(s.meta.Changes, change{ID: id, Path: to, From: from, Action: "rename", Version: old.Version, Hash: old.Hash, Timestamp: time.Now().UTC()})
		// The response version is the file's own version, which the move did not change. Returning the
		// move id made the client record a version the manifest never reports, so its next delete or
		// edit answered 412 ("current version 1, If-Match 3") and was only repaired by a later cycle.
		if e := s.saveMetaUnlocked(); e != nil {
			errorJSON(w, 500, "storage_error", "cannot persist rename")
			return
		}
		// The bytes were only moved, not replaced, so the history belongs to the new name. Leaving
		// it under the old path would orphan every blob: the tombstone is neither recycled nor
		// explicit, so the trash purge never reclaims them.
		if versions, ok := s.meta.Versions[from]; ok {
			delete(s.meta.Versions, from)
			s.meta.Versions[to] = versions
		}
		writeJSON(w, 200, map[string]any{"from": from, "to": to, "from_version": old.Version, "version": old.Version, "hash": old.Hash})
		return
	}
	// Only a live folder is a collision. A tombstone at the destination meant the folder is back:
	// refusing here made every move into a previously deleted folder fail with a 412.
	if dest, exists := s.meta.Directories[to]; exists && !dest.Deleted {
		preconditionErrorJSON(w, "destination already exists", nil)
		return
	}
	if e := os.MkdirAll(filepath.Dir(toPhysical), 0700); e != nil {
		errorJSON(w, 500, "storage_error", "cannot create destination directory")
		return
	}
	// A deleted folder can still be on disk. The tombstone says the name is free, so the leftover
	// is removed first; otherwise the move into that name fails every time.
	if prior, exists := s.meta.Directories[to]; exists && prior.Deleted {
		if e := os.RemoveAll(toPhysical); e != nil {
			errorJSON(w, 500, "rename_failed", "cannot clear the deleted destination")
			return
		}
	}
	if e := os.Rename(fromPhysical, toPhysical); e != nil {
		errorJSON(w, 500, "rename_failed", "cannot rename folder")
		return
	}
	// Update directory state
	prefix := from + "/"
	prefixTo := to + "/"
	// Rename all files inside the folder
	for path, st := range s.meta.Files {
		if strings.HasPrefix(path, prefix) {
			newPath := prefixTo + path[len(prefix):]
			s.meta.Files[newPath] = st
			delete(s.meta.Files, path)
		}
	}
	// Rename all subdirectories
	for path, ds := range s.meta.Directories {
		if strings.HasPrefix(path, prefix) {
			newPath := prefixTo + path[len(prefix):]
			s.meta.Directories[newPath] = ds
			delete(s.meta.Directories, path)
		}
	}
	// The version history moves with the bytes, or every archived blob strands under a path that
	// no longer exists.
	rekey(s.meta.Versions, from, to)
	// Only the destination is announced as a move; the emptied source is announced last, after its
	// children have moved out, so a second device never sees a folder delete while they are still in
	// it. Its tombstone is written once, at the end, with the change row that belongs to it.
	now := time.Now().UTC()

	s.meta.NextID++
	createVer := strconv.FormatInt(s.meta.NextID, 10)
	s.meta.Directories[to] = directoryState{Version: createVer, Deleted: false, ModifiedAt: now}
	s.meta.Changes = append(s.meta.Changes, change{ID: createVer, Path: to, Action: "mkdir", Version: createVer, IsDirectory: true, Timestamp: now})

	// The moved children need their own rows. Without them a client applying only the folder rows
	// keeps every file under the old prefix while the server reports the new one, and the two sides
	// stay apart until a full reconcile. Directories come first so every destination folder exists
	// by the time a file moves into it; sorting puts parents ahead of their own children.
	//
	// Each row gets its own change id: a client filters on `id > cursor`, so reusing the child's
	// existing version — always older than the cursor — would make the row invisible. The child's
	// version itself is untouched, since the bytes did not change.
	subdirs := make([]string, 0, len(s.meta.Directories))
	for path := range s.meta.Directories {
		// `to` itself already has its own mkdir row above; a second row would ask the client to move
		// a source that no longer exists. A tombstone under the destination was already deleted, so
		// there is nothing to move: a row for it only makes every client report a stale rename.
		if path == to || s.meta.Directories[path].Deleted || !strings.HasPrefix(path, prefixTo) {
			continue
		}
		subdirs = append(subdirs, path)
	}
	sort.Strings(subdirs)
	for _, path := range subdirs {
		ds := s.meta.Directories[path]
		s.meta.NextID++
		id := strconv.FormatInt(s.meta.NextID, 10)
		fromPath := from + "/" + strings.TrimPrefix(path, prefixTo)
		s.meta.Changes = append(s.meta.Changes, change{ID: id, Path: path, From: fromPath, Action: "rename", Version: ds.Version, IsDirectory: true, Timestamp: now})
	}
	childFiles := make([]string, 0, len(s.meta.Files))
	for path := range s.meta.Files {
		// Same rule as the subdirectories: a row is only a move when the child is still live.
		if s.meta.Files[path].Deleted || !strings.HasPrefix(path, prefixTo) {
			continue
		}
		childFiles = append(childFiles, path)
	}
	sort.Strings(childFiles)
	for _, path := range childFiles {
		st := s.meta.Files[path]
		s.meta.NextID++
		id := strconv.FormatInt(s.meta.NextID, 10)
		fromPath := from + "/" + strings.TrimPrefix(path, prefixTo)
		s.meta.Changes = append(s.meta.Changes, change{ID: id, Path: path, From: fromPath, Action: "rename", Version: st.Version, Hash: st.Hash, Timestamp: now})
	}
	// The emptied source folder is announced last, after every child has moved out of it. Announcing
	// it first made a second device treat the move as a folder delete while the children were still
	// inside; announcing it not at all left the old folder on every device until a full reconcile.
	// By the time this row is applied the folder is empty, so the client removes exactly that.
	s.meta.NextID++
	sourceTombstone := strconv.FormatInt(s.meta.NextID, 10)
	s.meta.Directories[from] = directoryState{Version: sourceTombstone, Deleted: true, ModifiedAt: now}
	s.meta.Changes = append(s.meta.Changes, change{ID: sourceTombstone, Path: from, Action: "delete", Version: sourceTombstone, IsDirectory: true, Timestamp: now})

	if e := s.saveMetaUnlocked(); e != nil {
		errorJSON(w, 500, "storage_error", "cannot persist rename")
		return
	}
		// from_version is the destination's version, exactly like the file move above: the client
	// records its new folder entry from the same value it would use for a follow-up delete.
	writeJSON(w, 200, map[string]any{"from": from, "to": to, "from_version": createVer, "version": createVer})
	return
}

func (s *server) v1Folder(w http.ResponseWriter, r *http.Request) {
	var rawPath string
	if r.Method == http.MethodPost {
		var in struct {
			Path string `json:"path"`
		}
		if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil {
			errorJSON(w, 400, "invalid_json", "folder body is invalid")
			return
		}
		rawPath = in.Path
	} else if r.Method == http.MethodDelete {
		rawPath = r.URL.Query().Get("path")
		if r.Header.Get("If-Match") == "" {
			errorJSON(w, http.StatusPreconditionRequired, "precondition_required", "If-Match is required")
			return
		}
	} else {
		w.Header().Set("Allow", "POST, DELETE")
		errorJSON(w, 405, "method_not_allowed", "POST or DELETE required")
		return
	}
	path, err := cleanPath(rawPath)
	if err != nil || path == "" {
		errorJSON(w, 400, "invalid_path", "invalid folder path")
		return
	}
	path = s.canonicalDir(path)
	physical, err := s.safePath(path, false)
	if err != nil {
		errorJSON(w, 400, "invalid_path", err.Error())
		return
	}
	if r.Method == http.MethodPost {
		state, err := s.commitFolderCreate(path, physical)
		if err != nil {
			errorJSON(w, 500, "storage_error", "cannot create folder or persist state")
			return
		}
		w.Header().Set("ETag", quote(state.Version))
		writeJSON(w, 201, map[string]any{"path": path, "is_directory": true, "version": state.Version})
		return
	}
	state, current, err := s.commitFolderDelete(path, physical, r.Header.Get("If-Match"))
	if errors.Is(err, errPreconditionFailed) {
		directoryPreconditionErrorJSON(w, "If-Match does not match current state", current)
		return
	}
	if errors.Is(err, os.ErrNotExist) {
		errorJSON(w, 404, "not_found", "folder not found")
		return
	}
	if err != nil {
		errorJSON(w, 500, "delete_failed", "cannot delete folder or persist state")
		return
	}
	writeJSON(w, 200, map[string]any{"success": true, "version": state.Version})
}

var errPreconditionFailed = errors.New("precondition failed")

func (s *server) commitFolderCreate(path, physical string) (directoryState, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if err := os.MkdirAll(physical, 0700); err != nil {
		return directoryState{}, err
	}
	return s.mutateDirectoryUnlocked(path, false)
}

func (s *server) commitFolderDelete(path, physical, ifMatch string) (directoryState, *directoryState, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	current, exists := s.meta.Directories[path]
	if !exists || current.Deleted {
		return directoryState{}, directoryStatePointer(current, exists), os.ErrNotExist
	}
	if !match(ifMatch, current.Version) {
		return directoryState{}, &current, errPreconditionFailed
	}
	if err := s.deleteTreeUnlocked(path, physical); err != nil {
		return directoryState{}, nil, err
	}
	// One save for both the delete row and its recycle flags. mutateDirectoryUnlocked already
	// persisted the tombstone; a second save that failed left a deleted folder with no Recycled and
	// no Explicit flag — present in the tree, invisible in the recycle bin, and never purged.
	s.meta.NextID++
	version := strconv.FormatInt(s.meta.NextID, 10)
	state := directoryState{Version: version, Deleted: true, Recycled: true, Explicit: true, ModifiedAt: time.Now().UTC()}
	s.meta.Directories[path] = state
	s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: path, Action: "delete", Version: version, IsDirectory: true, Timestamp: state.ModifiedAt})
	return state, &current, s.saveMetaUnlocked()
}

// deleteTreeUnlocked recycles every file below physical, then removes the tree.
// Content is archived before anything is deleted so a failure leaves the tree intact.
func (s *server) deleteTreeUnlocked(root, physical string) error {
	type target struct {
		path, physical string
		state          fileState
	}
	var files []target
	var dirs []string
	walked := map[string]bool{}
	err := filepath.Walk(physical, func(p string, info os.FileInfo, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		rel, relErr := filepath.Rel(s.root, p)
		if relErr != nil {
			return relErr
		}
		path := filepath.ToSlash(rel)
		if info.IsDir() {
			if path != root {
				dirs = append(dirs, path)
			}
			return nil
		}
		if !info.Mode().IsRegular() {
			return nil
		}
		st, ok := s.meta.Files[path]
		if !ok || st.Deleted || st.Hash == "" {
			hash := fileHash(p)
			if hash == "" {
				return fmt.Errorf("cannot hash %s", path)
			}
			s.meta.NextID++
			st = fileState{Version: strconv.FormatInt(s.meta.NextID, 10), Hash: hash, Size: info.Size(), ModifiedAt: info.ModTime().UTC()}
		}
		walked[path] = true
		files = append(files, target{path: path, physical: p, state: st})
		return nil
	})
	// A folder whose directory is already gone (removed outside NoDrive, or an earlier attempt that
	// got halfway) must still be deletable. Walking it reported 404 and left a live folder row that
	// answered 404 to every later delete, so a folder could never be removed again.
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	// The state can know about children the disk does not: a row whose bytes vanished still has to
	// be retired with the folder, or it stays live under a deleted parent and can never be deleted.
	// Their content is archived from version history when any is left, which is why these go through
	// the same archive step.
	extra := make([]string, 0)
	for path, st := range s.meta.Files {
		if !st.Deleted && subtreeOf(path, root) && !walked[path] {
			extra = append(extra, path)
		}
	}
	sort.Strings(extra)
	for _, path := range extra {
		files = append(files, target{path: path, state: s.meta.Files[path]})
	}
	for path, dir := range s.meta.Directories {
		if !dir.Deleted && path != root && subtreeOf(path, root) && !contains(dirs, path) {
			dirs = append(dirs, path)
		}
	}
	nextID := s.meta.NextID
	added := map[string]int{}
	for _, f := range files {
		before := len(s.meta.Versions[f.path])
		// A child whose bytes are gone everywhere has nothing to archive; it is still retired below.
		if err = s.archiveUnlocked(f.path, f.physical, f.state); err != nil && !errors.Is(err, errNothingToArchive) {
			for path, count := range added {
				s.meta.Versions[path] = s.meta.Versions[path][:count]
				if len(s.meta.Versions[path]) == 0 {
					delete(s.meta.Versions, path)
				}
			}
			s.meta.NextID = nextID
			// break the error chain so a missing versions dir is not reported as 404
			return fmt.Errorf("archive %s: %v", f.path, err)
		}
		if _, ok := added[f.path]; !ok {
			added[f.path] = before
		}
	}
	if err = os.RemoveAll(physical); err != nil && !errors.Is(err, os.ErrNotExist) {
		return fmt.Errorf("remove %s: %v", root, err)
	}
	now := time.Now().UTC()
	for _, f := range files {
		s.meta.NextID++
		version := strconv.FormatInt(s.meta.NextID, 10)
		s.meta.Files[f.path] = fileState{Version: version, Deleted: true, Recycled: true, ModifiedAt: now}
		s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: f.path, Action: "delete", Version: version, Timestamp: now})
	}
	for i := len(dirs) - 1; i >= 0; i-- {
		s.meta.NextID++
		version := strconv.FormatInt(s.meta.NextID, 10)
		s.meta.Directories[dirs[i]] = directoryState{Version: version, Deleted: true, Recycled: true, ModifiedAt: now}
		s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: dirs[i], Action: "delete", Version: version, IsDirectory: true, Timestamp: now})
	}
	return nil
}

func (s *server) mutateDirectoryUnlocked(path string, deleted bool) (directoryState, error) {
	s.meta.NextID++
	version := strconv.FormatInt(s.meta.NextID, 10)
	state := directoryState{Version: version, Deleted: deleted, ModifiedAt: time.Now().UTC()}
	s.meta.Directories[path] = state
	action := "mkdir"
	if deleted {
		action = "delete"
	}
	s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: path, Action: action, Version: version, IsDirectory: true, Timestamp: state.ModifiedAt})
	return state, s.saveMetaUnlocked()
}

func directoryStatePointer(state directoryState, exists bool) *directoryState {
	if !exists {
		return nil
	}
	return &state
}

func directoryPreconditionErrorJSON(w http.ResponseWriter, message string, current *directoryState) {
	body := map[string]any{"error": "precondition_failed", "message": message, "code": http.StatusPreconditionFailed, "current": current}
	if current != nil {
		body["version"] = current.Version
	}
	writeJSON(w, http.StatusPreconditionFailed, body)
}

func (s *server) commitV1Put(path, destination, temporary, hash string, size int64, ifMatch, ifNoneMatch string) (fileState, *fileState, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	current, exists := s.meta.Files[path]
	if ifMatch != "" {
		if !exists || !match(ifMatch, current.Version) {
			return fileState{}, statePointer(current, exists), errPreconditionFailed
		}
	} else if ifNoneMatch == "*" && exists && !current.Deleted {
		// A tombstone is not a live occupant: recreating a path this server has tombstoned is the
		// normal way a deleted file comes back. Refusing it left both sides stuck, because no
		// version is obtainable for a deleted entry to retry with.
		return fileState{}, &current, errPreconditionFailed
	}

	if exists && !current.Deleted {
		// A row whose bytes and version blobs are all gone has nothing to keep. This is not a data
		// loss: it means the content vanished outside NoDrive, and refusing the upload left the
		// row unreadable forever (GET 404, DELETE 404, PUT 500).
		if err := s.archiveUnlocked(path, destination, current); err != nil && !errors.Is(err, errNothingToArchive) {
			return fileState{}, nil, err
		}
		if err := os.Remove(destination); err != nil && !errors.Is(err, os.ErrNotExist) {
			return fileState{}, nil, err
		}
	}
	if err := os.Rename(temporary, destination); err != nil {
		return fileState{}, nil, err
	}
	s.reviveAncestorsUnlocked(path)
	return s.mutateUnlocked(path, "upload", hash, size)
}

func (s *server) commitV1Delete(path, destination, ifMatch string) (fileState, *fileState, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	current, exists := s.meta.Files[path]
	if !exists {
		return fileState{}, statePointer(current, exists), os.ErrNotExist
	}
	if !match(ifMatch, current.Version) {
		return fileState{}, &current, errPreconditionFailed
	}
	if current.Deleted {
		return fileState{}, &current, os.ErrNotExist
	}
	// A failed archive leaves the row live on purpose: a retried delete would otherwise mark the
	// file deleted with no content kept anywhere, and the file would quietly cease to exist.
	// Nothing-to-archive is the one exception: those bytes are already gone everywhere, so the row
	// is retired instead of staying live-but-unreadable forever.
	if err := s.archiveUnlocked(path, destination, current); err != nil && !errors.Is(err, errNothingToArchive) {
		return fileState{}, nil, err
	}
	if err := os.Remove(destination); err != nil && !errors.Is(err, os.ErrNotExist) {
		return fileState{}, nil, err
	}
	st, previous, err := s.mutateUnlocked(path, "delete", "", 0)
	if err == nil {
		st.Recycled = true
		st.Explicit = true
		s.meta.Files[path] = st
		err = s.saveMetaUnlocked()
	}
	return st, previous, err
}

func (s *server) mutateUnlocked(path, action, hash string, size int64) (fileState, *fileState, error) {
	s.meta.NextID++
	v := strconv.FormatInt(s.meta.NextID, 10)
	st := fileState{Version: v, Hash: hash, Size: size, ModifiedAt: time.Now().UTC(), Deleted: action == "delete"}
	s.meta.Files[path] = st
	s.meta.Changes = append(s.meta.Changes, change{ID: v, Path: path, Action: action, Version: v, Hash: hash, Timestamp: st.ModifiedAt})
	return st, nil, s.saveMetaUnlocked()
}

func statePointer(st fileState, exists bool) *fileState {
	if !exists {
		return nil
	}
	return &st
}

func preconditionErrorJSON(w http.ResponseWriter, message string, current *fileState) {
	body := map[string]any{"error": "precondition_failed", "message": message, "code": http.StatusPreconditionFailed, "current": current}
	if current != nil {
		body["version"] = current.Version
	}
	writeJSON(w, http.StatusPreconditionFailed, body)
}
func quote(v string) string  { return `"` + v + `"` }
func match(h, v string) bool { return h == v || h == quote(v) || h == "*" }
func conditional(r *http.Request, v string) bool {
	if h := r.Header.Get("If-Match"); h != "" && !match(h, v) {
		return false
	}
	if h := r.Header.Get("If-None-Match"); h == "*" {
		return false
	}
	return true
}

// Legacy handlers retain their original shapes but now update the durable versioned state.
// parentDir is the folder a path sits in, "" at the root.
func parentDir(path string) string {
	if i := strings.LastIndex(path, "/"); i >= 0 {
		return path[:i]
	}
	return ""
}

// pathName is the last segment of a path.
func pathName(path string) string {
	return path[strings.LastIndex(path, "/")+1:]
}

func (s *server) list(w http.ResponseWriter, r *http.Request) {
	if r.Method != "GET" {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	p, e := s.safePath(r.URL.Query().Get("path"), true)
	if e != nil {
		errorJSON(w, 404, "not_found", "directory not found")
		return
	}
	out := []map[string]any{}
	// The listing is read from state, not the disk: a delete that could not finish still marks the
	// entry deleted, and the folder on disk may simply not be there yet.
	s.mu.Lock()
	rootDir := p == s.root
	for path, st := range s.meta.Files {
		if st.Deleted || parentDir(path) != strings.Trim(r.URL.Query().Get("path"), "/") && !(rootDir && !strings.Contains(path, "/")) {
			continue
		}
		out = append(out, map[string]any{"name": pathName(path), "path": path, "is_directory": false, "version": st.Version, "etag": quote(st.Version), "hash": st.Hash, "size": st.Size, "modified_at": st.ModifiedAt, "comments": len(s.meta.Comments[path])})
	}
	for path, dir := range s.meta.Directories {
		if dir.Deleted || parentDir(path) != strings.Trim(r.URL.Query().Get("path"), "/") && !(rootDir && !strings.Contains(path, "/")) {
			continue
		}
		out = append(out, map[string]any{"name": pathName(path), "path": path, "is_directory": true, "version": dir.Version, "etag": quote(dir.Version), "size": int64(0), "modified_at": dir.ModifiedAt})
	}
	s.mu.Unlock()
	if es, err := os.ReadDir(p); err == nil {
		for _, x := range es {
			if strings.HasPrefix(strings.ToLower(x.Name()), ".nodrive") || strings.HasPrefix(x.Name(), ".upload-") {
				continue
			}
			rel, _ := filepath.Rel(s.root, filepath.Join(p, x.Name()))
			path := filepath.ToSlash(rel)
			s.mu.Lock()
			st := s.meta.Files[path]
			if x.IsDir() {
				if dir, ok := s.meta.Directories[path]; ok {
					st = fileState{Version: dir.Version, Deleted: dir.Deleted}
				} else {
					st = fileState{}
				}
			}
			s.mu.Unlock()
			if st.Deleted {
				continue
			}
			i, _ := x.Info()
			item := map[string]any{"name": x.Name(), "path": path, "is_directory": x.IsDir(), "version": st.Version, "etag": quote(st.Version), "hash": st.Hash}
			if i != nil {
				item["size"] = i.Size()
				item["modified_at"] = i.ModTime()
			}
			out = append(out, item)
		}
	}
	seen := map[string]bool{}
	unique := out[:0]
	for _, item := range out {
		key := item["path"].(string)
		if seen[strings.ToLower(key)] {
			continue
		}
		seen[strings.ToLower(key)] = true
		unique = append(unique, item)
	}
	out = unique
	writeJSON(w, 200, map[string]any{"files": out})
}
func (s *server) upload(w http.ResponseWriter, r *http.Request) {
	if r.Method != "POST" {
		errorJSON(w, 405, "method_not_allowed", "POST required")
		return
	}
	if r.ParseMultipartForm(32<<20) != nil {
		errorJSON(w, 400, "invalid_form", "multipart form required")
		return
	}
	f, h, e := r.FormFile("file")
	if e != nil {
		errorJSON(w, 400, "missing_file", "file is required")
		return
	}
	defer f.Close()
	path, pathErr := cleanPath(filepath.ToSlash(filepath.Join(r.FormValue("path"), h.Filename)))
	if pathErr != nil || path == "" {
		errorJSON(w, 400, "invalid_path", "invalid path")
		return
	}
	path = s.canonical(path)
	p, e := s.safePath(path, false)
	if e != nil {
		errorJSON(w, 400, "invalid_path", e.Error())
		return
	}
	os.MkdirAll(filepath.Dir(p), 0700)
	tmp, e := os.CreateTemp(filepath.Dir(p), ".upload-")
	if e != nil {
		errorJSON(w, 500, "storage_error", "cannot create temporary file")
		return
	}
	n, e := io.Copy(tmp, s.uploadReader(f))
	tmp.Close()
	defer os.Remove(tmp.Name())
	if e != nil || s.exceedsUpload(n) {
		errorJSON(w, 413, "upload_too_large", "upload exceeds limit")
		return
	}
	hash := fileHash(tmp.Name())
	st, _, e := s.commitLegacyPut(path, p, tmp.Name(), hash, n)
	if e != nil {
		errorJSON(w, 500, "storage_error", "cannot persist state")
		return
	}
	writeJSON(w, 200, map[string]any{"path": path, "name": h.Filename, "size": n, "hash": st.Hash, "modified_at": st.ModifiedAt})
}
func (s *server) download(w http.ResponseWriter, r *http.Request) {
	if r.Method != "GET" {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	path, _ := cleanPath(r.URL.Query().Get("path"))
	path = s.canonical(path)
	s.mu.Lock()
	st, ok := s.meta.Files[path]
	s.mu.Unlock()
	if !ok || st.Deleted || !conditional(r, st.Version) {
		errorJSON(w, 404, "not_found", "file not found")
		return
	}
	p, e := s.safePath(path, true)
	if e != nil {
		errorJSON(w, 404, "not_found", "file not found")
		return
	}
	w.Header().Set("ETag", quote(st.Version))
	// Without this a browser applies heuristic caching and keeps showing the previous bytes while
	// the row's timestamp already moved. The ETag still makes a repeat conditional request cheap.
	w.Header().Set("Cache-Control", "no-cache")
	http.ServeFile(w, r, p)
}
func hasPrefix(files map[string]fileState, prefix string) bool {
	for fp, st := range files {
		if !st.Deleted && strings.HasPrefix(fp, prefix) {
			return true
		}
	}
	return false
}
func (s *server) downloadZip(w http.ResponseWriter, r *http.Request) {
	if r.Method != "POST" {
		errorJSON(w, 405, "method_not_allowed", "POST required")
		return
	}
	var in struct {
		Paths []string `json:"paths"`
	}
	if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil || len(in.Paths) == 0 {
		errorJSON(w, 400, "invalid_json", "non-empty paths array required")
		return
	}
	type entry struct{ zipPath, physical string }
	entries := []entry{}
	seen := map[string]bool{}
	s.mu.Lock()
	files := make(map[string]fileState, len(s.meta.Files))
	for p, v := range s.meta.Files {
		files[p] = v
	}
	dirs := make(map[string]bool, len(s.meta.Directories))
	for p, v := range s.meta.Directories {
		if !v.Deleted {
			dirs[p] = true
		}
	}
	s.mu.Unlock()
	for _, raw := range in.Paths {
		path, err := cleanPath(raw)
		if err != nil || path == "" || seen[path] {
			errorJSON(w, 400, "invalid_path", "paths must be safe and unique")
			return
		}
		seen[path] = true
		if st, ok := files[path]; ok && !st.Deleted {
			physical, err := s.safePath(path, true)
			if err != nil {
				errorJSON(w, 404, "not_found", path+" not found")
				return
			}
			entries = append(entries, entry{path, physical})
			continue
		}
		if dirs[path] || hasPrefix(files, path+"/") {
			prefix := path + "/"
			found := false
			for fp, st := range files {
				if st.Deleted || !strings.HasPrefix(fp, prefix) {
					continue
				}
				physical, err := s.safePath(fp, true)
				if err != nil {
					continue
				}
				entries = append(entries, entry{fp, physical})
				found = true
			}
			if !found {
				errorJSON(w, 404, "not_found", path+" is empty")
				return
			}
			continue
		}
		errorJSON(w, 404, "not_found", path+" not found")
		return
	}
	if len(entries) == 0 {
		errorJSON(w, 404, "not_found", "nothing to download")
		return
	}
	// Build the archive into a temp file before touching the response. Writing the ZIP straight to
	// w meant the status line was already 200 when a member failed to open, so the client received a
	// truncated archive it could not distinguish from a complete one.
	tmp, err := os.CreateTemp(s.stateDir, "download-*.zip")
	if err != nil {
		errorJSON(w, 500, "zip_failed", "cannot create archive")
		return
	}
	defer os.Remove(tmp.Name())
	zw := zip.NewWriter(tmp)
	used := map[string]int{}
	for _, e := range entries {
		name := e.zipPath
		if n := used[name]; n > 0 {
			ext := filepath.Ext(name)
			name = strings.TrimSuffix(name, ext) + " (" + strconv.Itoa(n) + ")" + ext
		}
		used[e.zipPath]++
		f, err := os.Open(e.physical)
		if err != nil {
			tmp.Close()
			errorJSON(w, 409, "zip_failed", e.zipPath+" disappeared")
			return
		}
		info, err := f.Stat()
		if err != nil || !info.Mode().IsRegular() {
			f.Close()
			tmp.Close()
			errorJSON(w, 409, "zip_failed", e.zipPath+" is not readable")
			return
		}
		h := &zip.FileHeader{Name: name, Method: zip.Deflate}
		h.SetMode(info.Mode())
		h.Modified = info.ModTime()
		ze, err := zw.CreateHeader(h)
		if err == nil {
			_, err = io.Copy(ze, f)
		}
		f.Close()
		if err != nil {
			tmp.Close()
			errorJSON(w, 500, "zip_failed", "cannot read "+e.zipPath)
			return
		}
	}
	if err := zw.Close(); err != nil {
		tmp.Close()
		errorJSON(w, 500, "zip_failed", "cannot finish archive")
		return
	}
	info, err := tmp.Stat()
	if err != nil {
		tmp.Close()
		errorJSON(w, 500, "zip_failed", "cannot stat archive")
		return
	}
	w.Header().Set("Content-Type", "application/zip")
	w.Header().Set("Content-Disposition", `attachment; filename="nodrive-download.zip"`)
	http.ServeContent(w, r, "nodrive-download.zip", info.ModTime(), tmp)
	tmp.Close()
}
func (s *server) delete(w http.ResponseWriter, r *http.Request) {
	if r.Method != "DELETE" {
		errorJSON(w, 405, "method_not_allowed", "DELETE required")
		return
	}
	path, e := cleanPath(r.URL.Query().Get("path"))
	if e != nil || path == "" {
		errorJSON(w, 400, "invalid_path", "invalid path")
		return
	}
	path = s.canonical(path)
	s.mu.Lock()
	st, ok := s.meta.Files[path]
	s.mu.Unlock()
	if !ok || st.Deleted {
		errorJSON(w, 404, "not_found", "file not found")
		return
	}
	p, e := s.safePath(path, true)
	if e != nil {
		errorJSON(w, 404, "not_found", "file not found")
		return
	}
	ns, _, e := s.commitV1Delete(path, p, st.Version)
	if e != nil {
		errorJSON(w, 500, "delete_failed", "cannot delete file or persist state")
		return
	}
	writeJSON(w, 200, map[string]any{"success": true, "version": ns.Version})
}

func (s *server) commitLegacyPut(path, destination, temporary, hash string, size int64) (fileState, *fileState, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if current, ok := s.meta.Files[path]; ok && !current.Deleted {
		if err := s.archiveUnlocked(path, destination, current); err != nil && !errors.Is(err, errNothingToArchive) {
			return fileState{}, nil, err
		}
		if err := os.Remove(destination); err != nil && !errors.Is(err, os.ErrNotExist) {
			return fileState{}, nil, err
		}
	}
	if err := os.Rename(temporary, destination); err != nil {
		return fileState{}, nil, err
	}
	s.reviveAncestorsUnlocked(path)
	return s.mutateUnlocked(path, "upload", hash, size)
}

// errNothingToArchive means the bytes are already gone and no version blob holds them, so the row
// describes a file that exists nowhere. Retiring that row destroys nothing, and refusing the
// operation instead leaves a live entry that answers 404 to every GET and can never be deleted.
var errNothingToArchive = errors.New("no content to archive")

func (s *server) archiveUnlocked(path, source string, st fileState) error {
	if st.Deleted {
		return nil
	}
	_, missingErr := os.Stat(source)
	blob := st.Version + "-" + st.Hash
	destination := filepath.Join(s.stateDir, "versions", blob)
	if _, err := os.Stat(destination); errors.Is(err, os.ErrNotExist) {
		// The file may already be gone (a delete retried after a failed save). Its content still
		// exists as another version blob, and it must be archived before the row becomes a
		// tombstone: without that the only copy is dropped and the file can never be restored.
		if errors.Is(missingErr, os.ErrNotExist) {
			for i := len(s.meta.Versions[path]) - 1; i >= 0; i-- {
				v := s.meta.Versions[path][i]
				older := filepath.Join(s.stateDir, "versions", v.Blob)
				if info, statErr := os.Stat(older); statErr == nil && info.Size() == st.Size {
					source = older
					break
				}
			}
		}
		in, err := os.Open(source)
		if err != nil {
			if errors.Is(err, os.ErrNotExist) {
				return errNothingToArchive
			}
			return err
		}
		defer in.Close()
		out, err := os.OpenFile(destination, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
		if err != nil {
			return err
		}
		_, copyErr := io.Copy(out, in)
		closeErr := out.Close()
		if copyErr != nil || closeErr != nil {
			os.Remove(destination)
			if copyErr != nil {
				return copyErr
			}
			return closeErr
		}
	}
	s.meta.Versions[path] = append(s.meta.Versions[path], versionEntry{Version: st.Version, Hash: st.Hash, Size: st.Size, Blob: blob, CreatedAt: time.Now().UTC()})
	s.pruneVersionsUnlocked(path, blob)
	return nil
}

// pruneVersionsUnlocked drops the oldest retained versions beyond the configured cap, including
// their blobs. A file with unlimited history would otherwise grow without bound.
func (s *server) pruneVersionsUnlocked(path, keep string) {
	if s.maxVersions <= 0 {
		return
	}
	entries := s.meta.Versions[path]
	if len(entries) <= s.maxVersions {
		return
	}
	drop := len(entries) - s.maxVersions
	// The blob about to become the only copy of the live file is never dropped, even when the same
	// content was already archived several times.
	for i, entry := range entries[:drop] {
		if entry.Blob == keep {
			drop = i + 1
			break
		}
	}
	for _, entry := range entries[:drop] {
		os.Remove(filepath.Join(s.stateDir, "versions", entry.Blob))
	}
	s.meta.Versions[path] = append([]versionEntry(nil), entries[drop:]...)
}

func (s *server) restoreVersionUnlocked(path, version string) (fileState, error) {
	var selected versionEntry
	found := false
	for _, entry := range s.meta.Versions[path] {
		if entry.Version == version {
			selected = entry
			found = true
		}
	}
	if !found {
		return fileState{}, os.ErrNotExist
	}
	destination, err := s.safePath(path, false)
	if err != nil {
		return fileState{}, err
	}
	if err = os.MkdirAll(filepath.Dir(destination), 0700); err != nil {
		return fileState{}, err
	}
	in, err := os.Open(filepath.Join(s.stateDir, "versions", selected.Blob))
	if err != nil {
		return fileState{}, err
	}
	defer in.Close()
	tmp, err := os.CreateTemp(filepath.Dir(destination), ".restore-")
	if err != nil {
		return fileState{}, err
	}
	tmpName := tmp.Name()
	defer os.Remove(tmpName)
	if _, err = io.Copy(tmp, in); err != nil {
		tmp.Close()
		return fileState{}, err
	}
	if err = tmp.Close(); err != nil {
		return fileState{}, err
	}
	if current, ok := s.meta.Files[path]; ok && !current.Deleted {
		if err = s.archiveUnlocked(path, destination, current); err != nil && !errors.Is(err, errNothingToArchive) {
			return fileState{}, err
		}
		if err = os.Remove(destination); err != nil && !errors.Is(err, os.ErrNotExist) {
			return fileState{}, err
		}
	}
	if err = os.Rename(tmpName, destination); err != nil {
		return fileState{}, err
	}
	s.reviveAncestorsUnlocked(path)
	st, _, err := s.mutateUnlocked(path, "upload", selected.Hash, selected.Size)
	return st, err
}

// reviveAncestorsUnlocked registers or clears tombstones on parent folders so a stored file
// is visible in listings and its folders carry a version for conditional delete.
func (s *server) reviveAncestorsUnlocked(path string) {
	parts := strings.Split(path, "/")
	for i := 1; i < len(parts); i++ {
		parent := strings.Join(parts[:i], "/")
		if current, ok := s.meta.Directories[parent]; !ok || current.Deleted {
			s.meta.NextID++
			version := strconv.FormatInt(s.meta.NextID, 10)
			now := time.Now().UTC()
			s.meta.Directories[parent] = directoryState{Version: version, ModifiedAt: now}
			s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: parent, Action: "mkdir", Version: version, IsDirectory: true, Timestamp: now})
		}
	}
}
func (s *server) batchDelete(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		errorJSON(w, 405, "method_not_allowed", "POST required")
		return
	}
	var in struct {
		Paths []string `json:"paths"`
	}
	if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil || len(in.Paths) == 0 {
		errorJSON(w, 400, "invalid_json", "non-empty paths array required")
		return
	}
	type item struct {
		path, physical, backup string
		state                  fileState
		prevVersions           []versionEntry
		blobs                  []string
	}
	items := make([]item, 0, len(in.Paths))
	seen := map[string]bool{}
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, raw := range in.Paths {
		path, err := cleanPath(raw)
		if err != nil || path == "" || seen[path] {
			errorJSON(w, 400, "invalid_path", "paths must be safe and unique")
			return
		}
		seen[path] = true
		st, ok := s.meta.Files[path]
		physical, err := s.safePath(path, true)
		info, statErr := os.Stat(physical)
		if !ok || st.Deleted || err != nil || statErr != nil || !info.Mode().IsRegular() {
			errorJSON(w, 404, "not_found", path+" not found")
			return
		}
		items = append(items, item{path: path, physical: physical, state: st})
	}
	stage, err := os.MkdirTemp(s.stateDir, "batch-delete-")
	if err != nil {
		errorJSON(w, 500, "delete_failed", "batch delete failed")
		return
	}
	defer os.RemoveAll(stage)
	for i := range items {
		items[i].backup = filepath.Join(stage, strconv.Itoa(i))
		if err = copyFile(items[i].physical, items[i].backup); err != nil {
			errorJSON(w, 500, "delete_failed", "batch delete failed")
			return
		}
	}
	baseChanges, baseNextID := len(s.meta.Changes), s.meta.NextID
	// rollback restores the first `failed` items — exactly those whose archive step ran — from the
	// snapshots taken before any mutation. Items after that point were never touched, so rewriting
	// their version history from a zeroed counter would delete history the request never owned.
	rollback := func(failed int) {
		if failed > len(items) {
			failed = len(items)
		}
		for i := 0; i < failed; i++ {
			it := items[i]
			if _, statErr := os.Stat(it.physical); errors.Is(statErr, os.ErrNotExist) {
				_ = os.MkdirAll(filepath.Dir(it.physical), 0700)
				_ = copyFile(it.backup, it.physical)
			}
			s.meta.Files[it.path] = it.state
			keep := map[string]bool{}
			for _, v := range it.prevVersions {
				keep[v.Blob] = true
			}
			for _, v := range s.meta.Versions[it.path] {
				if !keep[v.Blob] {
					_ = os.Remove(filepath.Join(s.stateDir, "versions", v.Blob))
				}
			}
			if len(it.prevVersions) == 0 {
				delete(s.meta.Versions, it.path)
			} else {
				s.meta.Versions[it.path] = append([]versionEntry(nil), it.prevVersions...)
			}
			for _, blob := range it.blobs {
				if !keep[blob] {
					_ = os.Remove(filepath.Join(s.stateDir, "versions", blob))
				}
			}
		}
		s.meta.Changes = s.meta.Changes[:baseChanges]
		s.meta.NextID = baseNextID
		_ = s.saveMetaUnlocked()
	}
	for i := range items {
		items[i].prevVersions = append([]versionEntry(nil), s.meta.Versions[items[i].path]...)
		if err = s.archiveUnlocked(items[i].path, items[i].backup, items[i].state); err != nil && !errors.Is(err, errNothingToArchive) {
			rollback(i)
			errorJSON(w, 500, "delete_failed", "batch delete failed")
			return
		}
		before := map[string]bool{}
		for _, v := range items[i].prevVersions {
			before[v.Blob] = true
		}
		for _, v := range s.meta.Versions[items[i].path] {
			if !before[v.Blob] {
				items[i].blobs = append(items[i].blobs, v.Blob)
			}
		}
	}
	for i := range items {
		if err = os.Remove(items[i].physical); err != nil {
			rollback(i)
			errorJSON(w, 500, "delete_failed", "batch delete failed")
			return
		}
		s.meta.NextID++
		version := strconv.FormatInt(s.meta.NextID, 10)
		st := fileState{Version: version, Deleted: true, Recycled: true, Explicit: true, ModifiedAt: time.Now().UTC()}
		s.meta.Files[items[i].path] = st
		s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: items[i].path, Action: "delete", Version: version, Timestamp: st.ModifiedAt})
	}
	if err = s.saveMetaUnlocked(); err != nil {
		rollback(len(items))
		errorJSON(w, 500, "delete_failed", "batch delete failed")
		return
	}
	deleted := make([]string, len(items))
	for i, item := range items {
		deleted[i] = item.path
	}
	writeJSON(w, 200, map[string]any{"deleted": deleted})
}

func copyFile(source, destination string) error {
	in, err := os.Open(source)
	if err != nil {
		return err
	}
	defer in.Close()
	out, err := os.OpenFile(destination, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		return err
	}
	_, copyErr := io.Copy(out, in)
	closeErr := out.Close()
	if copyErr != nil {
		os.Remove(destination)
		return copyErr
	}
	return closeErr
}

type recycleEntry struct {
	Path        string    `json:"path"`
	Version     string    `json:"version"`
	Size        int64     `json:"size,omitempty"`
	IsDirectory bool      `json:"is_directory"`
	ModifiedAt  time.Time `json:"modified_at"`
}

// subtreeOf reports whether path is root itself or nested below it.
func subtreeOf(path, root string) bool {
	return path == root || strings.HasPrefix(path, root+"/")
}

// contains reports whether list already holds value.
func contains(list []string, value string) bool {
	for _, item := range list {
		if item == value {
			return true
		}
	}
	return false
}

// purgeExpiredTrashUnlocked permanently drops recycle-bin entries older than the retention
// window. Only explicit roots age out; their implicit children go with them.
func (s *server) purgeExpiredTrashUnlocked(now time.Time) {
	cutoff := now.Add(-trashRetention)
	roots := []string{}
	for path, dir := range s.meta.Directories {
		if dir.Deleted && dir.Recycled && dir.Explicit && !dir.ModifiedAt.IsZero() && dir.ModifiedAt.Before(cutoff) {
			roots = append(roots, path)
		}
	}
	for path, st := range s.meta.Files {
		if st.Deleted && st.Recycled && st.Explicit && !st.ModifiedAt.IsZero() && !s.hasRecycledAncestor(path) && s.deletedParent(path) == "" && st.ModifiedAt.Before(cutoff) {
			roots = append(roots, path)
		}
	}
	for _, root := range roots {
		s.purgeSubtreeUnlocked(root)
	}
	if len(roots) > 0 {
		log.Printf("trash: purged %d expired entries", len(roots))
	}
}

// pruneMetaUnlocked bounds state.json on every write: the change log is capped, and deletion rows
// nothing can still need are dropped. Both feed the marshal cost paid under the write lock on every
// mutation, so keeping them small is a latency fix, not housekeeping.
func (s *server) pruneMetaUnlocked() {
	// The log is re-marshalled on every mutation while the write lock is held, so its length is a
	// direct cost on each PUT/DELETE/rename. A client whose cursor falls off the end is told
	// "truncated" and rebuilds from the manifest, which is the designed path for a device that has
	// been away, so a shorter log trades one cheap full listing for a smaller per-write state.
	const maxChanges = 5000
	if len(s.meta.Changes) > maxChanges {
		s.meta.Changes = append([]change(nil), s.meta.Changes[len(s.meta.Changes)-maxChanges:]...)
	}
	s.pruneTombstonesUnlocked()
}

// pruneTombstonesUnlocked drops deletion rows nothing can still need, so state.json and the
// manifest do not grow with every file ever deleted: the live instance had 11.6k tombstones for 41
// live files, which made every mutation marshal 8 MB and every manifest 2.1 MB.
//
// A tombstone is still needed when a retained change row announces it (a client may replay that
// delete), when a version blob holds restorable content, or when it belongs to the recycle bin.
// Everything else is history: a client that comes back after its cursor fell off the log is told
// "truncated" and rebuilds from the manifest, where a missing path already means "not on the
// server" and removes the local copy.
func (s *server) pruneTombstonesUnlocked() {
	if len(s.meta.Changes) == 0 && len(s.meta.Files) == 0 {
		return
	}
	announced := make(map[string]bool, len(s.meta.Changes))
	for _, c := range s.meta.Changes {
		announced[c.Path] = true
	}
	// A tombstone whose ancestor folder is still in the recycle bin is part of a restorable tree.
	recycled := make(map[string]bool)
	for path, dir := range s.meta.Directories {
		if dir.Deleted && dir.Recycled {
			recycled[path] = true
		}
	}
	// A tombstone whose ancestor folder is still in the recycle bin is part of a restorable tree.
	// Only a folder that actually holds archived content counts: an emptied bin leaves recycled
	// flags behind with nothing to restore, and treating those as protection kept 7.5k dead rows
	// (and their 2 MB manifest) alive forever.
	restorable := make(map[string]bool)
	for path := range s.meta.Versions {
		parts := strings.Split(path, "/")
		for i := 1; i < len(parts); i++ {
			restorable[strings.Join(parts[:i], "/")] = true
		}
	}
	old := time.Now().UTC().Add(-24 * time.Hour)
	// A tombstone whose ancestor folder is still in the recycle bin is part of a restorable tree.
	underRecycled := func(path string) bool {
		for i := strings.LastIndex(path, "/"); i > 0; i = strings.LastIndex(path[:i], "/") {
			if recycled[path[:i]] && restorable[path[:i]] {
				return true
			}
		}
		return false
	}
	for path, st := range s.meta.Files {
		if !st.Deleted || announced[path] || st.Recycled || st.Explicit || underRecycled(path) {
			continue
		}
		if len(s.meta.Versions[path]) > 0 || st.ModifiedAt.IsZero() || st.ModifiedAt.After(old) {
			continue
		}
		delete(s.meta.Files, path)
	}
	for path, dir := range s.meta.Directories {
		if !dir.Deleted || announced[path] || underRecycled(path) {
			continue
		}
		// A bin entry stays while anything below it can still be restored.
		if dir.Recycled && dir.Explicit && restorable[path] {
			continue
		}
		if dir.ModifiedAt.IsZero() || dir.ModifiedAt.After(old) {
			continue
		}
		// The physical folder may still be on disk; dropping the row is what strands it, so leave
		// the tombstone alone in that case.
		if physical, err := s.safePath(path, false); err == nil {
			if _, err := os.Stat(physical); err == nil {
				continue
			}
		}
		delete(s.meta.Directories, path)
	}
}

// reconcileDiskUnlocked repairs live metadata whose bytes are gone: a row that claims a file the
// disk does not have would otherwise be served as a 404 forever, and the dashboard would count
// storage that cannot be downloaded. Bytes the metadata never recorded are left alone so a full
// data volume is not made worse; a save error is reported instead of silently ignored.
func (s *server) reconcileDiskUnlocked() error {
	versioned := func(hash string) bool {
		if hash == "" {
			return false
		}
		for _, entries := range s.meta.Versions {
			for _, v := range entries {
				if strings.EqualFold(v.Hash, hash) {
					return true
				}
			}
		}
		return false
	}
	for path, st := range s.meta.Files {
		if st.Deleted {
			continue
		}
		if dir, ok := s.meta.Directories[path]; ok && !dir.Deleted {
			log.Printf("reconcile: %s is listed as both a file and a folder; dropping the folder row", path)
			delete(s.meta.Directories, path)
		}
		physical, err := s.safePath(path, false)
		if err == nil {
			_, err = os.Stat(physical)
		}
		if err == nil || !errors.Is(err, os.ErrNotExist) {
			continue
		}
		// The file is gone from disk but its content survives as a version blob: bring it back
		// rather than telling every client the file vanished.
		restored := false
		for i := len(s.meta.Versions[path]) - 1; i >= 0; i-- {
			v := s.meta.Versions[path][i]
			source := filepath.Join(s.stateDir, "versions", v.Blob)
			info, statErr := os.Stat(source)
			if statErr != nil || info.Size() != st.Size {
				continue
			}
			if e := os.MkdirAll(filepath.Dir(physical), 0700); e != nil {
				log.Printf("reconcile: cannot recreate %s: %v", path, e)
				break
			}
			if e := installCopy(source, physical); e != nil {
				log.Printf("reconcile: cannot restore %s: %v", path, e)
				break
			}
			log.Printf("reconcile: restored %s from version %s", path, v.Version)
			restored = true
			break
		}
		if restored {
			continue
		}
		// Nothing left to restore. Keep a stale row only when its content is still in history, so a
		// later upload can match it; otherwise the row is a tombstone that stops being counted.
		if versioned(st.Hash) {
			log.Printf("reconcile: %s is missing from disk and only in version history", path)
			continue
		}
		s.meta.NextID++
		version := strconv.FormatInt(s.meta.NextID, 10)
		now := time.Now().UTC()
		s.meta.Files[path] = fileState{Version: version, Deleted: true, ModifiedAt: now}
		s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: path, Action: "delete", Version: version, Timestamp: now})
		log.Printf("reconcile: %s was missing from disk with no content anywhere; dropped", path)
	}
	return s.saveMetaUnlocked()
}

// installCopy writes source to destination through a temporary file, so a crash leaves either the
// old file or the new one and never a half-written one.
func installCopy(source, destination string) error {
	temporary := destination + ".nodrive-restore"
	if err := copyFile(source, temporary); err != nil {
		return err
	}
	if err := os.Rename(temporary, destination); err != nil {
		os.Remove(temporary)
		return err
	}
	return nil
}

// restoreSubtreeUnlocked revives a recycled folder and everything below it.
func (s *server) restoreSubtreeUnlocked(root string) error {
	var files, dirs []string
	for path, st := range s.meta.Files {
		if st.Deleted && st.Recycled && subtreeOf(path, root) && len(s.meta.Versions[path]) > 0 {
			files = append(files, path)
		}
	}
	for path, dir := range s.meta.Directories {
		if dir.Deleted && subtreeOf(path, root) {
			dirs = append(dirs, path)
		}
	}
	sort.Strings(dirs)
	sort.Strings(files)
	for _, path := range dirs {
		physical, err := s.safePath(path, false)
		if err != nil {
			return err
		}
		if err = os.MkdirAll(physical, 0700); err != nil {
			return err
		}
		s.meta.NextID++
		version := strconv.FormatInt(s.meta.NextID, 10)
		now := time.Now().UTC()
		s.meta.Directories[path] = directoryState{Version: version, ModifiedAt: now}
		s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: path, Action: "mkdir", Version: version, IsDirectory: true, Timestamp: now})
	}
	for _, path := range files {
		entries := s.meta.Versions[path]
		if _, err := s.restoreVersionUnlocked(path, entries[len(entries)-1].Version); err != nil {
			return err
		}
	}
	s.reviveAncestorsUnlocked(root)
	return nil
}

// purgeSubtreeUnlocked drops archived content for a recycled folder and its children.
// The tombstones stay behind so syncing clients still learn about the removal; they carry no
// versions anymore, which is how startup migration tells them apart from a legacy trash entry.
func (s *server) purgeSubtreeUnlocked(root string) {
	for path, st := range s.meta.Files {
		if !st.Deleted || !st.Recycled || !subtreeOf(path, root) {
			continue
		}
		for _, v := range s.meta.Versions[path] {
			_ = os.Remove(filepath.Join(s.stateDir, "versions", v.Blob))
		}
		s.dropIndex(path)
		delete(s.meta.Versions, path)
		st.Recycled = false
		st.Explicit = false
		s.meta.Files[path] = st
	}
	for token, sh := range s.meta.Shares {
		if sh.Path == root || strings.HasPrefix(sh.Path, root+"/") {
			delete(s.meta.Shares, token)
		}
	}
	// Comments go when the bytes go, not when the file is trashed: the trash can still restore it.
	s.dropCommentsUnlocked(root)
	s.dropIndex(root)
	for path, dir := range s.meta.Directories {
		if dir.Deleted && dir.Recycled && subtreeOf(path, root) {
			dir.Recycled = false
			dir.Explicit = false
			s.meta.Directories[path] = dir
		}
	}
}

// migrateTrashUnlocked upgrades pre-Drive-model metadata: recycled entries written before
// explicit trashing existed are marked so they are reachable from the recycle bin again.
// Files whose recycled ancestor folder is also in the bin stay implicit, matching new deletes.
// registerMissingDirectoriesUnlocked gives every folder holding a live file a directory entry.
// Legacy uploads only recorded file state, so such folders had no version and the web UI could
// not issue a conditional delete for them ("Folder version not found").
func (s *server) registerMissingDirectoriesUnlocked() {
	needed := map[string]bool{}
	for path, st := range s.meta.Files {
		if st.Deleted {
			continue
		}
		parts := strings.Split(path, "/")
		for i := 1; i < len(parts); i++ {
			needed[strings.Join(parts[:i], "/")] = true
		}
	}
	paths := make([]string, 0, len(needed))
	for path := range needed {
		if _, ok := s.meta.Directories[path]; !ok {
			paths = append(paths, path)
		}
	}
	sort.Strings(paths)
	now := time.Now().UTC()
	for _, path := range paths {
		s.meta.NextID++
		version := strconv.FormatInt(s.meta.NextID, 10)
		s.meta.Directories[path] = directoryState{Version: version, ModifiedAt: now}
		s.meta.Changes = append(s.meta.Changes, change{ID: version, Path: path, Action: "mkdir", Version: version, IsDirectory: true, Timestamp: now})
	}
}

func (s *server) migrateTrashUnlocked() {
	// A tombstone says nothing about why the entry is gone: a row from before the recycle model
	// and a folder emptied out of the bin look identical ("deleted, not recycled"). Archived
	// content or the zero timestamp of a row written before deletion times were recorded tells
	// them apart; emptying the bin leaves neither, since it drops the blobs and keeps the time.
	// Without this guard an emptied trash refilled on every restart.
	archived := map[string]bool{}
	for path := range s.meta.Versions {
		parts := strings.Split(path, "/")
		for i := 1; i < len(parts); i++ {
			archived[strings.Join(parts[:i], "/")] = true
		}
	}
	explicitRoots := map[string]bool{}
	for path, dir := range s.meta.Directories {
		if dir.Deleted && !dir.Recycled {
			if !archived[path] && !dir.ModifiedAt.IsZero() {
				continue
			}
			dir.Recycled = true
			dir.Explicit = s.deletedParent(path) == ""
			s.meta.Directories[path] = dir
			if dir.Explicit {
				explicitRoots[path] = true
			}
		} else if dir.Deleted && dir.Recycled && dir.Explicit {
			explicitRoots[path] = true
		}
	}
	for path, st := range s.meta.Files {
		if !st.Deleted || !st.Recycled || st.Explicit {
			continue
		}
		if !s.hasRecycledAncestor(path) {
			st.Explicit = true
			s.meta.Files[path] = st
		}
	}
	// Emptying the bin drops the blobs but keeps the tombstones and their deletion times. A root
	// with a time but no archived content left cannot be restored, so it must leave the bin
	// instead of being listed on every boot; rows without a time are legacy and handled above.
	for path, dir := range s.meta.Directories {
		if dir.Deleted && dir.Recycled && dir.Explicit && !dir.ModifiedAt.IsZero() && !archived[path] {
			dir.Recycled, dir.Explicit = false, false
			s.meta.Directories[path] = dir
		}
	}
	for path, st := range s.meta.Files {
		if st.Deleted && st.Recycled && st.Explicit && !st.ModifiedAt.IsZero() && len(s.meta.Versions[path]) == 0 {
			st.Recycled, st.Explicit = false, false
			s.meta.Files[path] = st
		}
	}
}

// deletedParent returns the nearest ancestor directory carrying a tombstone.
func (s *server) deletedParent(path string) string {
	parts := strings.Split(path, "/")
	for i := len(parts) - 1; i >= 1; i-- {
		parent := strings.Join(parts[:i], "/")
		if dir, ok := s.meta.Directories[parent]; ok && dir.Deleted {
			return parent
		}
	}
	return ""
}

// hasRecycledAncestor reports whether some ancestor folder sits in the recycle bin.
func (s *server) hasRecycledAncestor(path string) bool {
	parts := strings.Split(path, "/")
	for i := len(parts) - 1; i >= 1; i-- {
		parent := strings.Join(parts[:i], "/")
		if dir, ok := s.meta.Directories[parent]; ok && dir.Deleted && dir.Recycled {
			return true
		}
	}
	return false
}

func (s *server) recycle(w http.ResponseWriter, r *http.Request) {
	switch r.Method {
	case http.MethodGet:
		s.mu.Lock()
		items := []recycleEntry{}
		for path, st := range s.meta.Files {
			size := st.Size
			if size == 0 {
				// A delete replaces the state with a tombstone that no longer carries the size.
				// Report the archived version's size so the recycle bin can still show it.
				if vs := s.meta.Versions[path]; len(vs) > 0 {
					size = vs[len(vs)-1].Size
				}
			}
			if st.Deleted && st.Recycled && st.Explicit {
				items = append(items, recycleEntry{Path: path, Version: st.Version, Size: size, ModifiedAt: st.ModifiedAt})
			} else if st.Deleted && st.Recycled && len(s.meta.Versions[path]) > 0 && !s.hasRecycledAncestor(path) && s.deletedParent(path) == "" {
				// Deleted via a syncing client: restorable, so surface it in the bin too.
				items = append(items, recycleEntry{Path: path, Version: st.Version, Size: size, ModifiedAt: st.ModifiedAt})
			}
		}
		for path, dir := range s.meta.Directories {
			if dir.Deleted && dir.Recycled && dir.Explicit {
				items = append(items, recycleEntry{Path: path, Version: dir.Version, IsDirectory: true, ModifiedAt: dir.ModifiedAt})
			}
		}
		s.mu.Unlock()
		sort.Slice(items, func(i, j int) bool {
			if items[i].IsDirectory != items[j].IsDirectory {
				return items[i].IsDirectory
			}
			return items[i].Path < items[j].Path
		})
		writeJSON(w, 200, map[string]any{"files": items})
	case http.MethodPost:
		var in struct {
			Path string `json:"path"`
		}
		if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil {
			errorJSON(w, 400, "invalid_json", "path required")
			return
		}
		path, err := cleanPath(in.Path)
		s.mu.Lock()
		isDirectory := false
		if err == nil {
			if dir, ok := s.meta.Directories[path]; ok && dir.Deleted && dir.Recycled {
				isDirectory = true
				if err = s.restoreSubtreeUnlocked(path); err == nil {
					err = s.saveMetaUnlocked()
				}
			} else if st, ok := s.meta.Files[path]; ok && st.Deleted && st.Recycled && len(s.meta.Versions[path]) > 0 {
				version := s.meta.Versions[path][len(s.meta.Versions[path])-1].Version
				_, err = s.restoreVersionUnlocked(path, version)
			} else {
				err = os.ErrNotExist
			}
		}
		s.mu.Unlock()
		if errors.Is(err, os.ErrNotExist) {
			errorJSON(w, 404, "not_found", "recycled item not found")
			return
		}
		if err != nil {
			errorJSON(w, 500, "restore_failed", "cannot restore item")
			return
		}
		s.mu.Lock()
		version := s.meta.Files[path].Version
		if isDirectory {
			version = s.meta.Directories[path].Version
		}
		s.mu.Unlock()
		writeJSON(w, 200, map[string]any{"path": path, "version": version, "is_directory": isDirectory})
	case http.MethodDelete:
		path, err := cleanPath(r.URL.Query().Get("path"))
		s.mu.Lock()
		if err == nil {
			if dir, ok := s.meta.Directories[path]; ok && dir.Deleted && dir.Recycled {
				s.purgeSubtreeUnlocked(path)
				err = s.saveMetaUnlocked()
			} else if st, ok := s.meta.Files[path]; ok && st.Deleted && st.Recycled {
				s.purgeSubtreeUnlocked(path)
				err = s.saveMetaUnlocked()
			} else {
				err = os.ErrNotExist
			}
		}
		s.mu.Unlock()
		if err != nil {
			errorJSON(w, 404, "not_found", "recycled item not found")
			return
		}
		writeJSON(w, 200, map[string]bool{"success": true})
	default:
		errorJSON(w, 405, "method_not_allowed", "GET, POST, or DELETE required")
	}
}

func (s *server) versions(w http.ResponseWriter, r *http.Request) {
	switch r.Method {
	case http.MethodGet:
		path, err := cleanPath(r.URL.Query().Get("path"))
		if err != nil || path == "" {
			errorJSON(w, 400, "invalid_path", "invalid path")
			return
		}
		s.mu.Lock()
		versions := append([]versionEntry(nil), s.meta.Versions[path]...)
		s.mu.Unlock()
		writeJSON(w, 200, map[string]any{"path": path, "versions": versions})
	case http.MethodPost:
		var in struct {
			Path    string `json:"path"`
			Version string `json:"version"`
		}
		if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil {
			errorJSON(w, 400, "invalid_json", "path and version required")
			return
		}
		path, err := cleanPath(in.Path)
		s.mu.Lock()
		if err == nil && path != "" {
			var st fileState
			st, err = s.restoreVersionUnlocked(path, in.Version)
			if err == nil {
				writeJSON(w, 200, map[string]any{"path": path, "version": st.Version})
			}
		}
		s.mu.Unlock()
		if err != nil {
			errorJSON(w, 404, "not_found", "version not found")
		}
	default:
		errorJSON(w, 405, "method_not_allowed", "GET or POST required")
	}
}

func (s *server) search(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	q := strings.ToLower(strings.TrimSpace(r.URL.Query().Get("q")))
	if q == "" {
		errorJSON(w, 400, "invalid_query", "q required")
		return
	}
	// content=1 also matches text inside the file. That reads (or re-reads) one document per live
	// file, so it is opt-in rather than the default for a name search.
	content := r.URL.Query().Get("content") == "1"
	s.mu.Lock()
	out := []map[string]any{}
	for p, st := range s.meta.Files {
		if st.Deleted || !strings.Contains(strings.ToLower(p), q) {
			continue
		}
		out = append(out, map[string]any{
			"name":         path.Base(p),
			"path":         p,
			"is_directory": false,
			"version":      st.Version,
			"hash":         st.Hash,
			"size":         st.Size,
			"modified_at":  st.ModifiedAt,
		})
	}
	matched := map[string]bool{}
	for _, item := range out {
		matched[item["path"].(string)] = true
	}
	// A content hit is computed from a snapshot so the extraction does not run under the lock: a
	// deep search can take a second and would otherwise block every upload on the server.
	candidates := []struct{ path, version string }{}
	if content {
		scanned := 0
		for p, st := range s.meta.Files {
			if st.Deleted || matched[p] {
				continue
			}
			if scanned >= searchMaxScan {
				break
			}
			scanned++
			candidates = append(candidates, struct{ path, version string }{p, st.Version})
		}
	}
	// The folder hits are taken now too: the lock is released below so the extraction can run in the
	// open, and reading the map afterwards would race a concurrent upload.
	folders := []map[string]any{}
	for p, st := range s.meta.Directories {
		if st.Deleted || !strings.Contains(strings.ToLower(p), q) {
			continue
		}
		folders = append(folders, map[string]any{
			"name":         path.Base(p),
			"path":         p,
			"is_directory": true,
			"version":      st.Version,
			"modified_at":  st.ModifiedAt,
		})
	}
	s.mu.Unlock()
	for _, c := range candidates {
		text := s.contentText(c.path, c.version)
		if text == "" || !strings.Contains(strings.ToLower(text), q) {
			continue
		}
		s.mu.Lock()
		st, ok := s.meta.Files[c.path]
		s.mu.Unlock()
		if !ok || st.Deleted {
			continue
		}
		out = append(out, map[string]any{
			"name":         path.Base(c.path),
			"path":         c.path,
			"is_directory": false,
			"version":      st.Version,
			"hash":         st.Hash,
			"size":         st.Size,
			"modified_at":  st.ModifiedAt,
			"matched":      "content",
		})
	}
	out = append(out, folders...)
	sort.Slice(out, func(i, j int) bool { return out[i]["path"].(string) < out[j]["path"].(string) })
	writeJSON(w, 200, map[string]any{"files": out})
}

func (s *server) storageStats(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	var liveBytes, versionBytes int64
	var liveFiles, recycledFiles, versions int
	s.mu.Lock()
	for _, st := range s.meta.Files {
		if !st.Deleted {
			liveFiles++
			liveBytes += st.Size
		} else if st.Recycled {
			recycledFiles++
		}
	}
	for _, entries := range s.meta.Versions {
		versions += len(entries)
		for _, v := range entries {
			versionBytes += v.Size
		}
	}
	// Per-folder totals answer "what is eating the disk", which a single grand total cannot. Only
	// live files count: trash and versions are reported separately, so a folder's number always
	// matches what the file list shows for it.
	folders := map[string]*storageFolder{}
	for p, st := range s.meta.Files {
		if st.Deleted {
			continue
		}
		name := ""
		if i := strings.IndexByte(p, '/'); i >= 0 {
			name = p[:i]
		}
		bucket, ok := folders[name]
		if !ok {
			bucket = &storageFolder{Path: name}
			folders[name] = bucket
		}
		bucket.Bytes += st.Size
		bucket.Files++
	}
	s.mu.Unlock()
	// Largest first, and bounded: the dashboard shows a handful, and a server with thousands of
	// top-level folders must not answer with a body nobody can use.
	list := make([]storageFolder, 0, len(folders))
	for _, bucket := range folders {
		list = append(list, *bucket)
	}
	sort.Slice(list, func(i, j int) bool {
		if list[i].Bytes != list[j].Bytes {
			return list[i].Bytes > list[j].Bytes
		}
		return list[i].Path < list[j].Path
	})
	if len(list) > 20 {
		list = list[:20]
	}
	writeJSON(w, 200, map[string]any{"live_files": liveFiles, "live_bytes": liveBytes, "recycled_files": recycledFiles, "versions": versions, "version_bytes": versionBytes, "total_bytes": liveBytes + versionBytes, "folders": list})
}

// storageFolder is one top-level folder's share of the live bytes. Path is empty for files at the
// root of the data directory.
type storageFolder struct {
	Path  string `json:"path"`
	Bytes int64  `json:"bytes"`
	Files int    `json:"files"`
}

func (s *server) activity(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	limit := 8
	if n, err := strconv.Atoi(r.URL.Query().Get("limit")); err == nil && n > 0 && n <= 50 {
		limit = n
	}
	s.mu.Lock()
	changes := make([]change, len(s.meta.Changes))
	copy(changes, s.meta.Changes)
	s.mu.Unlock()
	for i, j := 0, len(changes)-1; i < j; i, j = i+1, j-1 {
		changes[i], changes[j] = changes[j], changes[i]
	}
	if len(changes) > limit {
		changes = changes[:limit]
	}
	if changes == nil {
		changes = []change{}
	}
	writeJSON(w, 200, map[string]any{"changes": changes})
}

func sharePassword(password, salt string) string {
	decoded, err := base64.RawURLEncoding.DecodeString(salt)
	if err != nil {
		return ""
	}
	return "pbkdf2-sha256$" + base64.RawStdEncoding.EncodeToString(derivePassword(password, decoded, passwordIterations))
}

func validSharePassword(password string, sh share) bool {
	actual := sharePassword(password, sh.PasswordSalt)
	if strings.HasPrefix(sh.PasswordHash, "pbkdf2-sha256$") {
		return subtle.ConstantTimeCompare([]byte(actual), []byte(sh.PasswordHash)) == 1
	}
	h := sha256.Sum256([]byte(sh.PasswordSalt + "\x00" + password))
	return subtle.ConstantTimeCompare([]byte(hex.EncodeToString(h[:])), []byte(sh.PasswordHash)) == 1
}

func (s *server) shares(w http.ResponseWriter, r *http.Request) {
	switch r.Method {
	case http.MethodGet:
		s.mu.Lock()
		shares := make([]map[string]any, 0, len(s.meta.Shares))
		for _, sh := range s.meta.Shares {
			shares = append(shares, map[string]any{"token": sh.Token, "path": sh.Path, "expires_at": sh.ExpiresAt, "max_downloads": sh.MaxDownloads, "downloads": sh.Downloads, "password_protected": sh.PasswordHash != ""})
		}
		s.mu.Unlock()
		writeJSON(w, 200, map[string]any{"shares": shares})
	case http.MethodPost:
		var in struct {
			Path         string `json:"path"`
			ExpiresIn    int64  `json:"expires_in"`
			ExpiresHours int64  `json:"expires_hours"`
			Password     string `json:"password"`
			MaxDownloads int    `json:"max_downloads"`
		}
		if json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&in) != nil || in.MaxDownloads < 0 {
			errorJSON(w, 400, "invalid_json", "invalid share request")
			return
		}
		if in.ExpiresIn <= 0 {
			in.ExpiresIn = in.ExpiresHours * 3600
		}
		if in.ExpiresIn <= 0 {
			errorJSON(w, 400, "invalid_json", "positive expiration required")
			return
		}
		path, err := cleanPath(in.Path)
		s.mu.Lock()
		st, ok := s.meta.Files[path]
		if err != nil || !ok || st.Deleted {
			s.mu.Unlock()
			errorJSON(w, 404, "not_found", "file not found")
			return
		}
		random := make([]byte, 32)
		if _, err = rand.Read(random); err != nil {
			s.mu.Unlock()
			errorJSON(w, 500, "random_failed", "cannot create share")
			return
		}
		token := base64.RawURLEncoding.EncodeToString(random)
		sh := share{Token: token, Path: path, ExpiresAt: time.Now().UTC().Add(time.Duration(in.ExpiresIn) * time.Second), MaxDownloads: in.MaxDownloads}
		if in.Password != "" {
			salt := make([]byte, 16)
			if _, err = rand.Read(salt); err != nil {
				s.mu.Unlock()
				errorJSON(w, 500, "random_failed", "cannot create share")
				return
			}
			sh.PasswordSalt = base64.RawURLEncoding.EncodeToString(salt)
			sh.PasswordHash = sharePassword(in.Password, sh.PasswordSalt)
		}
		s.meta.Shares[token] = sh
		err = s.saveMetaUnlocked()
		s.mu.Unlock()
		if err != nil {
			errorJSON(w, 500, "storage_error", "cannot persist share")
			return
		}
		writeJSON(w, 201, map[string]any{"token": sh.Token, "path": sh.Path, "expires_at": sh.ExpiresAt, "max_downloads": sh.MaxDownloads})
	case http.MethodDelete:
		token := r.URL.Query().Get("token")
		s.mu.Lock()
		_, ok := s.meta.Shares[token]
		delete(s.meta.Shares, token)
		err := s.saveMetaUnlocked()
		s.mu.Unlock()
		if !ok {
			errorJSON(w, 404, "not_found", "share not found")
			return
		}
		if err != nil {
			errorJSON(w, 500, "storage_error", "cannot persist state")
			return
		}
		writeJSON(w, 200, map[string]bool{"success": true})
	default:
		errorJSON(w, 405, "method_not_allowed", "GET, POST, or DELETE required")
	}
}

func (s *server) publicShare(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	token := strings.TrimPrefix(r.URL.Path, "/api/public/share/")
	s.mu.Lock()
	sh, ok := s.meta.Shares[token]
	st := s.meta.Files[sh.Path]
	password := r.Header.Get("X-Share-Password")
	if password == "" {
		password = r.URL.Query().Get("password")
	}
	validPassword := sh.PasswordHash == "" || validSharePassword(password, sh)
	if rs := s.shareFails[token]; sh.PasswordHash != "" && time.Now().Before(rs.Until) {
		s.mu.Unlock()
		errorJSON(w, 429, "rate_limited", "too many wrong passwords; try later")
		return
	}
	if !ok || time.Now().After(sh.ExpiresAt) || (sh.MaxDownloads > 0 && sh.Downloads >= sh.MaxDownloads) || !validPassword || st.Deleted {
		if ok && sh.PasswordHash != "" && !validPassword {
			rs := s.shareFails[token]
			rs.Count++
			if rs.Count >= sharePasswordLimit {
				rs.Until = time.Now().Add(time.Minute)
				rs.Count = 0
			}
			s.shareFails[token] = rs
		}
		s.mu.Unlock()
		errorJSON(w, 404, "not_found", "share not found")
		return
	}
	delete(s.shareFails, token)
	p, err := s.safePath(sh.Path, true)
	if err == nil {
		sh.Downloads++
		s.meta.Shares[token] = sh
		err = s.saveMetaUnlocked()
	}
	s.mu.Unlock()
	if err != nil {
		errorJSON(w, 500, "storage_error", "cannot access share")
		return
	}
	w.Header().Set("Content-Disposition", `attachment; filename="`+strings.ReplaceAll(filepath.Base(sh.Path), `"`, "")+`"`)
	// A share must serve what is current, never a cached copy from before the file changed.
	w.Header().Set("Cache-Control", "no-cache")
	http.ServeFile(w, r, p)
}

func (s *server) changes(w http.ResponseWriter, r *http.Request) {
	if r.Method != "GET" {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	after := int64(0)
	if v := r.URL.Query().Get("since"); v != "" {
		if t, e := time.Parse(time.RFC3339, v); e == nil {
			after = t.UnixNano()
		} else {
			errorJSON(w, 400, "invalid_since", "since must be RFC3339")
			return
		}
	}
	s.mu.Lock()
	out := []change{}
	for _, c := range s.meta.Changes {
		if c.Timestamp.UnixNano() > after {
			out = append(out, c)
		}
	}
	s.mu.Unlock()
	writeJSON(w, 200, map[string]any{"changes": out})
}
func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}
func errorJSON(w http.ResponseWriter, status int, code, msg string) {
	writeJSON(w, status, map[string]any{"error": code, "message": msg, "code": status})
}
