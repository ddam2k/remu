package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"database/sql"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"golang.org/x/crypto/argon2"
	_ "modernc.org/sqlite"
)

const cookieName = "remu_admin_session"
const isoChunkLimit = 8 << 20
const qcow2UploadLimit = 129 << 30
const qcow2TransferTimeout = 4 * time.Hour

type Config struct {
	Listen, RemuURL, TokenFile, DBPath, WebDir string
	DatabaseURL                                string
	TLSCert, TLSKey                            string
	DomainBind, ACMECache                      string
	DomainRoutes                               map[string]string
	DomainIngress                              string
	AdminIPs                                   []netip.Addr
	SecureCookie                               bool
}

type App struct {
	cfg        Config
	db         *sql.DB
	upstream   *url.URL
	client     *http.Client
	loginMu    sync.Mutex
	loginFails map[string][]time.Time
	issuer     *certificateManager
}

type User struct {
	ID          int64  `json:"id"`
	Principal   string `json:"principal"`
	Username    string `json:"username"`
	DisplayName string `json:"display_name"`
	Role        string `json:"role"`
	Active      bool   `json:"active"`
	CreatedAt   string `json:"created_at"`
	LastLogin   string `json:"last_login,omitempty"`
}

type Session struct {
	User      User
	CSRF      string
	Hash      string
	ExpiresAt int64
	APIToken  bool
}

func main() {
	syscall.Umask(0o077)
	var cfg Config
	var username string
	flag.StringVar(&cfg.Listen, "listen", "127.0.0.1:3300", "web listener")
	flag.StringVar(&cfg.RemuURL, "remu-url", "http://127.0.0.1:8080", "cluster controller URL")
	flag.StringVar(&cfg.TokenFile, "token-file", "/var/lib/remu/api.token", "cluster controller token file")
	flag.StringVar(&cfg.DBPath, "db", "remu-admin.db", "SQLite database path or import source")
	flag.StringVar(&cfg.WebDir, "web-dir", "../web/dist", "built Vue files")
	flag.StringVar(&cfg.TLSCert, "tls-cert", "", "HTTPS certificate PEM")
	flag.StringVar(&cfg.TLSKey, "tls-key", "", "HTTPS private key PEM")
	flag.StringVar(&cfg.DomainBind, "domain-bind", "", "IP for the configured admin domain on ports 80 and 443")
	flag.StringVar(&cfg.ACMECache, "domain-acme-dir", "", "private directory for Let's Encrypt account and certificates")
	flag.Func("domain-route", "Additional hostname and remu HTTP ingress address (NAME=IP:PORT, repeatable)", cfg.addDomainRoute)
	flag.StringVar(&cfg.DomainIngress, "domain-ingress", "", "Private remu HTTP ingress IP:PORT for domains published from the UI")
	flag.Func("domain-admin-ip", "Allowed client IP for the admin domain (repeatable, default: all)", cfg.addAdminIP)
	flag.BoolVar(&cfg.SecureCookie, "secure-cookie", true, "send session cookie over HTTPS only")
	flag.StringVar(&username, "username", "", "initial admin username for create-admin")
	flag.Parse()
	command := "serve"
	if flag.NArg() > 0 {
		command = flag.Arg(0)
	}
	cfg.DatabaseURL = strings.TrimSpace(os.Getenv("REMU_DATABASE_URL"))
	if command == "import-sqlite" && cfg.DatabaseURL == "" {
		log.Fatal("import-sqlite requires REMU_DATABASE_URL")
	}
	db, err := openDatabase(cfg)
	if err != nil {
		log.Fatal(err)
	}
	defer db.Close()
	if command == "import-sqlite" {
		if err := importSQLite(cfg.DBPath, db); err != nil {
			log.Fatal(err)
		}
		fmt.Println("imported SQLite users, sessions, SSH keys and audit records")
		return
	}
	if command == "create-admin" {
		if username == "" {
			log.Fatal("--username is required")
		}
		fmt.Fprint(os.Stderr, "Password from stdin: ")
		password, err := io.ReadAll(io.LimitReader(os.Stdin, 1024))
		if err != nil {
			log.Fatal(err)
		}
		if err := createUser(db, username, username, "admin", strings.TrimSpace(string(password))); err != nil {
			log.Fatal(err)
		}
		fmt.Println("admin created:", username)
		return
	}
	if command != "serve" {
		log.Fatal("unknown command")
	}
	if (cfg.TLSCert == "") != (cfg.TLSKey == "") {
		log.Fatal("--tls-cert and --tls-key must be set together")
	}
	u, err := url.Parse(cfg.RemuURL)
	if err != nil || u.Host == "" || (u.Scheme != "http" && u.Scheme != "https") || u.User != nil || u.RawQuery != "" || u.Fragment != "" || u.Path != "" {
		log.Fatal("invalid --remu-url")
	}
	a := &App{cfg: cfg, db: db, upstream: u, client: &http.Client{Timeout: 10 * time.Minute, CheckRedirect: func(_ *http.Request, _ []*http.Request) error { return http.ErrUseLastResponse }}, loginFails: map[string][]time.Time{}}
	if _, err := os.Stat(cfg.WebDir + "/index.html"); err != nil {
		log.Fatal("build web first: ", err)
	}
	if _, err := a.token(); err != nil {
		log.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := a.health(ctx); err != nil {
		log.Fatal("cluster controller unavailable: ", err)
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/api/", a.api)
	mux.HandleFunc("/", a.web)
	if err := a.serveDomain(mux); err != nil {
		log.Fatal(err)
	}
	server := webServer(cfg.Listen, securityHeaders(mux))
	log.Printf("remu-admin listening on %s", cfg.Listen)
	if cfg.TLSCert != "" {
		log.Fatal(server.ListenAndServeTLS(cfg.TLSCert, cfg.TLSKey))
	}
	log.Fatal(server.ListenAndServe())
}

func webServer(address string, handler http.Handler) *http.Server {
	return &http.Server{Addr: address, Handler: handler, ReadHeaderTimeout: 5 * time.Second, ReadTimeout: 15 * time.Second, WriteTimeout: 11 * time.Minute, IdleTimeout: 90 * time.Second, MaxHeaderBytes: 16 << 10}
}

func randomToken() (string, error) {
	b := make([]byte, 32)
	if _, err := rand.Read(b); err != nil {
		return "", err
	}
	return base64.RawURLEncoding.EncodeToString(b), nil
}
func hashToken(s string) string { h := sha256.Sum256([]byte(s)); return hex.EncodeToString(h[:]) }
func hashPassword(password string) (string, error) {
	if len(password) < 12 || len(password) > 1024 {
		return "", errors.New("password must be 12–1024 characters")
	}
	salt := make([]byte, 16)
	if _, err := rand.Read(salt); err != nil {
		return "", err
	}
	hash := argon2.IDKey([]byte(password), salt, 3, 64*1024, 4, 32)
	return "argon2id$" + base64.RawStdEncoding.EncodeToString(salt) + "$" + base64.RawStdEncoding.EncodeToString(hash), nil
}
func verifyPassword(stored, password string) bool {
	parts := strings.Split(stored, "$")
	if len(parts) != 3 || parts[0] != "argon2id" {
		return false
	}
	salt, e1 := base64.RawStdEncoding.DecodeString(parts[1])
	want, e2 := base64.RawStdEncoding.DecodeString(parts[2])
	if e1 != nil || e2 != nil || len(salt) != 16 || len(want) != 32 {
		return false
	}
	got := argon2.IDKey([]byte(password), salt, 3, 64*1024, 4, 32)
	return subtle.ConstantTimeCompare(got, want) == 1
}
func validUsername(s string) bool {
	if len(s) < 3 || len(s) > 48 {
		return false
	}
	for _, c := range s {
		if !((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '-' || c == '_') {
			return false
		}
	}
	return true
}
func createUser(db *sql.DB, username, displayName, role, password string) error {
	if !validUsername(username) || strings.TrimSpace(displayName) == "" || len(displayName) > 100 || !validRole(role) {
		return errors.New("invalid user fields")
	}
	hash, err := hashPassword(password)
	if err != nil {
		return err
	}
	principal, err := randomToken()
	if err != nil {
		return err
	}
	tx, err := db.Begin()
	if err != nil {
		return err
	}
	defer tx.Rollback()
	var id int64
	if err := tx.QueryRow(`INSERT INTO users(username,display_name,password_hash,role,active,created_at) VALUES($1,$2,$3,$4,1,$5) RETURNING id`, username, displayName, hash, role, time.Now().UTC().Format(time.RFC3339)).Scan(&id); err != nil {
		return err
	}
	if _, err := tx.Exec(`INSERT INTO user_identity(user_id,principal) VALUES($1,$2)`, id, principal); err != nil {
		return err
	}
	return tx.Commit()
}
func validRole(s string) bool { return s == "admin" || s == "operator" || s == "viewer" }

func (a *App) token() (string, error) {
	b, err := os.ReadFile(a.cfg.TokenFile)
	if err != nil {
		return "", err
	}
	s := strings.TrimSpace(string(b))
	if s == "" {
		return "", errors.New("empty remud token")
	}
	return s, nil
}
func (a *App) health(ctx context.Context) error {
	token, err := a.token()
	if err != nil {
		return err
	}
	// Node inventory verifies the controller without waiting on Ceph capacity probes.
	req, _ := http.NewRequestWithContext(ctx, "GET", a.cfg.RemuURL+"/v1/nodes", nil)
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := a.client.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode != 200 {
		return fmt.Errorf("cluster node inventory: HTTP %d", resp.StatusCode)
	}
	return nil
}
func securityHeaders(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, "/api/") {
			w.Header().Set("Cache-Control", "no-store")
		}
		w.Header().Set("X-Content-Type-Options", "nosniff")
		w.Header().Set("Referrer-Policy", "same-origin")
		w.Header().Set("X-Frame-Options", "DENY")
		wsScheme := "ws://"
		if r.TLS != nil {
			wsScheme = "wss://"
		}
		w.Header().Set("Content-Security-Policy", "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self' "+wsScheme+r.Host+"; frame-ancestors 'none'")
		next.ServeHTTP(w, r)
	})
}
func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}
func fail(w http.ResponseWriter, status int, msg string) {
	writeJSON(w, status, map[string]string{"error": msg})
}
func readJSON(r *http.Request, v any) error {
	return readLimitedJSON(r, v, 64<<10)
}

