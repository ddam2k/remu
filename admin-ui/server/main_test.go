package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestWebDeploymentCache(t *testing.T) {
	dir := t.TempDir()
	if err := os.Mkdir(filepath.Join(dir, "assets"), 0700); err != nil {
		t.Fatal(err)
	}
	for name, body := range map[string]string{
		"index.html":               "<html>latest</html>",
		"assets/index-AbCd1234.js": "new app",
		"assets/logo.svg":          "<svg/>",
	} {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0600); err != nil {
			t.Fatal(err)
		}
	}
	a := &App{cfg: Config{WebDir: dir}}
	for _, tc := range []struct {
		path, cache, body string
		status            int
	}{
		{"/", "no-store", "<html>latest</html>", 200},
		{"/vms/new", "no-store", "<html>latest</html>", 200},
		{"/index.html", "no-store", "<html>latest</html>", 200},
		{"/assets/index-AbCd1234.js", "public, max-age=31536000, immutable", "new app", 200},
		{"/assets/logo.svg", "no-store", "<svg/>", 200},
		{"/assets/index-Old12345.js", "no-store", "404 page not found\n", 404},
	} {
		t.Run(tc.path, func(t *testing.T) {
			req := httptest.NewRequest(http.MethodGet, tc.path, nil)
			if strings.Contains(tc.body, "<html>") {
				req.Header.Set("If-Modified-Since", time.Now().Add(time.Hour).UTC().Format(http.TimeFormat))
			}
			w := httptest.NewRecorder()
			a.web(w, req)
			if w.Code != tc.status || w.Header().Get("Cache-Control") != tc.cache || w.Body.String() != tc.body {
				t.Fatalf("got status %d, cache %q, body %q", w.Code, w.Header().Get("Cache-Control"), w.Body.String())
			}
		})
	}
}

func testApp(t *testing.T) (*App, *int) {
	t.Helper()
	db, err := sql.Open("sqlite", filepath.Join(t.TempDir(), "test.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { db.Close() })
	db.SetMaxOpenConns(1)
	if err := migrate(db); err != nil {
		t.Fatal(err)
	}
	if err := createUser(db, "admin", "Administrator", "admin", "admin-password-123"); err != nil {
		t.Fatal(err)
	}
	if err := createUser(db, "viewer", "Viewer", "viewer", "viewer-password-123"); err != nil {
		t.Fatal(err)
	}
	calls := 0
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer test-token" {
			t.Error("missing upstream token")
		}
		w.Header().Set("Content-Type", "application/json")
		if r.URL.Path == "/v1/groups" {
			_, _ = w.Write([]byte(`{"enabled":false,"groups":[]}`))
			return
		}
		calls++
		_, _ = w.Write([]byte(`{"name":"test","nodes":1}`))
	}))
	t.Cleanup(up.Close)
	u, _ := url.Parse(up.URL)
	tokenFile := filepath.Join(t.TempDir(), "token")
	if err := os.WriteFile(tokenFile, []byte("test-token\n"), 0600); err != nil {
		t.Fatal(err)
	}
	a := &App{cfg: Config{TokenFile: tokenFile, RemuURL: up.URL}, db: db, upstream: u, client: &http.Client{Timeout: time.Second}, loginFails: map[string][]time.Time{}}
	return a, &calls
}

