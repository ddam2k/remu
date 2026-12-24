package main

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"regexp"
	"strings"
	"time"
)

type serverSettings struct {
	Domain     string       `json:"domain"`
	Revision   int64        `json:"revision"`
	Mode       string       `json:"mode"`
	Policy     domainPolicy `json:"policy"`
	Automation bool         `json:"automation"`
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
	value := serverSettings{Mode: "off", Policy: a.defaultPolicy(), Automation: a.cfg.ACMECache != ""}
	if a.cfg.DomainBind != "" {
		value.Mode = "direct"
	}
	p := &value.Policy
	err := a.db.QueryRowContext(ctx, `SELECT s.domain,s.revision,COALESCE(p.http_mode,$1),COALESCE(p.certificate_mode,$2),
        COALESCE(p.key_file,''),COALESCE(p.revision,0) FROM server_settings s
        LEFT JOIN domain_policies p ON p.domain='' WHERE s.id=1`, p.HTTPMode, p.CertificateMode).
		Scan(&value.Domain, &value.Revision, &p.HTTPMode, &p.CertificateMode, &p.keyFile, &p.Revision)
	return value, err
}

type ingressRule struct {
	Domain      string `json:"domain"`
	Port        int    `json:"external_port"`
	Certificate string `json:"certificate"`
}

func (a *App) ingressRules(ctx context.Context) ([]ingressRule, error) {
	token, err := a.token()
	if err != nil {
		return nil, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, a.cfg.RemuURL+"/v1/ingresses", nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := a.client.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, errors.New("ingress lookup failed")
	}
	var rules []ingressRule
	if err := json.NewDecoder(io.LimitReader(resp.Body, 8<<20)).Decode(&rules); err != nil {
		return nil, err
	}
	return rules, nil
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
		policyInput
		Domain   *string `json:"domain"`
		Revision *int64  `json:"revision"`
	}
	if readLimitedJSON(r, &body, 256<<10) != nil || body.Domain == nil || body.Revision == nil {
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
	if domain != "" && domain != settings.Domain {
		if _, reserved := a.cfg.DomainRoutes[domain]; reserved {
			fail(w, 409, "인그레스에 연결된 도메인입니다.")
			return
		}
		p, err := a.policy(ctx, domain)
		if err != nil {
			fail(w, 503, "도메인 설정을 읽을 수 없습니다.")
			return
		}
		if p.Revision != 0 && p.CertificateMode != "off" {
			fail(w, 409, "인그레스에 연결된 도메인입니다.")
			return
		}
		rules, err := a.ingressRules(ctx)
		if err != nil {
			fail(w, 503, "인그레스 도메인을 확인할 수 없습니다.")
			return
		}
		for _, rule := range rules {
			if rule.Domain == domain && (rule.Port == 80 || rule.Port == 443) {
				fail(w, 409, "80 또는 443 포트의 인그레스에서 사용 중인 도메인입니다.")
				return
			}
		}
	}
	old := settings.Policy
	next := a.defaultPolicy()
	next.Revision = old.Revision
	if domain != "" {
		next, err = a.preparePolicy(domain, body.policyInput, old, domain == settings.Domain, true, false)
		if err != nil {
			fail(w, 400, err.Error())
			return
		}
	}
	if domain == settings.Domain && next == old {
		writeJSON(w, 200, settings)
		return
	}
	settings.Domain = domain
	if err := a.commitPolicy(ctx, "", old, next, &settings); err != nil {
		policyError(w, err)
		return
	}
	next.Revision++
	settings.Policy = next
	a.audit(&s.User, "update_server_domain", domain, "ok")
	writeJSON(w, 200, settings)
}
