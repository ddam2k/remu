package main

import (
	"context"
	"crypto/tls"
	"database/sql"
	"encoding/json"
	"errors"
	"io"
	"log"
	"net"
	"net/http"
	"net/netip"
	"regexp"
	"strings"
	"time"

	"golang.org/x/crypto/acme/autocert"
)

type serverSettings struct {
	Domain   string `json:"domain"`
	Revision int64  `json:"revision"`
	Mode     string `json:"mode"`
}

var dnsLabel = regexp.MustCompile(`^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$`)

func normalizeDomain(domain string) (string, bool) {
	domain = strings.ToLower(strings.TrimSuffix(strings.TrimSpace(domain), "."))
	if len(domain) > 253 || !strings.Contains(domain, ".") || net.ParseIP(domain) != nil {
		return "", false
	}
	for _, label := range strings.Split(domain, ".") {
		if !dnsLabel.MatchString(label) {
			return "", false
		}
	}
	return domain, true
}

func (a *App) settings(ctx context.Context) (serverSettings, error) {
	value := serverSettings{Mode: "off"}
	switch {
	case a.cfg.DomainProxy != "":
		value.Mode = "proxy"
	case a.cfg.DomainBind != "":
		value.Mode = "direct"
	}
	err := a.db.QueryRowContext(ctx, "SELECT domain,revision FROM server_settings WHERE id=1").Scan(&value.Domain, &value.Revision)
	return value, err
}