func loginTest(t *testing.T, a *App, user, password string) (*http.Cookie, string) {
	t.Helper()
	body, _ := json.Marshal(map[string]string{"username": user, "password": password})
	r := httptest.NewRequest("POST", "/api/auth/login", bytes.NewReader(body))
	r.Header.Set("Content-Type", "application/json")
	w := httptest.NewRecorder()
	a.api(w, r)
	if w.Code != 200 {
		t.Fatalf("login: %d %s", w.Code, w.Body.String())
	}
	var result struct {
		CSRF string `json:"csrf"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &result); err != nil {
		t.Fatal(err)
	}
	return w.Result().Cookies()[0], result.CSRF
}

func TestAccessControlAndProxy(t *testing.T) {
	a, calls := testApp(t)
	adminCookie, csrf := loginTest(t, a, "admin", "admin-password-123")
	viewerCookie, viewerCSRF := loginTest(t, a, "viewer", "viewer-password-123")
	call := func(method, path, body string, cookie *http.Cookie, token string) *httptest.ResponseRecorder {
		r := httptest.NewRequest(method, path, strings.NewReader(body))
		if cookie != nil {
			r.AddCookie(cookie)
		}
		if token != "" {
			r.Header.Set("X-CSRF-Token", token)
		}
		if body != "" {
			r.Header.Set("Content-Type", "application/json")
		}
		w := httptest.NewRecorder()
		a.api(w, r)
		return w
	}
	if got := call("GET", "/api/remu/cluster/status", "", nil, ""); got.Code != 401 {
		t.Fatalf("anonymous read: %d", got.Code)
	}
	if got := call("GET", "/api/remu/cluster/status", "", viewerCookie, ""); got.Code != 200 {
		t.Fatalf("viewer read: %d", got.Code)
	}
	if got := call("GET", "/api/remu/vms/vm-test/processes", "", viewerCookie, ""); got.Code != 403 {
		t.Fatalf("viewer process access: %d", got.Code)
	}
	if !allowedRemu("GET", []string{"vms", "vm-test", "processes"}) || allowedRemu("POST", []string{"vms", "vm-test", "processes"}) {
		t.Fatal("process endpoint must be read-only")
	}
	const logs = "/api/remu/vms/vm-test/system-logs"
	if got := call("GET", logs, "", viewerCookie, ""); got.Code != 403 {
		t.Fatalf("viewer system logs: %d", got.Code)
	}
	if got := call("GET", logs, "", adminCookie, ""); got.Code != 200 {
		t.Fatalf("admin system logs: %d", got.Code)
	}
	if allowedRemu("POST", []string{"vms", "vm-test", "system-logs"}) {
		t.Fatal("VM system logs must be read-only")
	}
	if got := call("POST", "/api/remu/vms", `{"name":"x"}`, viewerCookie, viewerCSRF); got.Code != 403 {
		t.Fatalf("viewer write: %d", got.Code)
	}
	if got := call("POST", "/api/remu/vms", `{"name":"x"}`, adminCookie, ""); got.Code != 403 {
		t.Fatalf("missing CSRF: %d", got.Code)
	}
	if got := call("GET", "/api/remu/node/resources", "", adminCookie, ""); got.Code != 404 {
		t.Fatalf("internal API escaped allowlist: %d", got.Code)
	}
	if got := call("GET", "/api/remu/storage/raw/../../etc", "", adminCookie, ""); got.Code != 404 {
		t.Fatalf("storage path escaped allowlist: %d", got.Code)
	}
	if got := call("GET", "/api/remu/storage/rbd", "", viewerCookie, ""); got.Code != 200 {
		t.Fatalf("storage read: %d", got.Code)
	}
	if got := call("POST", "/api/remu/storage/rbd", `{"name":"test","size_gib":1}`, viewerCookie, viewerCSRF); got.Code != 403 {
		t.Fatalf("viewer storage write: %d", got.Code)
	}
	if got := call("DELETE", "/api/remu/storage/cephfs/test", "", viewerCookie, viewerCSRF); got.Code != 403 {
		t.Fatalf("viewer storage delete: %d", got.Code)
	}
	if got := call("POST", "/api/remu/vms", `{"name":"x"}`, adminCookie, csrf); got.Code != 200 {
		t.Fatalf("admin write: %d %s", got.Code, got.Body.String())
	}
	consoleSize := "/api/remu/vms/" + testVM + "/console/size"
	size := `{"stream":"0123456789abcdef0123456789abcdef","cols":120,"rows":40}`
	if got := call("GET", consoleSize, "", viewerCookie, ""); got.Code != 200 {
		t.Fatalf("viewer console size read: %d", got.Code)
	}
	if got := call("PUT", consoleSize, size, viewerCookie, viewerCSRF); got.Code != 403 {
		t.Fatalf("viewer console size update: %d", got.Code)
	}
	if got := call("PUT", consoleSize, size, adminCookie, csrf); got.Code != 200 {
		t.Fatalf("admin console size update: %d %s", got.Code, got.Body.String())
	}
	containerEnv := "/api/remu/vms/" + testVM + "/container-env"
	if got := call("GET", containerEnv, "", viewerCookie, ""); got.Code != 403 {
		t.Fatalf("viewer container environment read: %d", got.Code)
	}
	if got := call("GET", containerEnv, "", adminCookie, ""); got.Code != 200 {
		t.Fatalf("admin container environment read: %d %s", got.Code, got.Body.String())
	}
	autostart := "/api/remu/vms/" + testVM + "/autostart"
	startup := `{"enabled":true,"container":false,"entrypoint":[],"command":["/opt/app"]}`
	if got := call("GET", autostart, "", viewerCookie, ""); got.Code != 403 {
		t.Fatalf("viewer autostart read: %d", got.Code)
	}
	if got := call("PUT", autostart, startup, viewerCookie, viewerCSRF); got.Code != 403 {
		t.Fatalf("viewer autostart update: %d", got.Code)
	}
	if got := call("GET", autostart, "", adminCookie, ""); got.Code != 200 {
		t.Fatalf("admin autostart read: %d %s", got.Code, got.Body.String())
	}
	if got := call("PUT", autostart, startup, adminCookie, csrf); got.Code != 200 {
		t.Fatalf("admin autostart update: %d %s", got.Code, got.Body.String())
	}
	if got := call("POST", "/api/remu/storage/autostart/node-a", `{"disk":"/test.raw"}`, adminCookie, csrf); got.Code != 200 {
		t.Fatalf("admin disk autostart read: %d %s", got.Code, got.Body.String())
	}
	overlayPath := "/api/remu/storage/raw/node-a/clone/overlay"
	overlay := `{"source":{"type":"raw","name":"base"}}`
	if got := call("GET", overlayPath, "", adminCookie, ""); got.Code != 404 {
		t.Fatalf("overlay creation path is POST only: %d", got.Code)
	}
	if got := call("POST", overlayPath, overlay, viewerCookie, viewerCSRF); got.Code != 403 {
		t.Fatalf("viewer overlay creation: %d", got.Code)
	}
	if got := call("POST", overlayPath, overlay, adminCookie, csrf); got.Code != 200 {
		t.Fatalf("admin overlay creation: %d %s", got.Code, got.Body.String())
	}
	if *calls != 11 {
		t.Fatalf("upstream calls=%d, want 11", *calls)
	}
}

func TestInventoryCacheProxy(t *testing.T) {
	a, _ := testApp(t)
	cookie, csrf := loginTest(t, a, "admin", "admin-password-123")
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		want := ""
		if r.Method == "GET" {
			want = "true"
		}
		if got := r.Header.Get("X-Remu-Inventory-Cache"); got != want {
			t.Errorf("%s inventory header = %q, want %q", r.Method, got, want)
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`[]`))
	}))
	t.Cleanup(up.Close)
	a.upstream, _ = url.Parse(up.URL)
	for _, method := range []string{"GET", "POST"} {
		r := httptest.NewRequest(method, "/api/remu/storage/rbd", strings.NewReader(`{}`))
		r.AddCookie(cookie)
		r.Header.Set("X-CSRF-Token", csrf)
		r.Header.Set("X-Remu-Inventory-Cache", "true")
		w := httptest.NewRecorder()
		a.api(w, r)
		if w.Code != http.StatusOK {
			t.Fatalf("%s inventory proxy: %d %s", method, w.Code, w.Body.String())
		}
	}
}

func TestUserAPITokenRevocation(t *testing.T) {
	a, _ := testApp(t)
	cookie, csrf := loginTest(t, a, "viewer", "viewer-password-123")
	create := httptest.NewRequest("POST", "/api/auth/tokens", strings.NewReader(`{"name":"cli","days":1}`))
	create.AddCookie(cookie)
	create.Header.Set("X-CSRF-Token", csrf)
	create.Header.Set("Content-Type", "application/json")
	w := httptest.NewRecorder()
	a.api(w, create)
	if w.Code != 201 {
		t.Fatalf("create token: %d %s", w.Code, w.Body.String())
	}
	var token struct {
		ID    string `json:"id"`
		Token string `json:"token"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &token); err != nil || len(token.Token) != 43 {
		t.Fatalf("invalid token response: %v", err)
	}
	var stored string
	if err := a.db.QueryRow("SELECT token_hash FROM api_tokens WHERE id=$1", token.ID).Scan(&stored); err != nil || stored == token.Token || stored != hashToken(token.Token) {
		t.Fatalf("token storage mismatch: %v", err)
	}
	call := func() int {
		r := httptest.NewRequest("GET", "/api/remu/cluster/status", nil)
		r.Header.Set("Authorization", "Bearer "+token.Token)
		response := httptest.NewRecorder()
		a.api(response, r)
		return response.Code
	}
	if got := call(); got != 200 {
		t.Fatalf("token rejected: %d", got)
	}
	revoke := httptest.NewRequest("DELETE", "/api/auth/tokens/"+token.ID, nil)
	revoke.AddCookie(cookie)
	revoke.Header.Set("X-CSRF-Token", csrf)
	w = httptest.NewRecorder()
	a.api(w, revoke)
	if w.Code != 204 {
		t.Fatalf("revoke token: %d %s", w.Code, w.Body.String())
	}
	if got := call(); got != 401 {
		t.Fatalf("revoked token accepted: %d", got)
	}
}

