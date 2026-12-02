package main

// Bundled Craft editors. The gridcraft, wordcraft and deckcraft web builds are large static sites
// (37-70 MB of wasm), too big to ship inside the repository and too big to copy into WEB_DIR on a
// hardened deployment. The server installs them from their upstream release into STATE_DIR, the one
// tree it can always write, and serves them from there under /office/<app>/. A copy already present
// in WEB_DIR (a vendored deploy) still wins, so both layouts work.

import (
	"archive/zip"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path"
	"path/filepath"
	"strings"
	"sync"
	"time"
)

type craftApp struct {
	App     string
	Name    string
	Version string
	URL     string
	SHA256  string
}

// craftCatalog pins the exact upstream artefacts. The checksum is the release asset's own hash, so a
// tampered or truncated download is rejected before anything is unpacked.
var craftCatalog = []craftApp{
	{"wordcraft", "WordCraft", "0.19.1", "https://github.com/storytold/wordcraft/releases/download/v0.19.1/wordcraft-web-0.19.1.zip", "4124c4979e85619f00c12129b87164c841befeffafd752ab07cfe6ddc02a051a"},
	{"deckcraft", "DeckCraft", "0.20.0", "https://github.com/storytold/deckcraft/releases/download/v0.20.0/deckcraft-web-0.20.0.zip", "43df09982a8472b7abf3519b9018c049f3b5024e77f7983ed7fd9644860e0551"},
	{"gridcraft", "GridCraft", "0.20.0", "https://github.com/storytold/gridcraft/releases/download/v0.20.0/gridcraft-web-0.20.0.zip", "0ae1cc078775c692fcdb1f034367024d56f41cd143d9e47086f1b63796f07e4e"},
}

const craftMaxBytes = 512 << 20

func craftFor(app string) (craftApp, bool) {
	for _, c := range craftCatalog {
		if c.App == app {
			return c, true
		}
	}
	return craftApp{}, false
}

// craftMarker records what was installed and when. It lives inside the installed directory so the
// bundle and its version can never disagree.
type craftMarker struct {
	Version     string `json:"version"`
	InstalledAt string `json:"installed_at"`
}

// craftInstalledDir returns the directory holding a ready-to-serve copy of the app, or "".
func (s *server) craftInstalledDir(app string) string {
	for _, dir := range []string{
		filepath.Join(getenv("WEB_DIR", "../web"), "office", app),
		filepath.Join(s.stateDir, "office", app),
	} {
		if st, err := os.Stat(filepath.Join(dir, "index.html")); err == nil && !st.IsDir() {
			return dir
		}
	}
	return ""
}

func (s *server) craftMarker(dir string) craftMarker {
	var m craftMarker
	if b, err := os.ReadFile(filepath.Join(dir, "nodrive-craft.json")); err == nil {
		_ = json.Unmarshal(b, &m)
	}
	return m
}

// craftStatus is what Settings shows: whether the editor is ready, where it lives, and which version.
func (s *server) craftStatus() []map[string]any {
	out := make([]map[string]any, 0, len(craftCatalog))
	for _, c := range craftCatalog {
		dir := s.craftInstalledDir(c.App)
		entry := map[string]any{"app": c.App, "name": c.Name, "available_version": c.Version, "installed": dir != ""}
		if dir != "" {
			m := s.craftMarker(dir)
			entry["location"] = dir
			entry["version"] = m.Version
			entry["installed_at"] = m.InstalledAt
			entry["vendored"] = dir == filepath.Join(getenv("WEB_DIR", "../web"), "office", c.App)
		}
		out = append(out, entry)
	}
	return out
}

func (s *server) craftEditors(w http.ResponseWriter, r *http.Request) {
	if r.Method != "GET" {
		errorJSON(w, 405, "method_not_allowed", "GET required")
		return
	}
	writeJSON(w, 200, map[string]any{"editors": s.craftStatus(), "state_dir": s.stateDir})
}

var craftInstallMu sync.Mutex

