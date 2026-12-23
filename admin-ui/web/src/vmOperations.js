import { canResource } from './api.js'

export const vmStates = {
  starting: '시작 중', running: '실행 중', pausing: '일시 정지 중',
  paused: '일시 정지', resuming: '재개 중', stopping: '중지 중',
  stopped: '중지됨', failed: '실패',
}
export const vmActionLabels = { start: '시작', stop: '중지', reboot: '재부팅', pause: '일시 정지', resume: '재개' }
export const abnormalVM = vm => Boolean(vm.unreachable || vm.state === 'failed')
export const vmStateLabel = vm => vmStates[vm.state] || vm.state

export function canVMAction(vm, action) {
  if (!vm || vm.unreachable) return false
  if (action === 'stop') return canResource(vm, 'stop') && !['stopped', 'failed', 'stopping'].includes(vm.state)
  if (!canResource(vm, 'control')) return false
  if (action === 'start') return ['stopped', 'failed'].includes(vm.state)
  if (action === 'resume') return vm.state === 'paused'
  if (action === 'reboot') return ['running', 'paused'].includes(vm.state)
  return action === 'pause' && vm.state === 'running'
}

export function vmLeases(vm) {
  return (vm.lans?.length ? vm.lans : vm.lan ? [vm.lan] : []).filter(lease => lease?.address)
}

export function targetsVM(rule, vm) {
  const target = rule.target
  return target?.type === 'vm' ? target.id === vm.id :
    target?.type === 'lan_ip' && vmLeases(vm).some(lease => lease.name === target.lan && lease.address === target.ip)
}
