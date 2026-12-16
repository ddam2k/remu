package main

import (
	"bytes"
	"crypto/rand"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"strings"

	"github.com/GehirnInc/crypt/sha512_crypt"
)

func cloudInitPasswordHash(password string, userID int64, requestID string) (string, error) {
	var salt [12]byte
	if requestID == "" {
		if _, err := rand.Read(salt[:]); err != nil {
			return "", err
		}
	} else {
		// The controller compares VM request bodies on retry. A new request
		// gets a new salt while a retry with the same ID gets the same hash.
		digest := sha256.Sum256([]byte(fmt.Sprintf("remu-cloud-init:%d:%s", userID, requestID)))
		copy(salt[:], digest[:])
	}
	encoded := strings.ReplaceAll(base64.RawStdEncoding.EncodeToString(salt[:]), "+", ".")
	secret := []byte(password)
	defer clear(secret)
	return sha512_crypt.New().Generate(secret, []byte("$6$rounds=100000$"+encoded))
}

func (a *App) prepareVMCloudInit(w http.ResponseWriter, r *http.Request, userID int64, data []byte) ([]byte, bool) {
	var request map[string]json.RawMessage
	if json.Unmarshal(data, &request) != nil {
		return data, true
	}
	settings, enabled := request["cloud_init"]
	if !enabled {
		return data, true
	}
	defer clear(data)
	defer clear(settings)

	var input struct {
		Password        string `json:"password"`
		SSHKeyID        int64  `json:"ssh_key_id"`
		SSHPasswordAuth bool   `json:"ssh_password_auth"`
	}
	decoder := json.NewDecoder(bytes.NewReader(settings))
	decoder.DisallowUnknownFields()
	if decoder.Decode(&input) != nil || input.SSHKeyID < 0 ||
		(input.Password == "" && input.SSHKeyID == 0) {
		fail(w, http.StatusBadRequest, "cloud-init needs a password or a registered SSH key")
		return nil, false
	}
	if len(input.Password) > 128 || strings.ContainsAny(input.Password, "\x00\r\n") ||
		(input.SSHPasswordAuth && input.Password == "") {
		fail(w, http.StatusBadRequest, "invalid cloud-init password settings")
		return nil, false
	}
	var boot map[string]json.RawMessage
	if json.Unmarshal(request["boot"], &boot) != nil || boot == nil {
		fail(w, http.StatusBadRequest, "cloud-init requires disk boot settings")
		return nil, false
	}
	if _, exists := boot["cloud_init"]; exists {
		fail(w, http.StatusBadRequest, "cloud-init settings were provided twice")
		return nil, false
	}
	requestID := r.Header.Get("Idempotency-Key")
	if requestID != "" && !validName(requestID) {
		fail(w, http.StatusBadRequest, "invalid request header")
		return nil, false
	}
	var config struct {
		PasswordHash    string `json:"password_hash,omitempty"`
		SSHPublicKey    string `json:"ssh_public_key,omitempty"`
		SSHPasswordAuth bool   `json:"ssh_password_auth,omitempty"`
	}
	if input.SSHKeyID != 0 {
		err := a.db.QueryRowContext(r.Context(), "SELECT public_key FROM ssh_keys WHERE id=$1 AND user_id=$2",
			input.SSHKeyID, userID).Scan(&config.SSHPublicKey)
		switch {
		case errors.Is(err, sql.ErrNoRows):
			fail(w, http.StatusNotFound, "registered SSH key not found")
			return nil, false
		case err != nil:
			fail(w, http.StatusInternalServerError, "database error")
			return nil, false
		}
	}
	if input.Password != "" {
		hash, err := cloudInitPasswordHash(input.Password, userID, requestID)
		if err != nil {
			fail(w, http.StatusInternalServerError, "could not hash cloud-init password")
			return nil, false
		}
		config.PasswordHash = hash
		config.SSHPasswordAuth = input.SSHPasswordAuth
	}
	boot["cloud_init"], _ = json.Marshal(config)
	request["boot"], _ = json.Marshal(boot)
	delete(request, "cloud_init")
	prepared, err := json.Marshal(request)
	if err != nil {
		fail(w, http.StatusBadRequest, "invalid VM creation request")
		return nil, false
	}
	return prepared, true
}
