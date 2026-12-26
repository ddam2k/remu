<script setup>
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { readScope, remu } from '../api'
import { fileSize, joinPath, volumeBrowser } from '../volumeFiles'
import { MAX_EDIT } from '../volumeEditor'
import VolumeEditor from './VolumeEditor.vue'
import InitrdEditor from './InitrdEditor.vue'

const props = defineProps({
  endpoint: { type: String, required: true },
  title: { type: String, required: true },
})
const emit = defineEmits(['close', 'changed'])
const dialog = ref(null), input = ref(null), search = ref('')
const editing = ref(null)
const archive = ref(false)
function edit(item, initrd = false) {
  archive.value = initrd
  editing.value = item
}
const { state, open, filePath, refresh, send, cancel, remove } = volumeBrowser(props.endpoint, remu)
const busy = computed(() => state.loading || !!state.operation)
const crumbs = computed(() => {
  const parts = state.path ? state.path.split('/') : []
  return parts.map((name, i) => ({ name, path: parts.slice(0, i + 1).join('/') }))
})
const shown = computed(() => {
  const key = search.value.trim().toLowerCase()
  return state.entries?.filter(entry => entry.name.toLowerCase().includes(key)) || []
})
const formatted = new Intl.DateTimeFormat('ko-KR', { dateStyle: 'medium', timeStyle: 'short' })

async function saved() {
  const name = editing.value.name
  editing.value = null
  emit('changed')
  await open(state.path)
  state.notice = name + ' 파일을 저장했습니다.'
}

async function deleteFile(item) {
  const path = joinPath(state.path, item.name)
  if (!window.confirm('/' + path + ' (' + fileSize(item.size_bytes) + ') 파일을 영구 삭제할까요?\n이 작업은 되돌릴 수 없습니다.')) return
  await remove(item)
  if (state.notice) emit('changed')
}

async function upload(event) {
  const files = Array.from(event.target.files)
  event.target.value = ''
  if (!files.length) return
  search.value = ''
  await send(files)
  if (state.notice) emit('changed')
}

watch(() => [state.number, state.path], () => { search.value = '' })
watch(readScope, () => emit('close'))
onMounted(() => { dialog.value.showModal(); refresh() })
onBeforeUnmount(() => { cancel(); dialog.value.close() })
</script>

