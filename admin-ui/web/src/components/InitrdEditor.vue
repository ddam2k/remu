<script setup>
import { computed, onBeforeUnmount, onMounted, reactive, ref, shallowRef, watch } from 'vue'
import { onBeforeRouteLeave } from 'vue-router'
import { remu } from '../api'
import { archiveChanges, directory, MAX_ENTRY } from '../initrd'
import { textDocument } from '../volumeEditor'
import { fileSize, message } from '../volumeFiles'

const props = defineProps({
  item: { type: Object, required: true },
  path: { type: String, required: true },
  url: { type: String, required: true },
})
const emit = defineEmits(['close', 'saved'])
const dialog = ref(null)
const listing = shallowRef(null)
const tag = ref('')
const busy = ref('')
const error = ref('')
const conflict = ref(false)
const folder = ref('')
const query = ref('')
const page = ref(0)
const changes = reactive(new Map())
const selected = shallowRef(null)
const picker = ref(null)
const document = shallowRef(null)
const text = ref('')
const originalText = ref(null)
const controller = new AbortController()
const entries = computed(() => directory(listing.value?.entries || [], folder.value, query.value))
const crumbs = computed(() => folder.value ? folder.value.split('/') : [])
const pageSize = 100
const visible = computed(() => entries.value.slice(page.value * pageSize, (page.value + 1) * pageSize))
const dirty = computed(() => changes.size > 0)
const formats = computed(() => listing.value?.formats.join(' + '))
const bootFile = computed(() => props.item.kind === 'initrd')
const archiveUrl = mode => props.url + (props.url.includes('?') ? '&' : '?') + 'initrd=' + mode
watch([folder, query], () => { page.value = 0 })

function navigate(path) {
  folder.value = path
  query.value = ''
  selected.value = null
  error.value = ''
}

async function read(mode) {
  const result = await remu(archiveUrl(mode), {
    responseType: 'versionedBlob', signal: controller.signal,
  })
  if (tag.value && result.tag !== tag.value) throw new Error('file changed')
  tag.value = result.tag
  return result.blob
}

async function run(label, action) {
  if (busy.value) return
  busy.value = label
  error.value = ''
  try { await action() }
  catch (e) {
    if (/file changed|file not found/.test(e.message)) conflict.value = true
    error.value = message(e)
  } finally { busy.value = '' }
}

async function select(entry) {
  if (entry.kind === 'directory') return navigate(entry.path)
  await run('파일 읽는 중…', async () => {
    const blob = await read(entry.id)
    if (blob.size !== entry.size) throw new Error('file changed')
    const doc = await textDocument(blob)
    const edited = changes.get(entry.id)
    const current = edited ? await textDocument(edited) : doc
    originalText.value = doc?.text ?? null
    document.value = current
    text.value = current?.text ?? ''
    selected.value = entry
  })
}

function update(value) {
  text.value = value
  const id = selected.value.id
  if (value === originalText.value) changes.delete(id)
  else changes.set(id, document.value.encode(value))
}

async function replace(event) {
  const file = event.target.files[0]
  event.target.value = ''
  if (!file) return
  if (file.size > MAX_ENTRY) {
    error.value = '내부 파일은 16 MiB까지 편집할 수 있습니다.'
    return
  }
  await run('교체 파일 읽는 중…', async () => {
    document.value = await textDocument(file)
    changes.set(selected.value.id, file)
    text.value = document.value?.text ?? ''
  })
}

function reset() {
  changes.delete(selected.value.id)
  selected.value = null
  error.value = ''
}

async function save() {
  if (!dirty.value || busy.value || conflict.value) return
  await run('다시 압축하고 저장하는 중…', async () => {
    const body = archiveChanges(changes)
    const copy = bootFile.value ? '\nVM이 참조 중이면 편집본을 새 파일로 저장합니다.' : ''
    if (!window.confirm('/' + props.path + '\n내부 파일 ' + changes.size + '개를 수정하고 다시 저장할까요?' + copy + '\n잘못 변경하면 VM이 부팅되지 않을 수 있습니다.')) return
    const result = await remu(archiveUrl('edit'), {
      method: 'PUT', body, signal: controller.signal,
      headers: { 'Content-Type': 'application/octet-stream', 'If-Match': tag.value },
    })
    emit('saved', result)
  })
}

function mayClose() {
  return !busy.value && (!dirty.value || window.confirm('저장하지 않은 변경 사항을 버리고 닫을까요?'))
}
function beforeUnload(event) {
  if (dirty.value) { event.preventDefault(); event.returnValue = true }
}
onBeforeRouteLeave(mayClose)
onMounted(() => {
  dialog.value.showModal()
  window.addEventListener('beforeunload', beforeUnload)
  run('initrd 압축을 풀고 있습니다…', async () => {
    listing.value = JSON.parse(await (await read('list')).text())
  })
})
onBeforeUnmount(() => {
  controller.abort()
  window.removeEventListener('beforeunload', beforeUnload)
  dialog.value.close()
})
</script>

