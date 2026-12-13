export function bytes(bytes) {
  if (bytes == null) return '—'
  if (bytes >= 1073741824) return `${(bytes / 1073741824).toFixed(2)} GiB`
  return `${(bytes / 1048576).toFixed(1)} MiB`
}

export function percent(value) {
  return value == null ? '—' : `${value.toFixed(1)}%`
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
