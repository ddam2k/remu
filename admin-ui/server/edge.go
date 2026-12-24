package main

import (
	"context"
	"crypto/tls"
	"errors"
	"log"
	"net"
	"net/http"
	"net/http/httputil"
	"net/netip"
	"strings"
	"time"
)

func (cfg *Config) addDomainRoute(value string) error {
	name, address, _ := strings.Cut(value, "=")
	domain, ok := normalizeDomain(name)
	backend, err := netip.ParseAddrPort(address)
	if !ok || err != nil || backend.Port() == 0 || backend.Addr().IsUnspecified() {
		return errors.New("expected DOMAIN=IP:PORT")
	}
	if cfg.DomainRoutes == nil {
		cfg.DomainRoutes = make(map[string]string)
	}
	if _, exists := cfg.DomainRoutes[domain]; exists {
		return errors.New("duplicate domain route")
	}
	cfg.DomainRoutes[domain] = backend.String()
	return nil
}

func (cfg *Config) addAdminIP(value string) error {
	addr, err := netip.ParseAddr(value)
	if err != nil {
		return err
	}
	cfg.AdminIPs = append(cfg.AdminIPs, addr.Unmap())
	return nil
}

func (a *App) adminAllowed(remote string) bool {
	if len(a.cfg.AdminIPs) == 0 {
		return true
	}
	addr, err := netip.ParseAddrPort(remote)
	if err != nil {
		return false
	}
	for _, allowed := range a.cfg.AdminIPs {
		if addr.Addr().Unmap() == allowed {
			return true
		}
	}
	return false
}

func ingressProxy(domain, address string) http.Handler {
	return &httputil.ReverseProxy{
		Rewrite: func(r *httputil.ProxyRequest) {
			r.Out.URL.Scheme = "http"
			r.Out.URL.Host = address
			r.Out.Host = domain
			r.SetXForwarded()
		},
		ModifyResponse: func(r *http.Response) error {
			// A guest may have no real-time clock. Use the edge server's Date.
			r.Header.Del("Date")
			return nil
		},
	}
}

type domainServer struct {
	app    *App
	admin  http.Handler
	routes map[string]http.Handler
	issuer *certificateManager
	static *tls.Certificate
}

func (s *domainServer) lookup(ctx context.Context, host string) (http.Handler, bool, domainPolicy) {
	ctx, cancel := context.WithTimeout(ctx, 3*time.Second)
	defer cancel()
	handler := s.routes[host]
	if handler == nil {
		settings, err := s.app.settings(ctx)
		if err != nil {
			return nil, false, domainPolicy{}
		}
		if host == settings.Domain {
			return s.admin, true, settings.Policy
		}
		if s.app.cfg.DomainIngress == "" {
			return nil, false, domainPolicy{}
		}
	}
	p, err := s.app.policy(ctx, host)
	if err != nil || p.CertificateMode == "off" {
		return nil, false, domainPolicy{}
	}
	if handler == nil {
		if p.Revision == 0 {
			return nil, false, domainPolicy{}
		}
		handler = ingressProxy(host, s.app.cfg.DomainIngress)
	}
	return handler, false, p
}

func (s *domainServer) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	host := r.Host
	if name, _, err := net.SplitHostPort(host); err == nil {
		host = name
	}
	host, ok := normalizeDomain(host)
	if !ok {
		http.NotFound(w, r)
		return
	}
	handler, admin, policy := s.lookup(r.Context(), host)
	if handler == nil {
		http.NotFound(w, r)
		return
	}
	if admin {
		w.Header().Set("Cache-Control", "no-store")
	}
	if r.TLS == nil {
		if policy.CertificateMode == "auto" && s.issuer != nil && s.issuer.serveChallenge(w, r, host) {
			return
		}
		switch policy.HTTPMode {
		case "disabled":
			http.NotFound(w, r)
			return
		case "redirect":
			w.Header().Set("Cache-Control", "no-store")
			http.Redirect(w, r, "https://"+host+r.URL.RequestURI(), http.StatusPermanentRedirect)
			return
		}
	} else if policy.CertificateMode == "none" || !strings.EqualFold(r.TLS.ServerName, host) {
		http.Error(w, "Host does not match TLS server name", http.StatusMisdirectedRequest)
		return
	}
	if admin {
		if !s.app.adminAllowed(r.RemoteAddr) {
			http.Error(w, "Forbidden", http.StatusForbidden)
			return
		}
		if r.TLS == nil {
			// Never serve a sign-in form, session or management API over plaintext.
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			w.Header().Set("Content-Security-Policy", "default-src 'none'; frame-ancestors 'none'")
			if r.Method != http.MethodGet && r.Method != http.MethodHead || strings.HasPrefix(r.URL.Path, "/api/") {
				http.Error(w, "HTTPS required", http.StatusForbidden)
				return
			}
			w.Write([]byte(`<!doctype html><html lang="ko"><meta charset="utf-8"><title>Remu</title><a href="https://` + host + `/">HTTPS로 관리자 화면 열기</a></html>`))
			return
		}
	}
	handler.ServeHTTP(w, r)
}

