package main

import "testing"

func TestAssistantMenus(t *testing.T) {
	for text, menu := range map[string]string{
		"스토리지 현황":           "storage",
		"ISO 목록":            "iso",
		"부팅 아티팩트 목록":        "artifact",
		"사용 가능한 GPU 장치 보여줘": "gpu",
		"작업 센터 현황":          "operations", "실패한 작업 목록": "operations", "서비스 그룹 상태": "service",
		"공유 폴더 목록": "share", "ISO 이미지 목록": "iso", "부팅 아티팩트 조회": "artifact",
		"아카이브 목록": "archive", "포트 포워딩 상태": "forward", "인그레스 규칙 조회": "ingress",
		"TLS 인증서 만료일 알려줘": "certificate", "라우터 목록": "router", "GPU 장치 목록": "gpu",
		"그룹 목록": "group", "서버 설정 조회": "server", "사용자 목록": "user",
		"공개 리소스 목록": "catalog", "감사 기록 조회": "audit", "SSH 키 목록": "ssh", "API 토큰 목록": "token",
	} {
		got, err := parseAssistant(text)
		if err != "" || got.Menu != menu || got.Action != "menu.read" {
			t.Errorf("%q got %+v %s", text, got, err)
		}
	}
}

func TestAssistantMenuActions(t *testing.T) {
	for text, want := range map[string]assistantCommand{
		"서버 설정 열어줘":                {Action: "menu.open", Menu: "server"},
		"GPU 장치 화면 열기":             {Action: "menu.open", Menu: "gpu"},
		"대시보드로 이동":                 {Action: "menu.open", Menu: "dashboard"},
		"VM 목록 화면 열어줘":             {Action: "menu.open", Menu: "vm"},
		"노드 관리 화면 열어줘":             {Action: "menu.open", Menu: "node"},
		"실패한 작업 목록":                {Action: "menu.read", Menu: "operations", State: "failed"},
		"그룹 team1 쿼터 확인":           {Action: "menu.read", Menu: "group", Name: "team1", State: "quota"},
		"web1 전체 스냅샷 생성":           {Action: "snapshot.create", Menu: "snapshot", Name: "web1", Kind: "full"},
		"web1 증분 스냅샷 찍어줘":          {Action: "snapshot.create", Menu: "snapshot", Name: "web1", Kind: "incremental"},
		"LAN dev 10.42.20.0/24 생성": {Action: "network.create", Menu: "network", Name: "dev", CIDR: "10.42.20.0/24"},
		"새 사용자 추가":                 {Action: "menu.editor", Menu: "user", Editor: "create"},
		"사용자 web1 수정":              {Action: "menu.editor", Menu: "user", Editor: "edit", Name: "web1"},
		"SSH 키 생성":                 {Action: "menu.editor", Menu: "ssh", Editor: "generate"},
		"API 토큰 발급":                {Action: "menu.editor", Menu: "token", Editor: "issue"},
		"TLS 인증서 등록":               {Action: "menu.editor", Menu: "certificate", Editor: "create"},
		"포트 포워딩 규칙 추가":             {Action: "menu.editor", Menu: "forward", Editor: "create"},
		"라우터 gw1 설정 수정":            {Action: "menu.editor", Menu: "router", Editor: "edit", Name: "gw1"},
		"ISO 업로드":                  {Action: "menu.editor", Menu: "iso", Editor: "create"},
		"서비스 그룹 생성":                {Action: "menu.editor", Menu: "service", Editor: "create"},
		"서비스 그룹 api1 자동 확장으로 복귀":   {Action: "service.resume", Menu: "service", Name: "api1"},
		"노드 등록":                    {Action: "menu.editor", Menu: "node", Editor: "create"},
		"그룹 생성":                    {Action: "menu.editor", Menu: "group", Editor: "create"},
	} {
		got, err := parseAssistant(text)
		if err != "" || got != want {
			t.Errorf("%q got %+v %s", text, got, err)
		}
	}
	cmd, err := parseAssistant("서비스 그룹 api1 리플리카 3대로 변경")
	if err != "" || cmd.Action != "service.scale" || cmd.Name != "api1" || cmd.Replicas == nil || *cmd.Replicas != 3 {
		t.Errorf("scale got %+v %s", cmd, err)
	}
}

func TestAssistantMenuInvalidChanges(t *testing.T) {
	for _, text := range []string{"LAN dev 10.42.20.5/24 생성", "서비스 그룹 web1 리플리카 129대로 변경", "web1 스냅샷 생성하지마", "VM web1 스냅샷 생성하고 삭제", "사용자 삭제", "API 토큰 발급해도 돼?"} {
		if cmd, message := parseAssistant(text); message == "" {
			t.Errorf("%q accepted as %+v", text, cmd)
		}
	}
}
