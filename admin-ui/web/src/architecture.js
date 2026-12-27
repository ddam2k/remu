export const architectures = ['x86_64', 'aarch64']
export const dockerArchitectures = { amd64: 'x86_64', arm64: 'aarch64' }

export function architectureLabel(architecture) {
  return architecture === 'aarch64' ? 'ARM64 (aarch64)' : architecture === 'x86_64' ? 'x86-64' : '확인되지 않음'
}

export function nodeArchitecture(node) {
  return node ? node.architecture ?? 'x86_64' : ''
}

export function rawBootTarget(source, architecture, nodes) {
  if (!source?.vm_disabled) return source?.name || ''
  const target = source.raw_boot_targets?.[architecture]
  const eligible = nodes.filter(node => node.state === 'ready' && node.placement_allowed !== false &&
    !node.network_only && !node.vm_disabled && nodeArchitecture(node) === architecture)
  if (target) return eligible.find(node => node.name === target)?.name || ''
  return eligible.length === 1 ? eligible[0].name : ''
}

export function volumeArchitectures(volume, kind, node) {
  if (Array.isArray(volume?.supported_architectures)) return volume.supported_architectures
  if (kind === 'raw') {
    const architecture = nodeArchitecture(node)
    if (volume?.overlay_base) return architecture === 'x86_64' ? ['x86_64'] : []
    return architecture ? [architecture] : []
  }
  // The current ARM64 backend does not attach RBD, ISO or CephFS volumes.
  return ['x86_64']
}

export function supportsArchitecture(volume, kind, architecture, node) {
  return volumeArchitectures(volume, kind, node).includes(architecture)
}

export function volumeArchitectureLabel(volume, kind, node) {
  return volumeArchitectures(volume, kind, node).map(architectureLabel).join(', ') || '지원 없음'
}