func readLimitedJSON(r *http.Request, v any, limit int64) error {
	if !strings.HasPrefix(r.Header.Get("Content-Type"), "application/json") {
		return errors.New("Content-Type must be application/json")
	}
	body := &io.LimitedReader{R: r.Body, N: limit + 1}
	dec := json.NewDecoder(body)
	dec.DisallowUnknownFields()
	if err := dec.Decode(v); err != nil {
		return err
	}
	var extra any
	if dec.Decode(&extra) != io.EOF || body.N == 0 {
		return errors.New("one JSON object required")
	}
	return nil
}
func (a *App) session(r *http.Request) (*Session, error) {
	if header := r.Header.Get("Authorization"); strings.HasPrefix(header, "Bearer ") {
		return a.tokenSession(r, strings.TrimPrefix(header, "Bearer "))
	}
	c, err := r.Cookie(cookieName)
	if err != nil {
		return nil, err
	}
	hash := hashToken(c.Value)
	var s Session
	var active int
	err = a.db.QueryRowContext(r.Context(), `SELECT u.id,i.principal,u.username,u.display_name,u.role,u.active,u.created_at,COALESCE(u.last_login,''),s.csrf,s.expires_at FROM sessions s JOIN users u ON u.id=s.user_id JOIN user_identity i ON i.user_id=u.id WHERE s.token_hash=$1`, hash).Scan(&s.User.ID, &s.User.Principal, &s.User.Username, &s.User.DisplayName, &s.User.Role, &active, &s.User.CreatedAt, &s.User.LastLogin, &s.CSRF, &s.ExpiresAt)
	if err != nil || active != 1 || s.ExpiresAt <= time.Now().Unix() {
		return nil, errors.New("session expired")
	}
	s.User.Active = true
	s.Hash = hash
	return &s, nil
}
func (a *App) audit(user *User, action, resource, result string) {
	var id any
	var username any
	if user != nil {
		id = user.ID
		username = user.Username
	}
	_, err := a.db.Exec(`INSERT INTO audit(at,user_id,username,action,resource,result) VALUES($1,$2,$3,$4,$5,$6)`, time.Now().UTC().Format(time.RFC3339), id, username, action, resource, result)
	if err != nil {
		log.Print("audit insert: ", err)
	}
}
func (a *App) originOK(r *http.Request) bool {
	o := r.Header.Get("Origin")
	if o == "" {
		return true
	}
	u, err := url.Parse(o)
	return err == nil && u.Host == r.Host && (u.Scheme == "https" || u.Scheme == "http")
}
func (a *App) api(w http.ResponseWriter, r *http.Request) {
	if r.URL.Path == "/api/auth/login" && r.Method == "POST" {
		if !a.originOK(r) {
			fail(w, 403, "invalid origin")
			return
		}
		a.login(w, r)
		return
	}
	s, err := a.session(r)
	if err != nil {
		fail(w, 401, "login required")
		return
	}
	if !s.APIToken && r.Method != "GET" && r.Method != "HEAD" {
		if !a.originOK(r) || subtle.ConstantTimeCompare([]byte(r.Header.Get("X-CSRF-Token")), []byte(s.CSRF)) != 1 {
			fail(w, 403, "invalid CSRF token or origin")
			return
		}
	}
	switch {
	case r.URL.Path == "/api/assistant" && r.Method == "POST":
		assistant(w, r)
	case r.URL.Path == "/api/server-settings":
		a.serverSettings(w, r, s)
	case r.URL.Path == "/api/domain-routes":
		a.domainRoutes(w, r, s)
	case r.URL.Path == "/api/auth/me" && r.Method == "GET":
		result := map[string]any{"user": s.User, "csrf": s.CSRF, "global_admin": s.User.Role == "admin"}
		// Session verification remains available while the cluster controller
		// is offline. Group roles are authoritative when returned by it.
		if groups := a.sessionGroups(r.Context(), s); groups != nil {
			result["group_access_enabled"] = groups.Enabled
			result["groups"] = groups.Groups
		}
		writeJSON(w, 200, result)
		return
	case r.URL.Path == "/api/auth/tokens" || strings.HasPrefix(r.URL.Path, "/api/auth/tokens/"):
		a.apiTokens(w, r, s)
		return
	case r.URL.Path == "/api/groups" || strings.HasPrefix(r.URL.Path, "/api/groups/") || strings.HasPrefix(r.URL.Path, "/api/resources/") || r.URL.Path == "/api/catalog/resources" || r.URL.Path == "/api/operations" || r.URL.Path == "/api/operations/retry":
		a.accessProxy(w, r, s)
		return
	case r.URL.Path == "/api/auth/password" && r.Method == "PUT":
		a.changePassword(w, r, s)
		return
	case r.URL.Path == "/api/auth/logout" && r.Method == "POST":
		_, _ = a.db.Exec(`DELETE FROM sessions WHERE token_hash=$1`, s.Hash)
		http.SetCookie(w, &http.Cookie{Name: cookieName, Value: "", Path: "/", MaxAge: -1, HttpOnly: true, Secure: a.cfg.SecureCookie, SameSite: http.SameSiteLaxMode})
		w.WriteHeader(204)
		return
	case r.URL.Path == "/api/capabilities" && r.Method == "GET":
		writeJSON(w, 200, map[string]any{"mode": "cluster", "role": s.User.Role})
		return
	case r.Method == "GET" && strings.HasPrefix(r.URL.Path, "/api/remu/vms/") &&
		(strings.HasSuffix(r.URL.Path, "/screen/ws") || strings.HasSuffix(r.URL.Path, "/console/ws")):
		a.vmWebSocket(w, r, s)
		return
	case r.URL.Path == "/api/users" || strings.HasPrefix(r.URL.Path, "/api/users/"):
		a.users(w, r, s)
		return
	case r.URL.Path == "/api/ssh-keys" || strings.HasPrefix(r.URL.Path, "/api/ssh-keys/"):
		a.sshKeys(w, r, s)
		return
	case r.URL.Path == "/api/audit" && r.Method == "GET":
		a.auditList(w, s)
		return
	case strings.HasPrefix(r.URL.Path, "/api/remu/"):
		a.remu(w, r, s)
		return
	default:
		fail(w, 404, "not found")
	}
}
func (a *App) limited(ip string) bool {
	a.loginMu.Lock()
	defer a.loginMu.Unlock()
	now := time.Now()
	var recent []time.Time
	for _, t := range a.loginFails[ip] {
		if now.Sub(t) < 10*time.Minute {
			recent = append(recent, t)
		}
	}
	a.loginFails[ip] = recent
	return len(recent) >= 8
}
func (a *App) login(w http.ResponseWriter, r *http.Request) {
	ip, _, _ := net.SplitHostPort(r.RemoteAddr)
	if a.limited(ip) {
		fail(w, 429, "too many login attempts")
		return
	}
	var body struct {
		Username string `json:"username"`
		Password string `json:"password"`
	}
	if err := readJSON(r, &body); err != nil {
		fail(w, 400, "invalid login request")
		return
	}
	var u User
	var hash string
	var active int
	err := a.db.QueryRow(`SELECT u.id,i.principal,u.username,u.display_name,u.role,u.active,u.created_at,COALESCE(u.last_login,''),u.password_hash FROM users u JOIN user_identity i ON i.user_id=u.id WHERE u.username=$1`, body.Username).Scan(&u.ID, &u.Principal, &u.Username, &u.DisplayName, &u.Role, &active, &u.CreatedAt, &u.LastLogin, &hash)
	if err != nil || active != 1 || !verifyPassword(hash, body.Password) {
		a.loginMu.Lock()
		a.loginFails[ip] = append(a.loginFails[ip], time.Now())
		a.loginMu.Unlock()
		a.audit(nil, "login", body.Username, "failed")
		fail(w, 401, "invalid credentials")
		return
	}
	secret, err := randomToken()
	if err != nil {
		fail(w, 500, "session error")
		return
	}
	csrf, err := randomToken()
	if err != nil {
		fail(w, 500, "session error")
		return
	}
	tx, err := a.db.BeginTx(r.Context(), nil)
	if err != nil {
		fail(w, 500, "session error")
		return
	}
	defer tx.Rollback()
	now := time.Now()
	err = tx.QueryRow(`UPDATE users SET last_login=$1 WHERE id=$2 AND active=1 AND password_hash=$3 RETURNING role,last_login`,
		now.UTC().Format(time.RFC3339), u.ID, hash).Scan(&u.Role, &u.LastLogin)
	if err == sql.ErrNoRows {
		fail(w, 401, "invalid credentials")
		return
	}
	if err == nil {
		_, err = tx.Exec(`INSERT INTO sessions(token_hash,user_id,csrf,expires_at) VALUES($1,$2,$3,$4)`, hashToken(secret), u.ID, csrf, now.Add(12*time.Hour).Unix())
	}
	if err != nil || tx.Commit() != nil {
		fail(w, 500, "session error")
		return
	}
	u.Active = true
	a.audit(&u, "login", "session", "ok")
	http.SetCookie(w, &http.Cookie{Name: cookieName, Value: secret, Path: "/", HttpOnly: true, Secure: a.cfg.SecureCookie, SameSite: http.SameSiteLaxMode, MaxAge: 12 * 3600})
	writeJSON(w, 200, map[string]any{"user": u, "csrf": csrf})
}

