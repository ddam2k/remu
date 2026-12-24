package main

import (
	"crypto/tls"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestServerSettings(t *testing.T) {
	a, _ := testApp(t)
	a.cfg.DomainProxy = "127.0.0.1:3401"
	cluster := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/ingresses" || r.Header.Get("Authorization") != "Bearer test-token" {
			t.Error("incorrect ingress lookup")
		}
		w.Write([]byte(`[{"domain":"app.example.com","external_port":443}]`))
	}))
	defer cluster.Close()
	a.cfg.RemuURL = cluster.URL
	admin, csrf := loginTest(t, a, "admin", "admin-password-123")
	viewer, viewerCSRF := loginTest(t, a, "viewer", "viewer-password-123")
	call := func(method, body string, cookie *http.Cookie, token string, want int) *httptest.ResponseRecorder {
		t.Helper()
		r := httptest.NewRequest(method, "/api/server-settings", strings.NewReader(body))
		r.Header.Set("Content-Type", "application/json")
		r.Header.Set("X-CSRF-Token", token)
		r.AddCookie(cookie)
		w := httptest.NewRecorder()
		a.api(w, r)
		if w.Code != want {
			t.Fatalf("%s: got %d, want %d: %s", body, w.Code, want, w.Body.String())
		}
		return w
	}
	call("GET", "", viewer, "", 403)
	call("PUT", `{"domain":"admin.example.com","revision":0}`, viewer, viewerCSRF, 403)
	call("PUT", `{"domain":"admin.example.com","revision":0}`, admin, "", 403)
	for _, input := range []string{"https://example.com", "example.com:443", "127.0.0.1", "*.example.com", "example.com/path", "a..com", "-a.example.com", "a.example.com@evil.com"} {
		call("PUT", `{"domain":"`+input+`","revision":0}`, admin, csrf, 400)
	}
	call("PUT", `{"domain":"app.example.com","revision":0}`, admin, csrf, 409)
	call("PUT", `{"domain":" ADMIN.example.com. ","revision":0}`, admin, csrf, 200)
	call("PUT", `{"domain":"other.example.com","revision":0}`, admin, csrf, 409)
	var saved serverSettings
	if err := json.Unmarshal(call("GET", "", admin, "", 200).Body.Bytes(), &saved); err != nil {
		t.Fatal(err)
	}
	if saved.Domain != "admin.example.com" || saved.Revision != 1 || saved.Mode != "proxy" {
		t.Fatalf("incorrect settings: %+v", saved)
	}
	call("PUT", `{"domain":"","revision":1}`, admin, csrf, 200)
}

func TestDomainRouting(t *testing.T) {
	a, _ := testApp(t)
	const domain = "admin.example.com"
	if _, err := a.db.Exec("UPDATE server_settings SET domain=$1 WHERE id=1", domain); err != nil {
		t.Fatal(err)
	}
	next := securityHeaders(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(204)
	}))
	for _, tc := range []struct {
		host, path, scheme, sni string
		proxy                   bool
		want                    int
	}{
		{domain + ":80", "/login?x=1", "", "", false, 308},
		{domain, "/", "https", "", false, 308},
		{domain, "/api/auth/me", "", domain, false, 204},
		{domain, "/", "", "wrong.example.com", false, 421},
		{"unknown.example.com", "/", "", "", false, 404},
		{domain, "/login?x=1", "http", "", true, 308},
		{domain, "/", "https", "", true, 204},
		{"other.example.com", "/", "https", "", true, 404},
		{"localhost", "/_remu/domain-check?domain=" + domain, "", "", true, 200},
		{"localhost", "/_remu/domain-check?domain=other.example.com", "", "", true, 404},
	} {
		r := httptest.NewRequest("GET", tc.path, nil)
		r.Host = tc.host
		r.Header.Set("X-Forwarded-Proto", tc.scheme)
		if tc.sni != "" {
			r.TLS = &tls.ConnectionState{ServerName: tc.sni}
		}
		w := httptest.NewRecorder()
		a.domainHandler(next, tc.proxy).ServeHTTP(w, r)
		if w.Code != tc.want {
			t.Fatalf("%+v: got %d", tc, w.Code)
		}
		if w.Code == 308 && w.Header().Get("Location") != "https://"+domain+tc.path {
			t.Fatal("incorrect redirect")
		}
		if w.Code == 204 && !strings.Contains(w.Header().Get("Content-Security-Policy"), "wss://"+domain) {
			t.Fatal("secure WebSocket not allowed")
		}
	}
	if _, err := a.db.Exec("UPDATE server_settings SET domain='' WHERE id=1"); err != nil {
		t.Fatal(err)
	}
	r := httptest.NewRequest("GET", "https://"+domain+"/", nil)
	w := httptest.NewRecorder()
	a.domainHandler(next, false).ServeHTTP(w, r)
	if w.Code != 404 {
		t.Fatal("removed domain still serves the UI")
	}
}
