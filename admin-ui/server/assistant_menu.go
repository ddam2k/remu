package main

import (
	"net/netip"
	"regexp"
	"strconv"
	"strings"
)

// Match an explicit resource before accepting a menu prediction. A menu keyword
// is sufficient for navigation, but direct changes require a verb and typed fields.
var menuTerms = []struct {
	key     string
	pattern *regexp.Regexp
}{
	{"service", regexp.MustCompile("서비스그룹|리플리카")},
	{"certificate", regexp.MustCompile("인증서")},
	{"operations", regexp.MustCompile("작업센터|작업현황|작업상태|작업내역|작업이력|작업목록|진행중인작업|실패한작업|오류.*작업")},
	{"audit", regexp.MustCompile("감사기록|감사로그|감사이력|관리기록|관리작업기록")},
	{"server", regexp.MustCompile("서버설정|관리자도메인|관리도메인|관리자화면주소")},
	{"catalog", regexp.MustCompile("공개리소스|공개자원|카탈로그")},
	{"group", regexp.MustCompile("그룹|쿼터|할당량")},
	{"user", regexp.MustCompile("사용자|계정")},
	{"ssh", regexp.MustCompile("ssh키|ssh공개키|공개키")},
	{"token", regexp.MustCompile("토큰")},
	{"assistant", regexp.MustCompile("자연어관리|명령예시|도움말|자연어명령")},
	{"dashboard", regexp.MustCompile("대시보드|모니터링화면")},
	{"gpu", regexp.MustCompile("gpu|cuda|그래픽카드")},
	{"forward", regexp.MustCompile("포트포워딩|포트전달|포워딩규칙")},
	{"ingress", regexp.MustCompile("인그레스|ingress|수신규칙")},
	{"router", regexp.MustCompile("라우터|라우팅")},
	{"artifact", regexp.MustCompile("아티팩트|부팅파일")},
	{"iso", regexp.MustCompile("iso|설치이미지|설치미디어")},
	{"share", regexp.MustCompile("공유폴더|공유디렉터리|cephfs|공유스토리지")},
	{"snapshot", regexp.MustCompile("스냅샷|스냅숏")},
	{"archive", regexp.MustCompile("아카이브|보관된vm|백업")},
	{"network", regexp.MustCompile("lan|네트워크|랜")},
	{"storage", regexp.MustCompile("스토리지|저장소|디스크관리")},
	{"node", regexp.MustCompile("노드|호스트")},
	{"vm", regexp.MustCompile("vm|가상머신|인스턴스|서버")},
}

var (
	menuOpen      = regexp.MustCompile("열어|열기|이동|보러|보여주는화면|화면|메뉴|바로가기|페이지|들어가")
	menuCreate    = regexp.MustCompile("만들|생성|추가|등록|발급|업로드|가져오기|가져와|신규")
	menuEdit      = regexp.MustCompile("수정|변경|편집|교체|바꿔|이름바꾸|설정해")
	menuRead      = regexp.MustCompile("목록|리스트|조회|확인|보여|상태|정보|현황|알려|얼마|몇|뭐|내역|이력|기록|만료|상세|사용량|남은|잔여|관리|설정|보기|있어|있니")
	replicaCount  = regexp.MustCompile(`\b([0-9]+)\s*(?:대|개|리플리카)`)
	resumeScale   = regexp.MustCompile(`^서비스그룹[a-z0-9_.-]+자동확장(으로)?복귀(해|해줘|해주세요)?$`)
	networkPrefix = regexp.MustCompile(`[0-9]+(?:\.[0-9]+){3}/[0-9]+`)
)

