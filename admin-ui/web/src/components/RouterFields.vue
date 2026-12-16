<script setup>
import { computed, ref, watch } from 'vue'
import { ipv4Number, parseSubnet } from '../resourceAddresses'

const props = defineProps({
  catalogs: { type: Object, required: true },
  initial: { type: Object, default: null },
})
let nextRow = 0
function interfaceRow(entry = {}) {
  return { row: ++nextRow, lan: entry.lan ?? '', gateway: entry.gateway ?? '', advertise: entry.advertise_routes ?? true }
}
function ruleRow(entry = {}) {
  return {
    row: ++nextRow, from: entry.from ?? '', to: entry.to ?? '', protocol: entry.protocol ?? 'tcp',
    port: entry.port ?? '', action: entry.action ?? 'allow', source: entry.source ?? '',
    destination: entry.destination ?? '', filtersOpen: Boolean(entry.source || entry.destination),
  }
}
const owner = ref(props.initial?.owner_node ?? '')
const interfaces = ref(props.initial?.interfaces?.length ? props.initial.interfaces.map(interfaceRow) : [interfaceRow()])
const rules = ref((props.initial?.rules ?? []).map(ruleRow))
const eligibleNodes = computed(() => (props.catalogs.nodes ?? []).filter(node => node.underlay_ip))
const availableLans = computed(() => (props.catalogs.networks ?? []).filter(network => network.kind === 'overlay' && !network.nat?.enabled))
const selectedLans = computed(() => [...new Set(interfaces.value.map(entry => entry.lan).filter(Boolean))])

watch(eligibleNodes, nodes => {
  if (!owner.value && nodes.length === 1) owner.value = nodes[0].name
})

function optionsFor(entry) {
  return availableLans.value.filter(network => network.name === entry.lan || !selectedLans.value.includes(network.name))
}

function moveRule(index, step) {
  const [rule] = rules.value.splice(index, 1)
  rules.value.splice(index + step, 0, rule)
}

function checkRuleAddress(value, lan, label) {
  if (!value) return
  const range = parseSubnet(value.includes('/') ? value : `${value}/32`)
  const network = availableLans.value.find(entry => entry.name === lan)
  const attached = network && parseSubnet(network.cidr)
  if (!range || (attached && (range.start < attached.start || range.end > attached.end))) {
    throw new Error(`${label} 주소를 연결된 LAN에 속하는 IPv4 주소 또는 CIDR로 입력하세요.`)
  }
}

function payload() {
  if (props.catalogs.nodes && !eligibleNodes.value.some(node => node.name === owner.value)) {
    throw new Error('라우터를 실행할 노드를 선택하세요.')
  }
  const seen = new Set()
  const subnets = []
  const attached = interfaces.value.map(entry => {
    if (!entry.lan || seen.has(entry.lan)) throw new Error('연결할 LAN을 중복 없이 선택하세요.')
    seen.add(entry.lan)
    const network = availableLans.value.find(item => item.name === entry.lan)
    if (props.catalogs.networks && !network) throw new Error('NAT가 꺼진 LAN을 선택하세요.')
    const subnet = network && parseSubnet(network.cidr)
    if (subnet) {
      if (subnets.some(range => range.start <= subnet.end && range.end >= subnet.start)) {
        throw new Error('라우터에 연결하는 LAN의 주소 대역이 서로 겹칠 수 없습니다.')
      }
      subnets.push(subnet)
    }
    if (entry.gateway) {
      const address = ipv4Number(entry.gateway)
      if (address === null || (subnet && (address <= subnet.start || address >= subnet.end))) {
        throw new Error(`${entry.lan}의 게이트웨이는 해당 LAN에서 사용할 수 있는 IPv4 주소여야 합니다.`)
      }
    }
    return { lan: entry.lan, advertise_routes: entry.advertise, ...(entry.gateway && { gateway: entry.gateway }) }
  })
  const firewall = rules.value.map((rule, index) => {
    if (!seen.has(rule.from) || !seen.has(rule.to) || rule.from === rule.to) {
      throw new Error(`방화벽 규칙 ${index + 1}의 출발지와 목적지에 서로 다른 연결 LAN을 선택하세요.`)
    }
    checkRuleAddress(rule.source, rule.from, `규칙 ${index + 1}의 출발지`)
    checkRuleAddress(rule.destination, rule.to, `규칙 ${index + 1}의 목적지`)
    return {
      from: rule.from, to: rule.to, protocol: rule.protocol, action: rule.action,
      ...(rule.protocol !== 'icmp' && rule.port !== '' && { port: rule.port }),
      ...(rule.source && { source: rule.source }),
      ...(rule.destination && { destination: rule.destination }),
    }
  })
  return { owner_node: owner.value, interfaces: attached, rules: firewall }
}

defineExpose({ payload })
</script>

