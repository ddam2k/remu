<script setup>
import { computed, ref, watch } from 'vue'
import { remu,groupAccess,ownershipHeaders } from '../api'
import { useSnapshotDemand } from '../snapshotDemand'

const props = defineProps({ catalogs: { type: Object, required: true }, ownerGroup:String })
const lan = ref(''), guestPort = ref('')
const sourceChoice = ref(''), snapshotId = ref(''), sourceNode = ref('')
const rawImages = ref([]), disk = ref(''), rawLoading = ref(false), rawError = ref('')
const firmware = ref('uefi'), cpus = ref(1), memory = ref(2048), customBoot = ref('')
const liveSnapshot = ref(true), kernel = ref(''), initrd = ref(''), append = ref('')
const min = ref(1), max = ref(4), connections = ref(20), cpuPercent = ref(65), memoryPercent = ref(0)
const scaleMode=ref('manual'), replicas=ref(1)
const readinessPort = ref(''), requestTimeout = ref(120), scaleInDelay = ref(120)
const readinessType = ref('tcp_connect'), readinessPath = ref('/health')

const overlayLans = computed(() => (props.catalogs.networks ?? []).filter(network => network.kind === 'overlay'))
const availableNodes = computed(() => props.catalogs.nodes ?? [])
const snapshots = computed(() => (props.catalogs.snapshots ?? [])
  .filter(snapshot => snapshot.state === 'complete' && !snapshot.system_managed && snapshot.node &&
    (!props.catalogs.nodes || availableNodes.value.some(node => node.name === snapshot.node)))
  .sort((a, b) => b.created_at_unix_ms - a.created_at_unix_ms))
const source = computed({
  get: () => sourceChoice.value || (props.catalogs.snapshots && !snapshots.value.length ? 'disk' : 'snapshot'),
  set: value => { sourceChoice.value = value },
})
const selectedSnapshot = computed(() => snapshots.value.find(snapshot => snapshot.id === snapshotId.value))
const snapshotDemand = useSnapshotDemand(selectedSnapshot, computed(() => props.ownerGroup))
const requested = computed(() => {
  const count = Number(scaleMode.value==='manual'?replicas.value:min.value)
  if (count === 0) return { cpus:0, memory_mib:0, disk_bytes:0, vms:0 }
  let demand = snapshotDemand.value
  if (source.value !== 'snapshot') {
    try {
      const boot = bootSettings()
      demand = { cpus:boot.cpus??1, memory_mib:boot.memory_mib??2048,
        disk_bytes:boot.disk?rawImages.value.find(image => image.path === boot.disk)?.size_bytes:0 }
    } catch { demand = null }
  }
  const estimate = key => demand?.[key] == null ? null : demand[key] * count
  return { cpus:estimate('cpus'), memory_mib:estimate('memory_mib'), disk_bytes:estimate('disk_bytes'), vms:count }
})

watch(overlayLans, networks => {
  if (!lan.value && networks.length === 1) lan.value = networks[0].name
})
watch(availableNodes, nodes => {
  if (!sourceNode.value && nodes.length === 1) sourceNode.value = nodes[0].name
})

let rawRequest = 0
watch([source, sourceNode], async ([type, node], [, previousNode]) => {
  const request = ++rawRequest
  if (node !== previousNode) disk.value = ''
  rawImages.value = []
  rawError.value = ''
  rawLoading.value = type !== 'snapshot' && Boolean(node)
  if (!rawLoading.value) return
  try {
    const images = await remu(`storage/raw/${encodeURIComponent(node)}`,{headers:ownershipHeaders(props.ownerGroup)})
    if (request === rawRequest) rawImages.value = images.filter(image => !image.overlay_base&&(!groupAccess.enabled||image.group_use===true))
  } catch (e) {
    if (request === rawRequest) rawError.value = e.message
  } finally {
    if (request === rawRequest) rawLoading.value = false
  }
})

function bootSettings() {
  if (source.value === 'custom') {
    let boot
    try { boot = JSON.parse(customBoot.value) }
    catch { throw new Error('부팅 설정에 올바른 JSON 객체를 입력하세요.') }
    if (!boot || typeof boot !== 'object' || Array.isArray(boot)) {
      throw new Error('부팅 설정에 올바른 JSON 객체를 입력하세요.')
    }
    return boot
  }
  if (!disk.value.startsWith('/')) throw new Error('원본 노드의 RAW 디스크를 선택하거나 절대 경로를 입력하세요.')
  return {
    disk: disk.value,
    firmware: firmware.value,
    disk_controller: 'virtio-blk',
    nic: 'virtio-net',
    cpus: cpus.value,
    memory_mib: memory.value,
    ...(liveSnapshot.value && { kernel:kernel.value, initrd:initrd.value, append:append.value }),
  }
}

