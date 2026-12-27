<script setup>
import { computed, ref, watch } from 'vue'
import { vmStateLabel } from '../vmOperations'
import { remu, groupAccess, ownershipHeaders } from '../api'
import { useSnapshotDemand } from '../snapshotDemand'
import { policyLabel } from '../serviceScale'

const props = defineProps({ catalogs: { type: Object, required: true }, ownerGroup: String, initial: Object })
const lan = ref(props.initial?.lan ?? ''), guestPort = ref(props.initial?.guest_port ?? '')
const vmIds = ref([...(props.initial?.vm_ids ?? [])])
const vmMode = ref(props.initial?.source_vm_id ? 'clone' : 'direct')
const sourceVM = ref(props.initial?.source_vm_id ?? '')
const source = ref('vm'), snapshotId = ref(''), sourceNode = ref('')
const versions = ref([]), versionId = ref(''), imageCPUs = ref(1), imageMemory = ref(512)
const selectedImage = computed(() => versions.value.find(item => item.image_version_id === versionId.value))
watch(() => props.ownerGroup, async group => {
  versions.value = []; versionId.value = ''
  if (props.initial || (groupAccess.enabled && !group)) return
  const result = await remu('container-images', {headers: ownershipHeaders(group)}).catch(() => [])
  if (group === props.ownerGroup) versions.value = result.filter(item => item.resolved_image.architecture === 'amd64'
    && (!groupAccess.enabled || item.group_id === group))
}, {immediate:true})
const liveSnapshot = ref(props.initial?.live_snapshot ?? false), customBoot = ref('')
const activePolicy = props.initial?.source_vm_id ? props.initial.autoscale : null
const policy = props.initial?.saved_autoscale ?? activePolicy
const min = ref(policy?.min ?? 1), max = ref(policy?.max || 4)
const connections = ref(policy?.connections_per_second ?? 20)
const cpuPercent = ref(policy?.cpu_target_percent ?? 65), memoryPercent = ref(policy?.memory_target_percent ?? 0)
const scaleMode = ref(activePolicy && activePolicy.min !== activePolicy.max ? 'auto' : 'manual'), replicas = ref(activePolicy?.min ?? 1)
const readinessPort = ref(props.initial?.readiness?.port ?? '')
const requestTimeout = ref(policy?.request_timeout_secs ?? 120), scaleInDelay = ref(policy?.scale_in_delay_secs ?? 120)
const readinessType = ref(props.initial?.readiness?.type ?? 'tcp_connect')
const readinessPath = ref(props.initial?.readiness?.path || '/health')

const overlayLans = computed(() => (props.catalogs.networks ?? []).filter(network => network.kind === 'overlay'))
const availableNodes = computed(() => props.catalogs.nodes ?? [])
const snapshotList = ref(null), snapshotError = ref('')
watch(source, async (mode, _, onCleanup) => {
  if (mode !== 'snapshot' || snapshotList.value) return
  const controller = new AbortController()
  onCleanup(() => controller.abort())
  snapshotError.value = ''
  try {
    const items = await remu('snapshots', { headers: ownershipHeaders(props.ownerGroup), signal: controller.signal })
    snapshotList.value = items.filter(item => !groupAccess.enabled || item.group_use === true)
  } catch (e) {
    if (!controller.signal.aborted) snapshotError.value = e.message
  }
})
const snapshots = computed(() => (snapshotList.value ?? [])
  .filter(snapshot => snapshot.state === 'complete' && !snapshot.system_managed && snapshot.node &&
    (!props.catalogs.nodes || availableNodes.value.some(node => node.name === snapshot.node)))
  .sort((a, b) => b.created_at_unix_ms - a.created_at_unix_ms))
const managedIds = computed(() => new Set((props.catalogs['service-groups'] ?? [])
  .filter(group => !group.vm_ids).flatMap(group => (group.members ?? []).map(member => member.vm_id))))
const choices = computed(() => (props.catalogs.vms ?? []).filter(vm => vm.lan?.address &&
  vm.lan.name === lan.value && !managedIds.value.has(vm.id)))