<template>
  <label>라우터 실행 노드
    <select v-model="owner" aria-label="라우터 실행 노드" required>
      <option value="" disabled>노드 선택</option>
      <option v-if="owner && !eligibleNodes.some(node => node.name === owner)" :value="owner">{{ owner }} (저장된 노드)</option>
      <option v-for="node in eligibleNodes" :key="node.name" :value="node.name">
        {{ node.name }} · {{ node.underlay_ip }}{{ node.state !== 'ready' ? ' (준비 대기)' : '' }}
      </option>
    </select>
  </label>
  <fieldset class="router-section">
    <legend>연결할 LAN</legend>
    <p class="muted form-note">NAT가 꺼진 LAN을 연결하세요. 비워 둔 게이트웨이 주소는 LAN의 첫 호스트 주소를 사용합니다.</p>
    <p v-if="!availableLans.length" class="muted form-note">선택 가능한 LAN이 없습니다. 네트워크 화면에서 NAT를 끈 LAN을 먼저 등록할 수 있습니다.</p>
    <fieldset v-for="(entry, index) in interfaces" :key="entry.row" class="router-entry">
      <legend>연결 {{ index + 1 }}</legend>
      <div class="field-grid">
        <label>LAN
          <select v-model="entry.lan" :aria-label="`연결 ${index + 1} LAN`" required>
            <option value="" disabled>LAN 선택</option>
            <option v-if="entry.lan && !availableLans.some(network => network.name === entry.lan)" :value="entry.lan">{{ entry.lan }} (저장된 LAN)</option>
            <option v-for="network in optionsFor(entry)" :key="network.name" :value="network.name">{{ network.name }} · {{ network.cidr }}</option>
          </select>
        </label>
        <label>게이트웨이 IPv4
          <input v-model.trim="entry.gateway" maxlength="15" placeholder="자동 지정">
        </label>
      </div>
      <div class="entry-actions">
        <label class="inline-check"><input v-model="entry.advertise" type="checkbox"> DHCP로 다른 LAN 경로 알림</label>
        <button class="button small" type="button" :disabled="interfaces.length <= 1" @click="interfaces.splice(index, 1)">LAN 제거</button>
      </div>
    </fieldset>
    <button class="button small" type="button" :disabled="interfaces.length >= Math.min(16, availableLans.length)"
      @click="interfaces.push(interfaceRow())">LAN 추가</button>
  </fieldset>

  <fieldset class="router-section">
    <legend>방화벽 규칙</legend>
    <p class="muted form-note">위에서부터 처음 일치하는 규칙을 적용합니다. 일치하는 규칙이 없는 새 연결은 차단됩니다.</p>
    <fieldset v-for="(rule, index) in rules" :key="rule.row" class="router-entry">
      <legend>규칙 {{ index + 1 }}</legend>
      <div class="field-grid">
        <label>출발지 LAN
          <select v-model="rule.from" :aria-label="`규칙 ${index + 1} 출발지 LAN`" required>
            <option value="" disabled>출발지 선택</option>
            <option v-if="rule.from && !selectedLans.includes(rule.from)" :value="rule.from">{{ rule.from }} (연결 필요)</option>
            <option v-for="item in selectedLans" :key="item" :value="item" :disabled="item === rule.to">{{ item }}</option>
          </select>
        </label>
        <label>목적지 LAN
          <select v-model="rule.to" :aria-label="`규칙 ${index + 1} 목적지 LAN`" required>
            <option value="" disabled>목적지 선택</option>
            <option v-if="rule.to && !selectedLans.includes(rule.to)" :value="rule.to">{{ rule.to }} (연결 필요)</option>
            <option v-for="item in selectedLans" :key="item" :value="item" :disabled="item === rule.from">{{ item }}</option>
          </select>
        </label>
        <label>프로토콜
          <select v-model="rule.protocol" :aria-label="`규칙 ${index + 1} 프로토콜`">
            <option value="tcp">TCP</option><option value="udp">UDP</option><option value="icmp">ICMP (ping)</option>
          </select>
        </label>
        <label>동작
          <select v-model="rule.action" :aria-label="`규칙 ${index + 1} 동작`">
            <option value="allow">허용</option><option value="deny">차단</option>
          </select>
        </label>
        <label v-if="rule.protocol !== 'icmp'">목적지 포트
          <input v-model.number="rule.port" type="number" min="1" max="65535" step="1" placeholder="모든 포트">
        </label>
      </div>
      <details :open="rule.filtersOpen" @toggle="rule.filtersOpen = $event.target.open">
        <summary>IP 주소로 범위 좁히기</summary>
        <div class="field-grid">
          <label>출발지 IPv4 또는 CIDR<input v-model.trim="rule.source" maxlength="18" placeholder="출발지 LAN 전체"></label>
          <label>목적지 IPv4 또는 CIDR<input v-model.trim="rule.destination" maxlength="18" placeholder="목적지 LAN 전체"></label>
        </div>
      </details>
      <div class="actions">
        <button v-if="rules.length > 1" class="button small" type="button" :disabled="index === 0" @click="moveRule(index, -1)">위로</button>
        <button v-if="rules.length > 1" class="button small" type="button" :disabled="index === rules.length - 1" @click="moveRule(index, 1)">아래로</button>
        <button class="button small" type="button" @click="rules.splice(index, 1)">규칙 제거</button>
      </div>
    </fieldset>
    <button class="button small" type="button" :disabled="selectedLans.length < 2" @click="rules.push(ruleRow())">규칙 추가</button>
  </fieldset>
</template>

<style scoped>
.router-section { margin: 0 0 18px; padding: 0; border: 0; min-width: 0; }
.router-section > legend { padding: 0; margin-bottom: 9px; font-size: 14px; font-weight: 800; }
.router-entry { min-width: 0; border: 1px solid #e1e8f2; padding: 12px; border-radius: 8px; margin: 0 0 12px; }
.router-entry > legend { color: #53667c; padding: 0 4px; font-size: 12px; }
.entry-actions { display: flex; align-items: center; flex-wrap: wrap; justify-content: space-between; gap: 8px; }
</style>