func TestResourceOwnershipRequiresActiveUser(t *testing.T) {
	a, calls := testApp(t)
	cookie, csrf := loginTest(t, a, "admin", "admin-password-123")
	var principal string
	if err := a.db.QueryRow(`SELECT i.principal FROM user_identity i JOIN users u ON u.id=i.user_id WHERE u.username='viewer'`).Scan(&principal); err != nil {
		t.Fatal(err)
	}
	call := func(path, key string) int {
		body, _ := json.Marshal(map[string]string{key: principal})
		r := httptest.NewRequest("POST", path, bytes.NewReader(body))
		r.AddCookie(cookie)
		r.Header.Set("X-CSRF-Token", csrf)
		r.Header.Set("Content-Type", "application/json")
		w := httptest.NewRecorder()
		a.api(w, r)
		return w.Code
	}
	if got := call("/api/resources/transfer", "target_owner_id"); got != 200 {
		t.Fatalf("active owner: %d", got)
	}
	if _, err := a.db.Exec(`UPDATE users SET active=0 WHERE username='viewer'`); err != nil {
		t.Fatal(err)
	}
	for _, entry := range []struct{ path, key string }{
		{"/api/resources/transfer", "target_owner_id"},
		{"/api/resources/artifacts", "owner_id"},
		{"/api/resources/vm/test/adopt", "owner_id"},
	} {
		if got := call(entry.path, entry.key); got != 400 {
			t.Errorf("inactive owner %s: %d", entry.path, got)
		}
	}
	if *calls != 1 {
		t.Fatalf("inactive ownership request reached controller: calls=%d", *calls)
	}
}