function payload() {
  const minimum=scaleMode.value==='manual'?replicas.value:min.value
  const maximum=scaleMode.value==='manual'?replicas.value:max.value
  if (minimum > maximum) throw new Error('최소 VM 수는 최대 VM 수보다 클 수 없습니다.')
  if (liveSnapshot.value && minimum < 1) throw new Error('실행 상태 복제는 최소 VM 수가 1대 이상이어야 합니다.')
  let template
  if (source.value === 'snapshot') {
    if (!selectedSnapshot.value) throw new Error('완료된 스냅샷을 선택하세요.')
    template = { source_node: selectedSnapshot.value.node, snapshot_id: selectedSnapshot.value.id }
  } else {
    if (!sourceNode.value) throw new Error('부팅 파일이 있는 원본 노드를 선택하세요.')
    template = { source_node: sourceNode.value, boot: bootSettings() }
  }
  return {
    lan: lan.value, protocol: 'tcp', guest_port: guestPort.value, ...template,
    live_snapshot:liveSnapshot.value,
    readiness: { type:readinessType.value, port:readinessPort.value || guestPort.value,
      ...(readinessType.value === 'http_get' && { path:readinessPath.value }) },
    autoscale: {
      min: minimum, max: maximum, connections_per_second: scaleMode.value==='auto'?connections.value:0,
      cpu_target_percent: scaleMode.value==='auto'?cpuPercent.value:0, memory_target_percent: scaleMode.value==='auto'?memoryPercent.value:0,
      request_timeout_secs: requestTimeout.value, scale_in_delay_secs: scaleInDelay.value,
    },
  }
}

defineExpose({ payload, requested })
</script>