func (s *domainServer) certificate(hello *tls.ClientHelloInfo) (*tls.Certificate, error) {
	host, ok := normalizeDomain(hello.ServerName)
	if !ok {
		return nil, errors.New("invalid server name")
	}
	handler, _, policy := s.lookup(hello.Context(), host)
	if handler == nil {
		return nil, errors.New("unknown domain")
	}
	switch policy.CertificateMode {
	case "auto":
		if s.issuer != nil {
			return s.issuer.get(hello.Context(), host)
		}
	case "manual":
		path := s.app.manualPath(policy.keyFile)
		cert, err := tls.LoadX509KeyPair(path, path)
		if err == nil && validCertificate(&cert, host, time.Now()) {
			return &cert, nil
		}
	case "static":
		if validCertificate(s.static, host, time.Now()) {
			return s.static, nil
		}
	}
	return nil, errors.New("certificate unavailable")
}

func (s *domainServer) renew() {
	ticker := time.NewTicker(time.Minute)
	defer ticker.Stop()
	for {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		settings, err := s.app.settings(ctx)
		if err == nil && settings.Domain != "" && settings.Policy.CertificateMode == "auto" {
			s.issuer.refresh(settings.Domain)
		}
		hosts := make(map[string]bool)
		for host := range s.routes {
			hosts[host] = true
		}
		rows, err := s.app.db.QueryContext(ctx, "SELECT domain,certificate_mode FROM domain_policies WHERE domain<>''")
		if err == nil {
			for rows.Next() {
				var host, mode string
				if err := rows.Scan(&host, &mode); err != nil {
					break
				}
				if hosts[host] || s.app.cfg.DomainIngress != "" {
					hosts[host] = mode == "auto"
				}
			}
			rows.Close()
			for host, auto := range hosts {
				if auto {
					s.issuer.refresh(host)
				}
			}
		}
		cancel()
		<-ticker.C
	}
}

func (a *App) serveDomain(mux http.Handler) error {
	cfg := a.cfg
	if cfg.DomainBind == "" {
		if cfg.ACMECache != "" || len(cfg.DomainRoutes) > 0 || cfg.DomainIngress != "" || len(cfg.AdminIPs) > 0 {
			return errors.New("domain options require --domain-bind")
		}
		return nil
	}
	if cfg.DomainIngress != "" {
		addr, err := netip.ParseAddrPort(cfg.DomainIngress)
		if err != nil || addr.Port() == 0 || addr.Addr().IsUnspecified() || addr.Port() == 80 || addr.Port() == 443 {
			return errors.New("--domain-ingress requires an internal HTTP ingress IP:PORT")
		}
	}
	if !cfg.SecureCookie {
		return errors.New("admin domains require --secure-cookie=true")
	}
	if net.ParseIP(cfg.DomainBind) == nil || (cfg.TLSCert == "") == (cfg.ACMECache == "") {
		return errors.New("--domain-bind requires an IP and exactly one of --domain-acme-dir or --tls-cert/--tls-key")
	}
	settings, err := a.settings(context.Background())
	if err != nil {
		return err
	}
	if _, conflict := cfg.DomainRoutes[settings.Domain]; conflict {
		return errors.New("admin domain conflicts with --domain-route")
	}
	edge := &domainServer{app: a, admin: securityHeaders(mux), routes: make(map[string]http.Handler)}
	for host, address := range cfg.DomainRoutes {
		edge.routes[host] = ingressProxy(host, address)
	}
	tlsConfig := &tls.Config{MinVersion: tls.VersionTLS12}
	if cfg.ACMECache != "" {
		edge.issuer, err = newCertificateManager(cfg.ACMECache)
		if err != nil {
			return err
		}
		a.issuer = edge.issuer
	} else {
		cert, err := tls.LoadX509KeyPair(cfg.TLSCert, cfg.TLSKey)
		if err != nil {
			return err
		}
		for host := range edge.routes {
			if err := cert.Leaf.VerifyHostname(host); err != nil {
				return err
			}
		}
		if settings.Domain != "" {
			if err := cert.Leaf.VerifyHostname(settings.Domain); err != nil {
				return err
			}
		}
		edge.static = &cert
	}
	tlsConfig.GetCertificate = edge.certificate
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
	httpServer := webServer(httpAddr, edge)
	httpsServer := webServer(httpsAddr, edge)
	httpsServer.TLSConfig = tlsConfig
	go func() { log.Fatal(httpServer.Serve(httpListener)) }()
	go func() { log.Fatal(httpsServer.ServeTLS(httpsListener, "", "")) }()
	if edge.issuer != nil {
		go edge.renew()
	}
	return nil
}
