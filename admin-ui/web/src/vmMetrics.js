export function bytes(bytes) {
  if (bytes == null) return '—'
  if (bytes >= 1073741824) return `${(bytes / 1073741824).toFixed(2)} GiB`
  return `${(bytes / 1048576).toFixed(1)} MiB`
}

export function percent(value) {
  return value == null ? '—' : `${value.toFixed(1)}%`
}

function sumMetric(vms, read) {
  let total = 0
  let measured = 0
  for (const vm of vms) {
    const value = read(vm)
    if (!Number.isFinite(value)) continue
    total += value
    measured++
  }
  return { value: measured > 0 || vms.length === 0 ? total : null, measured, count: vms.length }
}

export function vmResourceTotals(vms) {
  const active = vms.filter(vm => vm.state !== 'stopped' && vm.state !== 'failed')
  const running = active.filter(vm => vm.state === 'running')

  return {
    reservedCpus: sumMetric(vms, vm => vm.cpus),
    reservedMemoryMiB: sumMetric(vms, vm => vm.memory_mib),
    usedCpus: sumMetric(active, vm => {
      if (vm.unreachable) return null
      if (vm.state === 'paused') return 0
      if (vm.cpus == null || vm.cpu_percent == null) return null
      return vm.cpus * vm.cpu_percent / 100
    }),
    residentMemory: sumMetric(active, vm => vm.unreachable ? null : vm.host_memory_resident_bytes),
    guestMemory: sumMetric(running, vm => vm.unreachable ? null : vm.memory_used_bytes),
  }
}

export function guestMemory(vm) {
  return vm.memory_used_bytes == null || vm.memory_total_bytes == null
    ? '—'
    : `${bytes(vm.memory_used_bytes)} / ${bytes(vm.memory_total_bytes)}`
}

export function rawDisk(vm) {
  return vm.disk_allocated_bytes == null || vm.disk_bytes == null
    ? '—'
    : `${bytes(vm.disk_allocated_bytes)} / ${bytes(vm.disk_bytes)}`
}
