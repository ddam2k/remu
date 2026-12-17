package main

import (
	"bytes"
	"net/http"
	"net/http/httptest"
	"net/url"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

func TestConsoleWebSocketRelaysBinaryAndEnforcesReadOnly(t *testing.T) {
	a, _ := testApp(t)
	input := make(chan []byte, 2)
	packet := append([]byte("0123456789abcdef0123456789abcdef"), make([]byte, 8)...)
	packet = append(packet, 0xe2, 0x82)
	resume := "offset=12&stream=0123456789abcdef0123456789abcdef"
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/vms/"+testVM+"/console/ws" ||
			(r.URL.RawQuery != resume && r.URL.RawQuery != resume+"&port=1") ||
			r.Header.Get("Authorization") != "Bearer test-token" {
			w.WriteHeader(http.StatusForbidden)
			return
		}
		conn, err := (&websocket.Upgrader{}).Upgrade(w, r, nil)
		if err != nil {
			return
		}
		defer conn.Close()
		if conn.WriteMessage(websocket.BinaryMessage, packet) != nil {
			return
		}
		kind, raw, err := conn.ReadMessage()
		if err == nil && kind == websocket.BinaryMessage {
			input <- raw
			closeVMWebSocket(conn, websocket.CloseNormalClosure, "VM stopped")
		}
	}))
	defer upstream.Close()
	a.upstream, _ = url.Parse(upstream.URL)
	server := httptest.NewServer(http.HandlerFunc(a.api))
	defer server.Close()
	endpoint := "ws" + server.URL[4:] + "/api/remu/vms/" + testVM + "/console/ws?" + resume
	dial := func(user, password, query string) *websocket.Conn {
		t.Helper()
		cookie, _ := loginTest(t, a, user, password)
		conn, _, err := websocket.DefaultDialer.Dial(endpoint+query, http.Header{
			"Origin": []string{server.URL}, "Cookie": []string{cookie.String()},
		})
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { conn.Close() })
		conn.SetReadDeadline(time.Now().Add(3 * time.Second))
		kind, got, err := conn.ReadMessage()
		if err != nil || kind != websocket.BinaryMessage || !bytes.Equal(got, packet) {
			t.Fatalf("serial output: type %d, bytes %v, error %v", kind, got, err)
		}
		return conn
	}

	admin := dial("admin", "admin-password-123", "")
	key := []byte{0x1b, '[', 'A', '\r'}
	if err := admin.WriteMessage(websocket.BinaryMessage, key); err != nil {
		t.Fatal(err)
	}
	select {
	case got := <-input:
		if !bytes.Equal(got, key) {
			t.Fatalf("serial input changed: %v", got)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("serial input did not reach the node")
	}
	if _, _, err := admin.ReadMessage(); !websocket.IsCloseError(err, websocket.CloseNormalClosure) {
		t.Fatalf("normal VM stop was not relayed: %v", err)
	}

	viewer := dial("viewer", "viewer-password-123", "")
	if err := viewer.WriteMessage(websocket.BinaryMessage, key); err != nil {
		t.Fatal(err)
	}
	if _, _, err := viewer.ReadMessage(); !websocket.IsCloseError(err, websocket.ClosePolicyViolation) {
		t.Fatalf("viewer input was not rejected: %v", err)
	}
	select {
	case <-input:
		t.Fatal("viewer input reached the node")
	default:
	}
	logs := dial("admin", "admin-password-123", "&port=1")
	if err := logs.WriteMessage(websocket.BinaryMessage, key); err != nil {
		t.Fatal(err)
	}
	if _, _, err := logs.ReadMessage(); !websocket.IsCloseError(err, websocket.ClosePolicyViolation) {
		t.Fatalf("serial log input was not rejected: %v", err)
	}
	select {
	case <-input:
		t.Fatal("serial log input reached the node")
	default:
	}
}
