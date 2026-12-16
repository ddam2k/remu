package main

import (
	"bytes"
	"crypto/ed25519"
	"encoding/json"
	"encoding/pem"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"

	"golang.org/x/crypto/ssh"
)

func sshKeyRequest(t *testing.T, a *App, method, path string, cookie *http.Cookie, csrf string, data any, status int) *httptest.ResponseRecorder {
	t.Helper()
	body, err := json.Marshal(data)
	if err != nil {
		t.Fatal(err)
	}
	r := httptest.NewRequest(method, path, bytes.NewReader(body))
	r.Header.Set("Content-Type", "application/json")
	r.Header.Set("X-CSRF-Token", csrf)
	if cookie != nil {
		r.AddCookie(cookie)
	}
	w := httptest.NewRecorder()
	a.api(w, r)
	if w.Code != status {
		t.Fatalf("%s %s: got %d want %d", method, path, w.Code, status)
	}
	return w
}

func TestSSHKeysAreOwnedAndValidated(t *testing.T) {
	a, calls := testApp(t)
	if err := createUser(a.db, "operator", "Operator", "operator", "operator-password-123"); err != nil {
		t.Fatal(err)
	}
	admin, adminCSRF := loginTest(t, a, "admin", "admin-password-123")
	operator, operatorCSRF := loginTest(t, a, "operator", "operator-password-123")
	viewer, viewerCSRF := loginTest(t, a, "viewer", "viewer-password-123")
	call := func(method, path string, cookie *http.Cookie, csrf string, data any, status int) *httptest.ResponseRecorder {
		t.Helper()
		return sshKeyRequest(t, a, method, path, cookie, csrf, data, status)
	}
	public, private, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	key, err := ssh.NewPublicKey(public)
	if err != nil {
		t.Fatal(err)
	}
	privateBlock, err := ssh.MarshalPrivateKey(private, "")
	if err != nil {
		t.Fatal(err)
	}
	line := strings.TrimSpace(string(ssh.MarshalAuthorizedKey(key)))
	const collection = "/api/ssh-keys"
	withKey := func(name, key string) map[string]string { return map[string]string{"name": name, "public_key": key} }
	call("GET", collection, nil, "", nil, 401)
	call("POST", collection, viewer, viewerCSRF, withKey("laptop", line), 403)
	call("POST", collection, admin, "", withKey("laptop", line), 403)
	for _, invalid := range []string{
		string(pem.EncodeToMemory(privateBlock)),
		line + "\n" + line,
		"restrict " + line,
		strings.Replace(line, "ssh-ed25519", "ssh-rsa", 1),
	} {
		call("POST", collection, admin, adminCSRF, withKey("laptop", invalid), 400)
	}

	response := call("POST", collection, admin, adminCSRF, withKey("laptop", line+" contact\n"), 201)
	var added sshKey
	if err := json.Unmarshal(response.Body.Bytes(), &added); err != nil {
		t.Fatal(err)
	}
	if added.ID == 0 || added.KeyType != ssh.KeyAlgoED25519 || added.PublicKey != line+" contact" || added.Fingerprint != ssh.FingerprintSHA256(key) {
		t.Fatalf("unexpected registered key: %+v", added)
	}
	path := collection + "/" + strconv.FormatInt(added.ID, 10)
	call("POST", collection, admin, adminCSRF, withKey("other", line+" another comment"), 409)
	secondPublic, _, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	secondKey, err := ssh.NewPublicKey(secondPublic)
	if err != nil {
		t.Fatal(err)
	}
	secondLine := string(ssh.MarshalAuthorizedKey(secondKey))
	call("POST", collection, admin, adminCSRF, withKey("laptop", secondLine), 409)
	second := call("POST", collection, admin, adminCSRF, withKey("office", secondLine), 201)
	var office sshKey
	if err := json.Unmarshal(second.Body.Bytes(), &office); err != nil {
		t.Fatal(err)
	}
	call("PATCH", path, admin, adminCSRF, map[string]string{"name": office.Name}, 409)
	if list := call("GET", collection, operator, "", nil, 200); strings.TrimSpace(list.Body.String()) != "[]" {
		t.Fatalf("operator saw keys belonging to admin: %s", list.Body)
	}
	call("POST", collection, operator, operatorCSRF, withKey("laptop", line), 201)
	call("PATCH", path, operator, operatorCSRF, map[string]string{"name": "changed"}, 404)
	call("DELETE", path, operator, operatorCSRF, nil, 404)
	call("DELETE", path, viewer, viewerCSRF, nil, 403)
	call("PATCH", path, admin, adminCSRF, map[string]string{"name": "personal"}, 204)
	list := call("GET", collection, admin, "", nil, 200)
	var registered []sshKey
	if err := json.Unmarshal(list.Body.Bytes(), &registered); err != nil {
		t.Fatal(err)
	}
	if len(registered) != 2 || registered[1].Name != "personal" || registered[1].Fingerprint != added.Fingerprint {
		t.Fatalf("unexpected list after rename: %+v", registered)
	}
	call("DELETE", path, admin, adminCSRF, nil, 204)
	call("DELETE", path, admin, adminCSRF, nil, 404)
	var count int
	if err := a.db.QueryRow("SELECT COUNT(*) FROM audit WHERE action IN ('create_ssh_key','rename_ssh_key','delete_ssh_key')").Scan(&count); err != nil {
		t.Fatal(err)
	}
	if count != 5 || *calls != 0 {
		t.Fatalf("unexpected audit mutations or calls to remud: %d, %d", count, *calls)
	}
}

