import { canCreate, canResource, groupAccess, groupName, ownershipHeaders, remu, request } from './api.js'
import { nodeArchitecture, supportsArchitecture } from './architecture.js'
import { canVMAction, vmActionLabels, vmStateLabel } from './vmOperations.js'

const gib = 2 ** 30
const encode = encodeURIComponent
const nameOf = item => item.display_name || item.name || item.id
const read = path => remu(path, { signal: AbortSignal.timeout(30000) })
const percent = value => value == null ? '—' : value.toFixed(1) + '%'
const available = item => `${item.available?.cpus ?? '—'} vCPU · ${item.available?.memory_mib ?? '—'} MiB 여유`
const result = (title, rows) => ({ title, rows })

function findOne(items, name) {
  const matches = items.filter(item => [item.id, item.name, item.display_name].includes(name))
  if (!matches.length) throw new Error(`${name} 자원을 찾을 수 없습니다.`)
  if (matches.length > 1) throw new Error(`${name} 이름이 중복됩니다. 그룹, 노드 또는 자원 ID를 지정하세요.`)
  return matches[0]
}

function vmRow(vm) {
  const state = vm.unreachable ? '연결 끊김' : vmStateLabel(vm)
  const usage = vm.state === 'running' && !vm.unreachable
    ? ` · CPU ${percent(vm.cpu_percent)} · 메모리 ${percent(vm.memory_percent)}` : ''
  return [nameOf(vm), `${state} · ${vm.node || '노드 미확인'} · ${vm.cpus ?? '—'} vCPU · ${vm.memory_mib ?? '—'} MiB${usage}`]
}

async function vmPlan(cmd) {
  const vms = (await read('vms')).filter(vm => !cmd.node || vm.node === cmd.node)
  if (cmd.action === 'vm.list') {
    return result('가상 머신', vms.filter(vm => !cmd.state || vm.state === cmd.state).map(vmRow))
  }
  const vm = findOne(vms, cmd.name)
  const path = 'vms/' + encode(vm.id)
  const target = [nameOf(vm), `${vm.id} · ${vm.node}`]
  if (cmd.action === 'vm.status') return result('VM 상태', [vmRow(vm), ['VM ID', vm.id]])
  const action = cmd.action.split('.')[1]
  if (action === 'update') {
    if (vm.unreachable || vm.state !== 'stopped' || vm.vm_type === 'container' || !canResource(vm, 'manage')) {
      throw new Error('관리 권한이 있는 중지된 일반 VM을 선택하세요.')
    }
    const body = { cpus: cmd.cpus ?? vm.cpus, memory_mib: cmd.memory_mib ?? vm.memory_mib }
    if (!body.cpus || !body.memory_mib) throw new Error('현재 CPU와 메모리 할당량을 확인할 수 없습니다.')
    if (body.cpus === vm.cpus && body.memory_mib === vm.memory_mib) throw new Error('현재 설정과 같습니다.')
    return {
      title: 'VM 사양 변경',
      rows: [target, ['vCPU', `${vm.cpus} → ${body.cpus}`], ['메모리', `${vm.memory_mib} → ${body.memory_mib} MiB`]],
      async execute() {
        const current = await read(path)
        if (current.state !== 'stopped' || current.unreachable || current.cpus !== vm.cpus || current.memory_mib !== vm.memory_mib) {
          throw new Error('VM 상태가 변경되었습니다. 다시 조회하세요.')
        }
        await remu(path + '/compute', { method: 'PUT', body })
      },
    }
  }
  if (!canVMAction(vm, action)) throw new Error('현재 VM 상태와 권한으로는 이 작업을 실행할 수 없습니다.')
  return {
    title: 'VM ' + vmActionLabels[action], rows: [target, ['현재 상태', vmStateLabel(vm)]],
    execute: () => remu(path + '/' + action, { method: 'POST', body: {} }),
  }
}

async function diskPlan(cmd) {
  const rbd = cmd.kind === 'rbd'
  if (!rbd && !cmd.node) throw new Error('RAW 디스크의 노드 이름 또는 RBD를 입력하세요.')
  const collection = rbd ? 'storage/rbd' : 'storage/raw/' + encode(cmd.node)
  const location = rbd ? 'RBD' : 'RAW · ' + cmd.node
  const disks = await read(collection)
  const row = disk => [nameOf(disk), `${location} · ${disk.size_bytes / gib} GiB`]
  if (cmd.action === 'disk.list') {
    return result(cmd.node ? 'RAW 디스크' : 'RBD 디스크', disks.map(row))
  }
  const disk = findOne(disks, cmd.name)
  if (cmd.action === 'disk.status') return result('디스크 용량', [row(disk)])
  if (!canResource(disk, 'manage')) throw new Error('디스크 관리 권한이 필요합니다.')
  if (!(cmd.size_gib * gib > disk.size_bytes)) throw new Error('현재 용량보다 큰 최종 용량을 입력하세요.')
  const path = collection + '/' + encode(disk.name)
  return {
    title: '디스크 확장',
    rows: [[nameOf(disk), `${location} · ${disk.name}`], ['용량', `${disk.size_bytes / gib} → ${cmd.size_gib} GiB`]],
    async execute() {
      const current = findOne(await read(collection), disk.name)
      if (current.size_bytes !== disk.size_bytes) throw new Error('디스크 용량이 변경되었습니다. 다시 조회하세요.')
      await remu(path, { method: 'PUT', body: { size_gib: cmd.size_gib } })
    },
  }
}

