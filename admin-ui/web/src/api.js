import { reactive } from 'vue'

export const auth = reactive({ user: null, csrf: '', ready: false })
export const groupAccess = reactive({ enabled: false, groups: [], selected: '', ownership:'all', pending: null })
const retryKeys = new Map()

export async function loadGroups() {
  try {
    const result = await request('/groups')
    groupAccess.enabled = result.enabled === true
    groupAccess.groups = result.groups || []
    if (!groupAccess.groups.some(group => group.id === groupAccess.selected)) groupAccess.selected = ''
  } catch (error) {
    if (error.status===401) {
      groupAccess.enabled = false
      groupAccess.groups = []
      groupAccess.selected = ''
    }
  }
}

export function chooseCreation(name='') {
  if (!groupAccess.groups.length) return Promise.reject(new Error('리소스를 생성할 그룹이 없습니다.'))
  if (groupAccess.pending) return Promise.reject(new Error('이미 그룹 선택이 진행 중입니다.'))
  return new Promise((resolve, reject) => {
    groupAccess.pending = { resolve, reject, group: groupAccess.selected, visibility: 'private', name }
  })
}

export async function chooseGroup() {
  return groupAccess.selected || (await chooseCreation()).group
}

export function groupName(id) {
  return groupAccess.groups.find(group => group.id === id)?.name || id || '미등록'
}

export function matchesOwnership(item) {
  if (!groupAccess.enabled || groupAccess.ownership === 'all') return true
  const own = item?.owner_id === auth.user?.principal
  return groupAccess.ownership === 'mine' ? own : Boolean(item?.group_id) && !own
}

export function ownershipHeaders(group, visibility) {
  return group ? {'X-Remu-Group':group,'X-Remu-View-Group':group,'X-Remu-Visibility':visibility||'private'} : {}
}

export function resourceLabel(item) {
  if (!item?.group_id) return '미등록'
  const visibility = { private:'개인 전용', group:'그룹 공유', public:'공개' }[item.visibility]
  return [groupName(item.group_id), item.owner_id === auth.user?.principal ? '내 리소스' : '그룹 리소스', visibility].filter(Boolean).join(' · ')
}

export function finishGroupChoice(confirmed) {
  const pending = groupAccess.pending
  groupAccess.pending = null
  if (!pending) return
  if (confirmed && pending.group) pending.resolve({group:pending.group,visibility:pending.visibility})
  else pending.reject(new Error('그룹 선택이 취소되었습니다.'))
}

export function canCreate() {
  return groupAccess.enabled ? groupAccess.groups.length > 0 : auth.user?.role !== 'viewer'
}

export function canResource(resource, permission) {
  if (!groupAccess.enabled || !resource?.permissions) return auth.user?.role !== 'viewer'
  return resource.permissions[permission] === true
}

