package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"errors"
	"image"
	"image/draw"
	"image/png"
	"io"
	"net/http"
	"strings"
	"time"

	"github.com/gorilla/websocket"
)

const screenFrameLimit = 16 << 20
const screenFrameInterval = 50 * time.Millisecond
const screenTileSize = 64

// RSD1: magic(4), kind(1), width(2), height(2), then either a full PNG
// (kind 0) or count(2) and [x,y,w,h (2 each), png length(4), PNG] patches.
func (a *App) screenWebSocket(w http.ResponseWriter, r *http.Request) {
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
	up.Path = "/v1/vms/" + parts[1] + "/screen"
	conn, err := (&websocket.Upgrader{
		ReadBufferSize: 1024, WriteBufferSize: 16 << 10, CheckOrigin: a.originOK,
	}).Upgrade(w, r, nil)
	if err != nil {
		return
	}
	defer conn.Close()
	conn.SetReadLimit(256)
	ctx, cancel := context.WithCancel(r.Context())
	defer cancel()
	inputURL := *a.upstream
	inputURL.Path = "/v1/vms/" + parts[1] + "/input"
	go a.receiveScreenInput(ctx, cancel, conn, r, inputURL.String(), token)

	ticker := time.NewTicker(screenFrameInterval)
	defer ticker.Stop()
	var previous *image.NRGBA
	var previousDigest [sha256.Size]byte
	failures := 0
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
		}
		frame, status, err := a.readScreenFrame(ctx, up.String(), token)
		if err != nil {
			failures++
			if failures >= 3 {
				_ = conn.WriteControl(websocket.CloseMessage, websocket.FormatCloseMessage(websocket.CloseTryAgainLater, "screen unavailable"), time.Now().Add(time.Second))
				return
			}
			continue
		}
		failures = 0
		if status == http.StatusNoContent {
			continue
		}
		if status != http.StatusOK {
			_ = conn.WriteControl(websocket.CloseMessage, websocket.FormatCloseMessage(websocket.ClosePolicyViolation, "VM screen unavailable"), time.Now().Add(time.Second))
			return
		}
		digest := sha256.Sum256(frame)
		if previous != nil && digest == previousDigest {
			continue
		}
		packet, current, err := screenUpdate(frame, previous)
		if err != nil {
			failures++
			if failures >= 3 {
				return
			}
			continue
		}
		previous, previousDigest = current, digest
		if len(packet) == 0 {
			continue
		}
		if err := conn.SetWriteDeadline(time.Now().Add(5 * time.Second)); err != nil {
			return
		}
		if err := conn.WriteMessage(websocket.BinaryMessage, packet); err != nil {
			return
		}
	}
}

func screenUpdate(encoded []byte, previous *image.NRGBA) ([]byte, *image.NRGBA, error) {
	source, err := png.Decode(bytes.NewReader(encoded))
	if err != nil {
		return nil, nil, err
	}
	bounds := source.Bounds()
	w, h := bounds.Dx(), bounds.Dy()
	if w < 1 || h < 1 || w > 1920 || h > 1200 {
		return nil, nil, errors.New("invalid screen dimensions")
	}
	current := image.NewNRGBA(image.Rect(0, 0, w, h))
	draw.Draw(current, current.Bounds(), source, bounds.Min, draw.Src)
	header := make([]byte, 9)
	copy(header, "RSD1")
	binary.BigEndian.PutUint16(header[5:7], uint16(w))
	binary.BigEndian.PutUint16(header[7:9], uint16(h))
	full := func() []byte { return append(header, encoded...) }
	if previous == nil || !previous.Bounds().Eq(current.Bounds()) {
		return full(), current, nil
	}
	packet := append([]byte(nil), header...)
	packet[4] = 1
	packet = append(packet, 0, 0)
	count := 0
	encoder := png.Encoder{CompressionLevel: png.BestSpeed}
	for y := 0; y < h; y += screenTileSize {
		for x := 0; x < w; x += screenTileSize {
			tw, th := min(screenTileSize, w-x), min(screenTileSize, h-y)
			changed := false
			for row := 0; row < th; row++ {
				start := (y+row)*current.Stride + x*4
				if !bytes.Equal(current.Pix[start:start+tw*4], previous.Pix[start:start+tw*4]) {
					changed = true
					break
				}
			}
			if !changed {
				continue
			}
			patch := current.SubImage(image.Rect(x, y, x+tw, y+th))
			var imageBytes bytes.Buffer
			if err := encoder.Encode(&imageBytes, patch); err != nil {
				return nil, nil, err
			}
			var record [12]byte
			for i, n := range []int{x, y, tw, th} {
				binary.BigEndian.PutUint16(record[i*2:i*2+2], uint16(n))
			}
			binary.BigEndian.PutUint32(record[8:], uint32(imageBytes.Len()))
			packet = append(packet, record[:]...)
			packet = append(packet, imageBytes.Bytes()...)
			count++
			if len(packet) >= len(encoded)+len(header) {
				return full(), current, nil
			}
		}
	}
	if count == 0 {
		return nil, current, nil
	}
	binary.BigEndian.PutUint16(packet[9:11], uint16(count))
	return packet, current, nil
}

func (a *App) readScreenFrame(parent context.Context, endpoint, token string) ([]byte, int, error) {
	ctx, cancel := context.WithTimeout(parent, 5*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return nil, 0, err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := a.client.Do(req)
	if err != nil {
		return nil, 0, err
	}
	defer resp.Body.Close()
	if resp.StatusCode == http.StatusNoContent {
		return nil, resp.StatusCode, nil
	}
	if resp.StatusCode != http.StatusOK {
		return nil, resp.StatusCode, nil
	}
	if !strings.HasPrefix(resp.Header.Get("Content-Type"), "image/png") {
		return nil, 0, errors.New("invalid screen content type")
	}
	frame, err := io.ReadAll(io.LimitReader(resp.Body, screenFrameLimit+1))
	if err != nil {
		return nil, 0, err
	}
	if len(frame) == 0 || len(frame) > screenFrameLimit {
		return nil, 0, errors.New("invalid screen frame size")
	}
	return frame, resp.StatusCode, nil
}
