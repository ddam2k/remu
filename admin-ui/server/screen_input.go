package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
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
	Steps   *int   `json:"steps,omitempty"`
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
		if len(event.Code) > 24 || !validName(event.Code) || event.Down == nil || event.DX != nil || event.DY != nil ||
			event.Buttons != nil || event.Steps != nil {
			return event, errors.New("invalid key input")
		}
	case "mouse":
		if event.Code != "" || event.Down != nil || event.DX == nil || event.DY == nil || event.Buttons == nil || event.Steps != nil ||
			*event.DX < -1024 || *event.DX > 1024 || *event.DY < -1024 || *event.DY > 1024 ||
			*event.Buttons < 0 || *event.Buttons > 7 {
			return event, errors.New("invalid mouse input")
		}
	case "wheel":
		if event.Code != "" || event.Down != nil || event.DX != nil || event.DY != nil || event.Buttons != nil ||
			event.Steps == nil || *event.Steps < -128 || *event.Steps > 127 {
			return event, errors.New("invalid wheel input")
		}
	default:
		return event, errors.New("invalid input type")
	}
	return event, nil
}

func closeGraphicConnection(conn *websocket.Conn, code int, reason string) {
	_ = conn.WriteControl(websocket.CloseMessage, websocket.FormatCloseMessage(code, reason), time.Now().Add(time.Second))
}