<template>
  <dialog ref="dialog" class="modal volume-files" aria-labelledby="volume-files-title"
    @cancel.prevent="!state.operation && emit('close')">
    <header class="panel-head">
      <div>
        <div class="eyebrow">볼륨 파일 관리</div>
        <h2 id="volume-files-title">{{ title }}</h2>
      </div>
      <button class="icon-button" aria-label="닫기" :disabled="!!state.operation" @click="emit('close')">×</button>
    </header>
    <div class="actions controls">
      <select v-if="state.volumes.length" :value="state.number ?? state.volumes[0].number" :disabled="busy || state.number == null"
        aria-label="볼륨 선택" @change="open('', Number($event.target.value))">
        <option v-for="v in state.volumes" :key="v.number" :disabled="!v.format" :value="v.number">
          {{ v.number ? '파티션 ' + v.number : '전체 디스크' }}{{ v.name ? ' · ' + v.name : '' }} · {{ v.format || '미지원' }} · {{ fileSize(v.size_bytes) }}
        </option>
      </select>
      <button class="button" :disabled="busy" @click="refresh">새로고침</button>
      <input ref="input" type="file" multiple hidden @change="upload">
      <button class="primary" :disabled="busy || !state.entries" @click="input.click()">파일 업로드</button>
    </div>
    <p v-if="state.error" class="error-banner" role="alert">{{ state.error }}</p>
    <p v-if="state.notice" class="success-banner" role="status">{{ state.notice }}</p>
    <div v-if="state.operation" class="progress actions" role="status">
      <progress aria-label="파일 작업 진행 중"></progress>
      <span>{{ state.operation }}</span>
      <button v-if="state.uploading" class="button small" @click="cancel">업로드 취소</button>
    </div>
    <div v-if="state.number != null" class="browser">
      <div class="toolbar">
        <nav aria-label="현재 폴더">
          <button :disabled="busy || !state.path" @click="open()">루트</button>
          <template v-for="crumb in crumbs" :key="crumb.path">
            <span>/</span>
            <button :disabled="busy || crumb.path === state.path" @click="open(crumb.path)">{{ crumb.name }}</button>
          </template>
        </nav>
        <input v-model="search" type="search" aria-label="현재 폴더에서 검색" placeholder="이름 검색" :disabled="busy || !state.entries">
      </div>
      <div v-if="state.entries" class="table-scroll" :aria-busy="busy">
        <table>
          <thead><tr><th>이름</th><th>크기</th><th class="date">수정 시간</th><th>작업</th></tr></thead>
          <tbody>
            <tr v-for="item in shown" :key="item.name">
              <td>
                <button v-if="item.directory" class="folder" :disabled="busy" @click="open(joinPath(state.path, item.name))">
                  <svg aria-hidden="true" width="17" height="16" viewBox="0 0 20 16" fill="currentColor"><path d="M0 2a2 2 0 0 1 2-2h5l2 2h9a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H2a2 2 0 0 1-2-2Z"/></svg>
                  <bdi>{{ item.name }}</bdi>
                </button>
                <template v-else><bdi>{{ item.name }}</bdi> <small v-if="!item.regular">작업 미지원</small></template>
              </td>
              <td>{{ item.directory ? '—' : fileSize(item.size_bytes) }}</td>
              <td class="date">{{ item.modified_unix == null ? '—' : formatted.format(item.modified_unix * 1000) }}</td>
              <td>
                <div v-if="item.regular" class="actions">
                  <button v-if="item.version && item.size_bytes != null && item.size_bytes <= MAX_EDIT"
                    class="button small" :disabled="busy" :aria-label="item.name + ' 편집'"
                    @click="edit(item)">편집</button>
                  <button v-if="item.version && item.size_bytes <= MAX_EDIT && /^(initrd|initramfs)/i.test(item.name)"
                    class="button small" :disabled="busy" :aria-label="item.name + ' 내부 파일'"
                    @click="edit(item, true)">내부 파일</button>
                  <a v-if="!busy" class="button small" :href="'/api/remu/' + filePath(item.name)" :download="item.name"
                    target="_blank" rel="noopener" :aria-label="item.name + ' 다운로드'">다운로드</a>
                  <button class="danger small" :disabled="busy" :aria-label="item.name + ' 삭제'" @click="deleteFile(item)">삭제</button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
        <div v-if="!shown.length" class="empty">{{ search.trim() ? '검색 결과가 없습니다.' : '빈 폴더입니다.' }}</div>
      </div>
    </div>
    <div v-if="state.loading" class="empty" role="status">볼륨을 읽는 중…</div>
    <div v-else-if="state.number == null && !state.error" class="empty">
      읽을 수 있는 볼륨이 없습니다. 디스크가 ext2/3/4, XFS, FAT 또는 NTFS로 포맷되어 있는지 확인하세요.
    </div>
    <footer>
      <span>{{ state.entries ? shown.length + '개 항목 · ' : '' }}편집은 512 MiB까지 가능합니다. 일반 업로드는 기존 파일을 덮어쓰지 않습니다.</span>
      <button class="button" :disabled="!!state.operation" @click="emit('close')">닫기</button>
    </footer>
  </dialog>
  <component :is="archive ? InitrdEditor : VolumeEditor" v-if="editing" :item="editing" :path="joinPath(state.path, editing.name)"
    :url="filePath(editing.name, { version: editing.version })" @close="editing = null" @saved="saved" @archive="archive = true" />
</template>

<style scoped>
.volume-files { width: min(940px, calc(100% - 24px)); overflow-wrap: anywhere; }
h2 { margin: 0; font-size: 18px; }
.controls { margin-bottom: 16px; }
.controls select { flex: 1; min-width: 150px; }
.browser { border: 1px solid #e1e7ef; border-radius: 9px; overflow: hidden; }
.toolbar { padding: 10px 14px; flex-wrap: wrap; }
.toolbar input { width: 160px; padding: 7px 10px; }
nav, .folder, footer { display: flex; align-items: center; gap: 8px; }
nav { flex-wrap: wrap; color: #96a5b7; min-width: 0; }
nav button, .folder { padding: 3px 0; border: 0; background: transparent; color: #305caa; font-size: 12px; font-weight: 700; text-align: left; }
nav button:last-child { color: #1a2638; opacity: 1; cursor: default; }
nav button:enabled:hover, .folder:hover { text-decoration: underline; }
.folder svg { flex-shrink: 0; color: #7395d8; }
bdi { white-space: pre-wrap; overflow-wrap: anywhere; }
.table-scroll { max-height: 46dvh; }
.table-scroll table { min-width: 0; }
th { position: sticky; top: 0; z-index: 1; }
td:first-child { width: 48%; }
td:not(:first-child) { white-space: nowrap; }
td .actions { flex-wrap: nowrap; }
.progress, footer { font-size: 12px; color: #62748a; }
.progress { margin-bottom: 12px; }
footer { justify-content: space-between; margin-top: 16px; }
@media(max-width: 700px) {
  .volume-files { padding: 14px; }
  .date { display: none; }
  .table-scroll td, .table-scroll th { padding: 9px 6px; }
  td .actions { flex-wrap: wrap; }
  .controls select { flex-basis: 100%; }
}
</style>