func parseMenu(text, compact, intent string) (assistantCommand, bool) {
	var cmd assistantCommand
	key := strings.TrimPrefix(intent, "menu.")
	for _, term := range menuTerms {
		if term.pattern.MatchString(compact) {
			key = term.key
			break
		}
	}
	if key == intent && !strings.HasPrefix(intent, "menu.") {
		return cmd, false
	}
	open := menuOpen.MatchString(compact)
	create := menuCreate.MatchString(compact)
	edit := menuEdit.MatchString(compact)
	if key == "vm" && create && open {
		cmd.Action = "menu.editor"
		cmd.Menu = "vm"
		cmd.Editor = "create"
		return cmd, true
	}
	if key == "snapshot" && strings.Contains(compact, "스냅샷찍") {
		create = true
	}
	if key == "vm" || key == "node" || key == "network" || key == "snapshot" {
		if !open && !create && !edit && key != "network" && key != "snapshot" {
			return cmd, false
		}
		if key == "vm" && !open && (create || strings.Contains(compact, "cpu") || strings.Contains(compact, "메모리") || strings.Contains(compact, "램") || strings.Contains(compact, "코어") || strings.Contains(compact, "디스크")) {
			return cmd, false
		}
		if key == "node" && !open && (strings.Contains(compact, "디스크") || strings.Contains(compact, "볼륨") || vmMention.MatchString(text)) {
			return cmd, false
		}
	}
	if key == "storage" && (strings.Contains(compact, "디스크") || strings.Contains(compact, "볼륨")) && !open {
		return cmd, false
	}
	if open && (strings.Contains(compact, "디스크") || strings.Contains(compact, "볼륨") || strings.Contains(compact, "raw") || strings.Contains(compact, "rbd")) {
		key = "storage"
		if strings.Contains(compact, "rbd") {
			cmd.Kind = "rbd"
		}
	}
	if (key == "network" || key == "snapshot") && !open && !create && !edit && intent == key+".list" {
		return cmd, false
	}
	if key == "service" && (strings.Contains(compact, "리플리카") || strings.Contains(compact, "대")) && updateVerb.MatchString(compact) {
		values := replicaCount.FindAllStringSubmatch(text, -1)
		if len(values) != 1 || create || strings.ContainsAny(text, "?？") {
			return cmd, false
		}
		n, err := strconv.Atoi(values[0][1])
		if err != nil || n > 128 {
			return cmd, false
		}
		cmd.Replicas = &n
		text = strings.Replace(text, values[0][0], " ", 1)
	}
	if key == "network" && create {
		if cidr := networkPrefix.FindString(text); cidr != "" {
			prefix, err := netip.ParsePrefix(cidr)
			if err != nil || prefix.Bits() < 1 || prefix.Bits() > 30 || prefix.Masked() != prefix || strings.Contains(compact, "nat") {
				return cmd, false
			}
			cmd.CIDR = cidr
			text = strings.Replace(text, cidr, " ", 1)
		}
	}
	if strings.Contains(text, "/") || create && edit {
		return cmd, false
	}
	for _, name := range identifier.FindAllString(text, -1) {
		switch strings.ToLower(name) {
		case "vm", "lan", "api", "ssh", "iso", "gpu", "cuda", "tls", "https", "cephfs", "ingress", "raw", "rbd", "remu", "cidr":
			continue
		}
		if cmd.Name != "" || !validName(name) {
			return assistantCommand{}, false
		}
		cmd.Name = name
	}
	cmd.Menu = key
	cmd.Action = "menu.read"
	if open || key == "assistant" || key == "dashboard" {
		cmd.Action = "menu.open"
	}
	if key == "operations" {
		switch {
		case strings.Contains(compact, "오류") || strings.Contains(compact, "실패"):
			cmd.State = "failed"
		case strings.Contains(compact, "진행") || strings.Contains(compact, "대기"):
			cmd.State = "pending"
		case strings.Contains(compact, "완료"):
			cmd.State = "complete"
		}
	}
	if key == "gpu" && strings.Contains(compact, "사용가능") {
		cmd.State = "available"
	}
	if key == "group" && (strings.Contains(compact, "쿼터") || strings.Contains(compact, "할당량") || strings.Contains(compact, "잔여")) {
		cmd.State = "quota"
	}
	if key == "snapshot" && create && cmd.Name != "" && !open && !menuRead.MatchString(compact) {
		cmd.Action = "snapshot.create"
		cmd.Kind = "full"
		if strings.Contains(compact, "증분") {
			cmd.Kind = "incremental"
		}
	} else if key == "service" && cmd.Name != "" && resumeScale.MatchString(compact) {
		cmd.Action = "service.resume"
	} else if cmd.Replicas != nil && !open && !menuRead.MatchString(compact) {
		cmd.Action = "service.scale"
	} else if cmd.CIDR != "" && !open && !menuRead.MatchString(compact) {
		cmd.Action = "network.create"
	} else if (create || edit) && !strings.Contains(compact, "상태") && !strings.Contains(compact, "조회") {
		cmd.Action = "menu.editor"
		cmd.Editor = "create"
		if edit {
			cmd.Editor = "edit"
		}
		if key == "ssh" {
			if create && !strings.Contains(compact, "등록") {
				cmd.Editor = "generate"
			}
			if edit {
				cmd.Editor = "rename"
			}
		}
		if key == "token" && create {
			cmd.Editor = "issue"
		}
		if key == "server" {
			cmd.Editor = "edit"
		}
	} else if !open && !menuRead.MatchString(compact) && !strings.HasPrefix(intent, "menu.") {
		return assistantCommand{}, false
	}
	if cmd.Action != "menu.read" && cmd.Action != "menu.open" && strings.ContainsAny(text, "?？") {
		return assistantCommand{}, false
	}
	if cmd.Action == "service.scale" || cmd.Action == "service.resume" || cmd.Action == "network.create" {
		if cmd.Name == "" || len(cmd.Name) > 48 {
			return assistantCommand{}, false
		}
	}
	return cmd, true
}
