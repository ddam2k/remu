import { auth, canCreate, canResource, groupAccess, ownershipHeaders, remu, request } from './api.js'
import { menuFor } from './adminMenus.js'
import { proxyLabel, cudaDevices } from './gpu.js'
import { parseSubnet } from './resourceAddresses.js'
import { applyScale, memberCounts, policyLabel, scaleChange } from './serviceScale.js'

const read = path => remu(path, { signal: AbortSignal.timeout(30000) })
const settings = path => request(path, { signal: AbortSignal.timeout(30000) })
const id = encodeURIComponent
const titleOf = item => item.display_name || item.name || item.id
const gib = bytes => bytes == null ? '—' : (bytes / 2 ** 30).toFixed(2) + ' GiB'
const state = item => item.error ? '오류' : item.state || '—'
const resources = {
  service: ['service-groups', item => {
    const {ready, draining, waiting} = memberCounts(item)
    const target = item.vm_ids ? '직접 연결 ' + item.vm_ids.length + '대' : policyLabel(item.autoscale)
    return `${target} · 준비 ${ready}대 · 축소 중 ${draining}대 · 대기 ${waiting}대`
  }],
  archive: ['archives', item => `${item.node} · ${state(item)}`],
  network: ['networks', item => `${item.cidr} · ${item.gateway_ready ? '게이트웨이 준비됨' : state(item)}`],
  forward: ['network-forwards', item => `${item.protocol} ${item.external_port} · ${item.lan} · ${(item.nodes || []).filter(n => n.ready).length}개 노드 적용`],
  ingress: ['ingresses', item => `${item.domain || '—'} · ${item.external_port} · ${item.path} · ${item.error ? '수신 오류' : item.bound ? '수신 중' : '적용 대기'} · 준비된 백엔드 ${item.ready_backends ?? 0}개`],
  certificate: ['ingress-certificates', item => item.fingerprint || '등록됨'],
  router: ['routers', item => `${item.interfaces?.length ?? 0}개 인터페이스 · ${state(item)}`],
  share: ['storage/cephfs', item => `${item.export || item.name} · ${item.quota_bytes ? gib(item.quota_bytes) : '한도 미지정'}`],
  iso: ['storage/iso', item => gib(item.size_bytes)],
  snapshot: ['snapshots', item => `${item.vm_name || item.vm_id} · ${state(item)} · ${gib(item.stored_bytes)}`],
  user: ['/users', item => `${item.display_name || item.username} · ${item.role} · ${item.active ? '활성' : '비활성'}`],
  ssh: ['/ssh-keys', item => `${item.key_type} · ${item.fingerprint}`],
  token: ['/auth/tokens', item => `만료 ${new Date(item.expires_at * 1000).toLocaleString('ko-KR')}`],
  catalog: ['/catalog/resources', item => `${item.kind} · ${item.public_use ? '조회 + 사용' : '조회'}`],
}
const submenus = { share:'공유 폴더', iso:'ISO', certificate:'TLS 인증서' }

export function findOne(items, name) {
  const matches = items.filter(item => [item.id, item.name, item.display_name, item.username].includes(name))
  if (!matches.length) throw new Error(`${name} 자원을 찾을 수 없습니다.`)
  if (matches.length > 1) throw new Error(`${name} 이름이 중복됩니다. 그룹, 노드 또는 자원 ID를 지정하세요.`)
  return matches[0]
}

function linkFor(key, name) {
  const [url] = menuFor(key)
  const [path, search] = url.split('?')
  const query = Object.fromEntries(new URLSearchParams(search))
  if (key === 'share') query.kind = 'cephfs'
  if (key === 'iso') query.kind = key
  if (key === 'artifact') query.kind = 'raw'
  if (key === 'certificate') query.kind = 'certificate'
  if (name && ['node','vm','router','forward','service','network'].includes(key)) {
    return { path: path + '/' + id(name), query }
  }
  if (name && ['ingress','certificate','share','iso','artifact'].includes(key)) query.resource = name
  return { path, query }
}

async function groupRows(cmd) {
  const groups = (await settings('/groups')).groups
  if (!cmd.name && cmd.state !== 'quota') return groups.map(group => [group.name, group.role])
  if (!cmd.name && !groupAccess.selected) throw new Error('상단에서 그룹을 선택하거나 그룹 이름을 입력하세요.')
  const group = findOne(groups, cmd.name || groupAccess.selected)
  const data = await settings('/groups/' + id(group.id) + '/quota')
  const rows = [['그룹', group.name]]
  for (const [key,label,scale] of [['cpus','vCPU',1],['memory_mib','메모리 (GiB)',1024],['disk_bytes','디스크 (GiB)',2**30],['vms','VM 대수',1]]) {
    const quota = data[key]
    const format = n => n == null ? '무제한' : Number((n/scale).toFixed(3))
    rows.push([label, `한도 ${format(quota.limit)} · 할당 ${format(quota.allocated)} · 남은 양 ${format(quota.available)}`])
  }
  return rows
}

