import { vmStateLabel } from './vmOperations.js'

const finished = vm => ['stopped', 'failed'].includes(vm.state)

// Only act on the VM and snapshot the operator actually reviewed.
export async function restoreSnapshot({ vm, item, request, confirm, progress, signal }) {
  const path = 'vms/' + encodeURIComponent(vm.id)
  const snapshot = path + '/snapshots/' + encodeURIComponent(item.id)
  const check = async () => {
    const result = await request(snapshot + '/restore-check', { signal, cache: 'no-store' })
    if (result.vm_id !== vm.id || result.id !== item.id || result.node !== vm.node ||
        result.state !== vm.state || result.needs_stop !== !finished(vm)) {
      throw new Error('VM 상태 또는 대상이 변경되었습니다. 새로고침 후 다시 확인하세요.')
    }
    return result
  }
  let stage = '복원 사전 검사'
  try {
    progress('복원 가능 여부를 검사하고 있습니다.')
    const plan = await check()
    const time = item.created_at_unix_ms ? new Date(item.created_at_unix_ms).toLocaleString('ko-KR') : '시각 미기록'
    if (signal.aborted || !confirm([
      (vm.display_name || vm.name) + ' (' + vm.id + ') · ' + plan.node + ' · ' + vmStateLabel(vm),
      time + ' · ' + item.id,
      '스냅샷 이후 변경한 디스크 내용과 실행 상태가 사라집니다.',
      plan.needs_stop ? 'VM을 중지합니다. 중지 후 자원과 네트워크 예약이 실패하면 VM은 중지 상태로 남습니다.' : '이미 중지된 VM입니다.',
      '이 시점으로 복원할까요?',
    ].join('\n'))) return false
    if (plan.needs_stop) {
      // The confirmation dialog may have been open for a long time.
      const fresh = await check()
      if (fresh.disk_bytes !== plan.disk_bytes) throw new Error('디스크 크기가 변경되었습니다.')
      stage = 'VM 중지'
      progress('복원을 위해 VM을 중지하고 있습니다.')
      await request(path + '/stop', { method: 'POST', body: {}, signal })
      const deadline = Date.now() + 60000
      while (true) {
        signal.throwIfAborted()
        const current = await request(path, { signal, cache: 'no-store' })
        if (current.unreachable) throw new Error('VM에 연결할 수 없습니다.')
        if (finished(current)) break
        if (Date.now() >= deadline) throw new Error('중지 대기 시간이 지났습니다.')
        await new Promise(resolve => setTimeout(resolve, 1000))
      }
    }
    stage = '스냅샷 복원 요청'
    signal.throwIfAborted()
    await request(snapshot + '/restore', { method: 'POST', body: {}, signal })
    return true
  } catch (error) {
    if (signal.aborted) throw error
    const current = await request(path, { signal, cache: 'no-store' }).catch(() => null)
    const state = current && !current.unreachable ? vmStateLabel(current) : '확인 불가'
    throw new Error(stage + ' 실패 · ' + error.message + ' · 현재 상태 ' + state +
      '. VM과 백업 상태를 확인한 후 다시 시도하세요.')
  }
}
