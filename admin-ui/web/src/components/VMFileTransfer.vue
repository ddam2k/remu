<script setup>
import EditorDialog from './EditorDialog.vue'
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { auth, groupAccess, remu } from '../api'
import { bytes } from '../vmMetrics'

const props = defineProps({ vm: { type: Object, required: true } })
const status = ref(null), error = ref(''), loading = ref(false), changing = ref(false)
const path = ref(''), children = ref({}), expanded = ref(new Set([''])), folderName = ref('')
const creatingFolder = ref(false), folderBusy = ref(false)
const input = ref(null), upload = ref(null), drag = ref(false)
const endpoint = computed(() => 'vms/' + encodeURIComponent(props.vm.id) + '/transfer')
const items = computed(() => children.value[path.value] || [])
const stateText = computed(() => {
  if (!status.value?.available) return '장치 미설정'
  if (status.value.requested && status.value.mounted) return '연결됨'
  if (status.value.requested) return '게스트 마운트 대기'
  if (status.value.mounted) return '게스트 언마운트 대기'
  return '분리됨'
})
const join = (parent, name) => parent ? parent + '/' + name : name
const tree = computed(() => {
  const rows = []
  function visit(parent, depth) {
    rows.push({ path: parent, label: parent.split('/').pop() || '전송 폴더', depth })
    if (!expanded.value.has(parent)) return
    for (const child of children.value[parent] || []) {
      if (child.directory) visit(join(parent, child.name), depth + 1)
    }
  }
  visit('', 0)
  return rows
})
const query = value => '?' + new URLSearchParams({ path: value })
const downloadUrl = item => '/api/remu/' + endpoint.value + '/file' + query(join(path.value, item.name))
let timer, alive = true, statusPending = false
async function refreshStatus() {
  if (statusPending) return
  statusPending = true
  try {
    const next = await remu(endpoint.value)
    if (!alive) return
    const previous = status.value
    status.value = next
    if (next.available && (!previous || !previous.available || previous.mounted !== next.mounted)) await list(path.value)
  } catch (e) {
    if (alive) {
      if (e.status === 404 && !props.vm.file_transfer) status.value = { available: false }
      else error.value = e.message
    }
  } finally { statusPending = false }
}
async function list(folder) {
  loading.value = true
  try {
    const result = await remu(endpoint.value + '/files' + query(folder))
    if (alive) children.value = { ...children.value, [folder]: result }
  } catch (e) { if (alive) error.value = e.message }
  finally { loading.value = false }
}
async function select(folder) {
  if (upload.value) return
  path.value = folder
  expanded.value.add(folder)
  await list(folder)
}
async function toggle(row) {
  if (expanded.value.has(row.path)) { expanded.value.delete(row.path); return }
  expanded.value.add(row.path)
  await list(row.path)
}
async function attach(attached) {
  changing.value = true; error.value = ''
  try { status.value = await remu(endpoint.value, { method: 'PUT', body: { attached } }) }
  catch (e) { error.value = e.message }
  finally { changing.value = false }
}
function openFolder() {
  folderName.value = ''
  error.value = ''
  creatingFolder.value = true
}
async function mkdir() {
  const name = folderName.value.trim()
  if (!name || name.includes('/')) return
  folderBusy.value = true
  error.value = ''
  try {
    await remu(endpoint.value + '/files', { method: 'POST', body: { path: join(path.value, name) } })
    creatingFolder.value = false
    await list(path.value)
  } catch (e) { error.value = e.message }
  finally { folderBusy.value = false }
}
function sendFile(file, folder) {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest()
    xhr.open('PUT', '/api/remu/' + endpoint.value + '/file' + query(join(folder, file.name)))
    xhr.setRequestHeader('Content-Type', 'application/octet-stream')
    if (auth.csrf) xhr.setRequestHeader('X-CSRF-Token', auth.csrf)
    if (groupAccess.enabled) {
      xhr.setRequestHeader('X-Remu-Group-Mode', 'true')
      if (groupAccess.selected) xhr.setRequestHeader('X-Remu-View-Group', groupAccess.selected)
    }
    xhr.upload.onprogress = event => { if (upload.value) upload.value.loaded = event.loaded }
    xhr.onload = () => {
      if (xhr.status >= 200 && xhr.status < 300) resolve()
      else {
        let message = 'HTTP ' + xhr.status
        try { message = JSON.parse(xhr.responseText).error || message } catch {}
        reject(new Error(message))
      }
    }
    xhr.onerror = () => reject(new Error('파일 업로드 연결이 끊겼습니다.'))
    xhr.onabort = () => reject(new Error('파일 업로드가 취소되었습니다.'))
    xhr.send(file)
  })
}
async function uploadFiles(files) {
  if (!status.value?.available || upload.value) return
  const folder = path.value
  error.value = ''
  try {
    for (const file of files) {
      upload.value = { name: file.name, size: file.size, loaded: 0 }
      await sendFile(file, folder)
    }
  } catch (e) { error.value = e.message }
  finally { upload.value = null; if (alive) await list(folder) }
}
function drop(event) { drag.value = false; uploadFiles(Array.from(event.dataTransfer.files)) }
function permission(mode) {
  const value = parseInt(mode, 8)
  return [6,3,0].map(shift => [4,2,1].map((bit,index) => value & (bit << shift) ? 'rwx'[index] : '-').join('')).join('')
}
onMounted(() => { refreshStatus(); timer = setInterval(refreshStatus, 2000) })
onUnmounted(() => { alive = false; clearInterval(timer) })
</script>

