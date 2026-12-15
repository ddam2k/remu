package main

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"net/url"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

const testVM = "vm-0123456789abcdef0123456789abcdef"

func TestScreenWebSocketRelaysVideoAndInput(t *testing.T) {
	a, _ := testApp(t)
	inputs := make(chan graphicEvent, 4)
	var httpRequests, wsRequests atomic.Int32
	var wheelAvailable atomic.Bool
	wheelAvailable.Store(true)
	packet := []byte{'R', 'S', 'D', '1', 0, 1, 0, 1, 0, 42}
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/vms/"+testVM+"/screen/ws" || r.Header.Get("Authorization") != "Bearer test-token" {
			w.WriteHeader(http.StatusForbidden)
			return
		}
		if !websocket.IsWebSocketUpgrade(r) {
			httpRequests.Add(1)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		wsRequests.Add(1)
		headers := http.Header{}
		if wheelAvailable.Load() {
			headers.Set(screenWheelHeader, "1")
		}
		conn, err := (&websocket.Upgrader{CheckOrigin: func(*http.Request) bool { return true }}).Upgrade(w, r, headers)
		if err != nil {
			return
		}
		defer conn.Close()
		if conn.WriteMessage(websocket.BinaryMessage, packet) != nil {
			return
		}
		for {
			kind, raw, err := conn.ReadMessage()
			if err != nil {
				return
			}
			if kind != websocket.TextMessage {
				return
			}
			var event graphicEvent
			if json.Unmarshal(raw, &event) != nil {
				return
			}
			inputs <- event
		}
	}))
	defer upstream.Close()
	a.upstream, _ = url.Parse(upstream.URL)
	server := httptest.NewServer(http.HandlerFunc(a.api))
	defer server.Close()
	endpoint := "ws" + server.URL[4:] + "/api/remu/vms/" + testVM + "/screen/ws"
	cookie, csrf := loginTest(t, a, "admin", "admin-password-123")
	dial := func(origin string, auth bool) (*websocket.Conn, *http.Response, error) {
		header := http.Header{"Origin": []string{origin}}
		if auth {
			header.Set("Cookie", cookie.String())
		}
		return websocket.DefaultDialer.Dial(endpoint, header)
	}
	if conn, resp, err := dial(server.URL, false); err == nil || resp == nil || resp.StatusCode != http.StatusUnauthorized {
		if conn != nil {
			conn.Close()
		}
		t.Fatal("unauthenticated connection accepted")
	}
	if conn, resp, err := dial("https://evil.example", true); err == nil || resp == nil || resp.StatusCode != http.StatusForbidden {
		if conn != nil {
			conn.Close()
		}
		t.Fatal("cross-origin connection accepted")
	}
	conn, _, err := dial(server.URL, true)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	conn.SetReadDeadline(time.Now().Add(2 * time.Second))
	kind, got, err := conn.ReadMessage()
	if err != nil || kind != websocket.BinaryMessage || string(got) != string(packet) {
		t.Fatalf("video relay: %v %v", kind, err)
	}
	// Hold the only database connection while the first input is relayed.
	dbConn, err := a.db.Conn(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	defer dbConn.Close()
	if err := conn.WriteMessage(websocket.TextMessage, []byte(`{"type":"key","code":"KeyA","down":true}`)); err != nil {
		t.Fatal(err)
	}
	select {
	case event := <-inputs:
		if event.Type != "key" || event.Code != "KeyA" || event.Down == nil || !*event.Down {
			t.Fatalf("key: %+v", event)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("key relay waited for the database")
	}
	dbConn.Close()
	if err := conn.WriteMessage(websocket.TextMessage, []byte(`{"type":"mouse","dx":3,"dy":-2,"buttons":1}`)); err != nil {
		t.Fatal(err)
	}
	select {
	case event := <-inputs:
		if event.Type != "mouse" || event.DX == nil || *event.DX != 3 || event.Buttons == nil || *event.Buttons != 1 {
			t.Fatalf("mouse: %+v", event)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("mouse not relayed")
	}
	if err := conn.WriteMessage(websocket.TextMessage, []byte(`{"type":"wheel","steps":-3}`)); err != nil {
		t.Fatal(err)
	}
	select {
	case event := <-inputs:
		if event.Type != "wheel" || event.Steps == nil || *event.Steps != -3 {
			t.Fatalf("wheel: %+v", event)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("wheel not relayed")
	}
	viewerCookie, _ := loginTest(t, a, "viewer", "viewer-password-123")
	viewer, _, err := websocket.DefaultDialer.Dial(endpoint, http.Header{"Origin": []string{server.URL}, "Cookie": []string{viewerCookie.String()}})
	if err != nil {
		t.Fatal(err)
	}
	defer viewer.Close()
	viewer.SetReadDeadline(time.Now().Add(2 * time.Second))
	if _, _, err := viewer.ReadMessage(); err != nil {
		t.Fatal(err)
	}
	if err := viewer.WriteMessage(websocket.TextMessage, []byte(`{"type":"key","code":"KeyB","down":true}`)); err != nil {
		t.Fatal(err)
	}
	if _, _, err := viewer.ReadMessage(); err == nil {
		t.Fatal("viewer input accepted")
	}
	select {
	case <-inputs:
		t.Fatal("viewer input reached node")
	case <-time.After(100 * time.Millisecond):
	}
	wheelAvailable.Store(false)
	legacy, _, err := dial(server.URL, true)
	if err != nil {
		t.Fatal(err)
	}
	defer legacy.Close()
	if err := legacy.WriteMessage(websocket.TextMessage, []byte(`{"type":"wheel","steps":2}`)); err != nil {
		t.Fatal(err)
	}
	if err := legacy.WriteMessage(websocket.TextMessage, []byte(`{"type":"mouse","dx":1,"dy":0,"buttons":0}`)); err != nil {
		t.Fatal(err)
	}
	select {
	case event := <-inputs:
		if event.Type != "mouse" {
			t.Fatalf("legacy backend received unexpected input: %+v", event)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("mouse was not relayed after wheel input to a legacy backend")
	}
	if httpRequests.Load() != 0 || wsRequests.Load() != 3 {
		t.Fatalf("upstream requests HTTP=%d WS=%d", httpRequests.Load(), wsRequests.Load())
	}

	logout := httptest.NewRequest(http.MethodPost, "/api/auth/logout", nil)
	logout.AddCookie(cookie)
	logout.Header.Set("X-CSRF-Token", csrf)
	result := httptest.NewRecorder()
	a.api(result, logout)
	if result.Code != http.StatusNoContent {
		t.Fatalf("logout failed: %d %s", result.Code, result.Body.String())
	}
	conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	if _, _, err := conn.ReadMessage(); !websocket.IsCloseError(err, websocket.ClosePolicyViolation) {
		t.Fatalf("idle WebSocket did not close after session revocation: %v", err)
	}
}
