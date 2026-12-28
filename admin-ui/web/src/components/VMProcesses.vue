<script setup>
import { computed, ref, watch } from 'vue'
import { canResource, remu } from '../api'
import { bytes, percent } from '../vmMetrics'
import VMUsage from './VMUsage.vue'

const props = defineProps({ vm: { type: Object, required: true }, busy: Boolean })
const emit = defineEmits(['busy', 'refresh'])
const installStatus = ref('')
const installError = ref('')
const installing = ref(false)
const serialAvailable = ref(false)
const canInstall = computed(() => !props.vm.unreachable && canResource(props.vm, 'manage') &&
  canResource(props.vm, 'control') && (props.vm.state === 'stopped' ||
    (running.value && canResource(props.vm, 'stop'))))
const report = ref(null)
const error = ref('')
const search = ref('')
const sort = ref('cpu_percent')
const direction = ref(-1)
const running = computed(() => props.vm.state === 'running' && !props.vm.unreachable)

async function installAgent(serial = false) {
  if (props.busy || installing.value || !canInstall.value) return
  const path = 'vms/' + encodeURIComponent(props.vm.id)
  const endpoint = path + '/agent/install'
  installing.value = true
  emit('busy', true)
  installError.value = ''
  installStatus.value = '설치 가능 여부 확인 중'
  try {
    const check = await remu(endpoint)
    if (serial) {
      if (!check.serial_available) throw new Error('Guest Agent 설치 미디어가 연결된 실행 중인 VM이 필요합니다.')
      if (!confirm('시리얼 콘솔에 root로 로그인한 상태인가요? 현재 셸에서 설치 명령을 실행합니다.')) return
      installStatus.value = '시리얼 콘솔에서 Guest Agent 설치 중'
      await remu(endpoint + '/serial', { method: 'POST', body: {} })
    } else if (check.needs_stop) {
      if (!confirm('Guest Agent를 설치하기 위해 VM을 중지하고 다시 시작합니다. 저장하지 않은 작업은 사라질 수 있습니다. 계속할까요?')) return
      installStatus.value = 'VM 중지 대기 중'
      await remu(path + '/stop', { method: 'POST', body: {} })
      const deadline = Date.now() + 60000
      for (;;) {
        const state = await remu(path)
        if (state.state === 'stopped') break
        if (state.state === 'failed' || Date.now() >= deadline) throw new Error('VM 중지를 확인하지 못했습니다.')
        await new Promise(resolve => setTimeout(resolve, 1000))
      }
    }
    if (!serial) {
      installStatus.value = 'Guest Agent 설치 및 VM 시작 중'
      await remu(endpoint, { method: 'POST', body: {} })
      serialAvailable.value = check.method === 'cloud_init'
    }
    emit('refresh')
    const deadline = Date.now() + 180000
    while (Date.now() < deadline) {
      const state = await remu(path)
      if (state.state === 'failed' || state.state === 'stopped') throw new Error(state.error || 'VM이 중지됐습니다.')
      if (state.state === 'running') {
        try {
          const hello = await remu(path + '/agent')
          if (hello.protocol === 1 && hello.boot_id) {
            installStatus.value = 'Guest Agent 연결됨 · ' + hello.version
            serialAvailable.value = false
            return
          }
        } catch (error) {
          if (error.status !== 409) throw error
        }
      }
      await new Promise(resolve => setTimeout(resolve, 2000))
    }
    throw new Error('Guest Agent 연결 시간이 초과됐습니다. 콘솔에서 설치 로그를 확인하세요.')
  } catch (error) {
    installError.value = error.message
  } finally {
    if (!installStatus.value.startsWith('Guest Agent 연결됨')) installStatus.value = ''
    installing.value = false
    emit('busy', false)
    emit('refresh')
  }
}
const columns = [
  ['pid', 'PID'], ['name', '프로세스'], ['state', '상태'],
  ['cpu_percent', 'CPU'], ['rss_bytes', '상주 메모리 (RSS)']
]
const states = { R: '실행 가능', S: '대기', D: 'I/O 대기', Z: '좀비', T: '중지', t: '추적 중', I: '유휴' }

function sortBy(key) {
  if (sort.value === key) direction.value *= -1
  else direction.value = ['cpu_percent', 'rss_bytes'].includes(key) ? -1 : 1
  sort.value = key
}

const rows = computed(() => {
  const query = search.value.trim().toLowerCase()
  const list = (report.value?.processes ?? []).filter(process =>
    process.name.toLowerCase().includes(query) || String(process.pid).includes(query))
  return list.sort((a, b) => {
    const left = a[sort.value], right = b[sort.value]
    if (left == null || right == null) return Number(left == null) - Number(right == null)
    const result = typeof left === 'number' ? left - right : left.localeCompare(right)
    return direction.value * result || a.pid - b.pid
  })
})