func TestGenerateSSHKeyDownloadsMatchingPrivateKey(t *testing.T) {
	a, _ := testApp(t)
	admin, csrf := loginTest(t, a, "admin", "admin-password-123")
	viewer, viewerCSRF := loginTest(t, a, "viewer", "viewer-password-123")
	const collection = "/api/ssh-keys"
	const generate = collection + "/generate"
	body := map[string]string{"name": "Rocky VM"}
	sshKeyRequest(t, a, "POST", generate, nil, "", body, 401)
	sshKeyRequest(t, a, "POST", generate, viewer, viewerCSRF, body, 403)
	sshKeyRequest(t, a, "POST", generate, admin, "", body, 403)
	sshKeyRequest(t, a, "GET", generate, admin, "", nil, 405)

	response := sshKeyRequest(t, a, "POST", generate, admin, csrf, body, 201)
	if response.Header().Get("Content-Type") != "application/octet-stream" ||
		response.Header().Get("Content-Disposition") != `attachment; filename="id_ed25519"` ||
		response.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("unexpected private key download headers: %v", response.Header())
	}
	signer, err := ssh.ParsePrivateKey(response.Body.Bytes())
	if err != nil {
		t.Fatal("download was not an OpenSSH private key:", err)
	}
	duplicate := sshKeyRequest(t, a, "POST", generate, admin, csrf, body, 409)
	if duplicate.Header().Get("Content-Disposition") != "" || strings.Contains(duplicate.Body.String(), "PRIVATE KEY") {
		t.Fatal("duplicate generation returned a private key")
	}

	list := sshKeyRequest(t, a, "GET", collection, admin, "", nil, 200)
	if strings.Contains(list.Body.String(), "PRIVATE KEY") {
		t.Fatal("listing returned a private key")
	}
	var keys []sshKey
	if err := json.Unmarshal(list.Body.Bytes(), &keys); err != nil {
		t.Fatal(err)
	}
	if len(keys) != 1 || keys[0].Name != body["name"] || keys[0].KeyType != ssh.KeyAlgoED25519 ||
		keys[0].Fingerprint != ssh.FingerprintSHA256(signer.PublicKey()) {
		t.Fatal("registered public key does not match the download")
	}
	registered, _, _, _, err := ssh.ParseAuthorizedKey([]byte(keys[0].PublicKey))
	if err != nil || !bytes.Equal(registered.Marshal(), signer.PublicKey().Marshal()) {
		t.Fatal("could not read the matching registered public key")
	}
	var count int
	if err := a.db.QueryRow("SELECT COUNT(*) FROM audit WHERE action='generate_ssh_key' AND resource=$1", strconv.FormatInt(keys[0].ID, 10)).Scan(&count); err != nil || count != 1 {
		t.Fatalf("expected exactly one audit record for the generated key, got %d: %v", count, err)
	}
}
