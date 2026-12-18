package main

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"
)

func actorHeaders(headers http.Header, s *Session) {
	headers.Set("X-Remu-Actor", s.User.Principal)
	headers.Set("X-Remu-Role", s.User.Role)
}

func (a *App) tokenSession(r *http.Request, secret string) (*Session, error) {
	if len(secret) != 43 {
		return nil, errors.New("invalid API token")
	}
	var s Session
	var active int
	s.Hash = hashToken(secret)
	err := a.db.QueryRowContext(r.Context(), `SELECT u.id,i.principal,u.username,u.display_name,u.role,u.active,u.created_at,COALESCE(u.last_login,''),t.expires_at FROM api_tokens t JOIN users u ON u.id=t.user_id JOIN user_identity i ON i.user_id=u.id WHERE t.token_hash=$1`, s.Hash).Scan(&s.User.ID, &s.User.Principal, &s.User.Username, &s.User.DisplayName, &s.User.Role, &active, &s.User.CreatedAt, &s.User.LastLogin, &s.ExpiresAt)
	if err != nil || active != 1 || s.ExpiresAt <= time.Now().Unix() {
		return nil, errors.New("API token expired")
	}
	s.User.Active = true
	s.APIToken = true
	return &s, nil
}

func (a *App) apiTokens(w http.ResponseWriter, r *http.Request, s *Session) {
	if s.APIToken {
		fail(w, 403, "browser session required")
		return
	}
	if r.URL.Path == "/api/auth/tokens" {
		switch r.Method {
		case "GET":
			rows, err := a.db.QueryContext(r.Context(), `SELECT id,name,expires_at,created_at FROM api_tokens WHERE user_id=$1 ORDER BY created_at DESC`, s.User.ID)
			if err != nil {
				fail(w, 500, "database error")
				return
			}
			defer rows.Close()
			result := []map[string]any{}
			for rows.Next() {
				var id, name, created string
				var expires int64
				if err := rows.Scan(&id, &name, &expires, &created); err != nil {
					fail(w, 500, "database error")
					return
				}
				result = append(result, map[string]any{"id": id, "name": name, "expires_at": expires, "created_at": created})
			}
			if rows.Err() != nil {
				fail(w, 500, "database error")
				return
			}
			writeJSON(w, 200, result)
		case "POST":
			var body struct {
				Name string `json:"name"`
				Days int    `json:"days"`
			}
			if readJSON(r, &body) != nil || strings.TrimSpace(body.Name) == "" || len(body.Name) > 100 || body.Days < 1 || body.Days > 365 {
				fail(w, 400, "invalid token name or expiration")
				return
			}
			id, err := randomToken()
			if err != nil {
				fail(w, 500, "token generation failed")
				return
			}
			secret, err := randomToken()
			if err != nil {
				fail(w, 500, "token generation failed")
				return
			}
			now := time.Now().UTC()
			expires := now.Add(time.Duration(body.Days) * 24 * time.Hour).Unix()
			if _, err := a.db.ExecContext(r.Context(), `INSERT INTO api_tokens(id,user_id,token_hash,name,expires_at,created_at) VALUES($1,$2,$3,$4,$5,$6)`, id, s.User.ID, hashToken(secret), body.Name, expires, now.Format(time.RFC3339)); err != nil {
				fail(w, 500, "database error")
				return
			}
			a.audit(&s.User, "create_api_token", id, "ok")
			writeJSON(w, 201, map[string]any{"id": id, "token": secret, "expires_at": expires})
		default:
			fail(w, 404, "unknown token operation")
		}
		return
	}
	id := strings.TrimPrefix(r.URL.Path, "/api/auth/tokens/")
	if r.Method != "DELETE" || !validName(id) {
		fail(w, 404, "unknown token operation")
		return
	}
	if _, err := a.db.ExecContext(r.Context(), `DELETE FROM api_tokens WHERE id=$1 AND user_id=$2`, id, s.User.ID); err != nil {
		fail(w, 500, "database error")
		return
	}
	a.audit(&s.User, "revoke_api_token", id, "ok")
	w.WriteHeader(204)
}

