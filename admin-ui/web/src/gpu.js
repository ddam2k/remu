export function cudaDevices(node) {
  return node?.gpu_proxy?.cuda?.devices || []
}

export function proxyLabel(node) {
  const backend = node?.gpu_proxy?.backend
  if (backend === 'cuda' || (!backend && node?.architecture === 'aarch64' && node?.dxg_proxy_available)) return 'CUDA GPU 프록시'
  if (backend === 'dxg' || node?.dxg_proxy_available) return 'WSL GPU-P'
  return ''
}

export function cudaVersion(version) {
  return version ? `${Math.floor(version / 1000)}.${Math.floor(version % 1000 / 10)}` : '—'
}

