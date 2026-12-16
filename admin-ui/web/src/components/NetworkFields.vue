<script setup>
import { computed, ref, watch } from 'vue'
import { ipv4Text, parseSubnet } from '../resourceAddresses'

const props = defineProps({ catalogs: { type: Object, required: true } })
const cidr = ref('')
const nat = ref(false), owner = ref(''), mtu = ref('')
const networks = computed(() => props.catalogs.networks ?? [])
const eligibleNodes = computed(() => (props.catalogs.nodes ?? []).filter(node => node.underlay_ip))
const defaultMtu = computed(() => networks.value.find(network => network.name === 'default')?.mtu ?? 1450)
const subnet = computed(() => parseSubnet(cidr.value))
const suggestion = computed(() => {
  if (!props.catalogs.networks) return ''
  const used = networks.value.map(network => parseSubnet(network.cidr)).filter(Boolean)
  for (let part = 20; part < 255; part++) {
    const candidate = `10.42.${part}.0/24`
    const { start, end } = parseSubnet(candidate)
    if (!used.some(range => range.start <= end && range.end >= start)) return candidate
  }
  return ''
})

watch(suggestion, value => { if (!cidr.value) cidr.value = value }, { immediate: true })
watch([nat, eligibleNodes], () => {
  if (nat.value && !owner.value && eligibleNodes.value.length === 1) owner.value = eligibleNodes.value[0].name
})

function payload() {
  const range = subnet.value
  if (!range || range.prefix < 1 || range.prefix > 30) {
    throw new Error('네트워크 시작 주소와 /1~30 범위의 프리픽스를 입력하세요. 예: 10.42.20.0/24')
  }
  const first = range.start >>> 24
  const last = range.end >>> 24
  if (first === 0 || last >= 224 || (first <= 127 && last >= 127)) {
    throw new Error('LAN에서 사용할 수 있는 유니캐스트 IPv4 대역을 입력하세요.')
  }
  if (nat.value && !eligibleNodes.value.some(node => node.name === owner.value)) {
    throw new Error('NAT 게이트웨이를 실행할 노드를 선택하세요.')
  }
  return {
    kind: 'overlay',
    cidr: cidr.value,
    mtu: mtu.value === '' ? defaultMtu.value : mtu.value,
    nat: nat.value ? { enabled: true, owner_node: owner.value } : { enabled: false },
  }
}

defineExpose({ payload })
</script>

<template>
  <label>IPv4 주소 대역 (CIDR)
    <input v-model.trim="cidr" required maxlength="18" placeholder="예: 10.42.20.0/24">
  </label>
  <div v-if="suggestion && suggestion !== cidr" class="actions form-note">
    <button type="button" class="button small" @click="cidr = suggestion">제안 대역 사용 · {{ suggestion }}</button>
  </div>
  <label class="inline-check"><input v-model="nat" type="checkbox"> NAT 사용</label>
  <p class="muted form-note">외부 통신이나 포트 포워딩에 사용할 LAN은 NAT를 켜세요. 가상 라우터에 연결할 LAN은 NAT를 끄세요.</p>
  <label v-if="nat">게이트웨이 노드
    <select v-model="owner" aria-label="게이트웨이 노드" required>
      <option value="" disabled>노드 선택</option>
      <option v-for="node in eligibleNodes" :key="node.name" :value="node.name">
        {{ node.name }} · {{ node.underlay_ip }}{{ node.state !== 'ready' ? ' (준비 대기)' : '' }}
      </option>
    </select>
  </label>
  <p v-if="nat && !eligibleNodes.length" class="muted form-note">NAT를 사용하려면 호스트 통신 주소가 등록된 노드가 필요합니다.</p>
  <p v-if="nat && subnet" class="muted form-note">게이트웨이 주소 {{ ipv4Text(subnet.start + 1) }}</p>
  <details>
    <summary>고급 네트워크 설정</summary>
    <label>MTU (바이트)
      <input v-model.number="mtu" type="number" min="576" max="9000" step="1" :placeholder="String(defaultMtu)">
    </label>
  </details>
</template>
