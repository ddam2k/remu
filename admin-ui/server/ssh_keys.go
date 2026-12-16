package main

import (
	"crypto/ed25519"
	"database/sql"
	"encoding/base64"
	"encoding/pem"
	"errors"
	"net/http"
	"strconv"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/jackc/pgx/v5/pgconn"
	"golang.org/x/crypto/ssh"
	"modernc.org/sqlite"
	sqlite3 "modernc.org/sqlite/lib"
)

type sshKey struct {
	ID          int64  `json:"id"`
	Name        string `json:"name"`
	PublicKey   string `json:"public_key"`
	KeyType     string `json:"key_type"`
	Fingerprint string `json:"fingerprint"`
	CreatedAt   string `json:"created_at"`
}

func validSSHKeyName(name string) bool {
	return name != "" && utf8.RuneCountInString(name) <= 80 && strings.IndexFunc(name, unicode.IsControl) == -1
}

func parseSSHKey(text string) (sshKey, error) {
	invalid := errors.New("enter one OpenSSH public key from a .pub file")
	line := strings.TrimSpace(text)
	if len(line) > 16<<10 || strings.IndexFunc(line, func(r rune) bool {
		return r != '\t' && unicode.IsControl(r)
	}) != -1 {
		return sshKey{}, invalid
	}
	fields := strings.Fields(line)
	if len(fields) < 2 {
		return sshKey{}, invalid
	}
	wire, err := base64.StdEncoding.DecodeString(fields[1])
	if err != nil {
		return sshKey{}, invalid
	}
	key, err := ssh.ParsePublicKey(wire)
	if err != nil || key.Type() != fields[0] {
		return sshKey{}, invalid
	}
	if _, ok := key.(*ssh.Certificate); ok {
		return sshKey{}, invalid
	}
	publicKey := strings.TrimSpace(string(ssh.MarshalAuthorizedKey(key)))
	if len(fields) > 2 {
		publicKey += " " + strings.Join(fields[2:], " ")
	}
	return sshKey{PublicKey: publicKey, KeyType: key.Type(), Fingerprint: ssh.FingerprintSHA256(key)}, nil
}

func duplicateSSHKey(err error) bool {
	var pg *pgconn.PgError
	var local *sqlite.Error
	return errors.As(err, &pg) && pg.Code == "23505" ||
		errors.As(err, &local) && local.Code() == sqlite3.SQLITE_CONSTRAINT_UNIQUE
}

