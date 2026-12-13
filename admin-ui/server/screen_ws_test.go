package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"image"
	"image/color"
	"image/draw"
	"image/png"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

func sampleScreen() *image.NRGBA {
	img := image.NewNRGBA(image.Rect(0, 0, 256, 256))
	var value uint32 = 1
	for y := 0; y < 256; y++ {
		for x := 0; x < 256; x++ {
			value = value*1664525 + 1013904223
			img.SetNRGBA(x, y, color.NRGBA{R: byte(value >> 24), G: byte(value >> 16), B: byte(value >> 8), A: 255})
		}
	}
	return img
}

func pngBytes(t *testing.T, img image.Image) []byte {
	t.Helper()
	var out bytes.Buffer
	if err := png.Encode(&out, img); err != nil {
		t.Fatal(err)
	}
	return out.Bytes()
}

func applyScreenPacket(t *testing.T, packet []byte, canvas *image.NRGBA) *image.NRGBA {
	t.Helper()
	if len(packet) < 9 || string(packet[:4]) != "RSD1" {
		t.Fatal("bad screen packet")
	}
	width := int(binary.BigEndian.Uint16(packet[5:7]))
	height := int(binary.BigEndian.Uint16(packet[7:9]))
	if canvas == nil || packet[4] == 0 {
		canvas = image.NewNRGBA(image.Rect(0, 0, width, height))
	}
	if packet[4] == 0 {
		img, err := png.Decode(bytes.NewReader(packet[9:]))
		if err != nil {
			t.Fatal(err)
		}
		draw.Draw(canvas, canvas.Bounds(), img, image.Point{}, draw.Src)
		return canvas
	}
	if packet[4] != 1 || len(packet) < 11 {
		t.Fatal("bad patch packet")
	}
	count := int(binary.BigEndian.Uint16(packet[9:11]))
	at := 11
	for i := 0; i < count; i++ {
		if at+12 > len(packet) {
			t.Fatal("truncated patch")
		}
		x := int(binary.BigEndian.Uint16(packet[at:]))
		y := int(binary.BigEndian.Uint16(packet[at+2:]))
		length := int(binary.BigEndian.Uint32(packet[at+8:]))
		at += 12
		if at+length > len(packet) {
			t.Fatal("truncated PNG")
		}
		img, err := png.Decode(bytes.NewReader(packet[at : at+length]))
		if err != nil {
			t.Fatal(err)
		}
		draw.Draw(canvas, image.Rect(x, y, x+img.Bounds().Dx(), y+img.Bounds().Dy()), img, img.Bounds().Min, draw.Src)
		at += length
	}
	if at != len(packet) {
		t.Fatal("trailing data")
	}
	return canvas
}

func TestScreenUpdatesOnlyChangedTiles(t *testing.T) {
	first := sampleScreen()
	original := pngBytes(t, first)
	packet, previous, err := screenUpdate(original, nil)
	if err != nil || packet[4] != 0 {
		t.Fatalf("first frame: %v", err)
	}
	canvas := applyScreenPacket(t, packet, nil)
	next := image.NewNRGBA(first.Bounds())
	copy(next.Pix, first.Pix)
	next.SetNRGBA(10, 10, color.NRGBA{R: 255, G: 0, B: 0, A: 255})
	encoded := pngBytes(t, next)
	patch, current, err := screenUpdate(encoded, previous)
	if err != nil || len(patch) == 0 || patch[4] != 1 {
		t.Fatalf("changed tile: kind=%d err=%v", patch[4], err)
	}
	if len(patch) >= len(encoded) {
		t.Fatalf("patch %d bytes did not save over full %d", len(patch), len(encoded))
	}
	canvas = applyScreenPacket(t, patch, canvas)
	if !bytes.Equal(canvas.Pix, next.Pix) {
		t.Fatal("patched pixels differ from source")
	}
	unchanged, _, err := screenUpdate(encoded, current)
	if err != nil || len(unchanged) != 0 {
		t.Fatalf("unchanged frame was sent: %v", err)
	}
}