func (s *server) craftInstall(w http.ResponseWriter, r *http.Request) {
	if r.Method != "POST" {
		errorJSON(w, 405, "method_not_allowed", "POST required")
		return
	}
	var in struct {
		App string `json:"app"`
	}
	if json.NewDecoder(io.LimitReader(r.Body, 1<<16)).Decode(&in) != nil {
		errorJSON(w, 400, "invalid_json", "request must be JSON")
		return
	}
	c, ok := craftFor(in.App)
	if !ok {
		errorJSON(w, 400, "unknown_app", "app must be gridcraft, wordcraft or deckcraft")
		return
	}
	if dir := s.craftInstalledDir(c.App); dir != "" {
		writeJSON(w, 200, map[string]any{"status": "already_installed", "location": dir, "editors": s.craftStatus()})
		return
	}
	// One install at a time: two concurrent extractions into the same target would race.
	if !craftInstallMu.TryLock() {
		errorJSON(w, 409, "busy", "another editor is installing right now")
		return
	}
	defer craftInstallMu.Unlock()
	if err := s.installCraft(c); err != nil {
		errorJSON(w, 502, "install_failed", err.Error())
		return
	}
	writeJSON(w, 200, map[string]any{"status": "installed", "location": s.craftInstalledDir(c.App), "editors": s.craftStatus()})
}

// craftUninstall deletes every copy of the app, so Settings can go back to "Install" and a later
// install starts clean. A failure to remove anything is reported instead of being swallowed: the
// caller must never be told the editor is gone while files remain.
func (s *server) craftUninstall(w http.ResponseWriter, r *http.Request) {
	if r.Method != "POST" {
		errorJSON(w, 405, "method_not_allowed", "POST required")
		return
	}
	var in struct {
		App string `json:"app"`
	}
	if json.NewDecoder(io.LimitReader(r.Body, 1<<16)).Decode(&in) != nil {
		errorJSON(w, 400, "invalid_json", "request must be JSON")
		return
	}
	c, ok := craftFor(in.App)
	if !ok {
		errorJSON(w, 400, "unknown_app", "app must be gridcraft, wordcraft or deckcraft")
		return
	}
	if !craftInstallMu.TryLock() {
		errorJSON(w, 409, "busy", "an editor is being installed or removed right now")
		return
	}
	defer craftInstallMu.Unlock()
	removed := []string{}
	for _, dir := range []string{
		filepath.Join(getenv("WEB_DIR", "../web"), "office", c.App),
		filepath.Join(s.stateDir, "office", c.App),
	} {
		if _, err := os.Lstat(dir); err != nil {
			continue
		}
		if err := os.RemoveAll(dir); err != nil {
			errorJSON(w, 502, "uninstall_failed", fmt.Errorf("cannot remove %s: %w", dir, err).Error())
			return
		}
		removed = append(removed, dir)
	}
	if len(removed) == 0 {
		writeJSON(w, 200, map[string]any{"status": "not_installed", "editors": s.craftStatus()})
		return
	}
	writeJSON(w, 200, map[string]any{"status": "uninstalled", "removed": removed, "editors": s.craftStatus()})
}

