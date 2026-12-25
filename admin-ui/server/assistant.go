package main

import (
	"bytes"
	"compress/gzip"
	_ "embed"
	"encoding/json"
	"math"
	"net/http"
	"regexp"
	"strconv"
	"strings"
)

//go:embed remu_intent.json.gz
var intentData []byte

type intentModel struct {
	Labels []string
	Bias   []float64
	Grams  map[string][]float64
}

var remuIntent = loadIntent()

func loadIntent() intentModel {
	reader, err := gzip.NewReader(bytes.NewReader(intentData))
	if err != nil {
		panic(err)
	}
	defer reader.Close()
	var model intentModel
	if err := json.NewDecoder(reader).Decode(&model); err != nil {
		panic(err)
	}
	return model
}

var (
	word   = regexp.MustCompile(`[a-zA-Z][a-zA-Z0-9_-]*`)
	digits = regexp.MustCompile(`[0-9]+`)
	spaces = regexp.MustCompile(`[\s\p{Z}]+`)
)

func intentFeatures(text string) string {
	text = word.ReplaceAllStringFunc(text, func(s string) string {
		switch strings.ToLower(s) {
		case "vm", "cpu", "vcpu", "ram", "raw", "rbd", "lan", "remu", "gb", "gib", "mb", "mib",
			"iso", "gpu", "ssh", "api", "tls", "cephfs", "ingress", "cuda":
			return strings.ToLower(s)
		}
		return "대상"
	})
	return digits.ReplaceAllString(spaces.ReplaceAllString(text, ""), "숫자")
}

// Match the character TF-IDF and multinomial logistic regression in train_remu.py.
func (model intentModel) predict(text string) string {
	chars := []rune(intentFeatures(text))
	counts := make(map[string]int)
	for i := range chars {
		for j := i + 1; j <= len(chars) && j <= i+4; j++ {
			gram := string(chars[i:j])
			if model.Grams[gram] != nil {
				counts[gram]++
			}
		}
	}
	scores := make([]float64, len(model.Labels))
	var norm float64
	for gram, count := range counts {
		weights := model.Grams[gram]
		value := (1 + math.Log(float64(count))) * weights[0]
		norm += value * value
		for i := range scores {
			scores[i] += value * weights[i+1]
		}
	}
	if norm == 0 {
		return "reject"
	}
	best, second := math.Inf(-1), math.Inf(-1)
	label := "reject"
	for i, score := range scores {
		score = score/math.Sqrt(norm) + model.Bias[i]
		if score > best {
			second, best, label = best, score, model.Labels[i]
		} else if score > second {
			second = score
		}
	}
	if best-second < 0.01 {
		return "reject"
	}
	return label
}

type assistantCommand struct {
	Action   string `json:"action"`
	Name     string `json:"name,omitempty"`
	Node     string `json:"node,omitempty"`
	Kind     string `json:"kind,omitempty"`
	BootDisk string `json:"boot_disk,omitempty"`
	State    string `json:"state,omitempty"`
	CPUs     int    `json:"cpus,omitempty"`
	Memory   int    `json:"memory_mib,omitempty"`
	Size     int    `json:"size_gib,omitempty"`
	Menu     string `json:"menu,omitempty"`
	Editor   string `json:"editor,omitempty"`
	Replicas *int   `json:"replicas,omitempty"`
	CIDR     string `json:"cidr,omitempty"`
}