const cloning = computed(() => source.value === 'vm' && vmMode.value === 'clone')
const direct = computed(() => source.value === 'vm' && !cloning.value)
const selectedVM = computed(() => choices.value.find(vm => vm.id === sourceVM.value))
const canCapture = computed(() => selectedVM.value?.state === 'running' && selectedVM.value.can_snapshot)
watch(sourceVM, () => { liveSnapshot.value = Boolean(canCapture.value) })
watch(vmMode, mode => {
  if (mode === 'clone' && vmIds.value.length === 1) sourceVM.value = vmIds.value[0]
})
watch(source, value => {
  liveSnapshot.value = value === 'image' ? false : value !== 'vm' || Boolean(canCapture.value)
  if (value === 'image') readinessType.value = 'http_get'
})
const selectedSnapshot = computed(() => snapshots.value.find(snapshot => snapshot.id === snapshotId.value))
const snapshotDemand = useSnapshotDemand(selectedSnapshot, computed(() => props.ownerGroup))
const requested = computed(() => {
  if (direct.value) return { cpus: 0, memory_mib: 0, disk_bytes: 0, vms: 0 }
  const count = Number(scaleMode.value==='manual'?replicas.value:min.value)
  if (count === 0) return { cpus:0, memory_mib:0, disk_bytes:0, vms:0 }
  let demand = snapshotDemand.value
  if (cloning.value) {
    demand = selectedVM.value
  } else if (source.value === 'image') {
    demand = {cpus:imageCPUs.value,memory_mib:imageMemory.value,disk_bytes:selectedImage.value?.size_bytes || 0}
  } else if (source.value !== 'snapshot') {
    try {
      const boot = bootSettings()
      demand = { cpus:boot.cpus??1, memory_mib:boot.memory_mib??2048,
        disk_bytes:boot.disk ? null : 0 }
    } catch { demand = null }
  }
  const estimate = key => demand?.[key] == null ? null : demand[key] * count
  return { cpus:estimate('cpus'), memory_mib:estimate('memory_mib'), disk_bytes:estimate('disk_bytes'), vms:count }
})

watch([overlayLans, () => props.catalogs.vms], ([networks, vms]) => {
  if (lan.value) return
  const used = networks.filter(network => vms?.some(vm => vm.lan?.name === network.name))
  if (used.length === 1) lan.value = used[0].name
  else if (networks.length === 1) lan.value = networks[0].name
}, { immediate: true })
watch(availableNodes, nodes => {
  if (!sourceNode.value && nodes.length === 1) sourceNode.value = nodes[0].name
}, { immediate: true })

function bootSettings() {
  let boot
  try { boot = JSON.parse(customBoot.value) }
  catch { throw new Error('부팅 설정에 올바른 JSON 객체를 입력하세요.') }
  if (!boot || typeof boot !== 'object' || Array.isArray(boot)) {
    throw new Error('부팅 설정에 올바른 JSON 객체를 입력하세요.')
  }
  return boot
}