func accessPathAllowed(method string, parts []string) bool {
	if len(parts) == 0 {
		return false
	}
	if parts[0] == "operations" {
		return (len(parts) == 1 && method == "GET") || (len(parts) == 2 && parts[1] == "retry" && method == "POST")
	}
	if parts[0] == "groups" {
		if len(parts) == 1 {
			return method == "GET" || method == "POST"
		}
		if !validName(parts[1]) {
			return false
		}
		if len(parts) == 2 {
			return method == "GET" || method == "PATCH" || method == "DELETE"
		}
		if len(parts) == 3 {
			switch parts[2] {
			case "members", "resources", "deletion-blockers":
				return method == "GET"
			case "nodes", "quota", "network-policy":
				return method == "GET" || method == "PUT"
			}
		}
		return len(parts) == 4 && parts[2] == "members" && validName(parts[3]) && (method == "PUT" || method == "DELETE")
	}
	if parts[0] == "resources" {
		if len(parts) == 2 && parts[1] == "artifacts" {
			return method == "GET" || method == "POST"
		}
		if len(parts) == 3 && parts[1] == "artifacts" && validName(parts[2]) {
			return method == "GET" || method == "DELETE"
		}
		if len(parts) == 2 && parts[1] == "transfer" {
			return method == "POST"
		}
		if len(parts) < 4 || len(parts) > 5 || !validName(parts[1]) {
			return false
		}
		for _, segment := range strings.Split(parts[2], ":") {
			if !validName(segment) {
				return false
			}
		}
		if parts[3] == "visibility" {
			return len(parts) == 4 && method == "PATCH"
		}
		if parts[3] == "adopt" {
			return len(parts) == 4 && method == "POST"
		}
		if parts[3] != "shares" {
			return false
		}
		if len(parts) == 4 {
			return method == "GET"
		}
		if parts[4] == "targets" {
			return method == "GET"
		}
		return validName(parts[4]) && (method == "PUT" || method == "DELETE")
	}
	return len(parts) == 2 && parts[0] == "catalog" && parts[1] == "resources" && method == "GET"
}

