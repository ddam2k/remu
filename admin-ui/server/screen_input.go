package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"sync"
	"time"

	"github.com/gorilla/websocket"
)

type graphicEvent struct {
	Type    string `json:"type"`
	Code    string `json:"code,omitempty"`
	Down    *bool  `json:"down,omitempty"`
	DX      *int   `json:"dx,omitempty"`
	DY      *int   `json:"dy,omitempty"`
	Buttons *int   `json:"buttons,omitempty"`
}

func parseGraphicEvent(raw []byte) (graphicEvent, error) {
	var event graphicEvent
	if len(raw) == 0 || len(raw) > 256 {
		return event, errors.New("invalid input size")
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&event); err != nil {
		return event, err
	}
	if err := decoder.Decode(new(any)); err != io.EOF {
		return event, errors.New("trailing input data")
	}
	switch event.Type {
	case "key":
		if len(event.Code) > 24 || !validName(event.Code) || event.Down == nil || event.DX != nil || event.DY != nil || event.Buttons != nil {
			return event, errors.New("invalid key input")
		}
	case "mouse":
		if event.Code != "" || event.Down != nil || event.DX == nil || event.DY == nil || event.Buttons == nil ||
			*event.DX < -1024 || *event.DX > 1024 || *event.DY < -1024 || *event.DY > 1024 ||
			*event.Buttons < 0 || *event.Buttons > 7 {
			return event, errors.New("invalid mouse input")
		}
	default:
		return event, errors.New("invalid input type")
	}
	return event, nil
}

type graphicQueue struct {
	mu      sync.Mutex
	pending []graphicEvent
	wake    chan struct{}
}

func newGraphicQueue() *graphicQueue {
	return &graphicQueue{wake: make(chan struct{}, 1)}
}

func (q *graphicQueue) push(event graphicEvent) error {
	q.mu.Lock()
	defer q.mu.Unlock()
	if event.Type == "mouse" && (*event.DX != 0 || *event.DY != 0) && len(q.pending) > 0 {
		last := &q.pending[len(q.pending)-1]
		if last.Type == "mouse" && (*last.DX != 0 || *last.DY != 0) && *last.Buttons == *event.Buttons {
			dx, dy := *last.DX+*event.DX, *last.DY+*event.DY
			if dx >= -1024 && dx <= 1024 && dy >= -1024 && dy <= 1024 {
				*last.DX, *last.DY = dx, dy
				return nil
			}
		}
	}
	if len(q.pending) >= 256 {
		return errors.New("input queue full")
	}
	q.pending = append(q.pending, event)
	select {
	case q.wake <- struct{}{}:
	default:
	}
	return nil
}

func (q *graphicQueue) pop(ctx context.Context) (graphicEvent, bool) {
	for {
		q.mu.Lock()
		if len(q.pending) > 0 {
			event := q.pending[0]
			q.pending[0] = graphicEvent{}
			q.pending = q.pending[1:]
			q.mu.Unlock()
			return event, true
		}
		q.mu.Unlock()
		select {
		case <-ctx.Done():
			return graphicEvent{}, false
		case <-q.wake:
		}
	}
}

func (a *App) receiveScreenInput(ctx context.Context, cancel context.CancelFunc, conn *websocket.Conn, request *http.Request, endpoint, token string) {
	defer cancel()
	queue := newGraphicQueue()
	go a.forwardScreenInputs(ctx, cancel, conn, queue, endpoint, token)
	audited := false
	for {
		kind, raw, err := conn.ReadMessage()
		if err != nil {
			return
		}
		if kind != websocket.TextMessage {
			closeGraphicConnection(conn, websocket.CloseUnsupportedData, "input must be JSON text")
			return
		}
		session, err := a.session(request)
		if err != nil || session.User.Role == "viewer" {
			closeGraphicConnection(conn, websocket.ClosePolicyViolation, "input permission denied")
			return
		}
		event, err := parseGraphicEvent(raw)
		if err != nil {
			closeGraphicConnection(conn, websocket.CloseInvalidFramePayloadData, "invalid VM input")
			return
		}
		if err := queue.push(event); err != nil {
			closeGraphicConnection(conn, websocket.CloseTryAgainLater, "input queue full")
			return
		}
		if !audited {
			a.audit(&session.User, "WS", request.URL.Path, "input")
			audited = true
		}
	}
}

func closeGraphicConnection(conn *websocket.Conn, code int, reason string) {
	_ = conn.WriteControl(websocket.CloseMessage, websocket.FormatCloseMessage(code, reason), time.Now().Add(time.Second))
}

func (a *App) forwardScreenInputs(ctx context.Context, cancel context.CancelFunc, conn *websocket.Conn, queue *graphicQueue, endpoint, token string) {
	pressed := make(map[string]bool)
	buttons := 0
	defer func() {
		if len(pressed) == 0 && buttons == 0 {
			return
		}
		cleanup, done := context.WithTimeout(context.Background(), 5*time.Second)
		defer done()
		for code := range pressed {
			up := false
			_ = a.forwardGraphicEvent(cleanup, endpoint, token, graphicEvent{Type: "key", Code: code, Down: &up})
		}
		if buttons != 0 {
			zero := 0
			_ = a.forwardGraphicEvent(cleanup, endpoint, token, graphicEvent{Type: "mouse", DX: &zero, DY: &zero, Buttons: &zero})
		}
	}()
	for {
		event, ok := queue.pop(ctx)
		if !ok || ctx.Err() != nil {
			return
		}
		// The node may accept a press just before the HTTP response is canceled.
		// Remember presses before forwarding, then release them on disconnect.
		if event.Type == "key" && *event.Down {
			pressed[event.Code] = true
		} else if event.Type == "mouse" && *event.Buttons != 0 {
			buttons = *event.Buttons
		}
		if err := a.forwardGraphicEvent(ctx, endpoint, token, event); err != nil {
			closeGraphicConnection(conn, websocket.CloseTryAgainLater, "VM input unavailable")
			cancel()
			return
		}
		if event.Type == "key" {
			if !*event.Down {
				delete(pressed, event.Code)
			}
		} else if *event.Buttons == 0 {
			buttons = *event.Buttons
		}
	}
}

func (a *App) forwardGraphicEvent(parent context.Context, endpoint, token string, event graphicEvent) error {
	data, err := json.Marshal(event)
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(parent, 3*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(data))
	if err != nil {
		return err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Content-Type", "application/json")
	resp, err := a.client.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 512))
	if resp.StatusCode != http.StatusNoContent {
		return fmt.Errorf("VM input HTTP %d", resp.StatusCode)
	}
	return nil
}
