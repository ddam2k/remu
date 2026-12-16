package main

import (
	"bytes"
	"encoding/json"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/GehirnInc/crypt/sha512_crypt"
)

func TestVMCloudInitResolvesOwnedKeyAndHashesPassword(t *testing.T) {
	a, _ := testApp(t)
	var adminID, viewerID int64
	if err := a.db.QueryRow("SELECT id FROM users WHERE username='admin'").Scan(&adminID); err != nil {
		t.Fatal(err)
	}
	if err := a.db.QueryRow("SELECT id FROM users WHERE username='viewer'").Scan(&viewerID); err != nil {
		t.Fatal(err)
	}
	admin, csrf := loginTest(t, a, "admin", "admin-password-123")
	sshKeyRequest(t, a, "POST", "/api/ssh-keys/generate", admin, csrf, map[string]string{"name": "Rocky"}, 201)
	var keyID int64
	var public string
	if err := a.db.QueryRow("SELECT id, public_key FROM ssh_keys WHERE user_id=$1", adminID).Scan(&keyID, &public); err != nil {
		t.Fatal(err)
	}
	const password = "fixture:guest!.password"
	settings := map[string]any{"password": password, "ssh_key_id": keyID, "ssh_password_auth": true}
	prepare := func(userID int64, requestID string, expected int) []byte {
		t.Helper()
		body, err := json.Marshal(map[string]any{
			"name": "rocky", "boot": map[string]string{"disk": "/volumes/rocky.raw"}, "cloud_init": settings,
		})
		if err != nil {
			t.Fatal(err)
		}
		r := httptest.NewRequest("POST", "/api/remu/vms", nil)
		r.Header.Set("Idempotency-Key", requestID)
		w := httptest.NewRecorder()
		prepared, ok := a.prepareVMCloudInit(w, r, userID, body)
		if w.Code != expected || ok != (expected == 200) {
			t.Fatalf("expected %d, got %d", expected, w.Code)
		}
		return prepared
	}
	prepare(viewerID, "vm-request", 404)
	first := prepare(adminID, "vm-request", 200)
	if !bytes.Equal(first, prepare(adminID, "vm-request", 200)) ||
		bytes.Equal(first, prepare(adminID, "new-request", 200)) {
		t.Fatal("expected stable hashing on retry and a new salt for new requests")
	}
	if bytes.Contains(first, []byte(password)) || bytes.Contains(first, []byte("ssh_key_id")) {
		t.Fatal("browser credentials were forwarded without transformation")
	}
	var transformed struct {
		Boot struct {
			Disk      string `json:"disk"`
			CloudInit struct {
				PasswordHash    string `json:"password_hash"`
				SSHPublicKey    string `json:"ssh_public_key"`
				SSHPasswordAuth bool   `json:"ssh_password_auth"`
			} `json:"cloud_init"`
		} `json:"boot"`
	}
	if err := json.Unmarshal(first, &transformed); err != nil {
		t.Fatal(err)
	}
	config := transformed.Boot.CloudInit
	if transformed.Boot.Disk != "/volumes/rocky.raw" || config.SSHPublicKey != public || !config.SSHPasswordAuth {
		t.Fatal("VM boot data or registered key was not forwarded correctly")
	}
	if !strings.HasPrefix(config.PasswordHash, "$6$rounds=100000$") ||
		sha512_crypt.New().Verify(config.PasswordHash, []byte(password)) != nil {
		t.Fatal("forwarded password hash does not match supplied password")
	}
	settings = map[string]any{"ssh_key_id": keyID}
	keyOnly := prepare(adminID, "key-only", 200)
	if bytes.Contains(keyOnly, []byte("password_hash")) || !bytes.Contains(keyOnly, []byte("ssh_public_key")) {
		t.Fatal("key-only configuration did not stay key-only")
	}
	settings = map[string]any{"password": password}
	passwordOnly := prepare(adminID, "password-only", 200)
	if bytes.Contains(passwordOnly, []byte("ssh_public_key")) || !bytes.Contains(passwordOnly, []byte("password_hash")) {
		t.Fatal("password-only configuration did not stay password-only")
	}
}
