import { reactive } from 'vue'

export function vmDeletion(request) {
  const state = reactive({ plan: null, loading: false, error: '', root: false, snapshots: false })
  let generation = 0
  async function read(vm) {
    const current = ++generation
    Object.assign(state, { plan: null, loading: true, error: '', snapshots: false })
    try {
      const plan = await request('vms/' + encodeURIComponent(vm.id) + '/delete-plan', { cache: 'no-store' })
      if (plan?.vm_id !== vm.id || !Array.isArray(plan.snapshots) || !/^[a-f0-9]{64}$/.test(plan.snapshot_version)) {
        throw new Error('삭제 대상을 확인할 수 없습니다.')
      }
      if (generation === current) state.plan = plan
    } catch (e) {
      if (generation === current) state.error = e.message
    } finally {
      if (generation === current) state.loading = false
    }
  }
  function target(vm) {
    const query = new URLSearchParams()
    if (state.root && vm.vm_type !== 'container') query.set('delete_root_volume', 'true')
    if (state.snapshots) {
      if (state.plan?.vm_id !== vm.id || !state.plan.snapshots.length) throw new Error('스냅샷을 다시 조회하세요.')
      query.set('delete_snapshots', 'true')
      query.set('snapshot_version', state.plan.snapshot_version)
    }
    return 'vms/' + encodeURIComponent(vm.id) + (query.size ? '?' + query : '')
  }
  return { state, read, target }
}