func (a *App) sshKeys(w http.ResponseWriter, r *http.Request, s *Session) {
	const collection = "/api/ssh-keys"
	if r.Method != http.MethodGet && s.User.Role == "viewer" {
		fail(w, http.StatusForbidden, "operator or admin required")
		return
	}
	if r.URL.Path == collection {
		switch r.Method {
		case http.MethodGet:
			a.listSSHKeys(w, r, s.User.ID)
		case http.MethodPost:
			a.createSSHKey(w, r, &s.User)
		default:
			w.Header().Set("Allow", "GET, POST")
			fail(w, http.StatusMethodNotAllowed, "method not allowed")
		}
		return
	}
	if r.URL.Path == collection+"/generate" {
		if r.Method != http.MethodPost {
			w.Header().Set("Allow", "POST")
			fail(w, http.StatusMethodNotAllowed, "method not allowed")
			return
		}
		a.generateSSHKey(w, r, &s.User)
		return
	}
	id, err := strconv.ParseInt(strings.TrimPrefix(r.URL.Path, collection+"/"), 10, 64)
	if err != nil || id <= 0 {
		fail(w, http.StatusNotFound, "SSH key not found")
		return
	}
	if r.Method != http.MethodPatch && r.Method != http.MethodDelete {
		w.Header().Set("Allow", "PATCH, DELETE")
		fail(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	a.changeSSHKey(w, r, &s.User, id)
}

func (a *App) listSSHKeys(w http.ResponseWriter, r *http.Request, userID int64) {
	rows, err := a.db.QueryContext(r.Context(), `SELECT id,name,public_key,key_type,fingerprint,created_at
		FROM ssh_keys WHERE user_id=$1 ORDER BY name,id`, userID)
	if err != nil {
		fail(w, http.StatusInternalServerError, "database error")
		return
	}
	defer rows.Close()
	keys := []sshKey{}
	for rows.Next() {
		var key sshKey
		if err := rows.Scan(&key.ID, &key.Name, &key.PublicKey, &key.KeyType, &key.Fingerprint, &key.CreatedAt); err != nil {
			fail(w, http.StatusInternalServerError, "database error")
			return
		}
		keys = append(keys, key)
	}
	if rows.Err() != nil {
		fail(w, http.StatusInternalServerError, "database error")
		return
	}
	writeJSON(w, http.StatusOK, keys)
}

func (a *App) createSSHKey(w http.ResponseWriter, r *http.Request, user *User) {
	var body struct {
		Name      string `json:"name"`
		PublicKey string `json:"public_key"`
	}
	if readJSON(r, &body) != nil {
		fail(w, http.StatusBadRequest, "invalid SSH key request")
		return
	}
	name := strings.TrimSpace(body.Name)
	if !validSSHKeyName(name) {
		fail(w, http.StatusBadRequest, "SSH key name must be 1–80 characters")
		return
	}
	key, err := parseSSHKey(body.PublicKey)
	if err != nil {
		fail(w, http.StatusBadRequest, err.Error())
		return
	}
	key.Name = name
	if a.registerSSHKey(w, r, user, &key, "create_ssh_key") {
		writeJSON(w, http.StatusCreated, key)
	}
}

func (a *App) generateSSHKey(w http.ResponseWriter, r *http.Request, user *User) {
	var body struct {
		Name string `json:"name"`
	}
	if readJSON(r, &body) != nil {
		fail(w, http.StatusBadRequest, "invalid SSH key request")
		return
	}
	name := strings.TrimSpace(body.Name)
	if !validSSHKeyName(name) {
		fail(w, http.StatusBadRequest, "SSH key name must be 1–80 characters")
		return
	}
	public, private, err := ed25519.GenerateKey(nil)
	if err != nil {
		fail(w, http.StatusInternalServerError, "could not generate SSH key")
		return
	}
	defer clear(private)
	key, err := ssh.NewPublicKey(public)
	if err != nil {
		fail(w, http.StatusInternalServerError, "could not encode SSH public key")
		return
	}
	block, err := ssh.MarshalPrivateKey(private, name)
	if err != nil {
		fail(w, http.StatusInternalServerError, "could not encode SSH private key")
		return
	}
	defer clear(block.Bytes)
	download := pem.EncodeToMemory(block)
	defer clear(download)
	entry := sshKey{
		Name:        name,
		PublicKey:   strings.TrimSpace(string(ssh.MarshalAuthorizedKey(key))) + " " + name,
		KeyType:     key.Type(),
		Fingerprint: ssh.FingerprintSHA256(key),
	}
	if !a.registerSSHKey(w, r, user, &entry, "generate_ssh_key") {
		return
	}
	w.Header().Set("Content-Type", "application/octet-stream")
	w.Header().Set("Content-Disposition", `attachment; filename="id_ed25519"`)
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(http.StatusCreated)
	_, _ = w.Write(download)
}

func (a *App) registerSSHKey(w http.ResponseWriter, r *http.Request, user *User, key *sshKey, action string) bool {
	key.CreatedAt = time.Now().UTC().Format(time.RFC3339)
	err := a.db.QueryRowContext(r.Context(), `INSERT INTO ssh_keys(user_id,name,public_key,key_type,fingerprint,created_at)
		VALUES($1,$2,$3,$4,$5,$6) RETURNING id`,
		user.ID, key.Name, key.PublicKey, key.KeyType, key.Fingerprint, key.CreatedAt).Scan(&key.ID)
	switch {
	case duplicateSSHKey(err):
		fail(w, http.StatusConflict, "SSH key or name is already registered")
		return false
	case err != nil:
		fail(w, http.StatusInternalServerError, "database error")
		return false
	default:
		a.audit(user, action, strconv.FormatInt(key.ID, 10), "ok")
		return true
	}
}

func (a *App) changeSSHKey(w http.ResponseWriter, r *http.Request, user *User, id int64) {
	var err error
	var changed int64
	action := "delete_ssh_key"
	if r.Method == http.MethodPatch {
		var body struct {
			Name string `json:"name"`
		}
		if readJSON(r, &body) != nil {
			fail(w, http.StatusBadRequest, "invalid SSH key request")
			return
		}
		name := strings.TrimSpace(body.Name)
		if !validSSHKeyName(name) {
			fail(w, http.StatusBadRequest, "SSH key name must be 1–80 characters")
			return
		}
		action = "rename_ssh_key"
		err = a.db.QueryRowContext(r.Context(), `UPDATE ssh_keys SET name=$1 WHERE id=$2 AND user_id=$3 RETURNING id`,
			name, id, user.ID).Scan(&changed)
	} else {
		err = a.db.QueryRowContext(r.Context(), `DELETE FROM ssh_keys WHERE id=$1 AND user_id=$2 RETURNING id`,
			id, user.ID).Scan(&changed)
	}
	switch {
	case errors.Is(err, sql.ErrNoRows):
		fail(w, http.StatusNotFound, "SSH key not found")
	case duplicateSSHKey(err):
		fail(w, http.StatusConflict, "SSH key name is already registered")
	case err != nil:
		fail(w, http.StatusInternalServerError, "database error")
	default:
		a.audit(user, action, strconv.FormatInt(changed, 10), "ok")
		w.WriteHeader(http.StatusNoContent)
	}
}