func (a *App) accessProxy(w http.ResponseWriter, r *http.Request, s *Session) {
	parts := strings.Split(strings.TrimPrefix(r.URL.Path, "/api/"), "/")
	if len(parts) == 3 && parts[0] == "groups" && parts[2] == "eligible-users" && validName(parts[1]) && r.Method == "GET" {
		a.eligibleGroupUsers(w, r, s, parts[1])
		return
	}
	if !accessPathAllowed(r.Method, parts) || r.URL.RawQuery != "" {
		fail(w, 404, "unsupported group operation")
		return
	}
	if len(parts) == 4 && parts[0] == "groups" && parts[2] == "members" && r.Method == "PUT" {
		var exists bool
		if err := a.db.QueryRowContext(r.Context(), `SELECT EXISTS(SELECT 1 FROM user_identity i JOIN users u ON u.id=i.user_id WHERE i.principal=$1 AND u.active=1)`, parts[3]).Scan(&exists); err != nil {
			fail(w, 500, "database error")
			return
		}
		if !exists {
			fail(w, 404, "user not found")
			return
		}
	}
	body, err := io.ReadAll(io.LimitReader(r.Body, 64<<10+1))
	if err != nil || len(body) > 64<<10 {
		fail(w, 413, "request too large")
		return
	}
	if (r.Method == "POST" || r.Method == "PUT" || r.Method == "PATCH") && !json.Valid(body) {
		fail(w, 400, "invalid JSON")
		return
	}
	if r.Method == "POST" && parts[0] == "resources" {
		var principal string
		if len(parts) == 2 && parts[1] == "transfer" {
			var payload struct {
				Owner     string `json:"target_owner_id"`
				Resources []struct {
					Kind string `json:"kind"`
					ID   string `json:"id"`
				} `json:"resource_ids"`
			}
			if json.Unmarshal(body, &payload) == nil {
				principal = payload.Owner
				defaultOnly := len(payload.Resources) > 0
				for _, resource := range payload.Resources {
					defaultOnly = defaultOnly && resource.Kind == "network" && resource.ID == "default"
				}
				if defaultOnly {
					principal = ""
				}
			}
		} else if (len(parts) == 2 && parts[1] == "artifacts") || (len(parts) == 4 && parts[3] == "adopt") {
			var payload struct {
				Owner string `json:"owner_id"`
			}
			if json.Unmarshal(body, &payload) == nil {
				principal = payload.Owner
			}
		}
		if principal != "" {
			var active bool
			if err := a.db.QueryRowContext(r.Context(), `SELECT EXISTS(SELECT 1 FROM user_identity i JOIN users u ON u.id=i.user_id WHERE i.principal=$1 AND u.active=1)`, principal).Scan(&active); err != nil {
				fail(w, 500, "database error")
				return
			}
			if !active {
				fail(w, 400, "target owner must be an active user")
				return
			}
		}
	}
	response, err := a.accessRequest(r.Context(), s, r.Method, "/v1/"+strings.Join(parts, "/"), strings.NewReader(string(body)), r.Header)
	if err != nil {
		fail(w, 503, "cluster API unavailable")
		return
	}
	defer response.Body.Close()
	if r.Method != "GET" {
		a.audit(&s.User, r.Method, r.URL.Path, strconv.Itoa(response.StatusCode))
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(response.StatusCode)
	_, _ = io.Copy(w, io.LimitReader(response.Body, 4<<20))
}

func (a *App) eligibleGroupUsers(w http.ResponseWriter, r *http.Request, s *Session, group string) {
	username := strings.TrimSpace(r.URL.Query().Get("username"))
	if !validUsername(username) {
		fail(w, 400, "invalid username")
		return
	}
	resp, err := a.accessRequest(r.Context(), s, "GET", "/v1/groups/"+group+"/members", nil)
	if err != nil {
		fail(w, 503, "cluster API unavailable")
		return
	}
	resp.Body.Close()
	if resp.StatusCode != 200 {
		fail(w, resp.StatusCode, "group administrator required")
		return
	}
	rows, err := a.db.QueryContext(r.Context(), `SELECT u.username,u.display_name,i.principal FROM users u JOIN user_identity i ON i.user_id=u.id WHERE u.username=$1 AND u.active=1`, username)
	if err != nil {
		fail(w, 500, "database error")
		return
	}
	defer rows.Close()
	result := []map[string]string{}
	for rows.Next() {
		var u, n, p string
		if rows.Scan(&u, &n, &p) != nil {
			fail(w, 500, "database error")
			return
		}
		result = append(result, map[string]string{"username": u, "display_name": n, "principal": p})
	}
	if rows.Err() != nil {
		fail(w, 500, "database error")
		return
	}
	writeJSON(w, 200, result)
}

type sessionGroupAccess struct {
	Enabled bool             `json:"enabled"`
	Groups  []map[string]any `json:"groups"`
}

func (a *App) sessionGroups(ctx context.Context, s *Session) *sessionGroupAccess {
	ctx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	response, err := a.accessRequest(ctx, s, http.MethodGet, "/v1/groups", nil)
	if err != nil {
		return nil
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK {
		return nil
	}
	var groups sessionGroupAccess
	if json.NewDecoder(io.LimitReader(response.Body, 1<<20)).Decode(&groups) != nil {
		return nil
	}
	return &groups
}

func (a *App) accessRequest(ctx context.Context, s *Session, method, path string, body io.Reader, headers ...http.Header) (*http.Response, error) {
	token, err := a.token()
	if err != nil {
		return nil, err
	}
	up := *a.upstream
	up.Path = path
	req, err := http.NewRequestWithContext(ctx, method, up.String(), body)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Content-Type", "application/json")
	actorHeaders(req.Header, s)
	if len(headers) > 0 && headers[0].Get("X-Remu-View-Group") != "" {
		req.Header.Set("X-Remu-View-Group", headers[0].Get("X-Remu-View-Group"))
	}
	if len(headers) > 0 && validName(headers[0].Get("Idempotency-Key")) {
		req.Header.Set("Idempotency-Key", headers[0].Get("Idempotency-Key"))
	}
	return a.client.Do(req)
}
