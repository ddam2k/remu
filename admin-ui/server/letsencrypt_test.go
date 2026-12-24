package main

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"encoding/base64"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"math/big"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

func TestACMEIssuanceAndRenewal(t *testing.T) {
	const host = "admin.example.test"
	dir := filepath.Join(t.TempDir(), "acme")
	manager, err := newCertificateManager(dir)
	if err != nil {
		t.Fatal(err)
	}
	ca, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	var orders atomic.Int32
	var mu sync.Mutex
	var authorized bool
	var certificate []byte
	var server *httptest.Server
	server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		w.Header().Set("Replay-Nonce", "test-nonce")
		w.Header().Set("Content-Type", "application/json")
		base := server.URL
		switch r.URL.Path {
		case "/directory":
			fmt.Fprintf(w, `{"newAccount":"%s/account","newNonce":"%s/nonce","newOrder":"%s/new-order"}`, base, base, base)
		case "/account":
			w.Header().Set("Location", base+"/account/1")
			w.WriteHeader(http.StatusCreated)
			fmt.Fprint(w, `{"status":"valid"}`)
		case "/new-order":
			orders.Add(1)
			authorized = false
			w.Header().Set("Location", base+"/order")
			w.WriteHeader(http.StatusCreated)
			fmt.Fprintf(w, `{"status":"pending","authorizations":["%s/auth"],"finalize":"%s/finalize"}`, base, base)
		case "/auth":
			status := "pending"
			if authorized {
				status = "valid"
			}
			fmt.Fprintf(w, `{"status":"%s","identifier":{"type":"dns","value":"%s"},"challenges":[{"type":"http-01","url":"%s/challenge","token":"test-token"}]}`, status, host, base)
		case "/challenge":
			req := httptest.NewRequest("GET", "http://"+host+"/.well-known/acme-challenge/test-token", nil)
			rec := httptest.NewRecorder()
			manager.serveChallenge(rec, req, host)
			want, err := manager.client.HTTP01ChallengeResponse("test-token")
			if err != nil || rec.Code != 200 || rec.Body.String() != want {
				t.Error("incorrect HTTP-01 response")
			}
			blocked := httptest.NewRecorder()
			manager.serveChallenge(blocked, req, "other.example.test")
			if blocked.Code != 404 {
				t.Error("challenge escaped its domain")
			}
			authorized = true
			fmt.Fprint(w, `{"status":"valid"}`)
		case "/order":
			fmt.Fprintf(w, `{"status":"ready","finalize":"%s/finalize"}`, base)
		case "/finalize":
			var envelope struct{ Payload string }
			var payload struct{ CSR string }
			if err := json.NewDecoder(r.Body).Decode(&envelope); err != nil {
				t.Error(err)
				return
			}
			data, err := base64.RawURLEncoding.DecodeString(envelope.Payload)
			if err != nil || json.Unmarshal(data, &payload) != nil {
				t.Error("bad order payload")
				return
			}
			der, err := base64.RawURLEncoding.DecodeString(payload.CSR)
			if err != nil {
				t.Error(err)
				return
			}
			csr, err := x509.ParseCertificateRequest(der)
			if err != nil || csr.CheckSignature() != nil || len(csr.DNSNames) != 1 || csr.DNSNames[0] != host {
				t.Error("invalid certificate request")
				return
			}
			now := time.Now()
			leaf := &x509.Certificate{SerialNumber: big.NewInt(int64(orders.Load())), DNSNames: csr.DNSNames, NotBefore: now.Add(-time.Hour), NotAfter: now.Add(90 * 24 * time.Hour)}
			certificate, err = x509.CreateCertificate(rand.Reader, leaf, leaf, csr.PublicKey, ca)
			if err != nil {
				t.Error(err)
				return
			}
			fmt.Fprintf(w, `{"status":"valid","certificate":"%s/cert"}`, base)
		case "/cert":
			w.Write(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: certificate}))
		default:
			http.NotFound(w, r)
		}
	}))
	defer server.Close()
	manager.client.DirectoryURL = server.URL + "/directory"
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	first, err := manager.get(ctx, host)
	if err != nil || orders.Load() != 1 {
		t.Fatalf("issuance failed: %v", err)
	}
	rec := httptest.NewRecorder()
	manager.serveChallenge(rec, httptest.NewRequest("GET", "/.well-known/acme-challenge/test-token", nil), host)
	if rec.Code != 404 {
		t.Fatal("challenge remained after validation")
	}
	info, err := os.Stat(filepath.Join(dir, host+".pem"))
	if err != nil || info.Mode().Perm() != 0600 {
		t.Fatal("certificate cache is not private")
	}
	restarted, err := newCertificateManager(dir)
	if err != nil {
		t.Fatal(err)
	}
	restarted.client.DirectoryURL = server.URL + "/directory"
	mu.Lock()
	manager = restarted
	mu.Unlock()
	cached, err := restarted.get(ctx, host)
	if err != nil || !cached.Leaf.Equal(first.Leaf) || orders.Load() != 1 {
		t.Fatal("certificate not recovered from disk")
	}
	cached.Leaf.NotAfter = time.Now().Add(time.Minute)
	previous, pending := restarted.refresh(host)
	if pending == nil || previous != cached {
		t.Fatal("renewal did not keep the active certificate")
	}
	select {
	case <-pending:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	renewed, err := restarted.get(ctx, host)
	if err != nil || renewed.Leaf.Equal(first.Leaf) || orders.Load() != 2 {
		t.Fatal("certificate not renewed")
	}
}
