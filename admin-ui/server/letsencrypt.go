package main

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"encoding/pem"
	"errors"
	"fmt"
	"log"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"golang.org/x/crypto/acme"
)

const letsEncryptDirectory = "https://acme-v02.api.letsencrypt.org/directory"

type certificateState struct {
	certificate *tls.Certificate
	pending     chan struct{}
	retryAfter  time.Time
}

type httpChallenge struct {
	path, response string
}

type certificateManager struct {
	directory  string
	client     *acme.Client
	mu         sync.Mutex
	states     map[string]*certificateState
	challenges map[string]httpChallenge
}

func newCertificateManager(directory string) (*certificateManager, error) {
	if err := os.MkdirAll(directory, 0700); err != nil {
		return nil, err
	}
	info, err := os.Stat(directory)
	if err != nil {
		return nil, err
	}
	if info.Mode().Perm()&0077 != 0 {
		return nil, errors.New("ACME directory must be private")
	}
	accountPath := filepath.Join(directory, "account.key")
	key, err := os.ReadFile(accountPath)
	if errors.Is(err, os.ErrNotExist) {
		account, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
		if err != nil {
			return nil, err
		}
		key, err = x509.MarshalPKCS8PrivateKey(account)
		if err != nil {
			return nil, err
		}
		if err := savePrivateFile(accountPath, key); err != nil {
			return nil, err
		}
	} else if err != nil {
		return nil, err
	}
	parsed, err := x509.ParsePKCS8PrivateKey(key)
	if err != nil {
		return nil, err
	}
	account, ok := parsed.(*ecdsa.PrivateKey)
	if !ok {
		return nil, errors.New("invalid ACME account key")
	}
	return &certificateManager{
		directory:  directory,
		client:     &acme.Client{Key: account, DirectoryURL: letsEncryptDirectory},
		states:     make(map[string]*certificateState),
		challenges: make(map[string]httpChallenge),
	}, nil
}

func savePrivateFile(path string, content []byte) error {
	f, err := os.CreateTemp(filepath.Dir(path), ".acme-*")
	if err != nil {
		return err
	}
	defer os.Remove(f.Name())
	_, err = f.Write(content)
	if err == nil {
		err = f.Sync()
	}
	if closeErr := f.Close(); err == nil {
		err = closeErr
	}
	if err != nil {
		return err
	}
	return os.Rename(f.Name(), path)
}

func validCertificate(cert *tls.Certificate, domain string, now time.Time) bool {
	return cert != nil && cert.Leaf != nil && !now.Before(cert.Leaf.NotBefore) &&
		now.Before(cert.Leaf.NotAfter) && cert.Leaf.VerifyHostname(domain) == nil
}

func (m *certificateManager) refresh(domain string) (*tls.Certificate, <-chan struct{}) {
	m.mu.Lock()
	defer m.mu.Unlock()
	now := time.Now()
	state := m.states[domain]
	if state == nil {
		state = &certificateState{}
		m.states[domain] = state
		path := filepath.Join(m.directory, domain+".pem")
		if cert, err := tls.LoadX509KeyPair(path, path); err == nil && validCertificate(&cert, domain, now) {
			state.certificate = &cert
		}
	}
	cert := state.certificate
	if !validCertificate(cert, domain, now) {
		cert = nil
	}
	if cert != nil && now.Before(cert.Leaf.NotAfter.Add(-cert.Leaf.NotAfter.Sub(cert.Leaf.NotBefore)/3)) {
		return cert, nil
	}
	if state.pending == nil && !now.Before(state.retryAfter) {
		state.pending = make(chan struct{})
		go m.renew(domain, state)
	}
	return cert, state.pending
}

func (m *certificateManager) get(ctx context.Context, domain string) (*tls.Certificate, error) {
	cert, pending := m.refresh(domain)
	if cert == nil && pending != nil {
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-pending:
			cert, _ = m.refresh(domain)
		}
	}
	if cert == nil {
		return nil, errors.New("certificate unavailable")
	}
	return cert, nil
}

