package main

import (
	"net/http/httptest"
	"strings"
	"testing"
)

func TestAssistantCommands(t *testing.T) {
	for text, want := range map[string]assistantCommand{
		"RBD 디스크 data 용량 확인":        {Action: "disk.status", Name: "data", Kind: "rbd"},
		"web1 켜줘":                   {Action: "vm.start", Name: "web1"},
		"web1 중지해줘":                 {Action: "vm.stop", Name: "web1"},
		"web1 재부팅해줘":                {Action: "vm.reboot", Name: "web1"},
		"web1 CPU 4개 메모리 8GB로 변경해줘": {Action: "vm.update", Name: "web1", CPUs: 4, Memory: 8192},
		"RBD 디스크 cache 40GB로 확장해줘":  {Action: "disk.resize", Name: "cache", Kind: "rbd", Size: 40},
		"LAN 목록":                    {Action: "network.list"},
		"스냅샷 목록":                    {Action: "snapshot.list"},
		"노드 host1에 VM web1 CPU 2개 메모리 4GB 부팅 디스크 base1로 생성해줘": {Action: "vm.create", Name: "web1", Node: "host1", CPUs: 2, Memory: 4096, BootDisk: "base1"},
		"노드 host1에 VM web1 CPU 2개 메모리 4GB 부팅 디스크 20GB 생성":     {Action: "vm.create", Name: "web1", Node: "host1", CPUs: 2, Memory: 4096, Size: 20},
		"클러스터 상태 보여줘":                                    {Action: "cluster.status"},
		"노드 host1에 VM web1 CPU 2개 메모리 4GB 디스크 20GB 생성":   {Action: "vm.create", Name: "web1", Node: "host1", CPUs: 2, Memory: 4096, Size: 20},
		"노드 host1에 RAW 디스크 data 20GB 생성":                 {Action: "disk.create", Name: "data", Node: "host1", Kind: "raw", Size: 20},
		"RBD 디스크 data 40GB로 확장해줘":                        {Action: "disk.resize", Name: "data", Kind: "rbd", Size: 40},
		"web1 메모리를 4GB로 변경해줘":                            {Action: "vm.update", Name: "web1", Memory: 4096},
		"노드 host1의 RAW 디스크 목록":                           {Action: "disk.list", Node: "host1", Kind: "raw"},
		"web1 VM 상태 알려줘":                                 {Action: "vm.status", Name: "web1"},
		"실행 중인 VM 목록":                                    {Action: "vm.list", State: "running"},
		"VM 목록 보여줘":                                      {Action: "vm.list"},
		"VM db01 CPU 4개 메모리 8GB로 변경해줘":                   {Action: "vm.update", Name: "db01", CPUs: 4, Memory: 8192},
		"노드 host1에 VM web1 CPU 2코어 램 4기가 디스크 20기가로 만들어줘": {Action: "vm.create", Name: "web1", Node: "host1", CPUs: 2, Memory: 4096, Size: 20},
		"RBD 디스크 cache 20GB 생성":                          {Action: "disk.create", Name: "cache", Kind: "rbd", Size: 20},
		"중지된 VM 목록":                                      {Action: "vm.list", State: "stopped"},
		"실행중인 VM만 보여줘":                                   {Action: "vm.list", State: "running"},
		"prod-1 지금 어떤 상태야?":                              {Action: "vm.status", Name: "prod-1"},
		"노드 kvm-2의 남은 메모리 조회":                            {Action: "node.status", Name: "kvm-2"},
		"노드 목록":                                          {Action: "node.list"},
		"VM web1의 CPU를 4코어로 변경해줘":                        {Action: "vm.update", Name: "web1", CPUs: 4},
		"db2의 램을 16기가로 높여줘":                              {Action: "vm.update", Name: "db2", Memory: 16384},
		"가상머신 demo CPU 2코어 RAM 3GB 디스크 16GB로 만들어":        {Action: "vm.create", Name: "demo", CPUs: 2, Memory: 3072, Size: 16},
		"노드 kvm-2에 RAW 디스크 cache1 32GB로 생성해줘":            {Action: "disk.create", Name: "cache1", Node: "kvm-2", Kind: "raw", Size: 32},
		"볼륨 cache1을 60기가로 확장해줘":                          {Action: "disk.resize", Name: "cache1", Size: 60},
		"RBD cache1 크기 확인":                               {Action: "disk.status", Name: "cache1", Kind: "rbd"},
		"노드 kvm-2의 RAW 볼륨 목록 좀":                          {Action: "disk.list", Node: "kvm-2", Kind: "raw"},
		"LAN 리스트 출력해 줘":                                  {Action: "network.list"},
		"스냅샷 전체 조회해줘":                                    {Action: "snapshot.list"},
		"api-7 전원 올려 줘":                                  {Action: "vm.start", Name: "api-7"},
		"서버 api-7 중지 부탁해":                                {Action: "vm.stop", Name: "api-7"},
		"api-7 VM 재기동해 줘":                                {Action: "vm.reboot", Name: "api-7"},
	} {
		got, message := parseAssistant(text)
		if got != want || message != "" {
			t.Errorf("%q intent %s got %+v %s, want %+v", text, remuIntent.predict(text), got, message, want)
		}
	}
}

func TestAssistantRejectsAmbiguousCommands(t *testing.T) {
	for _, text := range []string{"web1 삭제해줘", "web1 꺼 줘 그리고 db2 켜", "web1 켜지 마", "VM web1 CPU 2코어 4코어로 변경", "VM web1 메모리 0GB로 변경", "VM web1 CPU 30개로 변경", "디스크 data 1.2GB로 확장", "web1 VM 만들어줘", "web1 켜도 돼?", "web1, db1 꺼줘", "오늘 날씨 어때", "web1 CPU 4개로 변경하고 메모리 2GB로 변경하지마"} {
		if got, message := parseAssistant(text); message == "" {
			t.Errorf("%q accepted as %+v", text, got)
		}
	}
}

func TestAssistantAuthAndPreview(t *testing.T) {
	app, calls := testApp(t)
	cookie, csrf := loginTest(t, app, "viewer", "viewer-password-123")
	for _, tc := range []struct {
		login  bool
		token  string
		status int
	}{
		{false, "", 401}, {true, "", 403}, {true, csrf, 200},
	} {
		r := httptest.NewRequest("POST", "/api/assistant", strings.NewReader(`{"text":"web1 VM 켜줘"}`))
		r.Header.Set("Content-Type", "application/json")
		if tc.login {
			r.AddCookie(cookie)
		}
		r.Header.Set("X-CSRF-Token", tc.token)
		w := httptest.NewRecorder()
		app.api(w, r)
		if w.Code != tc.status || *calls != 0 {
			t.Fatalf("status %d, upstream calls %d, body %s", w.Code, *calls, w.Body)
		}
	}
}