<template>
  <div class="field-grid">
    <label>서비스 LAN
      <select v-model="lan" aria-label="서비스 LAN" required>
        <option value="" disabled>LAN 선택</option>
        <option v-for="network in overlayLans" :key="network.name" :value="network.name">{{ network.name }} · {{ network.cidr }}</option>
      </select>
    </label>
    <label>게스트 TCP 포트
      <input v-model.number="guestPort" type="number" min="1" max="65535" step="1" required placeholder="예: 80">
    </label>
  </div>

  <fieldset class="service-section">
    <legend>VM 원본</legend>
    <label class="inline-check"><input v-model="liveSnapshot" type="checkbox"> 실행 상태 복제 (RAM · 디스크 CoW)</label>
    <p v-if="liveSnapshot" class="muted form-note">최초 VM이 헬스체크를 통과하면 실행 상태 스냅샷을 생성하고 모든 멤버를 같은 노드에서 복원합니다. CUDA/GPU와 펌웨어 부팅은 지원하지 않습니다.</p>
    <label>부팅 원본 유형
      <select v-model="source" aria-label="부팅 원본 유형">
        <option value="snapshot">스냅샷</option>
        <option value="disk">RAW 부팅 디스크</option>
        <option value="custom">직접 구성한 부팅 설정 (고급)</option>
      </select>
    </label>
    <template v-if="source === 'snapshot'">
      <label>스냅샷
        <select v-model="snapshotId" aria-label="스냅샷" required>
          <option value="" disabled>완료된 스냅샷 선택</option>
          <option v-for="snapshot in snapshots" :key="`${snapshot.node}/${snapshot.id}`" :value="snapshot.id">
            {{ snapshot.vm_name || 'VM 이름 미기록' }} · {{ snapshot.node }} · {{ snapshot.id }}
          </option>
        </select>
      </label>
      <p v-if="!snapshots.length" class="muted form-note">선택할 수 있는 완료 스냅샷이 없습니다. VM 상세 화면에서 스냅샷을 만들거나 RAW 부팅 디스크를 선택하세요.</p>
      <p v-else-if="selectedSnapshot" class="muted form-note">원본 노드 {{ selectedSnapshot.node }}</p>
    </template>
    <template v-else>
      <label>원본 노드
        <select v-model="sourceNode" aria-label="원본 노드" required>
          <option value="" disabled>노드 선택</option>
          <option v-for="node in availableNodes" :key="node.name" :value="node.name">{{ node.name }}{{ node.state !== 'ready' ? ' (준비 대기)' : '' }}</option>
        </select>
      </label>
      <template v-if="source === 'disk'">
        <label v-if="rawImages.length">관리형 RAW 디스크
          <select :value="rawImages.some(image => image.path === disk) ? disk : ''" aria-label="관리형 RAW 디스크"
            @change="disk = $event.target.value">
            <option value="">경로 직접 입력</option>
            <option v-for="image in rawImages" :key="image.path" :value="image.path">{{ image.name }}</option>
          </select>
        </label>
        <p v-if="rawLoading" class="muted form-note" role="status">RAW 디스크를 불러오는 중…</p>
        <p v-if="rawError" class="muted form-note">RAW 목록을 불러오지 못했습니다. 경로를 직접 입력할 수 있습니다.</p>
        <label>부팅 디스크 절대 경로
          <input v-model.trim="disk" required placeholder="/var/lib/remu/volumes/template.raw">
        </label>
        <template v-if="liveSnapshot">
          <label>직접 부팅 커널<input v-model.trim="kernel" required placeholder="/var/lib/remu/kernel"></label>
          <label>initrd<input v-model.trim="initrd"></label>
          <label>커널 인수<input v-model.trim="append"></label>
        </template>
        <p class="muted form-note">실행 중인 VM에 쓰기 연결된 RAW는 템플릿으로 복사할 수 없습니다.</p>
        <details>
          <summary>펌웨어와 VM 자원</summary>
          <div class="field-grid">
            <label>펌웨어
              <select v-model="firmware" aria-label="펌웨어"><option value="uefi">UEFI</option><option value="bios">BIOS</option></select>
            </label>
            <label>vCPU<input v-model.number="cpus" required type="number" min="1" max="16" step="1"></label>
            <label>메모리 (MiB)<input v-model.number="memory" required type="number" min="256" max="65536" step="1"></label>
          </div>
        </details>
      </template>
      <label v-else>부팅 설정 JSON
        <textarea v-model="customBoot" class="mono custom-boot" rows="5" required spellcheck="false"
          placeholder='{"disk":"/srv/remu/template.raw","firmware":"uefi","disk_controller":"virtio-blk"}'></textarea>
      </label>
    </template>
  </fieldset>

  <fieldset class="service-section">
    <legend>VM 대수</legend>
    <label>확장 방식<select v-model="scaleMode"><option value="manual">고정 리플리카</option><option value="auto">자동 확장</option></select></label>
    <label v-if="scaleMode==='manual'">리플리카 수<input v-model.number="replicas" required type="number" min="1" max="128" step="1"></label>
    <div v-else class="field-grid">
      <label>최소 VM 수<input v-model.number="min" required type="number" :min="liveSnapshot ? 1 : 0" :max="max || 128" step="1"></label>
      <label>최대 VM 수<input v-model.number="max" required type="number" min="1" max="128" step="1"></label>
    </div>
    <div class="field-grid">
      <label>헬스체크 방식<select v-model="readinessType"><option value="tcp_connect">TCP 연결</option><option value="http_get">HTTP GET (2xx)</option></select></label>
      <label>헬스체크 포트<input v-model.number="readinessPort" type="number" min="1" max="65535" step="1" placeholder="게스트 TCP 포트 사용"></label>
      <label v-if="readinessType === 'http_get'">헬스체크 경로<input v-model.trim="readinessPath" required placeholder="/health"></label>
    </div>
    <details v-if="scaleMode==='auto'">
      <summary>자동 확장과 상태 확인 설정</summary>
      <p class="muted form-note">연결·CPU·메모리 기준에 0을 입력하면 해당 기준을 사용하지 않습니다.</p>
      <div class="field-grid">
        <label>연결 기준 (초당)<input v-model.number="connections" required type="number" min="0" max="4294967295" step="1"></label>
        <label>CPU 기준 (%)<input v-model.number="cpuPercent" required type="number" min="0" max="100" step="1"></label>
        <label>메모리 기준 (%)<input v-model.number="memoryPercent" required type="number" min="0" max="100" step="1"></label>
        <label>요청 대기 시간 (초)<input v-model.number="requestTimeout" required type="number" min="1" max="4294967295" step="1"></label>
        <label>VM 축소 대기 (초)<input v-model.number="scaleInDelay" required type="number" min="1" max="4294967295" step="1"></label>
      </div>
    </details>
  </fieldset>
</template>

<style scoped>
.service-section { margin: 0 0 16px; padding: 0; border: 0; min-width: 0; }
.service-section > legend { padding: 0; margin-bottom: 9px; font-size: 14px; font-weight: 800; }
.custom-boot { line-height: 1.55; }
</style>
