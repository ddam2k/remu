package main

import (
	"context"
	"net/http"
	"strings"
	"time"

	"github.com/gorilla/websocket"
)

const (
	screenFrameLimit      = 40 << 20
	screenWheelHeader     = "X-Remu-Screen-Wheel"
	screenSessionInterval = time.Second
	screenSessionTimeout  = 500 * time.Millisecond
)

// RSD1: magic(4), kind(1), width(2), height(2), then either a full PNG
// (kind 0) or count(2) and [x,y,w,h (2 each), png length(4), PNG] patches.
func (a *App) screenWebSocket(w http.ResponseWriter, r *http.Request, session *Session) {
	parts := strings.Split(strings.TrimPrefix(r.URL.Path, "/api/remu/"), "/")
	if len(parts) != 4 || parts[0] != "vms" || parts[2] != "screen" || parts[3] != "ws" || !validName(parts[1]) || r.URL.RawQuery != "" {
		fail(w, http.StatusNotFound, "unknown VM screen")
		return
	}
	if r.Header.Get("Origin") == "" || !a.originOK(r) {
		fail(w, http.StatusForbidden, "invalid origin")
		return
	}
	token, err := a.token()
	if err != nil {
		fail(w, http.StatusServiceUnavailable, "cluster credential unavailable")
		return
	}
	up := *a.upstream
	switch up.Scheme {
	case "http":
		up.Scheme = "ws"
	case "https":
		up.Scheme = "wss"
	default:
		fail(w, http.StatusServiceUnavailable, "invalid cluster WebSocket address")
		return
	}
	up.Path = "/v1/vms/" + parts[1] + "/screen/ws"
	headers := http.Header{}
	headers.Set("Authorization", "Bearer "+token)
	backend, response, err := (&websocket.Dialer{HandshakeTimeout: 5 * time.Second}).DialContext(r.Context(), up.String(), headers)
	if err != nil {
		status := http.StatusServiceUnavailable
		if response != nil {
			status = response.StatusCode
		}
		fail(w, status, "VM screen WebSocket unavailable")
		return
	}
	defer backend.Close()
	backend.SetReadLimit(screenFrameLimit)
	wheelSupported := response.Header.Get(screenWheelHeader) == "1"
	browser, err := (&websocket.Upgrader{
		ReadBufferSize: 1024, WriteBufferSize: 16 << 10, CheckOrigin: a.originOK,
	}).Upgrade(w, r, nil)
	if err != nil {
		return
	}
	defer browser.Close()
	browser.SetReadLimit(256)
	ctx, cancel := context.WithCancel(r.Context())
	defer cancel()
	sessionDone := make(chan struct{})
	go func() {
		defer close(sessionDone)
		ticker := time.NewTicker(screenSessionInterval)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
			}
			check, stopCheck := context.WithTimeout(ctx, screenSessionTimeout)
			current, err := a.session(r.WithContext(check))
			stopCheck()
			if ctx.Err() != nil {
				return
			}
			if err != nil || current.User.ID != session.User.ID || current.User.Role != session.User.Role {
				cancel()
				closeGraphicConnection(browser, websocket.ClosePolicyViolation, "input permission denied")
				_ = browser.Close()
				_ = backend.Close()
				return
			}
		}
	}()
	done := make(chan struct{})
	go func() {
		defer close(done)
		defer backend.Close()
		audited := false
		for {
			kind, raw, err := browser.ReadMessage()
			if err != nil || ctx.Err() != nil {
				return
			}
			if kind != websocket.TextMessage {
				closeGraphicConnection(browser, websocket.CloseUnsupportedData, "input must be JSON text")
				return
			}
			if session.User.Role == "viewer" || session.ExpiresAt <= time.Now().Unix() {
				closeGraphicConnection(browser, websocket.ClosePolicyViolation, "input permission denied")
				return
			}
			event, err := parseGraphicEvent(raw)
			if err != nil {
				closeGraphicConnection(browser, websocket.CloseInvalidFramePayloadData, "invalid VM input")
				return
			}
			if event.Type == "wheel" && !wheelSupported {
				continue
			}
			if err := backend.WriteMessage(websocket.TextMessage, raw); err != nil {
				return
			}
			if !audited {
				a.audit(&session.User, "WS", r.URL.Path, "input")
				audited = true
			}
		}
	}()
	for {
		kind, packet, err := backend.ReadMessage()
		if err != nil {
			break
		}
		if kind != websocket.BinaryMessage || len(packet) < 9 || len(packet) > screenFrameLimit || string(packet[:4]) != "RSD1" {
			break
		}
		if err := browser.SetWriteDeadline(time.Now().Add(5 * time.Second)); err != nil {
			break
		}
		if err := browser.WriteMessage(websocket.BinaryMessage, packet); err != nil {
			break
		}
	}
	cancel()
	_ = browser.Close()
	<-done
	<-sessionDone
}
