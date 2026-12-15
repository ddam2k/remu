import { computed, reactive, readonly, shallowRef, watch } from 'vue'
import { auth, remu } from './api.js'

const current = shallowRef(null)
const legacyChunk = 1 << 20
const isoPath = name => `storage/iso/${encodeURIComponent(name)}`
const retryDelay = attempt => new Promise(resolve => setTimeout(resolve, 250 * 2 ** attempt))

export const isoUpload = readonly(current)
export const isoUploadBusy = computed(() => ['uploading', 'cancelling', 'registering'].includes(current.value?.phase))

watch(() => auth.user?.id, () => { current.value = null }, { flush: 'sync' })

function temporaryError(error) {
  return [502, 503, 504].includes(error.status) || error instanceof TypeError ||
    (error.status === 409 && error.message === 'ISO is in use')
}

export async function uploadIso(file, name) {
  if (isoUploadBusy.value) return false
  if (!file || !/^[A-Za-z0-9_-]{1,48}$/.test(name)) throw new Error('ISO 파일과 올바른 관리 이름을 입력하세요.')
  if (file.size < 34816 || file.size > 16 * 1073741824 || file.size % 2048) {
    throw new Error('ISO 크기는 34 KiB 이상, 16 GiB 이하이며 2048바이트 배수여야 합니다.')
  }

  const upload = reactive({ name, phase: 'uploading', progress: 0, error: '' })
  current.value = upload
  const base = isoPath(name)
  let chunkSize = 8 << 20
  let offset = 0, retries = 0

  try {
    while (current.value === upload && upload.phase === 'uploading' && offset < file.size) {
      const chunk = file.slice(offset, offset + chunkSize)
      try {
        await remu(`${base}/chunks/${offset}`, { method: 'PUT', body: chunk, headers: { 'Content-Type': 'application/octet-stream' } })
      } catch (error) {
        if (current.value !== upload || upload.phase !== 'uploading') break
        const legacyLimit = error.status === 413 || (error.status === 400 && error.message === 'invalid ISO chunk')
        if (legacyLimit && chunk.size > legacyChunk) {
          chunkSize = legacyChunk
          retries = 0
          continue
        }
        if (retries === 2 || !temporaryError(error)) throw error
        await retryDelay(retries++)
        continue
      }
      offset += chunk.size
      retries = 0
      upload.progress = Math.floor(offset / file.size * 100)
    }

    if (current.value !== upload) return false
    if (upload.phase === 'cancelling') {
      await removeStage(upload)
      return false
    }

    upload.phase = 'registering'
    await remu(`${base}/complete`, { method: 'POST', body: { size_bytes: file.size } })
    if (current.value !== upload) return false
    upload.phase = 'complete'
    return true
  } catch (error) {
    if (current.value === upload) {
      upload.phase = 'failed'
      upload.error = error.message
    }
    return false
  }
}

async function removeStage(upload) {
  upload.phase = 'cancelling'
  upload.error = ''
  for (let retries = 0; current.value === upload; retries++) {
    try {
      await remu(`${isoPath(upload.name)}/upload`, { method: 'DELETE' })
      upload.phase = 'cancelled'
      return
    } catch (error) {
      if (retries === 2 || !temporaryError(error)) {
        upload.phase = 'cancel-failed'
        upload.error = error.message
        return
      }
      await retryDelay(retries)
    }
  }
}

export function cancelIsoUpload() {
  const upload = current.value
  if (upload?.phase === 'uploading') {
    // Let the outstanding chunk settle before removing the staging file.
    upload.phase = 'cancelling'
  } else if (upload?.phase === 'cancel-failed' || upload?.phase === 'failed') {
    return removeStage(upload)
  }
}

export function dismissIsoUpload() {
  if (!isoUploadBusy.value) current.value = null
}
