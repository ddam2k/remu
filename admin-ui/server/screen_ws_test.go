package main

import (
	"bytes"
	"encoding/binary"
	"image"
	"image/color"
	"image/draw"
	"image/png"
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