var (
	unsupported   = regexp.MustCompile(`삭제|지워|제거|없애|취소|보류|말고|하지마|지마|지말|지않|않을|금지|건드리지|나중에|내일|이따|예약|하면|되면|그리고|동시에|이후|한뒤|후에|하고나서|여러|두대|세대|비밀번호|복원|마이그레이션|접속|연결해|분리해|방법|어떻게|해도|할까|가능한지|수있어|초기화|[;]`)
	unsupportedVM = regexp.MustCompile(`로그|백업|스냅샷찍|설치|포트|네트워크변경|망변경|이동|[2-9]대|/`)
	createVerb    = regexp.MustCompile(`생성|만들|추가|띄워|구성|할당해`)
	updateVerb    = regexp.MustCompile(`변경|수정|늘려|줄여|바꿔|확장|증설|조정|설정|높여|낮춰|키워|맞춰|올려|내려`)
	powerVerb     = map[string]*regexp.Regexp{
		"vm.start":  regexp.MustCompile(`켜|기동|가동|시작|전원올려`),
		"vm.stop":   regexp.MustCompile(`꺼|중지|중단|종료|정지|전원내려`),
		"vm.reboot": regexp.MustCompile(`재부팅|재기동|재시작|리부팅|다시시작`),
	}
	nodeName     = regexp.MustCompile(`(?i)(?:노드|호스트)\s*([a-z0-9_-]+)|([a-z0-9_-]+)\s*(?:노드|호스트)`)
	identifier   = regexp.MustCompile(`(?i)[a-z0-9_-]+`)
	vmMention    = regexp.MustCompile(`(?i)\bvm\b|가상\s*머신|인스턴스`)
	bootDiskName = regexp.MustCompile(`(?i)(?:부팅|부트)\s*(?:raw\s*)?디스크(?:는|로|를|:|=)?\s*([a-z][a-z0-9_-]*)`)
	ambiguous    = regexp.MustCompile(`(?:안|못)(?:켜|꺼|해|시작|중지|바꿔|만들)|(?:켜|꺼|중지하|시작하|만들|생성하|변경하|바꾸)고|[0-9]+(?:대|개)(?:의)?(?:vm|가상머신|인스턴스)|(?:cpu|코어|메모리|램|ram|디스크|용량)(?:를|을|는|:|=)?-[0-9]|[0-9]+(?:gb|기가|mb|gib|mib|코어)(?:씩|만큼|추가|더)|[0-9]+(?:gb|기가|mb|gib|mib|코어)(?:에서|부터)|(?:\d|[가-힣])\s*[,;]\s*(?:[a-z]|[가-힣])`)
	cpuAmount    = regexp.MustCompile(`(?i)(?:\bv?cpu|코어)(?:는|를|가|수|:|=)?\s*([0-9]+)(?:\s*(?:개|코어))?|\b([0-9]+)\s*(?:코어|v?cpu\b|cores?\b)`)
	sizeAmount   = regexp.MustCompile(`(?i)(?:(램|메모리|ram|디스크|볼륨|용량|크기)(?:는|를|을|가|:|=)?\s*)?([0-9]+(?:\.[0-9]+)?)\s*(gib|gb|기가(?:바이트)?|mib|mb|메가(?:바이트)?)`)
)

func assistant(w http.ResponseWriter, r *http.Request) {
	var input struct {
		Text string `json:"text"`
	}
	if readLimitedJSON(r, &input, 4096) != nil || strings.TrimSpace(input.Text) == "" || len([]rune(input.Text)) > 300 {
		fail(w, 400, "요청을 1~300자로 입력하세요.")
		return
	}
	cmd, message := parseAssistant(input.Text)
	if message != "" {
		fail(w, 422, message)
		return
	}
	writeJSON(w, 200, cmd)
}