async function menuRows(cmd) {
  const {menu, name} = cmd
  if (menu === 'server') {
    const info = await settings('/server-settings')
    return [['관리자 도메인', info.domain || '미등록'], ['도메인 수신', info.mode === 'off' ? '꺼짐' : info.mode]]
  }
  if (menu === 'group') return groupRows(cmd)
  if (menu === 'audit') {
    const events = await settings('/audit')
    return events.filter(item => (!groupAccess.selected || [item.group_id,item.target_group_id,item.previous_group_id].includes(groupAccess.selected)) &&
      (!name || [item.username,item.resource,item.request_id].includes(name)))
      .slice(0, 50).map(event => [event.at, `${event.username || '—'} · ${event.action} · ${event.resource} · ${event.result}`])
  }
  if (menu === 'gpu') {
    const nodes = await read('nodes')
    return (name ? [findOne(nodes, name)] : nodes).filter(node => node.gpu_devices?.length || proxyLabel(node))
      .filter(node => cmd.state !== 'available' || node.state === 'ready' && (node.gpu_devices?.some(d => d.available) || node.dxg_proxy_available))
      .map(node => [node.name, `${node.state} · PCI ${node.gpu_devices?.filter(d => d.available).length || 0}/${node.gpu_devices?.length || 0}개 가용 · ${proxyLabel(node)} ${cudaDevices(node).map(d => d.name).join(', ')}`])
  }
  if (menu === 'storage') {
    const summary = await read('cluster/status')
    return [['전체 디스크 여유', gib(summary.available?.disk_bytes)], ['Ceph 여유', gib(summary.ceph?.available_bytes)]]
  }
  if (menu === 'artifact') {
    const nodes = (await read('nodes')).filter(node => node.state === 'ready' && !node.network_only)
    const results = await Promise.all(nodes.map(node => read('storage/raw/' + id(node.name))))
    return results.flat().filter(item => item.kind && item.kind !== 'disk' && (!name || titleOf(item) === name))
      .map(item => [titleOf(item), `${item.node} · ${item.format} · ${gib(item.size_bytes)}`])
  }
  const [path, describe] = resources[menu]
  const items = await (path.startsWith('/') ? settings(path) : read(path))
  const selected = !name ? items : menu === 'snapshot'
    ? items.filter(item => [item.vm_id,item.vm_name,item.id].includes(name)) : [findOne(items, name)]
  return selected.map(item => [menu === 'user' ? item.username : titleOf(item), describe(item)])
}

async function editorLink(cmd, link) {
  const {menu, name, editor} = cmd
  if (menu === 'archive' && editor === 'create') {
    if (!name) throw new Error('아카이브할 VM 이름을 입력하세요.')
    const vm = findOne(await read('vms'),name)
    if (!canResource(vm,'delete') || vm.unreachable || vm.vm_type === 'container' || vm.state !== 'stopped') {
      throw new Error('관리 권한이 있는 중지된 일반 VM을 선택하세요.')
    }
    return {path:'/vms/'+id(vm.id),query:{editor:'archive'}}
  }
  if (menu === 'vm') {
    if (editor === 'create' && canCreate()) return {path:'/vms/new'}
    if (!name) throw new Error('설정할 VM 이름을 입력하세요.')
    const vm = findOne(await read('vms'),name)
    if (!canResource(vm,'manage')) throw new Error('VM 관리 권한이 필요합니다.')
    return { path:'/vms/'+id(vm.id), query:{tab:'settings'} }
  }
  if (menu === 'node' || menu === 'group' || menu === 'artifact') {
    if (auth.user.role !== 'admin') throw new Error('관리자 권한이 필요합니다.')
  } else if (menu === 'ssh') {
    if (auth.user.role === 'viewer') throw new Error('SSH 키 관리 권한이 필요합니다.')
  } else if (!['user','server','token'].includes(menu) && !canCreate()) {
    throw new Error('자원 관리 권한이 필요합니다.')
  }
  const modes = {
    service:['create','edit'], node:['create','edit'], router:['create','edit'], network:['create'],
    forward:['create','edit'], ingress:['create','edit'], certificate:['create','edit'],
    user:['create','edit'], group:['create','edit'], server:['edit'], ssh:['create','rename','generate'],
    token:['issue'], share:['create'], iso:['create'], artifact:['create'],
  }
  if (!modes[menu]?.includes(editor)) throw new Error('이 메뉴에서 지원하는 작업을 확인하세요.')
  if (['edit','rename'].includes(editor) && menu !== 'server') {
    if (!name) throw new Error('수정할 대상 이름을 입력하세요.')
    if (menu === 'group') {
      link.query.target = findOne(groupAccess.groups, name).id
    } else {
      const path = menu === 'node' ? 'nodes' : resources[menu][0]
      const item = findOne(await (path.startsWith('/') ? settings(path) : read(path)), name)
      if (!path.startsWith('/') && !canResource(item, 'manage')) throw new Error('관리 권한이 필요합니다.')
      link = linkFor(menu, item.name)
      link.query.target = String(item.id || item.name)
    }
  }
  if (!['edit','rename'].includes(editor)) {
    link = linkFor(menu)
    if (name) link.query.target = name
  }
  link.query.editor = editor
  return link
}