async function creation(cmd) {
  if (!canCreate()) throw new Error('자원 생성 권한이 필요합니다.')
  if (groupAccess.enabled && !groupAccess.selected) throw new Error('상단에서 소유 그룹을 선택하세요.')
  const headers = ownershipHeaders(groupAccess.enabled ? groupAccess.selected : '', 'private')
  const rows = [['이름', cmd.name]]
  if (groupAccess.enabled) rows.push(['소유 그룹', groupName(groupAccess.selected) + ' · 개인 전용'])
  const vm = cmd.action === 'vm.create'
  const rbd = cmd.kind === 'rbd'
  if (!rbd) {
    if (!cmd.node) throw new Error('생성할 노드 이름을 입력하세요. 예를 들어 노드 host1에 RAW 디스크 data 20GB 생성')
    const node = findOne(await read('nodes'), cmd.node)
    if (node.state !== 'ready' || node.placement_allowed === false || node.network_only) {
      throw new Error('자원을 배치할 수 있는 준비된 노드를 선택하세요.')
    }
    rows.push(['노드', node.name])
    if (vm) {
      const architecture = nodeArchitecture(node)
      if (architecture === 'aarch64' && cmd.cpus > 8) throw new Error('ARM64 VM은 최대 8 vCPU까지 지원합니다.')
      let disk
      if (cmd.boot_disk) {
        const image = findOne(await read('storage/raw/' + encode(node.name)), cmd.boot_disk)
        if (!image.path || !canResource(image, 'use_resource') || !supportsArchitecture(image, 'raw', architecture, node)) {
          throw new Error('선택한 노드에서 사용할 수 있는 RAW 부팅 디스크를 지정하세요.')
        }
        disk = image.path
        rows.push(['부팅 디스크', `기존 RAW · ${nameOf(image)} · ${disk}`])
      } else {
        disk = `/var/lib/remu/volumes/${cmd.name}-${crypto.randomUUID().slice(0,8)}.raw`
        rows.push(['부팅 디스크', `새 빈 RAW ${cmd.size_gib} GiB · ${disk}`])
      }
      const boot = {
        architecture, disk, create_disk_gib: cmd.size_gib ?? 0, cpus: cmd.cpus, memory_mib: cmd.memory_mib,
        firmware: 'uefi', disk_controller: 'virtio-blk', nic: 'virtio-net', order: 'disk',
        graphics: architecture === 'x86_64', memory_stats: architecture === 'x86_64',
        vram_mib: 16, max_width: 1920, max_height: 1080,
      }
      const body = { name: cmd.name, network: 'lan', lan: 'default', boot }
      headers['X-Remu-Target-Node'] = node.name
      rows.push(['CPU · 메모리', `${cmd.cpus} vCPU · ${cmd.memory_mib} MiB · ${architecture}`],
        ['네트워크', 'default LAN'])
      return { title: 'VM 생성', rows, execute: () => remu('vms', { method: 'POST', headers, body }) }
    }
  }
  const kind = rbd ? 'RBD' : 'RAW'
  const path = rbd ? 'storage/rbd' : 'storage/raw/' + encode(cmd.node)
  const body = { name: cmd.name, size_gib: cmd.size_gib }
  rows.push(['용량', cmd.size_gib + ' GiB'])
  return { title: kind + ' 디스크 생성', rows, execute: () => remu(path, { method: 'POST', headers, body }) }
}

export async function planRequest(text) {
  const cmd = await request('/assistant', { method: 'POST', body: { text } })
  if (cmd.action === 'cluster.status') {
    const cluster = await read('cluster/status')
    return result('클러스터 상태', [
      ['노드', `${cluster.ready_nodes} / ${cluster.nodes}개 준비됨`],
      ['VM', `${cluster.active_vms} / ${cluster.vms}대 실행 중`], ['가용 자원', available(cluster)],
    ])
  }
  if (cmd.action === 'node.list' || cmd.action === 'node.status') {
    const nodes = await read('nodes')
    const items = cmd.name ? [findOne(nodes, cmd.name)] : nodes
    return result('노드 상태', items.map(node => [node.name, `${node.state} · ${available(node)}`]))
  }
  if (cmd.action === 'network.list') {
    return result('LAN', (await read('networks')).map(item => [nameOf(item), `${item.cidr} · ${item.gateway_ready ? '게이트웨이 준비됨' : item.state || '—'}`]))
  }
  if (cmd.action === 'snapshot.list') {
    return result('스냅샷', (await read('snapshots')).map(item => [item.id, `${item.vm_name || item.vm_id} · ${item.state}`]))
  }
  if (cmd.action.endsWith('.create')) return creation(cmd)
  if (cmd.action.startsWith('vm.')) return vmPlan(cmd)
  if (cmd.action.startsWith('disk.')) return diskPlan(cmd)
  throw new Error('지원하는 요청을 입력하세요.')
}