func parseAssistant(text string) (assistantCommand, string) {
	const unclear = "한 번에 한 가지 요청을 입력하세요. 대상 이름과 작업을 명확히 적어 주세요."
	compact := strings.ToLower(spaces.ReplaceAllString(text, ""))
	if unsupported.MatchString(compact) || ambiguous.MatchString(compact) || strings.ContainsAny(text, "\r\n") {
		return assistantCommand{}, unclear
	}
	cmd := assistantCommand{Action: remuIntent.predict(text)}
	if menu, ok := parseMenu(text, compact, cmd.Action); ok {
		return menu, ""
	}
	if unsupportedVM.MatchString(compact) {
		return assistantCommand{}, unclear
	}
	if cmd.Action == "reject" {
		return assistantCommand{}, unclear
	}
	if strings.Contains(compact, "raw") && strings.Contains(compact, "rbd") {
		return assistantCommand{}, unclear
	}
	if strings.Contains(compact, "rbd") {
		cmd.Kind = "rbd"
	} else if strings.Contains(compact, "raw") {
		cmd.Kind = "raw"
	}
	if cmd.Kind == "rbd" && nodeName.MatchString(text) {
		return assistantCommand{}, unclear
	}
	if strings.HasPrefix(cmd.Action, "disk.") || strings.HasPrefix(cmd.Action, "vm.") {
		if match := nodeName.FindStringSubmatch(text); match != nil {
			cmd.Node = match[1] + match[2]
			if !validName(cmd.Node) || len(cmd.Node) > 48 {
				return assistantCommand{}, unclear
			}
			text = strings.Replace(text, match[0], " ", 1)
		}
	}
	if cmd.Action == "vm.create" {
		if match := bootDiskName.FindStringSubmatch(text); match != nil {
			cmd.BootDisk = match[1]
			if !validName(cmd.BootDisk) || len(cmd.BootDisk) > 48 {
				return assistantCommand{}, unclear
			}
			text = strings.Replace(text, match[0], " ", 1)
		}
	}
	var err string
	text, err = cmd.quantities(text)
	if err != "" {
		return assistantCommand{}, err
	}
	for _, value := range identifier.FindAllString(text, -1) {
		switch strings.ToLower(value) {
		case "vm", "raw", "rbd", "lan", "remu", "cpu", "vcpu", "ram", "gb", "gib", "mb", "mib":
			continue
		}
		if cmd.Name != "" || !validName(value) || len(value) > 48 {
			return assistantCommand{}, unclear
		}
		cmd.Name = value
	}
	if cmd.Name != "" {
		switch cmd.Action {
		case "vm.list":
			cmd.Action = "vm.status"
		case "node.list":
			cmd.Action = "node.status"
		case "disk.list":
			cmd.Action = "disk.status"
		}
	}
	if cmd.Action == "vm.list" {
		switch {
		case strings.Contains(compact, "실행중") || strings.Contains(compact, "가동중") || strings.Contains(compact, "켜진"):
			cmd.State = "running"
		case strings.Contains(compact, "중지된") || strings.Contains(compact, "정지된") || strings.Contains(compact, "꺼진"):
			cmd.State = "stopped"
		case strings.Contains(compact, "실패한"):
			cmd.State = "failed"
		}
	}
	if strings.HasSuffix(cmd.Action, ".list") || strings.HasSuffix(cmd.Action, ".status") {
		if cmd.CPUs+cmd.Memory+cmd.Size != 0 || createVerb.MatchString(compact) || updateVerb.MatchString(compact) || (cmd.Action == "cluster.status" && cmd.Name != "") {
			return assistantCommand{}, unclear
		}
		if cmd.Action == "cluster.status" || strings.HasSuffix(cmd.Action, ".list") || cmd.Name != "" {
			return cmd, ""
		}
	}
	if cmd.Name == "" {
		return assistantCommand{}, "대상 이름을 영문, 숫자, 하이픈 또는 밑줄로 입력하세요."
	}
	if strings.ContainsAny(text, "?？") || strings.Contains(compact, "상태") || strings.Contains(compact, "조회") {
		return assistantCommand{}, unclear
	}
	switch cmd.Action {
	case "vm.create", "disk.create":
		if !createVerb.MatchString(compact) || updateVerb.MatchString(compact) {
			return assistantCommand{}, unclear
		}
	case "vm.update", "disk.resize":
		if !updateVerb.MatchString(compact) || createVerb.MatchString(compact) {
			return assistantCommand{}, unclear
		}
	case "vm.start", "vm.stop", "vm.reboot":
		if !powerVerb[cmd.Action].MatchString(compact) || cmd.CPUs+cmd.Memory+cmd.Size != 0 || createVerb.MatchString(compact) || strings.Contains(compact, "디스크") {
			return assistantCommand{}, unclear
		}
		return cmd, ""
	default:
		return assistantCommand{}, unclear
	}
	if strings.HasPrefix(cmd.Action, "disk.") {
		if cmd.Size == 0 || cmd.Memory != 0 || cmd.CPUs != 0 || vmMention.MatchString(text) || cmd.Kind == "rbd" && cmd.Node != "" {
			return assistantCommand{}, "디스크 이름과 최종 용량을 입력하세요. 예를 들어 RAW 디스크 data 30GB로 확장"
		}
	} else if cmd.Action == "vm.create" {
		if (cmd.Size == 0) == (cmd.BootDisk == "") || cmd.CPUs == 0 || cmd.Memory == 0 || cmd.Kind == "rbd" {
			return assistantCommand{}, "VM 이름, CPU, 메모리와 새 RAW 디스크 용량 또는 기존 부팅 디스크 이름을 입력하세요."
		}
	} else if cmd.Size != 0 || cmd.CPUs+cmd.Memory == 0 {
		return assistantCommand{}, "변경할 CPU 코어 수 또는 메모리 용량을 입력하세요."
	}
	return cmd, ""
}

func (cmd *assistantCommand) quantities(text string) (string, string) {
	const invalid = "CPU는 1~16코어, 메모리는 256~65536MiB, 디스크는 1~128GiB 정수로 입력하세요."
	for _, match := range cpuAmount.FindAllStringSubmatch(text, -1) {
		n, err := strconv.Atoi(match[1] + match[2])
		if err != nil || n < 1 || n > 16 || cmd.CPUs != 0 {
			return "", invalid
		}
		cmd.CPUs = n
	}
	text = cpuAmount.ReplaceAllString(text, " ")
	for _, match := range sizeAmount.FindAllStringSubmatch(text, -1) {
		n, err := strconv.ParseFloat(match[2], 64)
		if err != nil || n <= 0 {
			return "", invalid
		}
		unit := strings.ToLower(match[3])
		if !strings.HasPrefix(unit, "m") && !strings.HasPrefix(unit, "메가") {
			n *= 1024
		}
		field := strings.ToLower(match[1])
		disk := field == "디스크" || field == "볼륨" || field == "용량" || field == "크기" || (field == "" && strings.HasPrefix(cmd.Action, "disk."))
		if disk {
			if cmd.Size != 0 || n > 128*1024 || math.Mod(n, 1024) != 0 {
				return "", invalid
			}
			cmd.Size = int(n / 1024)
		} else {
			if cmd.Memory != 0 || n < 256 || n > 65536 || math.Trunc(n) != n {
				return "", invalid
			}
			cmd.Memory = int(n)
		}
	}
	return sizeAmount.ReplaceAllString(text, " "), ""
}