func (a *App) changePassword(w http.ResponseWriter, r *http.Request, s *Session) {
	var body struct {
		CurrentPassword string `json:"current_password"`
		NewPassword     string `json:"new_password"`
	}
	if readJSON(r, &body) != nil || body.CurrentPassword == "" || len(body.CurrentPassword) > 1024 {
		fail(w, 400, "invalid password request")
		return
	}
	var currentHash string
	if err := a.db.QueryRowContext(r.Context(), `SELECT password_hash FROM users WHERE id=$1`, s.User.ID).Scan(&currentHash); err != nil {
		fail(w, 500, "database error")
		return
	}
	if !verifyPassword(currentHash, body.CurrentPassword) {
		a.audit(&s.User, "change_password", "self", "invalid current password")
		fail(w, 403, "현재 비밀번호가 올바르지 않습니다.")
		return
	}
	newHash, err := hashPassword(body.NewPassword)
	if err != nil {
		fail(w, 400, err.Error())
		return
	}
	tx, err := a.db.BeginTx(r.Context(), nil)
	if err != nil {
		fail(w, 500, "database error")
		return
	}
	defer tx.Rollback()
	var id int64
	err = tx.QueryRowContext(r.Context(), `UPDATE users SET password_hash=$1 WHERE id=$2 AND active=1 AND password_hash=$3
		AND EXISTS (SELECT 1 FROM sessions WHERE token_hash=$4 AND expires_at>$5) RETURNING id`,
		newHash, s.User.ID, currentHash, s.Hash, time.Now().Unix()).Scan(&id)
	if err == sql.ErrNoRows {
		fail(w, 409, "계정 상태가 변경되었습니다. 다시 시도해 주세요.")
		return
	}
	if err == nil {
		_, err = tx.ExecContext(r.Context(), `DELETE FROM sessions WHERE user_id=$1 AND token_hash<>$2`, id, s.Hash)
	}
	if err != nil || tx.Commit() != nil {
		fail(w, 500, "database error")
		return
	}
	a.audit(&s.User, "change_password", "self", "ok")
	w.WriteHeader(204)
}