func (m *certificateManager) renew(domain string, state *certificateState) {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	cert, err := m.issue(ctx, domain)
	m.mu.Lock()
	defer m.mu.Unlock()
	if err != nil {
		log.Printf("Let's Encrypt %s: %v", domain, err)
		state.retryAfter = time.Now().Add(30 * time.Minute)
	} else {
		state.certificate = cert
		log.Printf("Let's Encrypt certificate for %s valid until %s", domain, cert.Leaf.NotAfter.UTC())
	}
	close(state.pending)
	state.pending = nil
}

func (m *certificateManager) serveChallenge(w http.ResponseWriter, r *http.Request, domain string) bool {
	if !strings.HasPrefix(r.URL.Path, "/.well-known/acme-challenge/") {
		return false
	}
	m.mu.Lock()
	challenge, ok := m.challenges[domain]
	m.mu.Unlock()
	if !ok || r.Method != http.MethodGet || r.URL.Path != challenge.path {
		http.NotFound(w, r)
		return true
	}
	w.Header().Set("Cache-Control", "no-store")
	w.Header().Set("Content-Type", "text/plain")
	fmt.Fprint(w, challenge.response)
	return true
}

func (m *certificateManager) authorize(ctx context.Context, domain, url string) error {
	auth, err := m.client.GetAuthorization(ctx, url)
	if err != nil {
		return err
	}
	if auth.Identifier.Type != "dns" || auth.Identifier.Value != domain || auth.Wildcard {
		return errors.New("unexpected ACME identifier")
	}
	if auth.Status == acme.StatusValid {
		return nil
	}
	for _, challenge := range auth.Challenges {
		if challenge.Type != "http-01" {
			continue
		}
		response, err := m.client.HTTP01ChallengeResponse(challenge.Token)
		if err != nil {
			return err
		}
		m.mu.Lock()
		m.challenges[domain] = httpChallenge{m.client.HTTP01ChallengePath(challenge.Token), response}
		m.mu.Unlock()
		defer func() {
			m.mu.Lock()
			delete(m.challenges, domain)
			m.mu.Unlock()
		}()
		if _, err := m.client.Accept(ctx, challenge); err != nil {
			return err
		}
		_, err = m.client.WaitAuthorization(ctx, url)
		return err
	}
	return errors.New("ACME server did not offer HTTP-01")
}

func (m *certificateManager) issue(ctx context.Context, domain string) (*tls.Certificate, error) {
	if _, err := m.client.Register(ctx, &acme.Account{}, acme.AcceptTOS); err != nil && !errors.Is(err, acme.ErrAccountAlreadyExists) {
		return nil, err
	}
	order, err := m.client.AuthorizeOrder(ctx, acme.DomainIDs(domain))
	if err != nil {
		return nil, err
	}
	for _, url := range order.AuthzURLs {
		if err := m.authorize(ctx, domain, url); err != nil {
			return nil, err
		}
	}
	order, err = m.client.WaitOrder(ctx, order.URI)
	if err != nil {
		return nil, err
	}
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return nil, err
	}
	csr, err := x509.CreateCertificateRequest(rand.Reader, &x509.CertificateRequest{DNSNames: []string{domain}}, key)
	if err != nil {
		return nil, err
	}
	chain, _, err := m.client.CreateOrderCert(ctx, order.FinalizeURL, csr, true)
	if err != nil {
		return nil, err
	}
	der, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		return nil, err
	}
	bundle := pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: der})
	for _, item := range chain {
		bundle = append(bundle, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: item})...)
	}
	cert, err := tls.X509KeyPair(bundle, bundle)
	if err != nil {
		return nil, err
	}
	if !validCertificate(&cert, domain, time.Now()) {
		return nil, errors.New("invalid certificate returned by ACME server")
	}
	if err := savePrivateFile(filepath.Join(m.directory, domain+".pem"), bundle); err != nil {
		return nil, err
	}
	return &cert, nil
}