export async function request(path, { responseType, ...options } = {}) {
  const headers = { ...(options.headers || {}) }
  if (options.body !== undefined && typeof options.body !== 'string' && !(options.body instanceof Blob) && !(options.body instanceof ArrayBuffer)) {
    options.body = JSON.stringify(options.body)
    headers['Content-Type'] = 'application/json'
  }
  if (options.method && options.method !== 'GET' && auth.csrf) headers['X-CSRF-Token'] = auth.csrf
  let fingerprint
  if ((groupAccess.enabled || path === '/remu/container-jobs') && options.method && options.method !== 'GET' && !headers['Idempotency-Key'] &&
      /^(\/remu\/|\/groups(?:\/|$)|\/resources\/)/.test(path) &&
      !/\/(?:console|input|screen|container-env|autostart|chunks|qcow2|transfer)(?:\/|$)/.test(path) &&
      (options.body === undefined || typeof options.body === 'string') && globalThis.crypto?.subtle) {
    const scope = JSON.stringify([auth.user?.principal, options.method, path, headers['X-Remu-Group'] || '',
      headers['X-Remu-Visibility'] || '', headers['X-Remu-Target-Node'] || '', options.body || ''])
    fingerprint = Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',new TextEncoder().encode(scope))),byte=>byte.toString(16).padStart(2,'0')).join('')
    if (!retryKeys.has(fingerprint)) {
      if (retryKeys.size >= 200) retryKeys.delete(retryKeys.keys().next().value)
      retryKeys.set(fingerprint,crypto.randomUUID().replaceAll('-',''))
    }
    headers['Idempotency-Key'] = retryKeys.get(fingerprint)
  }
  const response = await fetch('/api' + path, { ...options, headers, credentials: 'same-origin' })
  if (response.ok && fingerprint) retryKeys.delete(fingerprint)
  if (response.status === 204) return null
  if (response.ok && responseType === 'blob') return response.blob()
  const type = response.headers.get('content-type') || ''
  const data = type.includes('application/json') ? await response.json() : await response.text()
  if (!response.ok) {
    if (response.status === 401 && path !== '/auth/login') { auth.user = null; auth.csrf = '' }
    let message=data?.error || `${response.status} ${response.statusText}`
    if(message==='quota_exceeded'&&data.details){
      const labels={cpus:['vCPU',1],memory_mib:['메모리 (GiB)',1024],disk_bytes:['디스크 (GiB)',2**30],vms:['VM 대수',1]}
      const deficits=Object.entries(data.details).filter(([key])=>labels[key]).map(([key,field])=>{
        const [label,scale]=labels[key]
        const format=value=>Number((value/scale).toFixed(3)).toLocaleString('ko-KR')
        return `${label}: 요청 ${format(field.requested_delta)}, 잔여 ${format(field.available)}`
      })
      if(deficits.length)message=`그룹 쿼터를 초과했습니다. ${deficits.join(' · ')}`
    }
    if(message==='group_has_dependencies'&&data.details){
      message=`그룹 삭제 전에 리소스 ${data.details.resources?.length||0}개, 멤버 ${data.details.members?.length||0}명, 수신 공유 ${data.details.incoming_shares?.length||0}개를 정리하세요.`
    }
    if(['resource_in_use','network_in_use'].includes(message)&&data.details){
      const names=(data.details.resources||[]).map(item=>item.name||`${item.kind}/${item.id}`)
      message=`참조 중인 리소스 ${data.details.count}개가 있습니다.${names.length?' '+names.join(', '):''}`
    }
    if(message==='node_has_resources'&&data.details?.resources?.length){
      const ids=data.details.resources.map(item=>typeof item==='string'?item:`${item.kind}/${item.id}`)
      message=`노드에 리소스가 남아 있습니다. ${ids.join(', ')}`
    }
    const error = new Error(message)
    error.status = response.status
    error.details = data?.details
    throw error
  }
  return data
}

export async function checkSession() {
  try {
    const data = await request('/auth/me')
    auth.user = data.user; auth.csrf = data.csrf
    if (Array.isArray(data.groups)) {
      groupAccess.enabled = data.group_access_enabled === true
      groupAccess.groups = data.groups
    } else {
      await loadGroups()
    }
  } catch { auth.user = null; auth.csrf = '' }
  auth.ready = true
}

function createsResource(path, method) {
  if (method !== 'POST') return false
  return /^(container-jobs|vms|networks|routers|network-forwards|ingresses|ingress-certificates|service-groups|storage\/(rbd|cephfs)|storage\/raw\/[^/]+(?:\/[^/]+\/(?:overlay|docker|qcow2))?)$/.test(path)
}

export async function remu(path, options = {}) {
  const headers = { ...options.headers }
  if (groupAccess.enabled) {
    headers['X-Remu-Group-Mode'] = 'true'
    if (groupAccess.selected && !headers['X-Remu-View-Group']) headers['X-Remu-View-Group'] = groupAccess.selected
    if (createsResource(path, options.method) && !headers['X-Remu-Group']) {
      const selection = await chooseCreation(options.body?.name || '')
      headers['X-Remu-Group'] = selection.group
      headers['X-Remu-Visibility'] = selection.visibility
    }
  }
  return request('/remu/' + path, { ...options, headers })
}
