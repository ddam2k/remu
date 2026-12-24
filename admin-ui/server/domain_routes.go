package main

import (
	"context"
	"database/sql"
	"net/http"
	"net/netip"
	"time"
)

type routeSettings struct {
	Routes      map[string]domainPolicy `json:"routes"`
	Ports       map[string]uint16       `json:"ports"`
	IngressPort uint16                  `json:"ingress_port"`
	Automation  bool                    `json:"automation"`
}

func (a *App) domainRoutes(w http.ResponseWriter, r *http.Request, s *Session) {
	if s.User.Role != "admin" || s.APIToken {
		fail(w, 403, "관리자 로그인이 필요합니다.")
		return
	}
	ctx, cancel := context.WithTimeout(r.Context(), 5*time.Second)
	defer cancel()
	if r.Method == http.MethodGet {
		result := routeSettings{Routes: map[string]domainPolicy{}, Automation: a.cfg.ACMECache != ""}
		if a.cfg.DomainBind == "" {
			writeJSON(w, 200, result)
			return
		}
		if address, err := netip.ParseAddrPort(a.cfg.DomainIngress); err == nil {
			result.IngressPort = address.Port()
		}
		result.Ports = map[string]uint16{}
		for host, address := range a.cfg.DomainRoutes {
			backend, _ := netip.ParseAddrPort(address)
			result.Ports[host] = backend.Port()
			result.Routes[host] = a.defaultPolicy()
		}
		rows, err := a.db.QueryContext(ctx, `SELECT domain,http_mode,certificate_mode,revision FROM domain_policies WHERE domain<>''`)
		if err != nil {
			fail(w, 503, "도메인 설정을 읽을 수 없습니다.")
			return
		}
		defer rows.Close()
		for rows.Next() {
			var domain string
			var p domainPolicy
			if err := rows.Scan(&domain, &p.HTTPMode, &p.CertificateMode, &p.Revision); err != nil {
				fail(w, 503, "도메인 설정을 읽을 수 없습니다.")
				return
			}
			result.Routes[domain] = p
		}
		if rows.Err() != nil {
			fail(w, 503, "도메인 설정을 읽을 수 없습니다.")
			return
		}
		writeJSON(w, 200, result)
		return
	}
	if r.Method != http.MethodPut && r.Method != http.MethodPost {
		w.Header().Set("Allow", "GET, POST, PUT")
		fail(w, 405, "method not allowed")
		return
	}
	var body struct {
		Domain   string `json:"domain"`
		Revision *int64 `json:"revision"`
		policyInput
	}
	if readLimitedJSON(r, &body, 256<<10) != nil || body.Revision == nil {
		fail(w, 400, "도메인과 설정 버전을 입력하세요.")
		return
	}
	host, ok := normalizeDomain(body.Domain)
	if !ok {
		fail(w, 400, "도메인 이름을 확인하세요.")
		return
	}
	address := a.cfg.DomainRoutes[host]
	if address == "" {
		address = a.cfg.DomainIngress
	}
	backend, err := netip.ParseAddrPort(address)
	if err != nil || a.cfg.DomainBind == "" {
		fail(w, 400, "이 서버에 도메인 수신 주소가 설정되어 있지 않습니다.")
		return
	}
	settings, err := a.settings(ctx)
	if err != nil {
		fail(w, 503, "서버 설정을 읽을 수 없습니다.")
		return
	}
	if host == settings.Domain {
		fail(w, 409, "관리자 화면에서 사용 중인 도메인입니다.")
		return
	}
	old, err := a.policy(ctx, host)
	if err != nil {
		fail(w, 503, "도메인 설정을 읽을 수 없습니다.")
		return
	}
	if old.Revision != *body.Revision {
		policyError(w, sql.ErrNoRows)
		return
	}
	if r.Method == http.MethodPut && body.CertificateMode != "off" {
		rules, err := a.ingressRules(ctx)
		if err != nil {
			fail(w, 503, "인그레스 도메인을 확인할 수 없습니다.")
			return
		}
		found := false
		for _, rule := range rules {
			if rule.Domain == host && rule.Port == int(backend.Port()) && rule.Certificate == "" {
				found = true
				break
			}
		}
		if !found {
			fail(w, 409, "이 도메인에 연결된 HTTP 인그레스 규칙을 먼저 저장하세요.")
			return
		}
	}
	next, err := a.preparePolicy(host, body.policyInput, old, true, false, r.Method == http.MethodPost)
	if err != nil {
		fail(w, 400, err.Error())
		return
	}
	if r.Method == http.MethodPost {
		w.WriteHeader(http.StatusNoContent)
		return
	}
	if err := a.commitPolicy(ctx, host, old, next, nil); err != nil {
		policyError(w, err)
		return
	}
	next.Revision++
	a.audit(&s.User, "update_ingress_domain", host, "ok")
	writeJSON(w, 200, next)
}