// VM metrics replace the VM object every two seconds. Only restart polling on an identity or state change.
watch([() => props.vm.id, running], ([id, active], _, onCleanup) => {
  report.value = null
  error.value = ''
  if (!active) return
  let checked = false
  const controller = new AbortController()
  let timer
  onCleanup(() => {
    controller.abort()
    clearTimeout(timer)
  })
  async function refresh() {
    if (!document.hidden) {
      try {
        const result = await remu(`vms/${encodeURIComponent(id)}/processes`, { signal: controller.signal })
        if (controller.signal.aborted) return
        report.value = result
        error.value = ''
      } catch (err) {
        if (controller.signal.aborted) return
        if ([401, 403, 404].includes(err.status)) report.value = null
        error.value = err.message
        if (err.status === 409 && !checked && !installing.value && canInstall.value && props.vm.vm_type !== 'container') {
          checked = true
          remu('vms/' + encodeURIComponent(id) + '/agent/install', { signal: controller.signal }).then(check => {
            if (!controller.signal.aborted) serialAvailable.value = check.serial_available
          }).catch(() => { if (!controller.signal.aborted) serialAvailable.value = false })
        }
      }
    }
    timer = setTimeout(refresh, 3000)
  }
  refresh()
}, { immediate: true })
</script>

<template>
  <section class="panel padded">
    <VMUsage :vm="vm" />
    <div v-if="canInstall && !report && (error || !running)" class="actions">
      <button type="button" class="primary" :disabled="busy || installing" @click="installAgent()">
        {{ running ? 'Guest Agent 설치 및 재시작' : 'Guest Agent 설치 및 시작' }}
      </button>
      <button v-if="serialAvailable && running && canResource(vm, 'use_resource')" type="button" class="button"
        :disabled="busy || installing" @click="installAgent(true)">시리얼 콘솔에서 설치</button>
    </div>
    <p v-if="installStatus" role="status">{{ installStatus }}</p>
    <p v-if="installError" class="error-banner" role="alert">{{ installError }}</p>
    <p v-if="installing" class="muted">VM에서 에이전트 연결을 확인하고 있습니다.</p>
    <p v-else-if="!running" class="muted">VM이 실행 중일 때 프로세스를 조회할 수 있습니다.</p>
    <template v-else-if="error && !report">
      <p class="error-banner" role="alert">프로세스 조회 실패 · {{ error }}</p>
      <p v-if="!canInstall" class="muted">게스트에 최신 Guest Agent를 설치하고 VM 설정에서 Guest Agent를 켜세요.</p>
    </template>
    <p v-else-if="!report" class="muted">프로세스를 조회하고 있습니다.</p>
    <template v-else>
      <div class="panel-head process-tools">
        <strong>프로세스 {{ rows.length }} / {{ report.total }}</strong>
        <input v-model="search" type="search" aria-label="프로세스 검색" placeholder="이름 또는 PID 검색">
      </div>
      <p v-if="report.processes.length < report.total" class="muted">사용량이 높은 {{ report.processes.length }}개 프로세스를 표시합니다.</p>
      <div class="table-scroll process-table">
        <table>
          <thead><tr>
            <th v-for="[key, label] in columns" :key="key"
              :aria-sort="sort === key ? (direction === 1 ? 'ascending' : 'descending') : 'none'">
              <button type="button" @click="sortBy(key)">{{ label }} {{ sort === key ? (direction === 1 ? '↑' : '↓') : '' }}</button>
            </th>
          </tr></thead>
          <tbody>
            <tr v-for="process in rows" :key="process.pid">
              <td class="mono">{{ process.pid }}</td>
              <td><strong>{{ process.name }}</strong></td>
              <td>{{ states[process.state] ?? process.state }}</td>
              <td>{{ percent(process.cpu_percent) }}</td>
              <td>{{ bytes(process.rss_bytes) }}</td>
            </tr>
            <tr v-if="!rows.length"><td colspan="5">일치하는 프로세스가 없습니다.</td></tr>
          </tbody>
        </table>
      </div>
      <p v-if="error" class="error-banner" role="status">프로세스 갱신 실패 · 마지막 조회 결과를 표시합니다. {{ error }}</p>
      <p class="muted">프로세스 CPU는 vCPU 1개 기준으로 표시합니다. 첫 측정 후 3초마다 갱신됩니다. RSS에는 공유 메모리가 포함됩니다.</p>
    </template>
  </section>
</template>

<style scoped>
.process-tools { margin-top: 1rem; flex-wrap: wrap; gap: .75rem; }
.process-tools input { width: min(100%, 18rem); }
.process-table { max-height: 60vh; overflow: auto; overflow-anchor: none; }
.process-table th button { padding: 0; background: none; border: none; color: inherit; font: inherit; white-space: nowrap; cursor: pointer; }
.process-table td { font-variant-numeric: tabular-nums; }
</style>
