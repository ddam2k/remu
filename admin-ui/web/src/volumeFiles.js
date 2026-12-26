import { reactive } from 'vue'

export const joinPath = (folder, name) => folder ? folder + '/' + name : name

export function volumeBusy(attachments) {
  return attachments?.some(vm => vm.unreachable || !['stopped', 'failed'].includes(vm.state)) ?? false
}

export function fileSize(size) {
  if (size == null) return '—'
  if (size < 1024) return size + ' B'
  const unit = Math.min(4, Math.floor(Math.log2(size) / 10))
  return (size / 1024 ** unit).toFixed(1) + ' ' + ['B', 'KiB', 'MiB', 'GiB', 'TiB'][unit]
}

export function message(error) {
  if (error.name === 'AbortError') return '업로드를 취소했습니다.'
  if (error.status === 403) return '이 볼륨의 파일을 관리할 권한이 없습니다.'
  if (error.status === 404) return '디스크 또는 파일을 찾을 수 없습니다. 노드의 파일 관리 지원 여부도 확인하세요.'
  if (/in use|active VM|reserved for hotplug|lock overlay disk|acquire exclusive RBD lock/.test(error.message))
    return '사용 중인 디스크입니다. VM을 중지하거나 디스크를 분리한 후 다시 시도하세요.'
  if (/already exists/.test(error.message)) return '같은 이름의 파일이나 폴더가 있습니다. 이름을 바꿔 업로드하세요.'
  if (/file changed/.test(error.message)) return '원본 파일이 변경되어 작업을 중단했습니다. 목록을 새로고침한 뒤 다시 열어 주세요.'
  if (/boot file already registered/.test(error.message)) return '같은 내용의 부팅 파일이 이미 RAW 목록에 있습니다.'
  if (/file not found|folder not found/.test(error.message)) return '파일 또는 폴더를 찾을 수 없습니다. 목록을 새로고침하세요.'
  if (/file is not editable/.test(error.message)) return '이 파일은 현재 파일시스템에서 수정할 수 없습니다.'
  if (/unsupported initrd format/.test(error.message)) return '지원하지 않는 initrd 형식입니다. CPIO, gzip, XZ, Zstandard, LZ4 이미지를 확인하세요.'
  if (/invalid compressed initrd|CPIO|truncated LZ4/.test(error.message)) return '압축 데이터 또는 CPIO 구조가 올바르지 않습니다.'
  if (/initrd expansion limit|initrd size limit/.test(error.message)) return '압축을 푼 initrd와 저장할 이미지의 크기는 각각 512 MiB까지 가능합니다.'
  if (/initrd entry is read-only/.test(error.message)) return '이 항목은 읽기 전용입니다.'
  if (/too large to edit/.test(error.message)) return '512 MiB 이하의 파일을 편집할 수 있습니다.'
  if (/operation in progress/.test(error.message)) return '다른 작업이 끝난 후 다시 시도하세요.'
  if (/base of a persistent overlay|parent of another overlay/.test(error.message)) return '다른 오버레이가 참조하는 원본은 변경할 수 없습니다.'
  if (/more than 5000 entries/.test(error.message)) return '항목이 5,000개를 넘는 폴더는 열 수 없습니다.'
  if (/read-only volume/.test(error.message)) return '읽기 전용 볼륨입니다. 파일을 변경할 수 없습니다.'
  return error.message
}

export function volumeBrowser(endpoint, request) {
  const state = reactive({
    volumes: [], number: null, path: '', entries: null, loading: false,
    operation: '', uploading: false, error: '', notice: '',
  })
  let upload
  const query = (path, extra = {}) => '?' + new URLSearchParams({ volume: state.number, path, ...extra })
  const filePath = (name, extra) => endpoint + '/file' + query(joinPath(state.path, name), extra)
  const busy = () => state.loading || !!state.operation

  async function list() {
    state.entries = null
    if (state.number != null) state.entries = await request(endpoint + '/files' + query(state.path))
  }

  async function open(path = '', number = state.number, discover = false) {
    if (busy()) return
    state.loading = true
    state.error = state.notice = ''
    state.path = path
    state.number = number
    state.entries = null
    try {
      if (discover) {
        state.volumes = await request(endpoint + '/volumes')
        const supported = state.volumes.filter(volume => volume.format)
        if (!supported.some(volume => volume.number === number)) {
          state.number = (supported.find(volume => volume.format !== 'FAT') || supported[0])?.number ?? null
          state.path = ''
        }
      }
      await list()
    } catch (e) { state.error = message(e) }
    finally { state.loading = false }
  }

  async function change(operation, action) {
    if (busy() || !state.entries) return
    state.error = state.notice = ''
    state.operation = operation
    try { await action() }
    catch (e) { state.error = message(e) }
    finally {
      state.operation = '목록 갱신 중…'
      try { await list() }
      catch (e) { state.error = [state.error, message(e)].filter(Boolean).join(' · ') }
      state.operation = ''
    }
  }

  function remove(item) {
    if (!item.regular || !item.version || !state.entries?.includes(item)) return
    return change('삭제 중…', async () => {
      await request(filePath(item.name, { version: item.version }), { method: 'DELETE' })
      state.notice = item.name + ' 파일을 삭제했습니다.'
    })
  }

  function send(files) {
    if (!files.length) return
    return change('업로드 준비 중…', async () => {
      upload = new AbortController()
      state.uploading = true
      try {
        for (const [i, file] of files.entries()) {
          state.operation = '업로드 중 (' + (i + 1) + '/' + files.length + ') · ' + file.name + ' · ' + fileSize(file.size)
          if (state.entries.some(item => item.name === file.name)) throw new Error('already exists')
          await request(filePath(file.name), {
            method: 'PUT', body: file, signal: upload.signal,
            headers: { 'Content-Type': 'application/octet-stream' },
          })
          state.notice = '파일 ' + (i + 1) + '개를 업로드했습니다.'
        }
      } finally { state.uploading = false; upload = null }
    })
  }

  return {
    state, open, filePath, remove, send, cancel: () => upload?.abort(),
    refresh: () => open(state.path, state.number, true),
  }
}