func TestQCOW2DownloadStopsWhenAccountDisabled(t *testing.T) {
	a, _ := testApp(t)
	cookie, _ := loginTest(t, a, "admin", "admin-password-123")
	started := make(chan struct{})
	stopped := make(chan struct{})
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/octet-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("qcow2"))
		w.(http.Flusher).Flush()
		close(started)
		select {
		case <-r.Context().Done():
			close(stopped)
		case <-time.After(10 * time.Second):
		}
	}))
	defer up.Close()
	a.upstream, _ = url.Parse(up.URL)
	r := httptest.NewRequest("GET", "/api/remu/storage/raw/node-a/root/qcow2", nil)
	r.AddCookie(cookie)
	finished := make(chan struct{})
	go func() {
		defer close(finished)
		a.api(httptest.NewRecorder(), r)
	}()
	select {
	case <-started:
	case <-time.After(5 * time.Second):
		t.Fatal("download did not start")
	}
	if _, err := a.db.Exec(`UPDATE users SET active=0 WHERE username='admin'`); err != nil {
		t.Fatal(err)
	}
	select {
	case <-stopped:
	case <-time.After(7 * time.Second):
		t.Fatal("upstream download continued after deactivation")
	}
	<-finished
}

func TestSnapshotAllowlist(t *testing.T) {
	id := "snap-0123456789abcdef0123456789abcdef"
	for _, tc := range []struct {
		method string
		parts  []string
		want   bool
	}{
		{"GET", []string{"snapshots"}, true},
		{"POST", []string{"snapshots"}, false},
		{"GET", []string{"snapshots", id}, true},
		{"GET", []string{"snapshots", id, "template-demand"}, true},
		{"POST", []string{"snapshots", id, "template-demand"}, false},
		{"DELETE", []string{"snapshots", id}, true},
		{"PUT", []string{"snapshots", id}, false},
		{"DELETE", []string{"snapshots", "snap-bad"}, false},
		{"DELETE", []string{"snapshots", "../token"}, false},
		{"POST", []string{"vms", "vm-0123456789abcdef0123456789abcdef", "snapshots", id, "restore"}, true},
		{"GET", []string{"vms", "vm-0123456789abcdef0123456789abcdef", "snapshots", id, "restore"}, false},
		{"GET", []string{"vms", "vm-0123456789abcdef0123456789abcdef", "snapshots", id, "restore-check"}, true},
		{"POST", []string{"vms", "vm-0123456789abcdef0123456789abcdef", "snapshots", id, "restore-check"}, false},
		{"POST", []string{"vms", "vm-0123456789abcdef0123456789abcdef", "snapshots", "../token", "restore"}, false},
	} {
		if got := allowedRemu(tc.method, tc.parts); got != tc.want {
			t.Fatalf("%s %v = %v, want %v", tc.method, tc.parts, got, tc.want)
		}
	}
}

func TestVMDeleteProxy(t *testing.T) {
	a, calls := testApp(t)
	adminCookie, csrf := loginTest(t, a, "admin", "admin-password-123")
	viewerCookie, viewerCSRF := loginTest(t, a, "viewer", "viewer-password-123")
	path := "/api/remu/vms/vm-0123456789abcdef0123456789abcdef"
	call := func(cookie *http.Cookie, token string) int {
		r := httptest.NewRequest("DELETE", path, nil)
		r.AddCookie(cookie)
		if token != "" {
			r.Header.Set("X-CSRF-Token", token)
		}
		w := httptest.NewRecorder()
		a.api(w, r)
		return w.Code
	}
	if got := call(viewerCookie, viewerCSRF); got != 403 {
		t.Fatalf("viewer delete: %d", got)
	}
	if got := call(adminCookie, ""); got != 403 {
		t.Fatalf("delete without CSRF: %d", got)
	}
	if got := call(adminCookie, csrf); got != 200 {
		t.Fatalf("admin delete: %d", got)
	}
	if *calls != 1 {
		t.Fatalf("upstream calls=%d, want 1", *calls)
	}
	if allowedRemu("DELETE", []string{"vms", "../token"}) {
		t.Fatal("unsafe VM path accepted")
	}
	if !allowedRemu("GET", []string{"vms", "vm-0123456789abcdef0123456789abcdef", "delete-plan"}) {
		t.Fatal("VM delete plan unavailable")
	}
	path += "?delete_snapshots=true"
	if got := call(adminCookie, csrf); got != 400 {
		t.Fatalf("unconfirmed snapshot deletion: %d", got)
	}
	path += "&snapshot_version=" + hashToken("confirmed")
	if got := call(adminCookie, csrf); got != 200 {
		t.Fatalf("confirmed snapshot deletion: %d", got)
	}
	path += "&snapshot_version=" + hashToken("duplicate")
	if got := call(adminCookie, csrf); got != 400 || *calls != 2 {
		t.Fatalf("duplicate version: %d, upstream calls=%d", got, *calls)
	}
}