export async function menuPlan(cmd) {
  const {menu, action, name} = cmd
  if (menu === 'assistant' && action === 'menu.open') {
    return { message: '관리할 대상과 원하는 작업을 한 번에 하나씩 입력해 주세요. 자원 상태를 조회하거나 관리 화면을 열 수 있어요. 생성과 변경은 내용을 확인한 뒤 실행해 주세요.' }
  }
  const [, label] = menuFor(menu)
  const title = submenus[menu] || label
  const link = linkFor(menu, name)
  if (action === 'menu.open') {
    if (menu === 'storage' && cmd.kind) link.query.kind = cmd.kind
    if (menu === 'vm' && name) link.path = '/vms/' + id(findOne(await read('vms'),name).id)
    if (menu === 'operations' && cmd.state) link.query.status = cmd.state
    if (menu === 'group' && name) link.query.group = findOne(groupAccess.groups,name).id
    return { title, rows: [], link, navigate: true }
  }
  if (action === 'menu.editor') {
    return { title, rows: name ? [['대상',name]] : [], link: await editorLink(cmd,link), editor:true }
  }
  if (action === 'menu.read') {
    if (menu === 'operations') {
      if (cmd.state) link.query.status = cmd.state
      return { title, rows: [], operationStatus: cmd.state || 'all', link }
    }
    if (menu === 'group' && name) link.query.group = findOne(groupAccess.groups,name).id
    return { title, rows: await menuRows(cmd), link, empty: true }
  }
  if (action === 'snapshot.create') {
    const vm = findOne(await read('vms'), name)
    if (!canResource(vm,'manage') || !vm.can_snapshot || vm.unreachable) throw new Error('스냅샷을 생성할 수 있는 VM을 선택하세요.')
    const body = { type: cmd.kind }
    return {
      title: '스냅샷 생성', rows: [['VM', titleOf(vm) + ' · ' + vm.id], ['종류', cmd.kind === 'full' ? '전체' : '증분']],
      execute: () => remu('vms/' + id(vm.id) + '/snapshots', {method:'POST',body}),
    }
  }
  if (action === 'service.scale' || action === 'service.resume') {
    const item = findOne(await read('service-groups'), name)
    if (!canResource(item,'manage') || item.vm_ids || item.deleting || (!item.source_vm_id && cmd.replicas === 0)) {
      throw new Error('리플리카 수를 조절할 수 있는 서비스 그룹을 선택하세요.')
    }
    const path = 'service-groups/' + id(item.name)
    const current = await read(path)
    const change = scaleChange(current, action === 'service.resume' ? null : cmd.replicas)
    return {
      title:'리플리카 수 변경', rows:[[titleOf(item),item.name],['목표',change.summary],['변경 영향',change.impact]],
      execute: () => applyScale(current, change),
    }
  }
  if (action === 'network.create') {
    if (!canCreate() || groupAccess.enabled && !groupAccess.selected) throw new Error('생성 권한과 소유 그룹을 확인하세요.')
    const range = parseSubnet(cmd.cidr)
    if (!range || range.prefix < 1 || range.prefix > 30) throw new Error('LAN 주소 대역을 확인하세요.')
    const networks = await read('networks')
    const mtu = networks.find(item => item.name === 'default')?.mtu ?? 1450
    const body = {name, cidr:cmd.cidr, kind:'overlay', mtu, nat:{enabled:false}}
    const headers = ownershipHeaders(groupAccess.enabled ? groupAccess.selected : '', 'private')
    return {
      title:'LAN 생성', rows:[['이름', name],['대역',cmd.cidr],['MTU',mtu],['NAT','사용 안 함']],
      execute: () => remu('networks',{method:'POST',headers,body}),
    }
  }
  throw new Error('지원하는 요청을 입력하세요.')
}
