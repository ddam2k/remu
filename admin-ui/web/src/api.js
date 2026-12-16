import { reactive } from 'vue'

export const auth = reactive({ user: null, csrf: '', ready: false })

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
  } catch { auth.user = null; auth.csrf = '' }
  auth.ready = true
}

export function remu(path, options) { return request('/remu/' + path, options) }