<template>
  <section class="panel padded transfer-panel">
    <header class="panel-head">
      <div>
        <h2>파일 관리</h2>
        <p class="muted">VM 전용 로컬 파일 교환 폴더</p>
      </div>
      <div class="actions">
        <span :class="['badge',status?.mounted&&status?.requested?'good':'neutral']">{{ stateText }}</span>
        <button class="button" :disabled="!status?.available || props.vm.state!=='running' || changing" @click="attach(!status.requested)">{{status?.requested ? '분리' : '연결'}}</button>
        <button class="button" :disabled="loading || !status?.available" @click="list(path)">↻ 새로고침</button>
      </div>
    </header>
    <p v-if="error" class="error-banner" role="alert">{{error}}</p>
    <p v-if="!status" class="muted">파일 전송 장치를 확인하는 중입니다.</p>
    <p v-else-if="!status.available" class="muted">VM을 중지한 뒤 설정에서 로컬 파일 전송 장치를 활성화하고 시작하세요. 이후에는 실행 중에 연결 및 분리할 수 있습니다.</p>
    <template v-else>
      <div class="transfer-info">
        <span>게스트 마운트 경로 <code>{{status.mount_path}}</code></span>
        <span v-if="status.requested&&!status.mounted" class="muted">게스트의 마운트 확인을 기다리는 중입니다.</span>
        <span v-if="!status.requested&&status.mounted" class="muted">게스트에서 사용 중인 파일을 닫으면 안전하게 분리됩니다. 수동 마운트한 경우 sync 및 umount /mnt/remu-transfer를 실행하세요.</span>
        <details v-if="!status.mounted">
          <summary>일반 Linux 게스트에 자동 연결 도우미 설치</summary>
          <pre>modprobe qemu_fw_cfg
sh /sys/firmware/qemu_fw_cfg/by_name/opt/remu/transfer-install.sh/raw</pre>
          <p class="muted">컨테이너 이미지 VM은 자동 설치됩니다. 수동으로 연결할 수도 있습니다.</p>
          <pre>mkdir -p /mnt/remu-transfer