func (a *App) users(w http.ResponseWriter, r *http.Request, s *Session) {
	if s.User.Role != "admin" {
		fail(w, 403, "admin required")
		return
	}
	if r.URL.Path == "/api/users" {
		switch r.Method {
		case "GET":
			rows, err := a.db.Query(`SELECT u.id,i.principal,u.username,u.display_name,u.role,u.active,u.created_at,COALESCE(u.last_login,'') FROM users u JOIN user_identity i ON i.user_id=u.id ORDER BY u.id`)
			if err != nil {
				fail(w, 500, "database error")
				return
			}
			defer rows.Close()
			out := []User{}
			for rows.Next() {
				var u User
				var active int
				if rows.Scan(&u.ID, &u.Principal, &u.Username, &u.DisplayName, &u.Role, &active, &u.CreatedAt, &u.LastLogin) == nil {
					u.Active = active == 1
					out = append(out, u)
				}
			}
			writeJSON(w, 200, out)
			return
		case "POST":
			var b struct {
				Username    string `json:"username"`
				DisplayName string `json:"display_name"`
				Role        string `json:"role"`
				Password    string `json:"password"`
			}
			if readJSON(r, &b) != nil {
				fail(w, 400, "invalid user")
				return
			}
			if err := createUser(a.db, b.Username, b.DisplayName, b.Role, b.Password); err != nil {
				fail(w, 400, err.Error())
				return
			}
			a.audit(&s.User, "create_user", b.Username, "ok")
			writeJSON(w, 201, map[string]string{"username": b.Username})
			return
		}
	}
	parts := strings.Split(strings.TrimPrefix(r.URL.Path, "/api/users/"), "/")
	id, err := strconv.ParseInt(parts[0], 10, 64)
	if err != nil || id < 1 {
		fail(w, 404, "user not found")
		return
	}
	if len(parts) == 1 && r.Method == "PATCH" {
		var b struct {
			DisplayName string `json:"display_name"`
			Role        string `json:"role"`
			Active      bool   `json:"active"`
		}
		if readJSON(r, &b) != nil || !validRole(b.Role) || strings.TrimSpace(b.DisplayName) == "" || len(b.DisplayName) > 100 {
			fail(w, 400, "invalid user")
			return
		}
		tx, err := a.db.BeginTx(r.Context(), nil)
		if err != nil {
			fail(w, 500, "database error")
			return
		}
		defer tx.Rollback()
		// Serialize role changes across PostgreSQL-backed UI instances.
		if a.cfg.DatabaseURL != "" {
			if _, err := tx.Exec(`LOCK TABLE users IN SHARE ROW EXCLUSIVE MODE`); err != nil {
				fail(w, 500, "database error")
				return
			}
		}
		var role string
		if err := tx.QueryRow(`SELECT role FROM users WHERE id=$1`, id).Scan(&role); err != nil {
			fail(w, 404, "user not found")
			return
		}
		if role == "admin" && (!b.Active || b.Role != "admin") {
			var adminCount int
			if err := tx.QueryRow(`SELECT COUNT(*) FROM users WHERE active=1 AND role='admin'`).Scan(&adminCount); err != nil {
				fail(w, 500, "database error")
				return
			}
			if adminCount <= 1 {
				fail(w, 409, "last admin cannot be disabled")
				return
			}
		}
		if id == s.User.ID && (!b.Active || b.Role != "admin") {
			fail(w, 409, "cannot remove own admin access")
			return
		}
		v := 0
		if b.Active {
			v = 1
		}
		_, err = tx.Exec(`UPDATE users SET display_name=$1,role=$2,active=$3 WHERE id=$4`, b.DisplayName, b.Role, v, id)
		if err == nil && (!b.Active || b.Role != role) {
			_, err = tx.Exec(`DELETE FROM sessions WHERE user_id=$1`, id)
		}
		if err == nil && !b.Active {
			_, err = tx.Exec(`DELETE FROM api_tokens WHERE user_id=$1`, id)
		}
		if err != nil || tx.Commit() != nil {
			fail(w, 500, "database error")
			return
		}
		a.audit(&s.User, "update_user", parts[0], "ok")
		w.WriteHeader(204)
		return
	}
	if len(parts) == 2 && r.Method == "POST" {
		var exists int
		if err := a.db.QueryRow(`SELECT 1 FROM users WHERE id=$1`, id).Scan(&exists); err != nil {
			fail(w, 404, "user not found")
			return
		}
		switch parts[1] {
		case "password":
			var b struct {
				Password string `json:"password"`
			}
			if readJSON(r, &b) != nil {
				fail(w, 400, "invalid password")
				return
			}
			hash, err := hashPassword(b.Password)
			if err != nil {
				fail(w, 400, err.Error())
				return
			}
			tx, err := a.db.BeginTx(r.Context(), nil)
			if err != nil {
				fail(w, 500, "database error")
				return
			}
			defer tx.Rollback()
			_, err = tx.Exec(`UPDATE users SET password_hash=$1 WHERE id=$2`, hash, id)
			if err == nil {
				_, err = tx.Exec(`DELETE FROM sessions WHERE user_id=$1`, id)
			}
			if err != nil || tx.Commit() != nil {
				fail(w, 500, "database error")
				return
			}
			a.audit(&s.User, "reset_password", parts[0], "ok")
			w.WriteHeader(204)
			return
		case "revoke-sessions":
			if _, err := a.db.Exec(`DELETE FROM sessions WHERE user_id=$1`, id); err != nil {
				fail(w, 500, "database error")
				return
			}
			a.audit(&s.User, "revoke_sessions", parts[0], "ok")
			w.WriteHeader(204)
			return
		}
	}
	fail(w, 404, "not found")
}
func (a *App) auditList(w http.ResponseWriter, s *Session) {
	var rows *sql.Rows
	var err error
	if s.User.Role == "admin" {
		rows, err = a.db.Query(`SELECT id,at,COALESCE(username,''),action,resource,result FROM audit ORDER BY id DESC LIMIT 300`)
	} else {
		rows, err = a.db.Query(`SELECT id,at,COALESCE(username,''),action,resource,result FROM audit WHERE user_id=$1 ORDER BY id DESC LIMIT 300`, s.User.ID)
	}
	if err != nil {
		fail(w, 500, "database error")
		return
	}
	defer rows.Close()
	type event struct {
		ID              int64           `json:"id"`
		At              string          `json:"at"`
		Username        string          `json:"username"`
		Action          string          `json:"action"`
		Resource        string          `json:"resource"`
		Result          string          `json:"result"`
		RequestID       string          `json:"request_id,omitempty"`
		GroupID         string          `json:"group_id,omitempty"`
		TargetGroupID   string          `json:"target_group_id,omitempty"`
		PreviousGroupID string          `json:"previous_group_id,omitempty"`
		ServiceID       string          `json:"service_id,omitempty"`
		Before          json.RawMessage `json:"before,omitempty"`
		After           json.RawMessage `json:"after,omitempty"`
	}
	out := []event{}
	for rows.Next() {
		var e event
		if rows.Scan(&e.ID, &e.At, &e.Username, &e.Action, &e.Resource, &e.Result) == nil {
			out = append(out, e)
		}
	}
	rows.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if response, err := a.accessRequest(ctx, s, "GET", "/v1/access-audit", nil); err == nil {
		defer response.Body.Close()
		var events []event
		if response.StatusCode == 200 && json.NewDecoder(io.LimitReader(response.Body, 4<<20)).Decode(&events) == nil {
			for _, entry := range events {
				entry.ID = -entry.ID
				var name string
				if a.db.QueryRow(`SELECT u.username FROM users u JOIN user_identity i ON i.user_id=u.id WHERE i.principal=$1`, entry.Username).Scan(&name) == nil {
					entry.Username = name
				}
				out = append(out, entry)
			}
			sort.SliceStable(out, func(i, j int) bool {
				return strings.Replace(out[i].At, " ", "T", 1) > strings.Replace(out[j].At, " ", "T", 1)
			})
			if len(out) > 300 {
				out = out[:300]
			}
		}
	}
	writeJSON(w, 200, out)
}