func TestServiceGroupScaleProxy(t *testing.T) {
	a, calls := testApp(t)
	adminCookie, adminCSRF := loginTest(t, a, "admin", "admin-password-123")
	viewerCookie, viewerCSRF := loginTest(t, a, "viewer", "viewer-password-123")
	path := "/api/remu/service-groups/test-group/scale"
	for _, tc := range []struct {
		method string
		cookie *http.Cookie
		csrf   string
		want   int
	}{
		{"PUT", adminCookie, adminCSRF, 200},
		{"PUT", viewerCookie, viewerCSRF, 403},
		{"PUT", adminCookie, "", 403},
		{"POST", adminCookie, adminCSRF, 404},
	} {
		r := httptest.NewRequest(tc.method, path, strings.NewReader(`{"replicas":3}`))
		r.AddCookie(tc.cookie)
		r.Header.Set("Content-Type", "application/json")
		r.Header.Set("X-CSRF-Token", tc.csrf)
		w := httptest.NewRecorder()
		a.api(w, r)
		if w.Code != tc.want {
			t.Fatalf("%s scale status=%d, want %d", tc.method, w.Code, tc.want)
		}
	}
	if *calls != 1 {
		t.Fatalf("upstream calls=%d, want 1", *calls)
	}
	if allowedRemu("PUT", []string{"service-groups", "../token", "scale"}) {
		t.Fatal("invalid service group path accepted")
	}
}

func TestDeploymentRoutes(t *testing.T) {
	for _, tc := range []struct {
		method, path string
		allowed bool
	}{
		{"POST", "service-groups/web/deployments", true},
		{"GET", "service-groups/web/deployments/abc", true},
		{"GET", "service-groups/web/deployments/abc/logs/vm-123", true},
		{"POST", "service-groups/web/deployments/abc/logs/vm-123", false},
		{"GET", "service-groups/web/deployments/abc/logs/..", false},
		{"GET", "service-groups/web/deployments/abc/console/vm-123", false},
	} {
		if allowedRemu(tc.method, strings.Split(tc.path, "/")) != tc.allowed {
			t.Errorf("%s %s expected allowed=%t", tc.method, tc.path, tc.allowed)
		}
	}
}

func TestGuestAgentInstallProxy(t *testing.T) {
	path := []string{"vms", testVM, "agent", "install"}
	if !allowedRemu("GET", path) || !allowedRemu("POST", path) || allowedRemu("DELETE", path) {
		t.Fatal("unexpected guest agent installation methods")
	}
	if allowedRemu("POST", []string{"vms", testVM, "agent", "other"}) {
		t.Fatal("unknown agent action accepted")
	}
	serial := append(path, "serial")
	if !allowedRemu("POST", serial) || allowedRemu("GET", serial) {
		t.Fatal("unexpected serial installation methods")
	}
}

func TestHotplugDevelopmentProxy(t *testing.T) {
	a, calls := testApp(t)
	admin, csrf := loginTest(t, a, "admin", "admin-password-123")
	viewer, viewerCSRF := loginTest(t, a, "viewer", "viewer-password-123")
	prefix := "/api/remu/vms/vm-0123456789abcdef0123456789abcdef/"
	for _, tc := range []struct {
		method, suffix string
		cookie         *http.Cookie
		csrf           string
		want           int
	}{
		{"GET", "hotplug", admin, csrf, 200},
		{"POST", "hotplug", admin, csrf, 200},
		{"DELETE", "hotplug/att-test", admin, csrf, 200},
		{"POST", "development", admin, csrf, 200},
		{"DELETE", "development", admin, csrf, 200},
		{"POST", "development", viewer, viewerCSRF, 403},
		{"POST", "hotplug", admin, "", 403},
		{"PUT", "development", admin, csrf, 404},
	} {
		r := httptest.NewRequest(tc.method, prefix+tc.suffix, strings.NewReader("{}"))
		r.AddCookie(tc.cookie)
		r.Header.Set("Content-Type", "application/json")
		r.Header.Set("X-CSRF-Token", tc.csrf)
		w := httptest.NewRecorder()
		a.api(w, r)
		if w.Code != tc.want {
			t.Fatalf("%s %s: got %d, want %d", tc.method, tc.suffix, w.Code, tc.want)
		}
	}
	if *calls != 5 {
		t.Fatalf("upstream calls=%d, want 5", *calls)
	}
}

func TestGraphicalConsoleAllowlist(t *testing.T) {
	id := "vm-0123456789abcdef0123456789abcdef"
	for _, tc := range []struct {
		method string
		parts  []string
		want   bool
	}{
		{"GET", []string{"vms", id, "screen"}, true},
		{"POST", []string{"vms", id, "screen"}, false},
		{"POST", []string{"vms", id, "input"}, true},
		{"GET", []string{"vms", id, "input"}, false},
		{"POST", []string{"vms", "../token", "input"}, false},
	} {
		if got := allowedRemu(tc.method, tc.parts); got != tc.want {
			t.Fatalf("%s %v = %v, want %v", tc.method, tc.parts, got, tc.want)
		}
	}
}

func TestGraphicalScreenBlobAllowedByCSP(t *testing.T) {
	w := httptest.NewRecorder()
	securityHeaders(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
	})).ServeHTTP(w, httptest.NewRequest(http.MethodGet, "/", nil))
	csp := w.Header().Get("Content-Security-Policy")
	if !strings.Contains(csp, "img-src 'self' data: blob:") {
		t.Fatalf("graphical VM screen blob blocked by CSP: %s", csp)
	}
	if !strings.Contains(csp, "connect-src 'self' ws://example.com") {
		t.Fatalf("graphical VM WebSocket blocked by CSP: %s", csp)
	}
}

