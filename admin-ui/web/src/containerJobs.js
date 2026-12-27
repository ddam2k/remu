import { computed, ref, toRef } from 'vue'
import { auth, remu, readScope } from './api.js'
import { readState } from './readState.js'

export const containerJobSource = readState('컨테이너 작업', 'container-jobs')
export const containerJobs = toRef(containerJobSource, 'data')
const terminal = job => ['complete', 'failed', 'deleted', 'delete_failed'].includes(job.state)
const jobKey = job => `${job.id}:${job.state}`
const storageKey = () => `remu:container-jobs:dismissed:${auth.user.principal}`

function loadDismissed() {
  if (!auth.user?.principal) return new Set()
  try {
    const saved = JSON.parse(localStorage.getItem(storageKey()))
    if (Array.isArray(saved)) return new Set(saved.slice(-100))
  } catch {
    // Storage can be unavailable in private browsing.
  }
  return new Set()
}

const dismissed = ref(loadDismissed())
export const displayedContainerJobs = computed(() => [
  ...containerJobs.value.filter(job => !terminal(job)),
  ...containerJobs.value.filter(terminal).slice(0, 5).filter(job => !dismissed.value.has(jobKey(job)))
])
export function dismissContainerJob(job) {
  dismissed.value.add(jobKey(job))
  if (!auth.user?.principal) return
  try {
    // The server returns at most 100 jobs per account.
    localStorage.setItem(storageKey(), JSON.stringify([...dismissed.value].slice(-100)))
  } catch {
    // Keep the dismissal in memory if the browser blocks writes.
  }
}

export function resetContainerJobs() {
  containerJobSource.reset()
  dismissed.value = loadDismissed()
}
export async function refreshContainerJobs() {
  if (!auth.user) return
  return containerJobSource.refresh()
}
export async function submitContainerJob(body, headers) {
  const scope = readScope()
  const job = await remu('container-jobs', { method: 'POST', headers, body })
  if (scope === readScope()) containerJobs.value = [job, ...containerJobs.value.filter(item => item.id !== job.id)]
  return job
}
export function containerJobText(job) {
  if (job.kind === 'deployment') {
    if (job.state === 'complete') return '서비스 배포 완료'
    if (job.state === 'failed') return '서비스 배포 실패'
    if (job.phase === 'rollout') return '서비스 복제본 교체 중'
  }
  if (job.state === 'complete') return job.kind === 'raw' ? 'Docker RAW 가져오기 완료' : '컨테이너 VM 생성 완료'
  if (job.state === 'failed') return '생성 실패'
  if (job.state === 'deleted') return 'VM 및 미사용 리소스 삭제 완료'
  if (job.state === 'delete_failed') return '리소스 삭제 실패'
  if (job.state === 'rollback') return '생성 실패 리소스 정리 중'
  if (job.state === 'deleting') return 'VM 및 미사용 리소스 삭제 중'
  return ({queued:'작업 대기 중', resolve:'이미지 버전 확인 중', raw:'Docker 이미지 가져오기 중', verify:'부팅 원본 검증 중', volume:'볼륨 생성 중', vm:'VM 생성 중', boot:'VM 부팅 확인 중'})[job.phase] || '포트 포워딩 설정 중'
}
export const containerJobTerminal = terminal
