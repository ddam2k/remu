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
	consoleFrameLimit     = (64 << 10) + 40
	consoleInputLimit     = 4096
	screenWheelHeader     = "X-Remu-Screen-Wheel"
	screenSessionInterval = time.Second
	screenSessionTimeout  = 500 * time.Millisecond
)

// RSD1: magic(4), kind(1), width(2), height(2), then either a full PNG
// (kind 0) or count(2) and [x,y,w,h (2 each), png length(4), PNG] patches.
func (a *App) vmWebSocket(w http.ResponseWriter, r *http.Request, session *Session) {
	parts := strings.Split(strings.TrimPrefix(r.URL.Path, "/api/remu/"), "/")
	if len(parts) != 4 || parts[0] != "vms" || parts[3] != "ws" || !validName(parts[1]) {
		fail(w, http.StatusNotFound, "unknown VM stream")
		return
	}
	console := parts[2] == "console"
	if (!console && (parts[2] != "screen" || r.URL.RawQuery != "")) || len(r.URL.RawQuery) > 128 {
		fail(w, http.StatusNotFound, "unknown VM stream")
		return
	}
	readOnly := console && r.URL.Query().Get("port") == "1"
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
	up.Path = "/v1/vms/" + parts[1] + "/" + parts[2] + "/ws"
	up.RawQuery = r.URL.RawQuery
	headers := http.Header{}
	headers.Set("Authorization", "Bearer "+token)
	actorHeaders(headers, session)
	backend, response, err := (&websocket.Dialer{HandshakeTimeout: 5 * time.Second}).DialContext(r.Context(), up.String(), headers)
	if err != nil {
		status := http.StatusServiceUnavailable
		if response != nil {
			status = response.StatusCode
			response.Body.Close()
		}
		fail(w, status, "VM WebSocket unavailable")
		return
	}
	defer backend.Close()
	frameLimit, inputLimit := int64(screenFrameLimit), int64(256)
	if console {
		frameLimit, inputLimit = consoleFrameLimit, consoleInputLimit
	}
	backend.SetReadLimit(frameLimit)
	wheelSupported := response.Header.Get(screenWheelHeader) == "1"
	groupUseGranted := response.Header.Get("X-Remu-Use-Granted") == "true"
	browser, err := (&websocket.Upgrader{
		ReadBufferSize: 1024, WriteBufferSize: 16 << 10, CheckOrigin: a.originOK,
	}).Upgrade(w, r, nil)
	if err != nil {
		return
	}
	defer browser.Close()
	browser.SetReadLimit(inputLimit)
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
				closeVMWebSocket(browser, websocket.ClosePolicyViolation, "input permission denied")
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
			if readOnly {
				closeVMWebSocket(browser, websocket.ClosePolicyViolation, "serial log is read-only")
				return
			}
			if (session.User.Role == "viewer" && !groupUseGranted) || session.ExpiresAt <= time.Now().Unix() {
				closeVMWebSocket(browser, websocket.ClosePolicyViolation, "input permission denied")
				return
			}
			if console {
				if kind != websocket.BinaryMessage {
					closeVMWebSocket(browser, websocket.CloseUnsupportedData, "serial input must be binary")
					return
				}
			} else {
				if kind != websocket.TextMessage {
					closeVMWebSocket(browser, websocket.CloseUnsupportedData, "input must be JSON text")
					return
				}
				event, err := parseGraphicEvent(raw)
				if err != nil {
					closeVMWebSocket(browser, websocket.CloseInvalidFramePayloadData, "invalid VM input")
					return
				}
				if event.Type == "wheel" && !wheelSupported {
					continue
				}
			}
			if err := backend.SetWriteDeadline(time.Now().Add(5 * time.Second)); err != nil {
				return
			}
			if err := backend.WriteMessage(kind, raw); err != nil {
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
			if closed, ok := err.(*websocket.CloseError); ok && closed.Code != websocket.CloseAbnormalClosure && closed.Code != websocket.CloseNoStatusReceived {
				closeVMWebSocket(browser, closed.Code, closed.Text)
			}
			break
		}
		if kind != websocket.BinaryMessage || (console && len(packet) < 40) ||
			(!console && (len(packet) < 9 || string(packet[:4]) != "RSD1")) {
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