func validName(s string) bool {
	if len(s) < 1 || len(s) > 80 {
		return false
	}
	for _, c := range s {
		if !((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '-' || c == '_') {
			return false
		}
	}
	return true
}
func validRBDName(s string) bool {
	if len(s) < 1 || len(s) > 128 {
		return false
	}
	for _, c := range s {
		if !((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '-' || c == '_' || c == '.') {
			return false
		}
	}
	return true
}
func validSnapshotID(s string) bool {
	if len(s) != 37 || !strings.HasPrefix(s, "snap-") {
		return false
	}
	for _, c := range s[5:] {
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')) {
			return false
		}
	}
	return true
}
func allowedRemu(method string, p []string) bool {
	if len(p) == 0 {
		return false
	}
	switch p[0] {
	case "container-images":
		return (len(p) == 1 && method == "GET") || (len(p) == 2 && validName(p[1]) && (method == "GET" || method == "DELETE"))
	case "container-jobs":
		if len(p) == 1 {
			return method == "GET" || method == "POST"
		}
		return (len(p) == 2 && validName(p[1]) && method == "GET") || (len(p) == 3 && p[1] == "image" && validName(p[2]) && method == "POST")
	case "archives":
		return (len(p) == 1 && method == "GET") || (len(p) == 2 && validName(p[1]) && method == "PUT") || (len(p) == 3 && validName(p[1]) && (p[2] == "restore" || p[2] == "retry") && method == "POST")
	case "snapshots":
		if len(p) == 1 {
			return method == "GET"
		}
		if len(p) == 3 {
			return method == "GET" && validSnapshotID(p[1]) && p[2] == "template-demand"
		}
		return len(p) == 2 && validSnapshotID(p[1]) && (method == "GET" || method == "DELETE")
	case "storage":
		if len(p) < 2 {
			return false
		}
		if op := volumeFileOperation(p); op != "" {
			return method == "GET" || (op == "file" && (method == "PUT" || method == "DELETE"))
		}
		switch p[1] {
		case "attachments":
			return len(p) == 2 && method == "GET"
		case "container-env", "autostart":
			return len(p) == 3 && validName(p[2]) && method == "POST"
		case "iso":
			if len(p) == 2 {
				return method == "GET"
			}
			if len(p) == 3 && validName(p[2]) {
				return method == "GET" || method == "DELETE" || (p[2] == "uploads" && method == "POST")
			}
			if len(p) == 4 && validName(p[2]) {
				return (p[3] == "complete" && method == "POST") || (p[3] == "upload" && method == "DELETE")
			}
			if len(p) == 5 && validName(p[2]) && p[3] == "chunks" && method == "PUT" {
				offset, err := strconv.ParseUint(p[4], 10, 64)
				return err == nil && offset%(1<<20) == 0 && offset <= 16<<30
			}
			return false
		case "raw":
			if len(p) == 3 && validName(p[2]) {
				return method == "GET" || method == "POST"
			}
			if len(p) == 5 && validName(p[2]) && p[3] == "qcow2" && p[4] == "capabilities" {
				return method == "GET"
			}
			if rawQCOW2Path(p) {
				return method == "GET" || method == "POST"
			}
			if rawUploadPath(p) {
				return method == "POST"
			}
			if rawBootPath(p) {
				return method == "GET" || method == "PUT" || method == "DELETE"
			}
			if len(p) == 5 && validName(p[2]) && validName(p[3]) && (p[4] == "overlay" || p[4] == "docker") {
				return method == "POST"
			}
			return len(p) == 4 && validName(p[2]) && validName(p[3]) && (method == "GET" || method == "PUT" || method == "DELETE")
		case "rbd":
			if len(p) == 2 {
				return method == "GET" || method == "POST"
			}
			return len(p) == 3 && validRBDName(p[2]) && (method == "GET" || method == "PUT" || method == "DELETE")
		case "cephfs":
			if len(p) == 2 {
				return method == "GET" || method == "POST"
			}
			return len(p) == 3 && validName(p[2]) && (method == "GET" || method == "DELETE")
		}
		return false
	case "cluster":
		return len(p) == 2 && p[1] == "status" && method == "GET"
	case "vms":
		if len(p) == 1 {
			return method == "GET" || method == "POST"
		}
		if !validName(p[1]) {
			return false
		}
		if len(p) == 2 {
			return method == "GET" || method == "DELETE"
		}
		if len(p) == 3 {
			if p[2] == "hotplug" {
				return method == "GET" || method == "POST"
			}
			if p[2] == "agent" || p[2] == "processes" || p[2] == "system-logs" {
				return method == "GET"
			}
			if p[2] == "development" {
				return method == "GET" || method == "POST" || method == "DELETE"
			}
			if p[2] == "start" || p[2] == "reboot" || p[2] == "archive" {
				return method == "POST"
			}
			if p[2] == "display" {
				return method == "PUT"
			}
			if p[2] == "compute" {
				return method == "PUT"
			}
			if p[2] == "boot" || p[2] == "settings" || p[2] == "container-env" || p[2] == "autostart" || p[2] == "transfer" {
				return method == "GET" || method == "PUT"
			}
			if p[2] == "cdrom" {
				return method == "PUT" || method == "DELETE"
			}
			if p[2] == "console" {
				return method == "GET" || method == "POST"
			}
			if p[2] == "screen" || p[2] == "delete-plan" {
				return method == "GET"
			}
			if p[2] == "input" {
				return method == "POST"
			}
			if p[2] == "snapshots" {
				return method == "GET" || method == "POST"
			}
			return (p[2] == "pause" || p[2] == "resume" || p[2] == "stop") && method == "POST"
		}
		if len(p) == 4 && p[2] == "agent" && p[3] == "install" {
			return method == "GET" || method == "POST"
		}
		if len(p) == 5 && p[2] == "agent" && p[3] == "install" && p[4] == "serial" {
			return method == "POST"
		}
		if len(p) == 4 && p[2] == "hotplug" {
			return validName(p[3]) && method == "DELETE"
		}
		if len(p) == 4 && p[2] == "transfer" {
			return (p[3] == "files" && (method == "GET" || method == "POST")) || (p[3] == "file" && (method == "GET" || method == "PUT"))
		}
		if len(p) == 4 && p[2] == "console" && p[3] == "size" {
			return method == "GET" || method == "PUT"
		}
		if len(p) == 5 && p[2] == "snapshots" && validName(p[3]) {
			return (p[4] == "restore" && method == "POST") || (p[4] == "restore-check" && method == "GET")
		}
		return len(p) == 4 && p[2] == "snapshots" && validName(p[3]) && method == "GET"
	case "nodes":
		if len(p) == 1 {
			return method == "GET" || method == "POST"
		}
		return len(p) == 2 && validName(p[1]) && (method == "GET" || method == "PUT" || method == "DELETE")
	case "networks":
		if len(p) == 1 {
			return method == "GET" || method == "POST"
		}
		return len(p) == 2 && validName(p[1]) && (method == "GET" || method == "DELETE")
	case "routers":
		if len(p) == 1 {
			return method == "GET" || method == "POST"
		}
		if len(p) == 2 && validName(p[1]) {
			return method == "GET" || method == "PUT" || method == "DELETE"
		}
		return len(p) == 3 && validName(p[1]) && p[2] == "nodes" && method == "GET"
	case "network-forwards", "ingresses":
		if len(p) == 1 {
			return method == "GET" || method == "POST"
		}
		return len(p) == 2 && validName(p[1]) && (method == "GET" || method == "PUT" || method == "DELETE")
	case "ingress-certificates":
		if len(p) == 1 {
			return method == "GET" || method == "POST"
		}
		return len(p) == 2 && validName(p[1]) && (method == "PUT" || method == "DELETE")
	case "service-groups":
		if len(p) == 1 {
			return method == "GET" || method == "POST"
		}
		if len(p) == 2 && validName(p[1]) {
			return method == "GET" || method == "DELETE" || method == "PUT"
		}
		if !validName(p[1]) {
			return false
		}
		if len(p)==3 {
			return (p[2]=="scale" && method=="PUT") || (p[2]=="revisions" && method=="GET") ||
				((p[2]=="rollouts" || p[2]=="rollback" || p[2]=="deployments") && method=="POST")
		}
		if p[2] == "deployments" {
			return method == "GET" && validName(p[3]) &&
				(len(p) == 4 || (len(p) == 6 && p[4] == "logs" && validName(p[5])))
		}
		return p[2]=="rollouts" && validName(p[3]) && ((len(p)==4 && method=="GET") ||
			(len(p)==5 && p[4]=="retry" && method=="POST"))
	}
	return false
}

func rawQCOW2Path(parts []string) bool {
	return len(parts) == 5 && parts[0] == "storage" && parts[1] == "raw" &&
		validName(parts[2]) && validName(parts[3]) && parts[4] == "qcow2"
}

func rawUploadPath(p []string) bool {
	return len(p) == 6 && p[0] == "storage" && p[1] == "raw" && validName(p[2]) && validName(p[3]) &&
		p[4] == "upload" && (p[5] == "disk" || p[5] == "kernel" || p[5] == "initrd")
}

func rawBootPath(p []string) bool {
	return len(p) == 5 && p[0] == "storage" && p[1] == "raw" && validName(p[2]) && validName(p[3]) && p[4] == "boot"
}

func validInitrdMode(method, mode string) bool {
	if method == "GET" {
		_, err := strconv.ParseUint(mode, 10, 32)
		return mode == "list" || err == nil
	}
	return method == "PUT" && mode == "edit"
}

func volumeFileOperation(p []string) string {
	if len(p) < 4 || p[0] != "storage" {
		return ""
	}
	raw := len(p) == 5 && p[1] == "raw" && validName(p[2]) && validName(p[3])
	rbd := len(p) == 4 && p[1] == "rbd" && validRBDName(p[2]) && p[2] != "." && p[2] != ".."
	if raw || rbd {
		switch op := p[len(p)-1]; op {
		case "volumes", "files", "file":
			return op
		}
	}
	return ""
}

func validVolumeQuery(op, method, raw string) bool {
	if op == "volumes" {
		return raw == ""
	}
	q, err := url.ParseQuery(raw)
	if err != nil || len(q["volume"]) != 1 || len(q["path"]) > 1 {
		return false
	}
	if _, err := strconv.ParseUint(q.Get("volume"), 10, 32); err != nil {
		return false
	}
	name := q.Get("path")
	if len(name) > 4096 || (op == "file" && name == "") || strings.ContainsAny(name, "\\\x00") {
		return false
	}
	if name != "" {
		for _, part := range strings.Split(name, "/") {
			if part == "" || part == "." || part == ".." || len(part) > 255 {
				return false
			}
		}
	}
	q.Del("volume")
	q.Del("path")
	if q.Has("initrd") {
		if op != "file" || len(q["initrd"]) != 1 || !q.Has("version") {
			return false
		}
		if !validInitrdMode(method, q.Get("initrd")) {
			return false
		}
		q.Del("initrd")
	}
	if method == "DELETE" || (op == "file" && q.Has("version")) {
		return len(q) == 1 && len(q["version"]) == 1 && validName(q.Get("version"))
	}
	return len(q) == 0
}

func (a *App) remu(w http.ResponseWriter, r *http.Request, s *Session) {
	parts := strings.Split(strings.TrimPrefix(r.URL.Path, "/api/remu/"), "/")
	if !allowedRemu(r.Method, parts) {
		fail(w, 404, "unsupported cluster operation")
		return
	}
	qcow2 := rawQCOW2Path(parts)
	rawUpload, rawBoot := rawUploadPath(parts), rawBootPath(parts)
	volumeOp := volumeFileOperation(parts)
	transfer := len(parts) >= 3 && parts[0] == "vms" && parts[2] == "transfer"
	transferFile := (transfer && len(parts) == 4 && parts[3] == "file") || volumeOp == "file" || rawBoot
	streamDownload := (qcow2 || transferFile) && r.Method == "GET"
	streamUpload := ((qcow2 || rawUpload) && r.Method == "POST") || (transferFile && r.Method == "PUT")
	vmEnvironment := len(parts) == 3 && parts[0] == "vms" && (parts[2] == "container-env" || parts[2] == "autostart" || parts[2] == "processes" || parts[2] == "system-logs" || parts[2] == "delete-plan")
	restoreCheck := len(parts) == 5 && parts[0] == "vms" && parts[4] == "restore-check"
	if (r.Method != "GET" || qcow2 || rawBoot || vmEnvironment || transfer || volumeOp != "" || restoreCheck) && s.User.Role == "viewer" && r.Header.Get("X-Remu-Group-Mode") != "true" && !s.APIToken {
		groups := a.sessionGroups(r.Context(), s)
		if groups == nil || !groups.Enabled {
			fail(w, 403, "operator required")
			return
		}
	}
	readConsole := len(parts) == 3 && parts[0] == "vms" && parts[2] == "console" && r.Method == "GET"
	deleteOptions := len(parts) == 2 && parts[0] == "vms" && r.Method == "DELETE"
	if rawBoot {
		w.Header().Set("Cache-Control", "no-store")
		if r.URL.RawQuery != "" || r.Method == "PUT" {
			q, err := url.ParseQuery(r.URL.RawQuery)
			if err != nil || len(q) != 1 || len(q["initrd"]) != 1 || !validInitrdMode(r.Method, q.Get("initrd")) {
				fail(w, 400, "invalid initrd operation")
				return
			}
			if r.Method == "PUT" && (r.Header.Get("If-Match") == "" || r.ContentLength <= 0) {
				fail(w, 400, "initrd edits require If-Match and content length")
				return
			}
		}
	} else if volumeOp != "" {
		w.Header().Set("Cache-Control", "no-store")
		if !validVolumeQuery(volumeOp, r.Method, r.URL.RawQuery) {
			fail(w, 400, "invalid volume file query")
			return
		}
		if r.Method == "PUT" {
			edit := r.URL.Query().Has("version")
			if edit != (r.Header.Get("If-Match") != "") {
				fail(w, 400, "file edits require both version and If-Match")
				return
			}
			if edit && (r.ContentLength > 512<<20 || (r.URL.Query().Has("initrd") && r.ContentLength > 32<<20)) {
				fail(w, 413, "file is too large to edit")
				return
			}
		}
	} else if r.URL.RawQuery != "" && !readConsole && !deleteOptions && !(transfer && len(parts) == 4) {
		fail(w, 400, "unsupported query")
		return
	}
	if transfer && r.URL.RawQuery != "" {
		query, err := url.ParseQuery(r.URL.RawQuery)
		if err != nil || len(query) != 1 || len(query["path"]) != 1 || len(query.Get("path")) > 4096 {
			fail(w, 400, "invalid transfer path")
			return
		}
	}
	if deleteOptions {
		query, err := url.ParseQuery(r.URL.RawQuery)
		if err != nil {
			fail(w, 400, "invalid delete options")
			return
		}
		if query.Get("delete_snapshots") == "true" {
			decoded, err := hex.DecodeString(query.Get("snapshot_version"))
			if err != nil || len(decoded) != sha256.Size || len(query["snapshot_version"]) != 1 {
				fail(w, 400, "snapshot_version required")
				return
			}
			query.Del("snapshot_version")
		}
		for name, values := range query {
			if (name != "delete_root_volume" && name != "delete_snapshots") || len(values) != 1 || (values[0] != "true" && values[0] != "false") {
				fail(w, 400, "invalid delete options")
				return
			}
		}
	}
	if readConsole {
		query, err := url.ParseQuery(r.URL.RawQuery)
		ports := query["port"]
		if err != nil || len(query) != len(query["offset"])+len(ports) || len(query["offset"]) > 1 ||
			len(ports) > 1 || (len(ports) == 1 && ports[0] != "0" && ports[0] != "1") {
			fail(w, 400, "invalid console query")
			return
		}
		if raw, ok := query["offset"]; ok {
			if _, err := strconv.ParseUint(raw[0], 10, 64); err != nil {
				fail(w, 400, "invalid offset")
				return
			}
		}
	}
	var body io.Reader
	isoChunk := r.Method == "PUT" && len(parts) == 5 && parts[0] == "storage" && parts[1] == "iso" && parts[3] == "chunks"
	if streamUpload {
		limit := int64(qcow2UploadLimit)
		if rawUpload {
			limit = 128 << 30
			if parts[5] != "disk" {
				limit = 512 << 20
			}
			if r.ContentLength <= 0 || (parts[5] == "disk" && r.ContentLength%512 != 0) {
				fail(w, 400, "invalid RAW upload size")
				return
			}
		}
		if transferFile {
			limit = 128 << 30
			if rawBoot {
				limit = 32 << 20
			}
			if r.ContentLength < 0 {
				fail(w, 400, "file content length required")
				return
			}
		}
		if r.ContentLength > limit {
			if rawUpload {
				fail(w, 413, "RAW upload too large")
			} else if rawBoot {
				fail(w, 413, "initrd edit exceeds 32 MiB")
			} else if transferFile {
				fail(w, 413, "file upload exceeds 128 GiB")
			} else {
				fail(w, 413, "QCOW2 upload exceeds 129 GiB")
			}
			return
		}
		_ = http.NewResponseController(w).SetReadDeadline(time.Now().Add(qcow2TransferTimeout))
		body = http.MaxBytesReader(w, r.Body, limit)
	} else if r.Method != "GET" {
		limit := int64(64 << 10)
		if vmEnvironment || (len(parts) == 1 && (parts[0] == "vms" || parts[0] == "container-jobs") && r.Method == "POST") {
			limit = 512 << 10
		}
		if parts[0] == "ingress-certificates" || parts[0] == "ingresses" {
			limit = 256 << 10
		}
		if isoChunk {
			limit = isoChunkLimit
			_ = http.NewResponseController(w).SetReadDeadline(time.Now().Add(2 * time.Minute))
		}
		if len(parts) == 3 && parts[0] == "vms" && parts[2] == "console" {
			limit = 4096
		}
		b, err := io.ReadAll(io.LimitReader(r.Body, limit+1))
		if err != nil || int64(len(b)) > limit {
			fail(w, 413, "request too large")
			return
		}
		if (r.Method == "POST" || r.Method == "PUT") && !isoChunk {
			if len(parts) == 3 && parts[2] == "console" {
				if len(b) == 0 {
					fail(w, 400, "empty console input")
					return
				}
			} else if !json.Valid(b) {
				fail(w, 400, "invalid JSON")
				return
			}
		}
		if r.Method == "POST" && len(parts) == 1 && parts[0] == "vms" {
			var ok bool
			b, ok = a.prepareVMCloudInit(w, r, s.User.ID, b)
			if !ok {
				return
			}
		}
		body = bytes.NewReader(b)
	}
	token, err := a.token()
	if err != nil {
		fail(w, 503, "cluster credential unavailable")
		return
	}
	up := *a.upstream
	up.Path = "/v1/" + strings.Join(parts, "/")
	up.RawQuery = r.URL.RawQuery
	upstreamContext := r.Context()
	if streamDownload || (transferFile && streamUpload) || rawUpload {
		var cancel context.CancelFunc
		upstreamContext, cancel = context.WithCancel(upstreamContext)
		defer cancel()
		go func(ctx context.Context) {
			ticker := time.NewTicker(2 * time.Second)
			defer ticker.Stop()
			for {
				select {
				case <-ctx.Done():
					return
				case <-ticker.C:
					check, done := context.WithTimeout(ctx, 2*time.Second)
					current, err := a.session(r.WithContext(check))
					done()
					if err != nil || current.User.ID != s.User.ID || current.User.Role != s.User.Role {
						cancel()
						return
					}
				}
			}
		}(upstreamContext)
	}
	req, err := http.NewRequestWithContext(upstreamContext, r.Method, up.String(), body)
	if err != nil {
		fail(w, 500, "request error")
		return
	}
	req.Header.Set("Authorization", "Bearer "+token)
	actorHeaders(req.Header, s)
	if (volumeOp == "file" || rawBoot) && r.Method == "PUT" && r.Header.Get("If-Match") != "" {
		req.Header.Set("If-Match", r.Header.Get("If-Match"))
	}
	if r.Method == "GET" && r.Header.Get("X-Remu-Inventory-Cache") == "true" {
		req.Header.Set("X-Remu-Inventory-Cache", "true")
	}
	for _, name := range []string{"X-Remu-Group", "X-Remu-View-Group", "X-Remu-Visibility"} {
		if value := r.Header.Get(name); value != "" {
			if !validName(value) {
				fail(w, 400, "invalid access header")
				return
			}
			req.Header.Set(name, value)
		}
	}
	if r.Method != "GET" {
		req.Header.Set("Content-Type", r.Header.Get("Content-Type"))
	}
	if streamUpload {
		req.ContentLength = r.ContentLength
		if transferFile {
			req.Header.Set("X-Remu-Upload-Length", strconv.FormatInt(r.ContentLength, 10))
		}
		if digest := r.Header.Get("X-Remu-Content-SHA256"); digest != "" {
			if decoded, err := hex.DecodeString(digest); err != nil || len(decoded) != 32 {
				fail(w, 400, "invalid QCOW2 upload digest")
				return
			}
			req.Header.Set("X-Remu-Content-SHA256", digest)
		}
	}
	if v := r.Header.Get("Idempotency-Key"); v != "" {
		if !validName(v) {
			fail(w, 400, "invalid idempotency key")
			return
		}
		req.Header.Set("Idempotency-Key", v)
	}
	if parts[0] == "vms" && len(parts) == 1 && r.Method == "POST" {
		for _, h := range []string{"X-Remu-Target-Node"} {
			if v := r.Header.Get(h); v != "" {
				if !validName(v) {
					fail(w, 400, "invalid request header")
					return
				}
				req.Header.Set(h, v)
			}
		}
	}
	client := a.client
	if qcow2 || transferFile || rawUpload {
		_ = http.NewResponseController(w).SetWriteDeadline(time.Now().Add(qcow2TransferTimeout))
		transferClient := *client
		transferClient.Timeout = qcow2TransferTimeout
		client = &transferClient
	}
	resp, err := client.Do(req)
	auditPath := up.Path
	if deleteOptions && r.URL.RawQuery != "" {
		auditPath = up.RequestURI()
	}
	if err != nil {
		if r.Method != "GET" || qcow2 {
			a.audit(&s.User, r.Method, auditPath, "upstream unavailable")
		}
		var tooLarge *http.MaxBytesError
		if streamUpload && errors.As(err, &tooLarge) {
			if transferFile {
				fail(w, 413, "file upload exceeds 128 GiB")
			} else {
				fail(w, 413, "QCOW2 upload exceeds 129 GiB")
			}
			return
		}
		fail(w, 503, "cluster API unavailable")
		return
	}
	defer resp.Body.Close()
	if v := resp.Header.Get("X-Remu-Console-Offset"); v != "" {
		w.Header().Set("X-Remu-Console-Offset", v)
	}
	if v := resp.Header.Get("Content-Type"); v != "" {
		w.Header().Set("Content-Type", v)
	}
	if (r.Method != "GET" || streamDownload) && (!isoChunk || parts[4] == "0" || resp.StatusCode >= 400) {
		result := "ok"
		if resp.StatusCode >= 400 {
			result = "HTTP " + strconv.Itoa(resp.StatusCode)
		}
		a.audit(&s.User, r.Method, auditPath, result)
	}
	if streamDownload && resp.StatusCode == http.StatusOK {
		for _, header := range []string{"Content-Disposition", "Content-Length", "Cache-Control", "ETag"} {
			if value := resp.Header.Get(header); value != "" {
				w.Header().Set(header, value)
			}
		}
		w.WriteHeader(resp.StatusCode)
		_, _ = io.Copy(w, resp.Body)
		return
	}
	limit := int64(2 << 20)
	if volumeOp == "files" || (transfer && len(parts) == 4 && parts[3] == "files") {
		limit = 16 << 20
	}
	if len(parts) == 3 && parts[0] == "vms" && parts[2] == "screen" {
		limit = 40 << 20
		w.Header().Set("Cache-Control", "no-store")
	}
	w.WriteHeader(resp.StatusCode)
	_, _ = io.Copy(w, io.LimitReader(resp.Body, limit))
}

var versionedWebAsset = regexp.MustCompile(`-[A-Za-z0-9_-]{8,}\.[A-Za-z0-9]+$`)

func (a *App) web(w http.ResponseWriter, r *http.Request) {
	if r.Method != "GET" && r.Method != "HEAD" {
		fail(w, 405, "method not allowed")
		return
	}
	if strings.HasPrefix(r.URL.Path, "/api/") {
		fail(w, 404, "not found")
		return
	}
	path := filepath.Join(a.cfg.WebDir, filepath.FromSlash(strings.TrimPrefix(r.URL.Path, "/")))
	rel, err := filepath.Rel(a.cfg.WebDir, path)
	if err != nil || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
		fail(w, 404, "not found")
		return
	}
	// HTML and other unversioned resources must be fetched after every deployment.
	w.Header().Set("Cache-Control", "no-store")
	if strings.HasPrefix(rel, "assets"+string(filepath.Separator)) {
		info, err := os.Stat(path)
		if err != nil || info.IsDir() {
			http.NotFound(w, r)
			return
		}
		if versionedWebAsset.MatchString(filepath.Base(path)) {
			w.Header().Set("Cache-Control", "public, max-age=31536000, immutable")
		}
		http.ServeFile(w, r, path)
		return
	}
	if rel != "index.html" {
		if info, err := os.Stat(path); err == nil && !info.IsDir() {
			http.ServeFile(w, r, path)
			return
		}
	}
	index, err := os.Open(filepath.Join(a.cfg.WebDir, "index.html"))
	if err != nil {
		http.NotFound(w, r)
		return
	}
	defer index.Close()
	// Avoid an old HTML Last-Modified validator returning 304 after a deployment.
	http.ServeContent(w, r, "index.html", time.Time{}, index)
}