<template>
  <dialog ref="dialog" class="modal archive" aria-labelledby="archive-title"
    @cancel.prevent="mayClose() && emit('close')" @keydown.ctrl.s.prevent="save" @keydown.meta.s.prevent="save">
    <header class="panel-head">
      <div>
        <h2 id="archive-title"><bdi>/{{ path }}</bdi></h2>
        <small v-if="listing">{{ formats }} · {{ listing.entries.length }}개 항목</small>
      </div>
      <a class="button small" :href="'/api/remu/' + url" :download="item.name">원본 다운로드</a>
    </header>
    <div v-if="listing" class="workspace">
      <section class="browser">
        <input v-model="query" type="search" placeholder="현재 폴더 및 하위 경로 검색" aria-label="내부 파일 검색" :disabled="!!busy">
        <nav aria-label="내부 경로">
          <button :disabled="!!busy" @click="navigate('')">/</button>
          <template v-for="(name, i) in crumbs" :key="i">
            <button :disabled="!!busy" @click="navigate(crumbs.slice(0, i + 1).join('/'))">{{ name }}</button>
            <span>/</span>
          </template>
        </nav>
        <div class="list" :key="folder + query + page">
          <div v-for="entry in visible" :key="entry.id ?? entry.path" class="entry" :class="{ active: selected && selected.id === entry.id }">
            <button v-if="entry.kind === 'directory' || (entry.kind === 'file' && entry.size <= MAX_ENTRY)"
              :disabled="!!busy" @click="select(entry)">
              <bdi>{{ entry.name }}{{ entry.kind === 'directory' ? '/' : '' }}</bdi>
            </button>
            <span v-else><bdi>{{ entry.name }}</bdi> {{ entry.target ? '→ ' + entry.target : '· 읽기 전용' }}</span>
            <small v-if="entry.kind === 'file'">{{ changes.has(entry.id) ? '수정됨' : fileSize(entry.size) }}</small>
          </div>
          <p v-if="!visible.length">항목이 없습니다.</p>
        </div>
        <div v-if="entries.length > pageSize" class="actions pages">
          <button class="button small" :disabled="page === 0 || !!busy" @click="page--">이전</button>
          <span>{{ page + 1 }} / {{ Math.ceil(entries.length / pageSize) }}</span>
          <button class="button small" :disabled="(page + 1) * pageSize >= entries.length || !!busy" @click="page++">다음</button>
        </div>
      </section>
      <section v-if="selected" class="details">
        <h3><bdi>/{{ selected.path }}</bdi></h3>
        <div class="actions">
          <small>{{ selected.mode }} · {{ fileSize(changes.get(selected.id)?.size ?? selected.size) }} · {{ document?.encoding || '바이너리' }}</small>
          <input ref="picker" type="file" hidden @change="replace">
          <button v-if="selected.editable" class="button small" :disabled="!!busy" @click="picker.click()">파일 교체</button>
          <button v-if="changes.has(selected.id)" class="button small" :disabled="!!busy" @click="reset">변경 취소</button>
        </div>
        <textarea v-if="document" :value="text" :readonly="!selected.editable || !!busy" aria-label="내부 파일 내용"
          spellcheck="false" wrap="off" @input="update($event.target.value)"></textarea>
        <p v-else-if="selected.editable">바이너리와 2 MiB가 넘는 파일은 파일 교체로 수정할 수 있습니다.</p>
        <p v-if="!selected.editable">이 항목은 읽기 전용입니다.</p>
      </section>
      <div v-else class="empty">파일을 선택하면 내용을 볼 수 있습니다.</div>
    </div>
    <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
    <footer class="actions">
      <span role="status">{{ busy || (dirty ? '수정한 파일 ' + changes.size + '개' : 'UTF-8 편집 2 MiB · 파일 교체 16 MiB까지') }}</span>
      <button class="button" :disabled="!!busy" @click="mayClose() && emit('close')">닫기</button>
      <button class="primary" :disabled="!dirty || !!busy || conflict" @click="save">다시 압축해 저장</button>
    </footer>
  </dialog>
</template>

<style scoped>
.archive { width: min(1080px, calc(100% - 24px)); overflow-wrap: anywhere; }
h2, h3 { font-size: 16px; margin: 0 0 6px; }
small, footer, nav, .pages { color: #53647c; font-size: 12px; }
.workspace { display: grid; grid-template-columns: minmax(250px, 36%) minmax(0, 1fr); gap: 18px; }
.browser { display: flex; flex-direction: column; min-width: 0; height: min(53dvh, 550px); }
.browser input { width: 100%; }
nav, .entry { display: flex; align-items: center; gap: 8px; padding: 6px 8px; font-size: 13px; }
nav { flex-wrap: wrap; }
nav button, .entry button { border: 0; background: transparent; padding: 0; text-align: left; color: #2156a8; }
.entry button { flex: 1; }
.entry small { white-space: nowrap; }
.list { border: 1px solid #dae3ee; border-radius: 8px; overflow: auto; flex: 1; }
.entry { border-bottom: 1px solid #edf1f7; }
.entry:hover, .active { background: #edf4ff; }
.pages { padding-top: 6px; }
.details { display: flex; flex-direction: column; min-width: 0; }
.details textarea { flex: 1; margin-top: 12px; resize: vertical; font: 13px/1.6 Consolas, monospace; tab-size: 4; }
footer { margin-top: 16px; }
footer span { margin-right: auto; }
@media(max-width: 720px) {
  .workspace { grid-template-columns: 1fr; }
  .browser { height: 31dvh; }
  .details textarea { min-height: 30dvh; }
}
</style>
