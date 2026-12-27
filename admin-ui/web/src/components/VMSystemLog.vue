<script setup>
import { ref, watch } from 'vue'
import { remu } from '../api'

const props = defineProps({ vm: { type: Object, required: true } })
const events = ref(null)
const error = ref('')
const loading = ref(false)
const labels = {
  vm_start: 'VM 기동 시작',
  vm_running: 'VMM 기동 완료',
  boot_complete: '게스트 부팅 완료',
  vm_restart: 'VM 재시작',
  vm_stop_requested: 'VM 종료 요청',
  vm_stopped: 'VM 종료',
  vm_failed: 'VM 오류 종료',
  vm_paused: 'VM 일시 정지',
  vm_resumed: 'VM 실행 재개',
  program_start: '프로그램 시작',
  program_exit: '프로그램 종료',
  program_restart: '프로그램 재실행',
  boot_fallback: '펌웨어 부팅으로 전환',
  snapshot_started: '스냅샷 생성 시작',
  snapshot_complete: '스냅샷 생성 완료',
  snapshot_failed: '스냅샷 생성 실패',
  media_changed: 'CD-ROM 변경',
  disk_attached: '디스크 연결',
  disk_detached: '디스크 분리',
}
const reasons = {
  normal_exit: '정상 종료',
  nonzero_exit: '오류 종료',
  user_stop: '사용자 중지 요청',
  daemon_shutdown: '노드 데몬 종료',
  guest_poweroff: '게스트 전원 종료',
  autostart_exit: '자동 실행 프로그램 종료',
  user_reboot: '사용자 재부팅 요청',
  guest_reboot: '게스트 재부팅',
  exit_on_reboot: '재부팅 시 종료 설정',
  cold_start: '중지된 VM 다시 시작',
  snapshot_restore: '스냅샷 복원',
  vm_failed: 'VM 실행 오류',
  mounted: '미디어 삽입',
  ejected: '미디어 제거',
}
const signalNames = { 1: 'SIGHUP', 2: 'SIGINT', 3: 'SIGQUIT', 6: 'SIGABRT', 9: 'SIGKILL', 11: 'SIGSEGV', 15: 'SIGTERM' }
function describe(event) {
  if (event.reason === 'signal') {
    const signal = event.exit_code - 128
    return `시그널 종료 추정 (${signalNames[signal] || signal})`
  }
  return reasons[event.reason] || event.reason || '—'
}
const formatTime = new Intl.DateTimeFormat('ko-KR', {
  year: 'numeric', month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit',
  second: '2-digit', fractionalSecondDigits: 3, hourCycle: 'h23',
})

let refresh
watch([() => props.vm.id, () => props.vm.state, () => props.vm.unreachable], ([id, state, unreachable], old, onCleanup) => {
  if (id !== old?.[0]) events.value = null
  error.value = ''
  loading.value = false
  const controller = new AbortController()
  let timer
  onCleanup(() => {
    controller.abort()
    clearTimeout(timer)
  })
  refresh = async () => {
    if (loading.value) return
    clearTimeout(timer)
    loading.value = true
    try {
      const result = await remu(`vms/${encodeURIComponent(id)}/system-logs`, {
        signal: controller.signal, cache: 'no-store',
      })
      if (controller.signal.aborted) return
      events.value = result
      error.value = ''
    } catch (err) {
      if (controller.signal.aborted) return
      if ([401, 403, 404].includes(err.status)) events.value = null
      error.value = err.message
    } finally {
      if (!controller.signal.aborted) {
        loading.value = false
        if (!['stopped', 'failed'].includes(state)) timer = setTimeout(refresh, 3000)
      }
    }
  }
  if (unreachable) error.value = 'VM 노드에 연결할 수 없습니다.'
  else refresh()
}, { immediate: true })
</script>

<template>
  <section class="panel padded">
    <div class="panel-head">
      <h2>시스템 로그</h2>
      <button class="button" type="button" :disabled="loading || vm.unreachable" @click="refresh()">새로고침</button>
    </div>
    <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
    <p v-else-if="!events" class="muted" role="status">시스템 로그를 불러오는 중…</p>
    <p v-else-if="!events.length" class="muted">기록된 시스템 로그가 없습니다.</p>
    <div v-if="events?.length" class="table-scroll system-log">
      <table>
        <thead><tr><th>시각</th><th>이벤트</th><th>종료 코드</th><th>사유</th></tr></thead>
        <tbody>
          <tr v-for="(event, index) in events" :key="index">
            <td class="time">{{ formatTime.format(event.timestamp_ms) }}</td>
            <td>{{ labels[event.event] || event.event }}</td>
            <td>{{ event.exit_code ?? '—' }}</td>
            <td>{{ describe(event) }}</td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>
</template>

<style scoped>
.system-log { max-height: 65vh; overflow: auto; }
.system-log th { position: sticky; top: 0; }
.system-log .time { white-space: nowrap; font-variant-numeric: tabular-nums; }
.system-log td:last-child { overflow-wrap: anywhere; }
</style>
