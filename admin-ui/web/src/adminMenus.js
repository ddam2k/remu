import { computed } from 'vue'
import { auth, groupAccess } from './api.js'

export const adminMenus = computed(() => [
  ['모니터링', [['/', '대시보드', '◫', 'dashboard'], ['/assistant', '자연어 관리', '⌨', 'assistant'], ['/operations', '작업 센터', '◷', 'operations']]],
  ['컴퓨팅', [['/vms', '가상 머신', '▣', 'vm'], ['/service-groups', '서비스 그룹', '▤', 'service']]],
  ['스토리지', [['/storage', '디스크 · 공유 폴더 · ISO', '▥', 'storage'], ['/snapshots', '스냅샷', '◩', 'snapshot'],
    ...(groupAccess.enabled || auth.user?.role !== 'viewer' ? [['/archives', '아카이브', '▤', 'archive']] : [])]],
  ['네트워크', [['/networks', 'LAN', '◎', 'network'], ['/network-forwards', '포트 포워딩', '⇄', 'forward'], ['/ingresses', '인그레스', '⇥', 'ingress'], ['/routers', '라우터', '⬡', 'router']]],
  ['인프라', [['/nodes', '노드', '◇', 'node'], ['/nodes?gpu=1', 'GPU 장치', '▧', 'gpu']]],
  ['관리', [
    ...(groupAccess.enabled || auth.user?.role === 'admin' ? [['/settings/groups','그룹 관리','▦','group']] : []),
    ...(auth.user?.role === 'admin' ? [['/settings/server','서버 설정','⚙','server'], ['/settings/users','사용자 관리','♙','user']] : []),
    ...(groupAccess.enabled ? [['/catalog','공개 리소스','▧','catalog']] : []), ['/settings/audit','감사 기록','≡','audit']]],
  ['내 계정', [['/settings/ssh-keys','SSH 키','⌘','ssh'], ['/settings/tokens','API 토큰','◇','token']]],
])

export function menuFor(key) {
  const parent = { share:'storage', iso:'storage', artifact:'storage', certificate:'ingress' }[key] || key
  const item = adminMenus.value.flatMap(([, items]) => items).find(entry => entry[3] === parent)
  if (!item || (key === 'artifact' && !groupAccess.enabled)) throw new Error('현재 계정에서 사용할 수 없는 메뉴입니다.')
  return item
}