mount -t virtiofs remu-transfer /mnt/remu-transfer</pre>
        </details>
      </div>
      <div class="transfer-browser">
        <nav class="folder-tree" aria-label="폴더 트리">
          <strong>폴더</strong>
          <div v-for="row in tree" :key="row.path" class="folder-row" :class="{selected:row.path===path}" :style="{paddingLeft: 8+row.depth*16+'px'}">
            <button class="expand" type="button" :aria-label="expanded.has(row.path)?'접기':'펼치기'" @click="toggle(row)">{{expanded.has(row.path)?'▾':'▸'}}</button>
            <button class="folder-name" type="button" @click="select(row.path)">{{row.label}}</button>
          </div>
        </nav>
        <div class="file-pane" :class="{dragging:drag}" @dragover.prevent="drag=true" @dragleave.prevent="drag=false" @drop.prevent="drop">
          <div class="toolbar multi">
            <strong class="path">/{{path}}</strong>
            <div class="actions">
              <input ref="input" type="file" multiple hidden @change="uploadFiles(Array.from($event.target.files));$event.target.value=''">
              <button class="primary small" :disabled="!!upload" @click="input.click()">파일 업로드</button>
              <button class="button small" :disabled="!!upload" @click="openFolder">폴더 생성</button>
            </div>
          </div>
          <div v-if="upload" class="upload-progress"><span>{{upload.name}} · {{bytes(upload.loaded)}} / {{bytes(upload.size)}}</span><progress :value="upload.loaded" :max="upload.size||1"></progress></div>
          <div class="table-scroll">
            <table><thead><tr><th>이름</th><th>크기</th><th>권한</th><th>UID:GID</th><th>수정 시간</th><th>작업</th></tr></thead>
              <tbody>
                <tr v-if="path"><td colspan="6"><button class="text-link" @click="select(path.split('/').slice(0,-1).join('/'))">↰ 상위 폴더</button></td></tr>
                <tr v-for="item in items" :key="item.name">
                  <td><button v-if="item.directory" class="text-link" @click="select(join(path,item.name))">▸ {{item.name}}</button><span v-else>{{item.name}}</span></td>
                  <td>{{item.directory?'—':bytes(item.size_bytes)}}</td>
                  <td class="mono">{{permission(item.mode)}} ({{item.mode}})</td><td class="mono">{{item.uid}}:{{item.gid}}</td>
                  <td>{{new Date(item.modified_unix*1000).toLocaleString('ko-KR')}}</td>
                  <td><a v-if="item.regular" class="button small" :href="downloadUrl(item)" :download="item.name">다운로드</a></td>
                </tr>
              </tbody>
            </table>
          </div>
          <div v-if="!items.length" class="empty">{{loading?'불러오는 중…':'파일을 여기로 끌어다 놓을 수 있습니다.'}}</div>
        </div>
      </div>
    </template>
  </section>
  <EditorDialog v-if="creatingFolder" title="폴더 생성" submit-label="생성" :busy="folderBusy" :error="error"
    :submit-disabled="!folderName.trim()" @close="creatingFolder = false; error = ''" @submit="mkdir">
    <p class="muted">/{{ path }}</p>
    <label>새 폴더 이름<input v-model="folderName" required pattern="[^\/]+" title="폴더 이름에는 /를 사용할 수 없습니다."></label>
  </EditorDialog>
</template>

<style scoped>
.transfer-info { display: grid; gap: 8px; padding: 8px 0 16px; }
.transfer-info pre { white-space: pre-wrap; }
.transfer-browser { display: grid; grid-template-columns: minmax(160px, 220px) minmax(0, 1fr); min-height: 360px; border: 1px solid var(--line, #d8dee5); border-radius: 6px; overflow: hidden; }
.folder-tree { border-right: 1px solid var(--line, #d8dee5); padding: 12px 4px; overflow: auto; }
.folder-tree strong { display: block; padding: 0 8px 10px; }
.folder-row { display: flex; align-items: center; gap: 4px; padding-block: 5px; }
.folder-row.selected { background: var(--surface-hover, #e5edf9); color: #2854a0; }
.folder-row button, .text-link { background: transparent; border: 0; color: inherit; cursor: pointer; text-align: left; padding: 2px; }
.folder-name { overflow-wrap: anywhere; }
.file-pane { min-width: 0; }
.file-pane.dragging { outline: 2px dashed #3872db; outline-offset: -3px; }
.toolbar { gap: 10px; padding: 10px; flex-wrap: wrap; }
.path { overflow-wrap: anywhere; }
.upload-progress { display: grid; gap: 6px; padding: 10px; }
.upload-progress progress { width: 100%; }
td { white-space: nowrap; }
@media(max-width: 750px) { .transfer-browser { grid-template-columns: 1fr; } .folder-tree { border-right: 0; border-bottom: 1px solid var(--line, #d8dee5); max-height: 180px; } }
</style>