func (s *server) installCraft(c craftApp) error {
	base := filepath.Join(s.stateDir, "office")
	if err := os.MkdirAll(base, 0700); err != nil {
		return fmt.Errorf("cannot create %s: %w", base, err)
	}
	client := &http.Client{Timeout: 30 * time.Minute}
	resp, err := client.Get(c.URL)
	if err != nil {
		return fmt.Errorf("download failed: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != 200 {
		return fmt.Errorf("download failed: HTTP %d", resp.StatusCode)
	}
	tmp, err := os.CreateTemp(base, c.App+"-*.zip")
	if err != nil {
		return fmt.Errorf("cannot stage download: %w", err)
	}
	zipPath := tmp.Name()
	defer os.Remove(zipPath)
	sum := sha256.New()
	n, err := io.Copy(io.MultiWriter(tmp, sum), io.LimitReader(resp.Body, craftMaxBytes+1))
	tmp.Close()
	if err != nil {
		return fmt.Errorf("download failed: %w", err)
	}
	if n > craftMaxBytes {
		return errors.New("download exceeded the size limit")
	}
	if got := hex.EncodeToString(sum.Sum(nil)); got != c.SHA256 {
		return fmt.Errorf("checksum mismatch: got %s", got)
	}
	return extractCraft(zipPath, filepath.Join(base, c.App), c)
}

// extractCraft unpacks into a temporary directory beside the target and only swaps it in once every
// member has been written, so a failed install never leaves a half-served editor behind.
func extractCraft(zipPath, target string, c craftApp) error {
	zr, err := zip.OpenReader(zipPath)
	if err != nil {
		return fmt.Errorf("archive is unreadable: %w", err)
	}
	defer zr.Close()
	staging, err := os.MkdirTemp(filepath.Dir(target), c.App+"-staging-*")
	if err != nil {
		return fmt.Errorf("cannot create staging directory: %w", err)
	}
	defer os.RemoveAll(staging)
	var total int64
	for _, f := range zr.File {
		name := path.Clean("/" + strings.ReplaceAll(f.Name, "\\", "/"))
		if strings.Contains(name, "..") {
			return errors.New("archive contains an unsafe path")
		}
		// Release archives wrap everything in one top folder; serve the contents without it.
		rel := strings.TrimPrefix(strings.TrimPrefix(name, "/"), c.zipRoot())
		// The archive also carries a bare entry for the wrapper folder itself; it must not become a
		// stray directory beside the served files.
		if rel == "" || rel == strings.TrimSuffix(c.zipRoot(), "/") {
			continue
		}
		dest := filepath.Join(staging, filepath.FromSlash(rel))
		if !strings.HasPrefix(dest, staging+string(os.PathSeparator)) {
			return errors.New("archive escapes the install directory")
		}
		if f.FileInfo().IsDir() {
			if err := os.MkdirAll(dest, 0700); err != nil {
				return err
			}
			continue
		}
		total += int64(f.UncompressedSize64)
		if total > craftMaxBytes {
			return errors.New("archive expands past the size limit")
		}
		if err := os.MkdirAll(filepath.Dir(dest), 0700); err != nil {
			return err
		}
		if err := writeZipMember(f, dest); err != nil {
			return err
		}
	}
	if _, err := os.Stat(filepath.Join(staging, "index.html")); err != nil {
		return errors.New("archive has no index.html")
	}
	marker, _ := json.Marshal(craftMarker{Version: c.Version, InstalledAt: time.Now().UTC().Format(time.RFC3339)})
	if err := os.WriteFile(filepath.Join(staging, "nodrive-craft.json"), marker, 0600); err != nil {
		return err
	}
	if err := os.RemoveAll(target); err != nil {
		return err
	}
	return os.Rename(staging, target)
}

func (c craftApp) zipRoot() string { return c.App + "-web-" + c.Version + "/" }

func writeZipMember(f *zip.File, dest string) error {
	rc, err := f.Open()
	if err != nil {
		return err
	}
	defer rc.Close()
	out, err := os.OpenFile(dest, os.O_CREATE|os.O_TRUNC|os.O_WRONLY, 0600)
	if err != nil {
		return err
	}
	if _, err := io.Copy(out, rc); err != nil {
		out.Close()
		return err
	}
	return out.Close()
}

// craftAssets serves a bundled editor from wherever it was installed. The hashed .js/.wasm names may
// be cached forever; index.html is revalidated so an upgrade is picked up.
func (s *server) craftAssets() http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		clean := path.Clean("/" + r.URL.Path)
		rest := strings.TrimPrefix(clean, "/office/")
		app, rel := rest, ""
		if i := strings.Index(rest, "/"); i >= 0 {
			app, rel = rest[:i], rest[i+1:]
		}
		if _, ok := craftFor(app); !ok {
			http.NotFound(w, r)
			return
		}
		dir := s.craftInstalledDir(app)
		if dir == "" {
			http.NotFound(w, r)
			return
		}
		slash := r.URL.Path[len(r.URL.Path)-1] == '/'
		if !slash {
			// The page loads its assets through relative URLs, so it needs the trailing slash.
			if rel == "" {
				http.Redirect(w, r, "/office/"+app+"/", http.StatusMovedPermanently)
				return
			}
		} else if rel == "" {
			rel = "index.html"
		}
		switch strings.ToLower(filepath.Ext(rel)) {
		case ".wasm":
			w.Header().Set("Content-Type", "application/wasm")
		case ".js":
			w.Header().Set("Content-Type", "text/javascript; charset=utf-8")
		case ".html":
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			w.Header().Set("Cache-Control", "no-cache")
		}
		serveEditorAsset(w, r, clean, http.StripPrefix("/office/"+app+"/", http.FileServer(http.Dir(dir))))
	})
}

// craftApps lists the installed apps, used by the capability flags in /api/config.
func (s *server) craftApps() map[string]bool {
	out := map[string]bool{}
	for _, c := range craftCatalog {
		out[c.App] = s.craftInstalledDir(c.App) != ""
	}
	return out
}
