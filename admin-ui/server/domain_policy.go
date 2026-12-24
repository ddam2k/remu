package main

import (
	"context"
	"crypto/tls"
	"database/sql"
	"errors"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"
)

type domainPolicy struct {
	HTTPMode        string `json:"http_mode"`
	CertificateMode string `json:"certificate_mode"`
	Revision        int64  `json:"revision"`
	keyFile         string
}

type policyInput struct {
	HTTPMode        string `json:"http_mode"`
	CertificateMode string `json:"certificate_mode"`
	CertificatePEM  string `json:"certificate_pem"`
	PrivateKeyPEM   string `json:"private_key_pem"`
}

func (a *App) defaultPolicy() domainPolicy {
	mode := "auto"
	if a.cfg.TLSCert != "" && a.cfg.DomainBind != "" {
		mode = "static"
	}
	return domainPolicy{HTTPMode: "redirect", CertificateMode: mode}
}

func (a *App) policy(ctx context.Context, domain string) (domainPolicy, error) {
	p := a.defaultPolicy()
	err := a.db.QueryRowContext(ctx, `SELECT http_mode,certificate_mode,key_file,revision
        FROM domain_policies WHERE domain=$1`, domain).Scan(&p.HTTPMode, &p.CertificateMode, &p.keyFile, &p.Revision)
	if errors.Is(err, sql.ErrNoRows) {
		return p, nil
	}
	return p, err
}

func (a *App) manualPath(file string) string {
	return filepath.Join(a.cfg.ACMECache, "manual-"+file+".pem")
}

func (a *App) preparePolicy(domain string, input policyInput, old domainPolicy, sameDomain, admin, validateOnly bool) (domainPolicy, error) {
	p := domainPolicy{HTTPMode: input.HTTPMode, CertificateMode: input.CertificateMode, Revision: old.Revision}
	if p.HTTPMode == "" {
		p.HTTPMode = old.HTTPMode
	}
	if p.CertificateMode == "" {
		p.CertificateMode = old.CertificateMode
	}
	if p.HTTPMode != "redirect" && p.HTTPMode != "serve" && p.HTTPMode != "disabled" {
		return p, errors.New("HTTP 사용 설정이 올바르지 않습니다.")
	}
	if p.CertificateMode != "manual" && (input.CertificatePEM != "" || input.PrivateKeyPEM != "") {
		return p, errors.New("수동 인증서를 선택하세요.")
	}
	switch p.CertificateMode {
	case "off", "none":
		if admin || p.HTTPMode != "serve" {
			return p, errors.New("인그레스의 HTTP 설정을 확인하세요.")
		}
	case "auto":
		if a.cfg.DomainBind != "" && a.cfg.ACMECache == "" {
			return p, errors.New("이 서버에서는 Let’s Encrypt를 사용할 수 없습니다.")
		}
	case "static":
		cert, err := tls.LoadX509KeyPair(a.cfg.TLSCert, a.cfg.TLSKey)
		if err != nil || !validCertificate(&cert, domain, time.Now()) {
			return p, errors.New("이 도메인에 맞는 TLS 인증서가 필요합니다.")
		}
	case "manual":
		if a.cfg.ACMECache == "" {
			return p, errors.New("인증서를 저장할 도메인 수신 서버에서 설정하세요.")
		}
		if input.CertificatePEM == "" && input.PrivateKeyPEM == "" && sameDomain && old.CertificateMode == "manual" {
			p.keyFile = old.keyFile
			return p, nil
		}
		if input.CertificatePEM == "" || input.PrivateKeyPEM == "" || len(input.CertificatePEM) > 64<<10 || len(input.PrivateKeyPEM) > 64<<10 {
			return p, errors.New("인증서 체인과 개인 키를 각각 64 KiB 이하의 PEM 파일로 올려주세요.")
		}
		cert, err := tls.X509KeyPair([]byte(input.CertificatePEM), []byte(input.PrivateKeyPEM))
		if err != nil {
			return p, errors.New("인증서와 개인 키의 형식 또는 쌍을 확인하세요.")
		}
		if !validCertificate(&cert, domain, time.Now()) {
			return p, errors.New("인증서의 도메인과 유효기간을 확인하세요.")
		}
		if validateOnly {
			return p, nil
		}
		id, err := randomToken()
		if err != nil {
			return p, errors.New("인증서 저장에 실패했습니다.")
		}
		content := strings.TrimSpace(input.CertificatePEM) + "\n" + strings.TrimSpace(input.PrivateKeyPEM) + "\n"
		if err := savePrivateFile(a.manualPath(id), []byte(content)); err != nil {
			return p, errors.New("인증서 저장에 실패했습니다.")
		}
		p.keyFile = id
	default:
		return p, errors.New("인증서 방식을 확인하세요.")
	}
	return p, nil
}

// The admin policy uses the empty key. Ingress policies are shared by all paths on a host.
func savePolicy(ctx context.Context, tx *sql.Tx, domain string, p domainPolicy) error {
	result, err := tx.ExecContext(ctx, `INSERT INTO domain_policies(domain,http_mode,certificate_mode,key_file,revision)
        VALUES($1,$2,$3,$4,1) ON CONFLICT(domain) DO UPDATE SET http_mode=excluded.http_mode,
        certificate_mode=excluded.certificate_mode,key_file=excluded.key_file,revision=domain_policies.revision+1
        WHERE domain_policies.revision=$5`, domain, p.HTTPMode, p.CertificateMode, p.keyFile, p.Revision)
	if err != nil {
		return err
	}
	n, err := result.RowsAffected()
	if err == nil && n != 1 {
		return sql.ErrNoRows
	}
	return err
}

func (a *App) commitPolicy(ctx context.Context, domain string, old, p domainPolicy, settings *serverSettings) error {
	tx, err := a.db.BeginTx(ctx, nil)
	if err == nil {
		defer tx.Rollback()
		if settings != nil {
			err = tx.QueryRowContext(ctx, `UPDATE server_settings SET domain=$1,revision=revision+1
                WHERE id=1 AND revision=$2 RETURNING revision`, settings.Domain, settings.Revision).Scan(&settings.Revision)
		}
		if err == nil {
			err = savePolicy(ctx, tx, domain, p)
		}
	}
	if err != nil {
		if p.keyFile != "" && p.keyFile != old.keyFile {
			os.Remove(a.manualPath(p.keyFile))
		}
		return err
	}
	if err := tx.Commit(); err != nil {
		return err
	}
	if old.keyFile != "" && old.keyFile != p.keyFile {
		os.Remove(a.manualPath(old.keyFile))
	}
	if settings != nil {
		domain = settings.Domain
	}
	if domain != "" && p.CertificateMode == "auto" && a.issuer != nil {
		a.issuer.refresh(domain)
	}
	return nil
}

func policyError(w http.ResponseWriter, err error) {
	if errors.Is(err, sql.ErrNoRows) {
		fail(w, 409, "설정이 변경되었습니다. 새로고침 후 다시 시도하세요.")
	} else {
		fail(w, 503, "도메인 설정을 저장할 수 없습니다.")
	}
}