func TestScreenWebSocketAuthAndChangedFrame(t *testing.T) {
	a, _ := testApp(t)
	first := sampleScreen()
	next := image.NewNRGBA(first.Bounds())
	copy(next.Pix, first.Pix)
	next.SetNRGBA(10, 10, color.NRGBA{R: 255, A: 255})
	var frame atomic.Value
	frame.Store(pngBytes(t, first))
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/v1/vms/vm-0123456789abcdef0123456789abcdef/screen/delta" {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		if r.URL.Path != "/v1/vms/vm-0123456789abcdef0123456789abcdef/screen" || r.Header.Get("Authorization") != "Bearer test-token" {
			w.WriteHeader(http.StatusForbidden)
			return
		}
		w.Header().Set("Content-Type", "image/png")
		_, _ = w.Write(frame.Load().([]byte))
	}))
	defer upstream.Close()
	a.upstream, _ = url.Parse(upstream.URL)
	a.client = &http.Client{Timeout: time.Second}
	server := httptest.NewServer(http.HandlerFunc(a.api))
	defer server.Close()
	endpoint := "ws" + server.URL[4:] + "/api/remu/vms/vm-0123456789abcdef0123456789abcdef/screen/ws"
	cookie, _ := loginTest(t, a, "admin", "admin-password-123")
	dial := func(origin string, authenticated bool) (*websocket.Conn, *http.Response, error) {
		header := http.Header{"Origin": []string{origin}}
		if authenticated {
			header.Set("Cookie", cookie.String())
		}
		return websocket.DefaultDialer.Dial(endpoint, header)
	}
	if conn, resp, err := dial(server.URL, false); err == nil || resp == nil || resp.StatusCode != http.StatusUnauthorized {
		if conn != nil {
			conn.Close()
		}
		t.Fatal("unauthenticated websocket was accepted")
	}
	if conn, resp, err := dial("https://evil.example", true); err == nil || resp == nil || resp.StatusCode != http.StatusForbidden {
		if conn != nil {
			conn.Close()
		}
		t.Fatal("cross-origin websocket was accepted")
	}
	if conn, resp, err := dial("", true); err == nil || resp == nil || resp.StatusCode != http.StatusForbidden {
		if conn != nil {
			conn.Close()
		}
		t.Fatal("websocket without Origin was accepted")
	}
	conn, _, err := dial(server.URL, true)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	_, packet, err := conn.ReadMessage()
	if err != nil || packet[4] != 0 {
		t.Fatalf("first websocket frame: %v", err)
	}
	canvas := applyScreenPacket(t, packet, nil)
	nextMessage := make(chan []byte, 1)
	readError := make(chan error, 1)
	go func() {
		_, data, err := conn.ReadMessage()
		if err != nil {
			readError <- err
		} else {
			nextMessage <- data
		}
	}()
	select {
	case <-nextMessage:
		t.Fatal("unchanged frame was retransmitted")
	case err := <-readError:
		t.Fatal(err)
	case <-time.After(180 * time.Millisecond):
	}
	frame.Store(pngBytes(t, next))
	select {
	case packet := <-nextMessage:
		if packet[4] != 1 {
			t.Fatalf("expected tile patch, got kind %d", packet[4])
		}
		canvas = applyScreenPacket(t, packet, canvas)
		if !bytes.Equal(canvas.Pix, next.Pix) {
			t.Fatal("websocket patch produced wrong pixels")
		}
	case err := <-readError:
		t.Fatal(err)
	case <-time.After(3 * time.Second):
		t.Fatal("changed frame was not delivered")
	}
}

