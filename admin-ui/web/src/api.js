import { reactive } from 'vue'

export const auth = reactive({ user: null, csrf: '', ready: false })
export const groupAccess = reactive({ enabled: false, groups: [], selected: '', pending: null })

export async function loadGroups() {
  try {
    const result = await request('/groups')
    groupAccess.enabled = result.enabled === true
    groupAccess.groups = result.groups || []
    if (!groupAccess.groups.some(group => group.id === groupAccess.selected)) groupAccess.selected = ''
  } catch {
    groupAccess.enabled = false
    groupAccess.groups = []
    groupAccess.selected = ''
  }
}

export function chooseGroup() {
  if (groupAccess.selected) return Promise.resolve(groupAccess.selected)
  if (!groupAccess.groups.length) return Promise.reject(new Error('리소스를 생성할 그룹이 없습니다.'))
  if (groupAccess.pending) return Promise.reject(new Error('이미 그룹 선택이 진행 중입니다.'))
  return new Promise((resolve, reject) => { groupAccess.pending = { resolve, reject, group: '', visibility: 'private' } })
}

export function finishGroupChoice(confirmed) {
  const pending = groupAccess.pending
  groupAccess.pending = null
  if (!pending) return
  if (confirmed && pending.group) pending.resolve(pending.group)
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
  const response = await fetch('/api' + path, { ...options, headers, credentials: 'same-origin' })
  if (response.status === 204) return null
  if (response.ok && responseType === 'blob') return response.blob()
  const type = response.headers.get('content-type') || ''
  const data = type.includes('application/json') ? await response.json() : await response.text()
  if (!response.ok) {
    if (response.status === 401 && path !== '/auth/login') { auth.user = null; auth.csrf = '' }
    const error = new Error(data?.error || `${response.status} ${response.statusText}`)
    error.status = response.status
    throw error
  }
  return data
}

export async function checkSession() {
  try {
    const data = await request('/auth/me')
    auth.user = data.user; auth.csrf = data.csrf
    await loadGroups()
  } catch { auth.user = null; auth.csrf = '' }
  auth.ready = true
}

function createsResource(path, method) {
  if (method !== 'POST') return false
  return /^(vms|networks|routers|network-forwards|ingresses|ingress-certificates|service-groups|storage\/(rbd|cephfs)|storage\/raw\/[^/]+(?:\/[^/]+\/(?:overlay|docker|qcow2))?)$/.test(path)
}

export async function remu(path, options = {}) {
  const headers = { ...options.headers }
  if (groupAccess.enabled) {
    headers['X-Remu-Group-Mode'] = 'true'
    if (groupAccess.selected) headers['X-Remu-View-Group'] = groupAccess.selected
    if (createsResource(path, options.method) && !headers['X-Remu-Group']) headers['X-Remu-Group'] = await chooseGroup()
  }
  return request('/remu/' + path, { ...options, headers })
}