func (a *App) domainConflict(ctx context.Context, domain string) (bool, error) {
	token, err := a.token()
	if err != nil {
		return false, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, a.cfg.RemuURL+"/v1/ingresses", nil)
	if err != nil {
		return false, err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := a.client.Do(req)
	if err != nil {
		return false, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return false, errors.New("ingress lookup failed")
	}
	var rules []struct {
		Domain string `json:"domain"`
		Port   int    `json:"external_port"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, 8<<20)).Decode(&rules); err != nil {
		return false, err
	}
	for _, rule := range rules {
		if rule.Domain == domain && (rule.Port == 80 || rule.Port == 443) {
			return true, nil
		}
	}
	return false, nil
}

func (a *App) serverSettings(w http.ResponseWriter, r *http.Request, s *Session) {
	if s.User.Role != "admin" || s.APIToken {
		fail(w, 403, "관리자 로그인이 필요합니다.")
		return
	}
	ctx, cancel := context.WithTimeout(r.Context(), 5*time.Second)
	defer cancel()
	settings, err := a.settings(ctx)
	if err != nil {
		fail(w, 503, "서버 설정을 읽을 수 없습니다.")
		return
	}
	if r.Method == http.MethodGet {
		writeJSON(w, 200, settings)
		return
	}
	if r.Method != http.MethodPut {
		w.Header().Set("Allow", "GET, PUT")
		fail(w, 405, "method not allowed")
		return
	}
	var body struct {
		Domain   *string `json:"domain"`
		Revision *int64  `json:"revision"`
	}
	if readJSON(r, &body) != nil || body.Domain == nil || body.Revision == nil {
		fail(w, 400, "도메인과 설정 버전을 입력하세요.")
		return
	}
	if *body.Revision != settings.Revision {
		fail(w, 409, "설정이 변경되었습니다. 새로고침 후 다시 시도하세요.")
		return
	}
	domain := strings.TrimSpace(*body.Domain)
	if domain != "" {
		var valid bool
		domain, valid = normalizeDomain(domain)
		if !valid {
			fail(w, 400, "프로토콜, 포트, 경로 없이 도메인 이름만 입력하세요.")
			return
		}
	}
	if domain == settings.Domain {
		writeJSON(w, 200, settings)
		return
	}
	if domain != "" {
		if a.cfg.DomainBind != "" && a.cfg.TLSCert != "" {
			cert, err := tls.LoadX509KeyPair(a.cfg.TLSCert, a.cfg.TLSKey)
			if err != nil || cert.Leaf.VerifyHostname(domain) != nil {
				fail(w, 400, "이 도메인에 맞는 TLS 인증서가 필요합니다.")
				return
			}
		}
		used, err := a.domainConflict(ctx, domain)
		if err != nil {
			fail(w, 503, "인그레스 도메인을 확인할 수 없습니다.")
			return
		}
		if used {
			fail(w, 409, "80 또는 443 포트의 인그레스에서 사용 중인 도메인입니다.")
			return
		}
	}
	err = a.db.QueryRowContext(ctx, `UPDATE server_settings SET domain=$1,revision=revision+1
		WHERE id=1 AND revision=$2 RETURNING revision`, domain, settings.Revision).Scan(&settings.Revision)
	if errors.Is(err, sql.ErrNoRows) {
		fail(w, 409, "설정이 변경되었습니다. 새로고침 후 다시 시도하세요.")
		return
	}
	if err != nil {
		fail(w, 503, "서버 설정을 저장할 수 없습니다.")
		return
	}
	settings.Domain = domain
	a.audit(&s.User, "update_server_domain", domain, "ok")
	writeJSON(w, 200, settings)
}

type domainHTTPS struct{}

func (a *App) checkDomain(ctx context.Context, host string) error {
	ctx, cancel := context.WithTimeout(ctx, 3*time.Second)
	defer cancel()
	settings, err := a.settings(ctx)
	if err != nil {
		return err
	}
	if settings.Domain == "" || !strings.EqualFold(settings.Domain, strings.TrimSuffix(host, ".")) {
		return errors.New("unconfigured admin domain")
	}
	return nil
}

func (a *App) domainHandler(next http.Handler, proxy bool) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Cache-Control", "no-store")
		if proxy && r.URL.Path == "/_remu/domain-check" {
			if r.Method != http.MethodGet || a.checkDomain(r.Context(), r.URL.Query().Get("domain")) != nil {
				http.NotFound(w, r)
				return
			}
			w.WriteHeader(http.StatusOK)
			return
		}
		host := r.Host
		if name, _, err := net.SplitHostPort(host); err == nil {
			host = name
		}
		if a.checkDomain(r.Context(), host) != nil {
			http.NotFound(w, r)
			return
		}
		secure := r.TLS != nil
		if proxy {
			secure = r.Header.Get("X-Forwarded-Proto") == "https"
		} else if secure && !strings.EqualFold(r.TLS.ServerName, host) {
			http.Error(w, "Host does not match TLS server name", http.StatusMisdirectedRequest)
			return
		}
		if !secure {
			http.Redirect(w, r, "https://"+host+r.URL.RequestURI(), http.StatusPermanentRedirect)
			return
		}
		next.ServeHTTP(w, r.WithContext(context.WithValue(r.Context(), domainHTTPS{}, true)))
	})
}

func (a *App) serveDomain(mux http.Handler) error {
	cfg := a.cfg
	if cfg.DomainBind == "" && cfg.DomainProxy == "" {
		if cfg.ACMECache != "" {
			return errors.New("--domain-acme-dir requires --domain-bind")
		}
		return nil
	}
	if !cfg.SecureCookie {
		return errors.New("admin domains require --secure-cookie=true")
	}
	if cfg.DomainProxy != "" {
		addr, err := netip.ParseAddrPort(cfg.DomainProxy)
		if err != nil || !addr.Addr().IsLoopback() || addr.Port() == 0 || cfg.DomainBind != "" || cfg.ACMECache != "" {
			return errors.New("--domain-proxy requires a loopback address and cannot be used with --domain-bind or --domain-acme-dir")
		}
		listener, err := net.Listen("tcp", cfg.DomainProxy)
		if err != nil {
			return err
		}
		server := webServer(cfg.DomainProxy, a.domainHandler(securityHeaders(mux), true))
		go func() { log.Fatal(server.Serve(listener)) }()
		return nil
	}
	if net.ParseIP(cfg.DomainBind) == nil || (cfg.TLSCert == "") == (cfg.ACMECache == "") {
		return errors.New("--domain-bind requires an IP and exactly one of --domain-acme-dir or --tls-cert/--tls-key")
	}
	handler := a.domainHandler(securityHeaders(mux), false)
	plain := handler
	tlsConfig := &tls.Config{MinVersion: tls.VersionTLS12}
	var getCertificate func(*tls.ClientHelloInfo) (*tls.Certificate, error)
	if cfg.ACMECache != "" {
		manager := &autocert.Manager{Cache: autocert.DirCache(cfg.ACMECache), Prompt: autocert.AcceptTOS, HostPolicy: a.checkDomain}
		plain = manager.HTTPHandler(handler)
		getCertificate = manager.GetCertificate
	} else {
		cert, err := tls.LoadX509KeyPair(cfg.TLSCert, cfg.TLSKey)
		if err != nil {
			return err
		}
		getCertificate = func(hello *tls.ClientHelloInfo) (*tls.Certificate, error) {
			if err := cert.Leaf.VerifyHostname(hello.ServerName); err != nil {
				return nil, err
			}
			return &cert, nil
		}
	}
	tlsConfig.GetCertificate = func(hello *tls.ClientHelloInfo) (*tls.Certificate, error) {
		// Check even for cached certificates after a domain change.
		if err := a.checkDomain(hello.Context(), hello.ServerName); err != nil {
			return nil, err
		}
		return getCertificate(hello)
	}
	httpAddr, httpsAddr := net.JoinHostPort(cfg.DomainBind, "80"), net.JoinHostPort(cfg.DomainBind, "443")
	httpListener, err := net.Listen("tcp", httpAddr)
	if err != nil {
		return err
	}
	httpsListener, err := net.Listen("tcp", httpsAddr)
	if err != nil {
		httpListener.Close()
		return err
	}
	httpServer := webServer(httpAddr, plain)
	httpsServer := webServer(httpsAddr, handler)
	httpsServer.TLSConfig = tlsConfig
	go func() { log.Fatal(httpServer.Serve(httpListener)) }()
	go func() { log.Fatal(httpsServer.ServeTLS(httpsListener, "", "")) }()
	return nil
}
