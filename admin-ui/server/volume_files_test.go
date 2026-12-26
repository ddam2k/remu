package main

import (
	"bytes"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strconv"
	"strings"
	"testing"
)

func TestVolumeFilesProxy(t *testing.T) {
	app, _ := testApp(t)
	admin, csrf := loginTest(t, app, "admin", "admin-password-123")
	viewer, _ := loginTest(t, app, "viewer", "viewer-password-123")
	const name = "home/한 글 + &#.txt"
	query := "volume=2&path=" + url.QueryEscape(name)
	data := bytes.Repeat([]byte{0, 0xff, 0x21}, 1<<20)
	const attachment = "attachment; filename*=UTF-8''example.txt"
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/v1/groups" {
			writeJSON(w, 200, map[string]bool{"enabled": false})
			return
		}
		if r.Header.Get("X-Remu-Role") != "admin" {
			t.Errorf("unexpected actor %s", r.Header.Get("X-Remu-Role"))
		}
		switch {
		case strings.HasSuffix(r.URL.Path, "/volumes"), strings.HasSuffix(r.URL.Path, "/files"):
			writeJSON(w, 200, []string{})
		case strings.HasSuffix(r.URL.Path, "/file"):
			if r.URL.Query().Get("path") != name || r.URL.Query().Get("volume") != "2" {
				t.Errorf("incorrect query %q", r.URL.RawQuery)
			}
			switch r.Method {
			case "PUT":
				got, err := io.ReadAll(r.Body)
				if err != nil || !bytes.Equal(got, data) || r.Header.Get("X-Remu-Upload-Length") != strconv.Itoa(len(data)) {
					t.Error("upload changed")
				}
				w.WriteHeader(201)
			case "GET":
				w.Header().Set("Content-Type", "application/octet-stream")
				w.Header().Set("Content-Disposition", attachment)
				w.Header().Set("Content-Length", strconv.Itoa(len(data)))
				_, _ = w.Write(data)
			case "DELETE":
				if r.URL.Query().Get("version") != "12-5-42" {
					t.Error("file version missing")
				}
				w.WriteHeader(204)
			}
		default:
			t.Errorf("unexpected request %s", r.URL)
		}
	}))
	defer up.Close()
	app.upstream, _ = url.Parse(up.URL)
	for _, base := range []string{"storage/raw/node-a/ubuntu/", "storage/rbd/data.img/"} {
		call := func(method, path string, cookie *http.Cookie, token string, status int) *httptest.ResponseRecorder {
			t.Helper()
			var body io.Reader
			if method == "PUT" {
				body = bytes.NewReader(data)
			}
			r := httptest.NewRequest(method, "/api/remu/"+base+path, body)
			r.AddCookie(cookie)
			r.Header.Set("X-CSRF-Token", token)
			r.Header.Set("Content-Type", "application/octet-stream")
			w := httptest.NewRecorder()
			app.api(w, r)
			if w.Code != status {
				t.Fatalf("%s %s: got %d, expected %d", method, r.URL, w.Code, status)
			}
			return w
		}
		for _, path := range []string{"volumes", "files?volume=2", "file?" + query} {
			call("GET", path, viewer, "", 403)
			got := call("GET", path, admin, "", 200)
			if got.Header().Get("Cache-Control") != "no-store" {
				t.Error("volume response is cacheable")
			}
			if path == "file?"+query && (!bytes.Equal(got.Body.Bytes(), data) || got.Header().Get("Content-Disposition") != attachment) {
				t.Error("download changed or truncated")
			}
		}
		call("PUT", "file?"+query, admin, csrf, 201)
		call("DELETE", "file?"+query+"&version=12-5-42", admin, csrf, 204)
		call("DELETE", "file?"+query+"&version=12-5-42", admin, "", 403)
		call("DELETE", "file?"+query, admin, csrf, 400)
		call("DELETE", "files?"+query, admin, csrf, 404)
		for _, path := range []string{"file?volume=2", "files?path=here", "file?" + query + "&path=b", "files?volume=2&volume=1", "file?volume=2&path=..%2Fx", "volumes?other=1"} {
			call("GET", path, admin, "", 400)
		}
	}
}