function payload() {
  const service = {
    lan: lan.value, protocol: 'tcp', guest_port: guestPort.value,
    readiness: { type: readinessType.value, port: readinessPort.value || guestPort.value,
      ...(readinessType.value === 'http_get' && { path: readinessPath.value }) },
  }
  if (direct.value) {
    if (!vmIds.value.length || vmIds.value.length > 128) throw new Error('서비스에 연결할 VM을 1~128대 선택하세요.')
    if (vmIds.value.some(id => !choices.value.some(vm => vm.id === id))) {
      throw new Error('선택한 VM의 서비스 LAN과 사용 권한을 확인하세요.')
    }
    return { ...service, vm_ids: [...vmIds.value] }
  }
  const minimum=scaleMode.value==='manual'?replicas.value:min.value
  const maximum=scaleMode.value==='manual'?replicas.value:max.value
  if (minimum > maximum) throw new Error('최소 VM 수는 최대 VM 수보다 클 수 없습니다.')
  if (!cloning.value && liveSnapshot.value && minimum < 1) throw new Error('실행 상태 복제는 최소 VM 수가 1대 이상이어야 합니다.')
  let template
  if (cloning.value) {
    if (!sourceVM.value || (!selectedVM.value && !props.initial)) throw new Error('복제할 원본 VM을 선택하세요.')
    template = { source_vm_id: sourceVM.value }
  } else if (source.value === 'image') {
    if (!selectedImage.value) throw new Error('준비된 이미지 버전을 선택하세요.')
    template = {image_version_id:versionId.value,cpus:imageCPUs.value,memory_mib:imageMemory.value}
  } else if (source.value === 'snapshot') {
    if (!selectedSnapshot.value) throw new Error('완료된 스냅샷을 선택하세요.')
    template = { source_node: selectedSnapshot.value.node, snapshot_id: selectedSnapshot.value.id }
  } else {
    if (!sourceNode.value) throw new Error('부팅 파일이 있는 원본 노드를 선택하세요.')
    template = { source_node: sourceNode.value, boot: bootSettings() }
  }
  return {
    ...service, ...template,
    live_snapshot:liveSnapshot.value,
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
      <select v-model="lan" aria-label="서비스 LAN" required :disabled="!!initial?.source_vm_id" @change="vmIds = []; sourceVM = ''">
        <option value="" disabled>LAN 선택</option>
        <option v-for="network in overlayLans" :key="network.name" :value="network.name">{{ network.name }} · {{ network.cidr }}</option>
      </select>
    </label>
    <label>게스트 TCP 포트
      <input v-model.number="guestPort" type="number" min="1" max="65535" step="1" required placeholder="예: 80">
    </label>
  </div>

  <fieldset class="service-section">
    <legend>VM 구성</legend>
    <label v-if="!initial">VM 원본
      <select v-model="source" aria-label="VM 원본">
        <option value="vm">기존 VM 선택</option>
        <option v-if="versions.length" value="image">컨테이너 이미지 버전</option>
        <option value="snapshot">스냅샷</option>
        <option value="custom">직접 구성한 부팅 설정 (고급)</option>
      </select>
    </label>
    <label v-if="source === 'vm' && !initial?.source_vm_id">VM 사용 방식
      <select v-model="vmMode">
        <option value="direct">기존 VM 직접 연결</option>
        <option value="clone">VM 복제 및 리플리카 확장</option>
      </select>
    </label>
    <template v-if="direct">
      <div class="member-head"><strong>멤버 VM</strong><span>{{ vmIds.length }}대 선택</span></div>
      <p v-if="!lan" class="muted">서비스 LAN을 선택하세요.</p>
      <p v-else-if="!choices.length" class="muted">이 LAN에서 선택할 수 있는 VM이 없습니다.</p>
      <div v-else class="members">
        <label v-for="vm in choices" :key="vm.id" class="member">
          <input v-model="vmIds" type="checkbox" :value="vm.id" :disabled="vmIds.length >= 128 && !vmIds.includes(vm.id)">
          <span><strong>{{ vm.name || vm.id }}</strong><small>{{ vm.node }} · {{ vm.lan.address }}</small></span>
          <span class="badge" :class="vm.state === 'running' && !vm.unreachable ? 'good' : 'neutral'">
            {{ vm.unreachable ? '연결 끊김' : vmStateLabel(vm) }}
          </span>
        </label>
      </div>
      <p class="muted form-note">실행 중이고 헬스체크를 통과한 VM에만 요청을 전달합니다. 그룹 삭제 시 VM은 유지됩니다.</p>
    </template>
    <template v-else-if="cloning">
      <label>복제 원본 VM
        <select v-model="sourceVM" required :disabled="!!initial?.source_vm_id">
          <option value="" disabled>원본 VM 선택</option>
          <option v-if="initial?.source_vm_id && !selectedVM" :value="sourceVM">{{ sourceVM }}</option>
          <option v-for="vm in choices" :key="vm.id" :value="vm.id"
            :disabled="!initial?.source_vm_id && (vm.unreachable || !['running','stopped'].includes(vm.state))">
            {{ vm.name || vm.id }} · {{ vm.node }} · {{ vmStateLabel(vm) }}
          </option>
        </select>
      </label>
      <label class="inline-check">
        <input v-model="liveSnapshot" type="checkbox" :disabled="!!initial?.source_vm_id || !canCapture">
        실행 상태 복제 (RAM · 디스크 CoW)
      </label>
      <p class="muted form-note">원본 VM은 유지됩니다. 실행 상태 복제에는 스냅샷을 지원하는 실행 중인 VM이 필요합니다. 정지된 VM은 저장된 부팅 설정으로 복제합니다.</p>
      <p v-if="initial?.vm_ids" class="muted form-note">저장하면 기존 멤버의 직접 연결을 해제하고 복제본으로 요청을 전달합니다. 원본과 기존 멤버 VM은 유지됩니다.</p>
    </template>
    <template v-else>
      <label class="inline-check"><input v-model="liveSnapshot" type="checkbox"> 실행 상태 복제 (RAM · 디스크 CoW)</label>
      <p v-if="liveSnapshot" class="muted form-note">최초 VM이 헬스체크를 통과하면 실행 상태 스냅샷을 생성하고 모든 멤버를 같은 노드에서 복원합니다. CUDA/GPU와 펌웨어 부팅은 지원하지 않습니다.</p>
    </template>
    <template v-if="source === 'image'">
      <label>이미지 버전<select v-model="versionId" required>
        <option value="">선택</option>
        <option v-for="item in versions" :key="item.image_version_id" :value="item.image_version_id">{{item.resolved_image.requested}} · {{item.resolved_image.manifest_digest.slice(7,19)}}</option>
      </select></label>
      <label>vCPU<input type="number" v-model.number="imageCPUs" min="1" max="16" required></label>
      <label>메모리 (MiB)<input type="number" v-model.number="imageMemory" min="256" max="65536" required></label>
    </template>
    <template v-if="source === 'snapshot'">
      <label>스냅샷
        <select v-model="snapshotId" aria-label="스냅샷" required>
          <option value="" disabled>완료된 스냅샷 선택</option>
          <option v-for="snapshot in snapshots" :key="`${snapshot.node}/${snapshot.id}`" :value="snapshot.id">
            {{ snapshot.vm_name || 'VM 이름 미기록' }} · {{ snapshot.node }} · {{ snapshot.id }}
          </option>
        </select>
      </label>
      <p v-if="snapshotError" class="error-banner">{{ snapshotError }}</p>
      <p v-else-if="!snapshotList" class="muted form-note">스냅샷을 불러오는 중…</p>
      <p v-else-if="!snapshots.length" class="muted form-note">선택할 수 있는 완료 스냅샷이 없습니다. VM 상세 화면에서 스냅샷을 만들거나 기존 VM을 선택하세요.</p>
      <p v-else-if="selectedSnapshot" class="muted form-note">원본 노드 {{ selectedSnapshot.node }}</p>
    </template>
    <template v-if="source === 'custom'">
      <label>원본 노드
        <select v-model="sourceNode" aria-label="원본 노드" required>
          <option value="" disabled>노드 선택</option>
          <option v-for="node in availableNodes" :key="node.name" :value="node.name">{{ node.name }}{{ node.state !== 'ready' ? ' (준비 대기)' : '' }}</option>
        </select>
      </label>
      <label>부팅 설정 JSON
        <textarea v-model="customBoot" class="mono custom-boot" rows="5" required spellcheck="false"
          placeholder='{"disk":"/srv/remu/template.raw","firmware":"uefi","disk_controller":"virtio-blk"}'></textarea>
      </label>
    </template>
  </fieldset>

  <fieldset class="service-section">
    <legend>{{ direct ? '헬스체크' : 'VM 대수' }}</legend>
    <template v-if="!direct">
    <label>확장 방식<select v-model="scaleMode"><option value="manual">고정 리플리카</option><option value="auto">자동 확장</option></select></label>
    <p v-if="activePolicy && scaleMode==='manual' && policy.min!==policy.max" class="muted form-note">
      {{policyLabel(activePolicy)}} → 고정 {{replicas}}대 · {{policyLabel(policy)}} 정책을 보존합니다.
    </p>
    <label v-if="scaleMode==='manual'">리플리카 수<input v-model.number="replicas" required type="number" :min="cloning ? 0 : 1" max="128" step="1"></label>
    <div v-else class="field-grid">
      <label>최소 VM 수<input v-model.number="min" required type="number" :min="liveSnapshot && !cloning ? 1 : 0" :max="max || 128" step="1"></label>
      <label>최대 VM 수<input v-model.number="max" required type="number" min="1" max="128" step="1"></label>
    </div>
    <p v-if="scaleMode === 'auto' && min === 0" class="muted form-note">유휴 상태가 이어지면 0대까지 줄이고, 새 요청이 오면 다시 확장합니다.</p>
    <p v-if="scaleMode === 'manual' && replicas === 0" class="muted form-note">리플리카 수를 다시 늘릴 때까지 복제본을 실행하지 않습니다.</p>
    </template>
    <div class="field-grid">
      <label>헬스체크 방식<select v-model="readinessType" :disabled="source==='image'"><option value="tcp_connect">TCP 연결</option><option value="http_get">HTTP GET (2xx)</option></select></label>
      <label>헬스체크 포트<input v-model.number="readinessPort" type="number" min="1" max="65535" step="1" placeholder="게스트 TCP 포트 사용"></label>
      <label v-if="readinessType === 'http_get'">헬스체크 경로<input v-model.trim="readinessPath" required placeholder="/health"></label>
    </div>
    <details v-if="!direct && scaleMode==='auto'">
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
.member-head, .member { display: flex; align-items: center; gap: 12px; }
.member-head { justify-content: space-between; font-size: 13px; margin: 16px 0 8px; }
.members { max-height: 240px; overflow: auto; border: 1px solid #dce3ed; border-radius: 8px; }
.member { padding: 12px; margin: 0; cursor: pointer; }
.member + .member { border-top: 1px solid #e5eaf0; }
.member input { width: auto; margin: 0; accent-color: #4777e7; }
.member span:nth-child(2) { flex: 1; min-width: 0; overflow-wrap: anywhere; }
.member small { display: block; margin-top: 4px; color: #63758b; }
</style>
