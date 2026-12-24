package main

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"testing"
	"time"
)

func domainTestPair(t *testing.T, host string) (string, string) {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	leaf := &x509.Certificate{SerialNumber: big.NewInt(1), DNSNames: []string{host},
		NotBefore: time.Now().Add(-time.Hour), NotAfter: time.Now().Add(time.Hour)}
	cert, err := x509.CreateCertificate(rand.Reader, leaf, leaf, key.Public(), key)
	if err != nil {
		t.Fatal(err)
	}
	raw, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		t.Fatal(err)
	}
	return string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: cert})),
		string(pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: raw}))
}

func TestDomainPolicy(t *testing.T) {
	const host = "plus.example.com"
	a, _ := testApp(t)
	a.cfg.DomainBind = "127.0.0.1"
	a.cfg.ACMECache = t.TempDir()
	backend := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Host != host {
			t.Error("incorrect backend host")
		}
		w.WriteHeader(204)
	}))
	defer backend.Close()
	a.cfg.DomainIngress = strings.TrimPrefix(backend.URL, "http://")
	cluster := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		json.NewEncoder(w).Encode([]ingressRule{{Domain: host, Port: backend.Listener.Addr().(*net.TCPAddr).Port}})
	}))
	defer cluster.Close()
	a.cfg.RemuURL = cluster.URL
	session := &Session{User: User{Role: "admin"}}
	call := func(method string, body map[string]any, want int) {
		t.Helper()
		data, _ := json.Marshal(body)
		r := httptest.NewRequest(method, "/api/domain-routes", strings.NewReader(string(data)))
		r.Header.Set("Content-Type", "application/json")
		w := httptest.NewRecorder()
		a.domainRoutes(w, r, session)
		if w.Code != want || strings.Contains(w.Body.String(), "PRIVATE KEY") || strings.Contains(w.Body.String(), "BEGIN CERTIFICATE") {
			t.Fatalf("unexpected response %d for %s", w.Code, method)
		}
	}
	edge := &domainServer{app: a, issuer: &certificateManager{challenges: map[string]httpChallenge{
		host: {path: "/.well-known/acme-challenge/check", response: "ok"},
	}}}
	check := func(path string, want int) {
		t.Helper()
		w := httptest.NewRecorder()
		edge.ServeHTTP(w, httptest.NewRequest("GET", "http://"+host+path, nil))
		if w.Code != want {
			t.Fatalf("%s: got %d, want %d", path, w.Code, want)
		}
		if want == 308 && w.Header().Get("Location") != "https://"+host+path {
			t.Fatal("redirect lost path or query")
		}
	}
	check("/", 404)
	cert, key := domainTestPair(t, host)
	other, wrongKey := domainTestPair(t, "other.example.com")
	body := map[string]any{"domain": host, "revision": 0, "http_mode": "disabled", "certificate_mode": "manual",
		"certificate_pem": cert, "private_key_pem": wrongKey}
	call("POST", body, 400)
	body["certificate_pem"] = other
	call("PUT", body, 400)
	body["certificate_pem"], body["private_key_pem"] = cert, key
	call("POST", body, 204)
	check("/", 404)
	call("PUT", body, 200)
	call("PUT", body, 409)
	call("GET", nil, 200)
	check("/", 404)
	check("/.well-known/acme-challenge/check", 404)
	https := httptest.NewUnstartedServer(edge)
	https.TLS = &tls.Config{GetCertificate: edge.certificate}
	https.StartTLS()
	defer https.Close()
	roots := x509.NewCertPool()
	roots.AppendCertsFromPEM([]byte(cert))
	connect := func() error {
		conn, err := tls.Dial("tcp", https.Listener.Addr().String(), &tls.Config{ServerName: host, RootCAs: roots})
		if err == nil {
			conn.Close()
		}
		return err
	}
	if err := connect(); err != nil {
		t.Fatal(err)
	}
	files, err := os.ReadDir(a.cfg.ACMECache)
	if err != nil || len(files) != 1 {
		t.Fatal("unexpected manual key files")
	}
	info, err := files[0].Info()
	if err != nil || info.Mode().Perm() != 0600 {
		t.Fatal("manual key must be private")
	}
	delete(body, "certificate_pem")
	delete(body, "private_key_pem")
	body["revision"], body["http_mode"] = 1, "serve"
	call("PUT", body, 200)
	check("/", 204)
	body["revision"], body["http_mode"], body["certificate_mode"] = 2, "disabled", "auto"
	call("PUT", body, 200)
	check("/", 404)
	check("/.well-known/acme-challenge/check", 200)
	if files, err := os.ReadDir(a.cfg.ACMECache); err != nil || len(files) != 0 {
		t.Fatal("obsolete key retained")
	}
	body["revision"], body["http_mode"] = 3, "redirect"
	call("PUT", body, 200)
	check("/test?q=1", 308)
	body["revision"], body["http_mode"], body["certificate_mode"] = 4, "serve", "none"
	call("PUT", body, 200)
	check("/", 204)
	if err := connect(); err == nil {
		t.Fatal("HTTP-only domain served TLS")
	}
	body["revision"], body["certificate_mode"] = 5, "off"
	call("PUT", body, 200)
	check("/", 404)
	session.User.Role = "viewer"
	call("GET", nil, 403)
	session.User.Role = "admin"
	session.APIToken = true
	call("PUT", body, 403)
}
