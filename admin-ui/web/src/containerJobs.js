import { computed, ref } from 'vue'
import { auth, remu } from './api'

export const containerJobs = ref([])
const dismissed = ref(new Set())
let pending
const terminal = job => ['complete', 'failed', 'deleted', 'delete_failed'].includes(job.state)
export const displayedContainerJobs = computed(() => [
  ...containerJobs.value.filter(job => !terminal(job)),
  ...containerJobs.value.filter(terminal).slice(0, 5).filter(job => !dismissed.value.has(job.id + job.state))
])
export function dismissContainerJob(job) { dismissed.value.add(job.id + job.state) }
export function resetContainerJobs() { containerJobs.value = []; dismissed.value.clear() }
export async function refreshContainerJobs() {
  if (!auth.user) return
  if (pending) return pending
  const user = auth.user
  pending = remu('container-jobs').then(jobs => {
    if (auth.user === user) containerJobs.value = jobs
  }).catch(() => {}).finally(() => { pending = null })
  return pending
}
export async function submitContainerJob(body, headers) {
  const job = await remu('container-jobs', { method: 'POST', headers, body })
  containerJobs.value = [job, ...containerJobs.value.filter(item => item.id !== job.id)]
  return job
}
export function containerJobText(job) {
  if (job.state === 'complete') return job.kind === 'raw' ? 'Docker RAW 가져오기 완료' : '컨테이너 VM 생성 완료'
  if (job.state === 'failed') return '생성 실패'
  if (job.state === 'deleted') return 'VM 및 미사용 리소스 삭제 완료'
  if (job.state === 'delete_failed') return '리소스 삭제 실패'
  if (job.state === 'rollback') return '생성 실패 리소스 정리 중'
  if (job.state === 'deleting') return 'VM 및 미사용 리소스 삭제 중'
  return ({queued:'작업 대기 중', raw:'Docker 이미지 가져오기 중', volume:'볼륨 생성 중', vm:'VM 생성 중', boot:'VM 부팅 확인 중'})[job.phase] || '포트 포워딩 설정 중'
}
export const containerJobTerminal = terminal
