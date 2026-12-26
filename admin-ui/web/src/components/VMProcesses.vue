<script setup>
import { computed, ref, watch } from 'vue'
import { remu } from '../api'
import { bytes, percent } from '../vmMetrics'
import VMUsage from './VMUsage.vue'

const props = defineProps({ vm: { type: Object, required: true } })
const report = ref(null)
const error = ref('')
const search = ref('')
const sort = ref('cpu_percent')
const direction = ref(-1)
const running = computed(() => props.vm.state === 'running' && !props.vm.unreachable)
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
    <p v-if="!running" class="muted">VM이 실행 중일 때 프로세스를 조회할 수 있습니다.</p>
    <template v-else-if="error && !report">
      <p class="error-banner" role="alert">프로세스 조회 실패 · {{ error }}</p>
      <p class="muted">게스트에 최신 Guest Agent를 설치하고 VM 설정에서 Guest Agent를 켜세요.</p>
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