func TestScreenWebSocketUsesRemuDelta(t *testing.T) {
	a, _ := testApp(t)
	first := sampleScreen()
	original := pngBytes(t, first)
	full, previous, err := screenUpdate(original, nil)
	if err != nil {
		t.Fatal(err)
	}
	next := image.NewNRGBA(first.Bounds())
	copy(next.Pix, first.Pix)
	next.SetNRGBA(10, 10, color.NRGBA{R: 255, A: 255})
	patch, _, err := screenUpdate(pngBytes(t, next), previous)
	if err != nil || patch[4] != 1 {
		t.Fatalf("test patch: %v", err)
	}
	response := func(packet []byte, firstHash uint64) []byte {
		body := append([]byte("RDM1"), 1, 0, 1, 0, 0, 16)
		for i := 0; i < 16; i++ {
			var hash [8]byte
			value := uint64(1)
			if i == 0 {
				value = firstHash
			}
			binary.BigEndian.PutUint64(hash[:], value)
			body = append(body, hash[:]...)
		}
		return append(body, packet...)
	}
	var changed atomic.Bool
	var sawManifest atomic.Bool
	var legacyGET atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodGet {
			legacyGET.Add(1)
			w.WriteHeader(http.StatusNotFound)
			return
		}
		if r.URL.Path != "/v1/vms/vm-0123456789abcdef0123456789abcdef/screen/delta" || r.Header.Get("Authorization") != "Bearer test-token" {
			w.WriteHeader(http.StatusForbidden)
			return
		}
		request, _ := io.ReadAll(r.Body)
		if len(request) < 4 || string(request[:4]) != "RDR1" {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		w.Header().Set("Content-Type", "application/octet-stream")
		if len(request) == 10 {
			_, _ = w.Write(response(full, 1))
			return
		}
		sawManifest.Store(true)
		if !changed.Load() {
			w.WriteHeader(http.StatusNoContent)
			return
		}
		_, _ = w.Write(response(patch, 2))
	}))
	defer upstream.Close()
	a.upstream, _ = url.Parse(upstream.URL)
	a.client = &http.Client{Timeout: time.Second}
	server := httptest.NewServer(http.HandlerFunc(a.api))
	defer server.Close()
	cookie, _ := loginTest(t, a, "admin", "admin-password-123")
	endpoint := "ws" + server.URL[4:] + "/api/remu/vms/vm-0123456789abcdef0123456789abcdef/screen/ws"
	conn, _, err := websocket.DefaultDialer.Dial(endpoint, http.Header{"Origin": []string{server.URL}, "Cookie": []string{cookie.String()}})
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	_, firstPacket, err := conn.ReadMessage()
	if err != nil || firstPacket[4] != 0 {
		t.Fatalf("initial delta frame: %v", err)
	}
	canvas := applyScreenPacket(t, firstPacket, nil)
	deadline := time.Now().Add(time.Second)
	for !sawManifest.Load() && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if !sawManifest.Load() {
		t.Fatal("delta manifest was not sent back to remud")
	}
	changed.Store(true)
	_, nextPacket, err := conn.ReadMessage()
	if err != nil || nextPacket[4] != 1 {
		t.Fatalf("changed delta frame: %v", err)
	}
	canvas = applyScreenPacket(t, nextPacket, canvas)
	if !bytes.Equal(canvas.Pix, next.Pix) || legacyGET.Load() != 0 {
		t.Fatal("remud delta was not forwarded directly")
	}
}

func TestGraphicQueueCoalescesMotionWithoutReorderingButtons(t *testing.T) {
	queue := newGraphicQueue()
	integer := func(value int) *int { return &value }
	for _, dx := range []int{3, 4, -2} {
		if err := queue.push(graphicEvent{Type: "mouse", DX: integer(dx), DY: integer(1), Buttons: integer(0)}); err != nil {
			t.Fatal(err)
		}
	}
	if err := queue.push(graphicEvent{Type: "mouse", DX: integer(0), DY: integer(0), Buttons: integer(1)}); err != nil {
		t.Fatal(err)
	}
	if err := queue.push(graphicEvent{Type: "mouse", DX: integer(5), DY: integer(0), Buttons: integer(1)}); err != nil {
		t.Fatal(err)
	}
	first, _ := queue.pop(context.Background())
	button, _ := queue.pop(context.Background())
	last, _ := queue.pop(context.Background())
	if *first.DX != 5 || *first.DY != 3 || *first.Buttons != 0 || *button.Buttons != 1 || *button.DX != 0 || *last.DX != 5 || *last.Buttons != 1 {
		t.Fatal("motion was not coalesced or button order changed")
	}
}