func TestISOBootEndpointRemoved(t *testing.T) {
	for _, tc := range []struct {
		method string
		parts  []string
		want   bool
	}{
		{"POST", []string{"storage", "iso", "ubuntu", "boot"}, false},
		{"GET", []string{"storage", "iso", "ubuntu", "boot"}, false},
		{"POST", []string{"storage", "iso", "../token", "boot"}, false},
	} {
		if got := allowedRemu(tc.method, tc.parts); got != tc.want {
			t.Fatalf("%s %v = %v, want %v", tc.method, tc.parts, got, tc.want)
		}
	}
}

func TestISOChunkProxyAndLimits(t *testing.T) {
	a, _ := testApp(t)
	cookie, csrf := loginTest(t, a, "admin", "admin-password-123")
	var received []byte
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !strings.HasPrefix(r.URL.Path, "/v1/storage/iso/install/chunks/") || r.Method != "PUT" {
			t.Errorf("unexpected upstream request: %s %s", r.Method, r.URL.Path)
		}
		if r.Header.Get("Content-Type") != "application/octet-stream" {
			t.Errorf("unexpected content type: %s", r.Header.Get("Content-Type"))
		}
		received, _ = io.ReadAll(r.Body)
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"offset":1048576}`))
	}))
	defer up.Close()
	a.upstream, _ = url.Parse(up.URL)
	data := bytes.Repeat([]byte{0xa5}, isoChunkLimit)
	call := func(body []byte, path string) *httptest.ResponseRecorder {
		r := httptest.NewRequest("PUT", path, bytes.NewReader(body))
		r.AddCookie(cookie)
		r.Header.Set("X-CSRF-Token", csrf)
		r.Header.Set("Content-Type", "application/octet-stream")
		w := httptest.NewRecorder()
		a.api(w, r)
		return w
	}
	if got := call(data, "/api/remu/storage/iso/install/chunks/0"); got.Code != 200 {
		t.Fatalf("ISO chunk upload: %d %s", got.Code, got.Body.String())
	}
	if !bytes.Equal(received, data) {
		t.Fatal("ISO bytes changed in proxy")
	}
	if got := call(append(data, 0), "/api/remu/storage/iso/install/chunks/0"); got.Code != 413 {
		t.Fatalf("oversized ISO chunk: %d", got.Code)
	}
	if got := call([]byte{1}, "/api/remu/storage/iso/install/chunks/1"); got.Code != 404 {
		t.Fatalf("unaligned ISO chunk: %d", got.Code)
	}
	if got := call([]byte{1}, "/api/remu/storage/iso/install/chunks/8388608"); got.Code != 200 {
		t.Fatalf("subsequent ISO chunk: %d %s", got.Code, got.Body.String())
	}
	var audited int
	if err := a.db.QueryRow("SELECT count(*) FROM audit WHERE resource LIKE '/v1/storage/iso/install/chunks/%'").Scan(&audited); err != nil || audited != 1 {
		t.Fatalf("expected one successful upload start audit, got %d (%v)", audited, err)
	}
}

func TestQCOW2Transfers(t *testing.T) {
	a, _ := testApp(t)
	admin, csrf := loginTest(t, a, "admin", "admin-password-123")
	viewer, viewerCSRF := loginTest(t, a, "viewer", "viewer-password-123")
	const path = "/storage/raw/node-a/root/qcow2"
	const capabilities = "/storage/raw/node-a/qcow2/capabilities"
	const attachment = `attachment; filename="root.qcow2"`
	data := bytes.Repeat([]byte{0xa5}, 3<<20)
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/v1/groups" {
			writeJSON(w, http.StatusOK, map[string]bool{"enabled": false})
			return
		}
		if r.URL.Path == "/v1"+capabilities && r.Method == http.MethodGet {
			writeJSON(w, http.StatusOK, map[string]bool{"supported": false})
			return
		}
		if r.URL.Path != "/v1"+path {
			t.Errorf("unexpected upstream path %s", r.URL.Path)
		}
		if r.Method == http.MethodPost {
			received, err := io.ReadAll(r.Body)
			if err != nil || !bytes.Equal(received, data) || r.Header.Get("Content-Type") != "application/octet-stream" {
				t.Error("QCOW2 upload body or content type changed")
			}
			w.WriteHeader(http.StatusCreated)
			return
		}
		w.Header().Set("Content-Type", "application/octet-stream")
		w.Header().Set("Content-Disposition", attachment)
		w.Header().Set("Content-Length", strconv.Itoa(len(data)))
		_, _ = w.Write(data)
	}))
	defer up.Close()
	a.upstream, _ = url.Parse(up.URL)
	capabilityRequest := httptest.NewRequest(http.MethodGet, "/api/remu"+capabilities, nil)
	capabilityRequest.AddCookie(admin)
	capabilityResponse := httptest.NewRecorder()
	a.api(capabilityResponse, capabilityRequest)
	if capabilityResponse.Code != 200 || !strings.Contains(capabilityResponse.Body.String(), `"supported":false`) {
		t.Fatalf("QCOW2 capability check: %d %s", capabilityResponse.Code, capabilityResponse.Body.String())
	}
	call := func(method string, user *http.Cookie, token string, size int64) *httptest.ResponseRecorder {
		r := httptest.NewRequest(method, "/api/remu"+path, nil)
		r.AddCookie(user)
		if method == http.MethodPost {
			r.Header.Set("Content-Type", "application/octet-stream")
			r.Header.Set("X-CSRF-Token", token)
			r.Body = io.NopCloser(bytes.NewReader(data))
			r.ContentLength = size
		}
		w := httptest.NewRecorder()
		a.api(w, r)
		return w
	}

	if got := call("POST", admin, csrf, int64(len(data))); got.Code != 201 {
		t.Fatalf("QCOW2 upload: %d %s", got.Code, got.Body.String())
	}
	if got := call("POST", admin, csrf, qcow2UploadLimit+1); got.Code != 413 {
		t.Fatalf("oversized QCOW2 upload: %d", got.Code)
	}
	got := call("GET", admin, "", 0)
	if got.Code != 200 || got.Header().Get("Content-Disposition") != attachment ||
		got.Header().Get("Content-Length") != strconv.Itoa(len(data)) || !bytes.Equal(got.Body.Bytes(), data) {
		t.Fatal("QCOW2 download body or headers changed")
	}
	if got := call("GET", viewer, "", 0); got.Code != 403 {
		t.Fatalf("viewer QCOW2 download: %d", got.Code)
	}
	if got := call("POST", viewer, viewerCSRF, int64(len(data))); got.Code != 403 {
		t.Fatalf("viewer QCOW2 upload: %d", got.Code)
	}
}

func TestVMFileTransferProxy(t *testing.T) {
	a, _ := testApp(t)
	admin, csrf := loginTest(t, a, "admin", "admin-password-123")
	viewer, _ := loginTest(t, a, "viewer", "viewer-password-123")
	const path = "/vms/vm-test/transfer/file"
	const name = "folder/한글 file.bin"
	const attachment = "attachment; filename=sample.bin"
	data := bytes.Repeat([]byte{0, 0xff, 0x21}, 2<<20)
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/v1/groups" {
			writeJSON(w, 200, map[string]bool{"enabled": false})
			return
		}
		if r.URL.Path != "/v1"+path || r.URL.Query().Get("path") != name {
			t.Errorf("wrong transfer URL: %s", r.URL.String())
		}
		if r.Method == "PUT" {
			received, err := io.ReadAll(r.Body)
			if err != nil || !bytes.Equal(received, data) || r.Header.Get("X-Remu-Upload-Length") != strconv.Itoa(len(data)) {
				t.Error("file upload bytes or length changed")
			}
			w.WriteHeader(201)
			return
		}
		w.Header().Set("Content-Type", "application/octet-stream")
		w.Header().Set("Content-Disposition", attachment)
		w.Header().Set("Content-Length", strconv.Itoa(len(data)))
		_, _ = w.Write(data)
	}))
	defer up.Close()
	a.upstream, _ = url.Parse(up.URL)
	call := func(method string, user *http.Cookie, query string) *httptest.ResponseRecorder {
		r := httptest.NewRequest(method, "/api/remu"+path+"?"+query, nil)
		r.AddCookie(user)
		if method == "PUT" {
			r.Header.Set("Content-Type", "application/octet-stream")
			r.Header.Set("X-CSRF-Token", csrf)
			r.Body = io.NopCloser(bytes.NewReader(data))
			r.ContentLength = int64(len(data))
		}
		w := httptest.NewRecorder()
		a.api(w, r)
		return w
	}
	query := url.Values{"path": {name}}.Encode()
	if got := call("PUT", admin, query); got.Code != 201 {
		t.Fatalf("upload: %d %s", got.Code, got.Body.String())
	}
	got := call("GET", admin, query)
	if got.Code != 200 || got.Header().Get("Content-Disposition") != attachment || !bytes.Equal(got.Body.Bytes(), data) {
		t.Fatal("download bytes/header changed")
	}
	if got := call("GET", viewer, query); got.Code != 403 {
		t.Fatalf("viewer download: %d", got.Code)
	}
	if got := call("GET", admin, "path=a&path=b"); got.Code != 400 {
		t.Fatalf("duplicate path query: %d", got.Code)
	}
}

func TestISOUploadCancellationProxy(t *testing.T) {
	a, _ := testApp(t)
	admin, adminCSRF := loginTest(t, a, "admin", "admin-password-123")
	viewer, viewerCSRF := loginTest(t, a, "viewer", "viewer-password-123")
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/v1/groups" {
			writeJSON(w, http.StatusOK, map[string]bool{"enabled": false})
			return
		}
		if r.Method != http.MethodDelete || r.URL.Path != "/v1/storage/iso/install/upload" {
			t.Errorf("unexpected upstream request: %s %s", r.Method, r.URL.Path)
		}
		w.WriteHeader(http.StatusNoContent)
	}))
	defer up.Close()
	a.upstream, _ = url.Parse(up.URL)
	for _, test := range []struct {
		cookie *http.Cookie
		csrf   string
		status int
	}{
		{admin, adminCSRF, http.StatusNoContent},
		{admin, "", http.StatusForbidden},
		{viewer, viewerCSRF, http.StatusForbidden},
	} {
		r := httptest.NewRequest(http.MethodDelete, "/api/remu/storage/iso/install/upload", nil)
		r.AddCookie(test.cookie)
		r.Header.Set("X-CSRF-Token", test.csrf)
		w := httptest.NewRecorder()
		a.api(w, r)
		if w.Code != test.status {
			t.Errorf("ISO cancellation status = %d, want %d", w.Code, test.status)
		}
	}
}

func TestLastAdminAndPasswordReset(t *testing.T) {
	a, _ := testApp(t)
	cookie, csrf := loginTest(t, a, "admin", "admin-password-123")
	r := httptest.NewRequest("PATCH", "/api/users/1", strings.NewReader(`{"display_name":"Administrator","role":"viewer","active":true}`))
	r.AddCookie(cookie)
	r.Header.Set("Content-Type", "application/json")
	r.Header.Set("X-CSRF-Token", csrf)
	w := httptest.NewRecorder()
	a.api(w, r)
	if w.Code != 409 {
		t.Fatalf("last admin changed: %d %s", w.Code, w.Body.String())
	}
	r = httptest.NewRequest("POST", "/api/users/2/password", strings.NewReader(`{"password":"new-viewer-password-123"}`))
	r.AddCookie(cookie)
	r.Header.Set("Content-Type", "application/json")
	r.Header.Set("X-CSRF-Token", csrf)
	w = httptest.NewRecorder()
	a.api(w, r)
	if w.Code != 204 {
		t.Fatalf("reset password: %d %s", w.Code, w.Body.String())
	}
	loginTest(t, a, "viewer", "new-viewer-password-123")
}

func TestChangeOwnPassword(t *testing.T) {
	a, _ := testApp(t)
	cookie, csrf := loginTest(t, a, "viewer", "viewer-password-123")
	other, _ := loginTest(t, a, "viewer", "viewer-password-123")
	admin, _ := loginTest(t, a, "admin", "admin-password-123")
	change := func(token, current string) *httptest.ResponseRecorder {
		body, _ := json.Marshal(map[string]string{
			"current_password": current, "new_password": "new-viewer-password-123",
		})
		r := httptest.NewRequest(http.MethodPut, "/api/auth/password", bytes.NewReader(body))
		r.AddCookie(cookie)
		r.Header.Set("Content-Type", "application/json")
		r.Header.Set("X-CSRF-Token", token)
		w := httptest.NewRecorder()
		a.api(w, r)
		return w
	}
	if w := change("", "viewer-password-123"); w.Code != http.StatusForbidden {
		t.Fatalf("missing CSRF: %d %s", w.Code, w.Body.String())
	}
	if w := change(csrf, "wrong-password-123"); w.Code != http.StatusForbidden {
		t.Fatalf("wrong current password: %d %s", w.Code, w.Body.String())
	}
	if w := change(csrf, "viewer-password-123"); w.Code != http.StatusNoContent {
		t.Fatalf("change password: %d %s", w.Code, w.Body.String())
	}
	for _, test := range []struct {
		cookie *http.Cookie
		status int
	}{{cookie, http.StatusOK}, {admin, http.StatusOK}, {other, http.StatusUnauthorized}} {
		r := httptest.NewRequest(http.MethodGet, "/api/auth/me", nil)
		r.AddCookie(test.cookie)
		w := httptest.NewRecorder()
		a.api(w, r)
		if w.Code != test.status {
			t.Errorf("session status: got %d, want %d", w.Code, test.status)
		}
	}
	if w := change(csrf, "viewer-password-123"); w.Code != http.StatusForbidden {
		t.Fatalf("old password remained valid: %d %s", w.Code, w.Body.String())
	}
	loginTest(t, a, "viewer", "new-viewer-password-123")
}

func TestArchiveAllowlist(t *testing.T) {
	id := "archive-0123456789abcdef0123456789abcdef"
	vm := "vm-0123456789abcdef0123456789abcdef"
	for _, tc := range []struct {
		method string
		parts  []string
		want   bool
	}{
		{"POST", []string{"vms", vm, "archive"}, true},
		{"GET", []string{"archives"}, true},
		{"PUT", []string{"archives", id}, true},
		{"POST", []string{"archives", id, "restore"}, true},
		{"POST", []string{"archives", id, "retry"}, true},
		{"GET", []string{"vms", vm, "archive"}, false},
		{"POST", []string{"archives", "../token", "restore"}, false},
		{"DELETE", []string{"archives", id}, false},
	} {
		if got := allowedRemu(tc.method, tc.parts); got != tc.want {
			t.Fatalf("%s %v = %v, want %v", tc.method, tc.parts, got, tc.want)
		}
	}
}

func TestHealthUsesNodeInventory(t *testing.T) {
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/nodes" || r.Header.Get("Authorization") != "Bearer test-token" {
			t.Errorf("unexpected health request: %s", r.URL.Path)
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		_, _ = w.Write([]byte(`[]`))
	}))
	defer up.Close()
	tokenFile := filepath.Join(t.TempDir(), "token")
	if err := os.WriteFile(tokenFile, []byte("test-token"), 0600); err != nil {
		t.Fatal(err)
	}
	app := &App{cfg: Config{RemuURL: up.URL, TokenFile: tokenFile}, client: up.Client()}
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	if err := app.health(ctx); err != nil {
		t.Fatal(err)
	}
}
