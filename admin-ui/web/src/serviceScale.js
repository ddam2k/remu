import { remu } from './api.js'

export function policyLabel(policy) {
  if (!policy) return '확인 불가'
  return policy.min === policy.max ? '고정 ' + policy.min + '대' : '자동 ' + policy.min + '~' + policy.max + '대'
}

export function memberCounts(group) {
  const counts = { ready:0, draining:0, waiting:0 }
  for (const member of group.members ?? []) {
    if (member.draining) counts.draining++
    else if (member.ready) counts.ready++
    else counts.waiting++
  }
  return counts
}

export function scaleChange(group, replicas) {
  const generation = group?.policy_generation
  if (!Number.isSafeInteger(generation) || generation <= 0 || !group.autoscale || group.vm_ids || group.deleting) {
    throw new Error('조정 가능한 서비스 그룹과 최신 정책을 확인하세요.')
  }
  const resume = replicas === null
  if (resume && !group.saved_autoscale) throw new Error('복귀할 자동 확장 정책이 없습니다.')
  const minimum = group.source_vm_id ? 0 : 1
  if (!resume && (!Number.isInteger(replicas) || replicas < minimum || replicas > 128)) {
    throw new Error(minimum + '~128 사이의 정수로 입력하세요.')
  }
  const target = resume ? group.saved_autoscale : { min:replicas, max:replicas }
  const saved = group.autoscale.min < group.autoscale.max || group.saved_autoscale
  const impact = resume ? '저장한 범위와 부하 기준, 대기 시간을 다시 적용합니다.'
    : (replicas === 0 ? '복제본을 모두 중지하며 새 요청으로 시작하지 않습니다.' : '부하와 관계없이 목표 대수를 유지합니다.')
      + (saved ? ' 자동 확장 정책은 보존됩니다.' : '')
  return {
    summary: policyLabel(group.autoscale) + ' → ' + policyLabel(target),
    impact,
    body: { expected_generation:generation, ...(resume ? {mode:'auto'} : {replicas}) },
  }
}

export async function applyScale(group, change) {
  const path = 'service-groups/' + encodeURIComponent(group.name)
  const current = await remu(path, {signal:AbortSignal.timeout(30000)})
  if (current.policy_generation !== change.body.expected_generation ||
      current.autoscale?.min !== group.autoscale.min || current.autoscale?.max !== group.autoscale.max) {
    throw new Error('서비스 그룹 설정이 변경되었습니다. 다시 조회하세요.')
  }
  await remu(path + '/scale', {method:'PUT', body:change.body})
}