func TestScreenWebSocketForwardsInputAndReleasesKeys(t *testing.T) {
	a, _ := testApp(t)
	frame := pngBytes(t, sampleScreen())
	inputs := make(chan graphicEvent, 8)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer test-token" {
			w.WriteHeader(http.StatusForbidden)
			return
		}
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/v1/vms/vm-0123456789abcdef0123456789abcdef/screen":
			w.Header().Set("Content-Type", "image/png")
			_, _ = w.Write(frame)
		case r.Method == http.MethodPost && r.URL.Path == "/v1/vms/vm-0123456789abcdef0123456789abcdef/input":
			var event graphicEvent
			if err := json.NewDecoder(r.Body).Decode(&event); err != nil {
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			inputs <- event
			w.WriteHeader(http.StatusNoContent)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer upstream.Close()
	a.upstream, _ = url.Parse(upstream.URL)
	a.client = &http.Client{Timeout: 2 * time.Second}
	server := httptest.NewServer(http.HandlerFunc(a.api))
	defer server.Close()
	endpoint := "ws" + server.URL[4:] + "/api/remu/vms/vm-0123456789abcdef0123456789abcdef/screen/ws"
	dial := func(user, password string) *websocket.Conn {
		cookie, _ := loginTest(t, a, user, password)
		conn, _, err := websocket.DefaultDialer.Dial(endpoint, http.Header{"Origin": []string{server.URL}, "Cookie": []string{cookie.String()}})
		if err != nil {
			t.Fatal(err)
		}
		return conn
	}
	viewer := dial("viewer", "viewer-password-123")
	if err := viewer.WriteMessage(websocket.TextMessage, []byte(`{"type":"key","code":"KeyA","down":true}`)); err != nil {
		t.Fatal(err)
	}
	viewer.SetReadDeadline(time.Now().Add(2 * time.Second))
	for {
		_, _, err := viewer.ReadMessage()
		if err != nil {
			closeError, ok := err.(*websocket.CloseError)
			if !ok || closeError.Code != websocket.ClosePolicyViolation {
				t.Fatalf("viewer input was not rejected: %v", err)
			}
			break
		}
	}
	viewer.Close()
	select {
	case <-inputs:
		t.Fatal("viewer input reached VM")
	default:
	}
	admin := dial("admin", "admin-password-123")
	if err := admin.WriteMessage(websocket.TextMessage, []byte(`{"type":"key","code":"KeyA","down":true}`)); err != nil {
		t.Fatal(err)
	}
	select {
	case event := <-inputs:
		if event.Type != "key" || event.Code != "KeyA" || event.Down == nil || !*event.Down {
			t.Fatalf("wrong key input: %+v", event)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("WebSocket key input did not reach upstream")
	}
	if err := admin.WriteMessage(websocket.TextMessage, []byte(`{"type":"mouse","dx":4,"dy":-2,"buttons":1}`)); err != nil {
		t.Fatal(err)
	}
	select {
	case event := <-inputs:
		if event.Type != "mouse" || event.DX == nil || *event.DX != 4 || event.DY == nil || *event.DY != -2 || event.Buttons == nil || *event.Buttons != 1 {
			t.Fatalf("wrong mouse input: %+v", event)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("WebSocket mouse input did not reach upstream")
	}
	admin.Close()
	select {
	case event := <-inputs:
		if event.Type != "key" || event.Code != "KeyA" || event.Down == nil || *event.Down {
			t.Fatalf("key was not released on disconnect: %+v", event)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("key release did not reach upstream")
	}
	select {
	case event := <-inputs:
		if event.Type != "mouse" || event.Buttons == nil || *event.Buttons != 0 {
			t.Fatalf("mouse button was not released on disconnect: %+v", event)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("mouse button release did not reach upstream")
	}
}
