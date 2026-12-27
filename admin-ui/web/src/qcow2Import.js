import { computed, reactive, readonly, shallowRef, watch } from 'vue'
import { auth, groupAccess, chooseGroup } from './api.js'

const current = shallowRef(null)

export const qcow2Import = readonly(current)
export const qcow2ImportBusy = computed(() => ['uploading', 'converting'].includes(current.value?.phase))

export async function qcow2ImportBytes(file) {
  if (!file || file.size < 32 || file.size > 129 * 2**30) return null
  const header = new DataView(await file.slice(0, 32).arrayBuffer())
  if (header.getUint32(0) !== 0x514649fb) return null
  const size = header.getBigUint64(24)
  if (size < 512n || size > 128n * 2n**30n || size % 512n !== 0n) return null
  // The controller reserves both the upload and expanded RAW until conversion settles.
  return file.size + Number(size)
}

watch(() => auth.user?.id, () => { current.value = null }, { flush: 'sync' })

function uploadFile(file, job) {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest()
    xhr.open('POST', `/api/remu/storage/raw/${encodeURIComponent(job.node)}/${encodeURIComponent(job.name)}/qcow2`)
    xhr.responseType = 'json'
    xhr.setRequestHeader('Content-Type', 'application/octet-stream')
    if (auth.csrf) xhr.setRequestHeader('X-CSRF-Token', auth.csrf)
    if (job.group) { xhr.setRequestHeader('X-Remu-Group',job.group);xhr.setRequestHeader('X-Remu-Group-Mode','true');xhr.setRequestHeader('X-Remu-Visibility',job.visibility) }
    xhr.upload.onprogress = event => {
      if (event.lengthComputable && event.total > 0) job.progress = Math.floor(event.loaded / event.total * 100)
    }
    xhr.upload.onload = () => { job.phase = 'converting' }
    xhr.onload = () => {
      if (xhr.status === 201) {
        resolve()
        return
      }
      if (xhr.status === 401 && current.value === job) {
        auth.user = null
        auth.csrf = ''
      }
      reject(new Error(xhr.response?.error || `HTTP ${xhr.status}`))
    }
    xhr.onerror = () => reject(new Error('QCOW2 업로드 연결이 끊겼습니다.'))
    xhr.send(file)
  })
}

export async function startQCOW2Import(file, name, node, selection, onStart) {
  if (qcow2ImportBusy.value) return false
  if (!file || !node || !/^[A-Za-z0-9_-]{1,48}$/.test(name)) {
    throw new Error('노드와 QCOW2 파일을 선택하고 올바른 RAW 이름을 입력하세요.')
  }
  const group=groupAccess.enabled?(selection?.group || await chooseGroup()):''
  const job = reactive({ name, node, group, visibility:selection?.visibility||'private', phase: 'uploading', progress: 0, error: '' })
  current.value = job
  onStart?.()
  try {
    await uploadFile(file, job)
    if (current.value !== job) return false
    job.phase = 'complete'
    return true
  } catch (error) {
    if (current.value === job) {
      job.phase = 'failed'
      job.error = error.message
    }
    return false
  }
}

export function dismissQCOW2Import() {
  if (!qcow2ImportBusy.value) current.value = null
}
