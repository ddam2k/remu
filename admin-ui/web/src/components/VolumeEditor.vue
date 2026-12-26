<script setup>
import { computed, nextTick, onBeforeUnmount, onMounted, reactive, ref, shallowRef } from 'vue'
import { onBeforeRouteLeave } from 'vue-router'
import { remu } from '../api'
import { fileSize, message } from '../volumeFiles'
import { MAX_EDIT, MAX_TEXT, PAGE, ROW, binaryDocument, hex, parseRow, readPage, rowText, textDocument } from '../volumeEditor'

const props = defineProps({
  url: { type: String, required: true },
  path: { type: String, required: true },
  item: { type: Object, required: true },
})
const emit = defineEmits(['close', 'saved', 'archive'])
const dialog = ref(null), picker = ref(null), error = ref(''), loading = ref(true), saving = ref(false)
const original = shallowRef(null), doc = shallowRef(null), replacement = shallowRef(null)
const text = ref(''), rows = ref([]), offset = ref(0), address = ref('0'), paging = ref(false)
const changes = reactive(new Map())
const controller = new AbortController()
const binary = computed(() => !doc.value)
const dirty = computed(() => !!replacement.value || (binary.value ? changes.size > 0 : doc.value.text !== text.value))
const invalid = computed(() => rows.value.some(row => !parseRow(row.value, row.length)))
const canSave = computed(() => original.value && dirty.value && (replacement.value || !invalid.value) && !paging.value && !saving.value)
const bootImage = /^(?:initrd|initramfs|kernel|vmlinuz|vmlinux|(?:bz|z)?image)(?:$|[._-])/i.test(props.item.name)
const conflict = ref('')

async function open() {
  error.value = ''
  loading.value = true
  try {
    const source = await remu(props.url, { responseType: 'versionedBlob', signal: controller.signal })
    if (source.blob.size !== props.item.size_bytes) throw new Error('file changed')
    doc.value = await textDocument(source.blob)
    if (doc.value) text.value = doc.value.text
    else rows.value = await readPage(source.blob, 0, changes)
    original.value = source
  } catch (e) { error.value = message(e) }
  finally { loading.value = false }
}

async function page(start, selectByte = false) {
  if (paging.value || invalid.value || saving.value) return
  const blob = original.value.blob
  if (!Number.isSafeInteger(start) || start < 0 || start >= blob.size) {
    error.value = '파일 범위 안의 16진수 주소를 입력하세요.'
    return
  }
  paging.value = true
  error.value = ''
  try {
    const pos = start - start % PAGE
    rows.value = await readPage(blob, pos, changes)
    address.value = hex(start)
    offset.value = pos
  } catch (e) { error.value = message(e) }
  finally { paging.value = false }
  if (error.value) return
  await nextTick()
  const grid = dialog.value?.querySelector('.hex-grid')
  if (!grid) return
  grid.scrollTop = 0
  if (selectByte) {
    const input = grid.querySelectorAll('input')[Math.floor((start - offset.value) / ROW)]
    const index = 3 * (start % ROW)
    input.focus()
    input.scrollIntoView({ block: 'center' })
    input.setSelectionRange(index, index + 2)
  }
}

function editRow(row, value) {
  row.value = value
  const bytes = parseRow(value, row.length)
  if (bytes && rowText(bytes) === row.original) changes.delete(row.start)
  else changes.set(row.start, bytes ? rowText(bytes) : value)
}

function ascii(row) {
  const bytes = parseRow(row.value, row.length)
  return bytes ? Array.from(bytes, b => b >= 32 && b < 127 ? String.fromCharCode(b) : '·').join('') : '입력 확인'
}

function replace(event) {
  const file = event.target.files[0]
  event.target.value = ''
  if (!file) return
  if (!file.size || file.size > MAX_EDIT) {
    error.value = '교체 파일은 1바이트 이상, 512 MiB 이하여야 합니다.'
    return
  }
  error.value = ''
  replacement.value = file
}

function download(blob, name) {
  const link = document.createElement('a')
  link.href = URL.createObjectURL(blob)
  link.download = name
  link.click()
  setTimeout(() => URL.revokeObjectURL(link.href), 30000)
}

function content() {
  if (replacement.value) return replacement.value
  return binary.value ? binaryDocument(original.value.blob, changes) : doc.value.encode(text.value)
}

async function save() {
  if (!canSave.value || conflict.value) return
  error.value = ''
  try {
    const body = content()
    if (!binary.value && !replacement.value && body.size > MAX_TEXT) throw new Error('텍스트는 2 MiB까지 저장할 수 있습니다.')
    const action = replacement.value ? replacement.value.name + ' 파일로 교체' : body.size ? '변경 사항을 저장' : '내용을 모두 지우고 저장'
    const warning = binary.value || bootImage || replacement.value ? '\n부팅 파일을 잘못 수정하면 VM이 시작되지 않을 수 있습니다.' : ''
    if (!window.confirm('/' + props.path + '\n' + action + '할까요? 원본 내용이 변경됩니다.' + warning)) return
    saving.value = true
    await remu(props.url, {
      method: 'PUT', body, signal: controller.signal,
      headers: { 'Content-Type': 'application/octet-stream', 'If-Match': original.value.tag },
    })
    emit('saved')
  } catch (e) {
    if (/file changed|file not found/.test(e.message)) conflict.value = message(e)
    else error.value = message(e)
  } finally { saving.value = false }
}

function mayClose() {
  return !saving.value && (!dirty.value || window.confirm('저장하지 않은 변경 사항을 버리고 닫을까요?'))
}
function beforeUnload(event) {
  if (dirty.value) { event.preventDefault(); event.returnValue = true }
}

onBeforeRouteLeave(mayClose)
onMounted(() => {
  dialog.value.showModal()
  window.addEventListener('beforeunload', beforeUnload)
  open()
})
onBeforeUnmount(() => {
  controller.abort()
  window.removeEventListener('beforeunload', beforeUnload)
  dialog.value.close()
})
</script>

<template>
  <dialog ref="dialog" class="modal editor" aria-labelledby="edit-title" @cancel.prevent="mayClose() && emit('close')"
    @keydown.ctrl.s.prevent="save" @keydown.meta.s.prevent="save">
    <header class="panel-head">
      <div>
        <div class="eyebrow">파일 편집 · {{ fileSize(item.size_bytes) }}</div>
        <h2 id="edit-title"><bdi>/{{ path }}</bdi></h2>
      </div>
      <button class="icon-button" aria-label="편집기 닫기" :disabled="saving" @click="mayClose() && emit('close')">×</button>
    </header>
    <div v-if="loading" class="empty" role="status">원본 파일을 읽는 중…</div>
    <div v-else-if="original">
      <div class="actions tools">
        <strong>{{ replacement ? '파일 교체' : binary ? '16진수 편집' : doc.encoding }}</strong>
        <button v-if="binary && !dirty" class="button small" :disabled="saving"
          @click="emit('archive')">initrd 내부 파일</button>
        <button class="button small" @click="download(original.blob, item.name)">원본 다운로드</button>
        <input ref="picker" type="file" hidden @change="replace">
        <button class="button small" :disabled="saving" @click="picker.click()">새 파일로 교체</button>
      </div>
      <p v-if="bootImage" class="caution">
        부팅 이미지를 변경하면 서명이 무효화되거나 부팅에 실패할 수 있습니다. 원본을 먼저 내려받으세요.
        추출한 직접 부팅 프로필을 사용한다면 변경 후 다시 추출하세요.
      </p>
      <p v-else-if="binary && !replacement" class="caution">
        {{ item.size_bytes > MAX_TEXT ? '2 MiB가 넘는 파일은 16진수로 열립니다.' : 'UTF-8 텍스트로 읽을 수 없어 16진수로 열었습니다.' }}
        원본을 먼저 내려받으세요.
      </p>
      <div v-if="replacement" class="replacement">
        <strong>{{ replacement.name }}</strong> · {{ fileSize(replacement.size) }}
        <p>저장하면 이 파일의 내용으로 원본을 교체합니다. 편집 중인 내용은 적용되지 않습니다.</p>
        <button class="button small" :disabled="saving" @click="replacement = null">교체 취소</button>
      </div>
      <template v-else-if="binary">
        <div class="actions pager">
          <button class="button small" :disabled="paging || invalid || saving || offset === 0" @click="page(offset - PAGE)">이전</button>
          <code>0x{{ hex(offset) }} – 0x{{ hex(Math.min(item.size_bytes, offset + PAGE) - 1) }}</code>
          <button class="button small" :disabled="paging || invalid || saving || offset + PAGE >= item.size_bytes" @click="page(offset + PAGE)">다음</button>
          <form @submit.prevent="page(/^(0x)?[a-f0-9]+$/i.test(address) ? parseInt(address, 16) : -1, true)">
            <input v-model.trim="address" aria-label="16진수 주소" maxlength="10" :disabled="paging || saving">
            <button class="button small" :disabled="paging || invalid || saving">주소 이동</button>
          </form>
        </div>
        <div class="hex-grid">
          <div class="hex-row labels"><span>주소</span><span>16진수 · 한 바이트당 두 자리</span><span>ASCII</span></div>
          <div v-for="row in rows" :key="row.start" class="hex-row" :class="{ modified: changes.has(row.start) }">
            <span>{{ hex(row.start).padStart(8, '0') }}</span>
            <input :value="row.value" :aria-label="'0x' + hex(row.start) + ' 데이터'" :aria-invalid="!parseRow(row.value, row.length)"
              :disabled="paging || saving" maxlength="64" spellcheck="false" autocomplete="off" @input="editRow(row, $event.target.value)">
            <span>{{ ascii(row) }}</span>
          </div>
        </div>
        <p v-if="invalid" class="error-banner" role="alert">각 줄의 바이트 수를 유지하고 00부터 FF까지의 값만 입력하세요.</p>
      </template>
      <textarea v-else v-model="text" aria-label="파일 내용" spellcheck="false" autocapitalize="off" autocomplete="off"
        wrap="off" :readonly="saving"></textarea>
    </div>
    <p v-if="conflict" class="error-banner" role="alert">{{ conflict }} 수정본을 내려받아 보관할 수 있습니다.</p>
    <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
    <footer class="actions">
      <span role="status">{{ saving ? '저장 중…' : dirty ? '저장하지 않은 변경 사항' : original ? 'Ctrl + S로 저장' : '' }}</span>
      <button v-if="canSave" class="button small" @click="download(content(), item.name)">수정본 다운로드</button>
      <button class="button" :disabled="saving" @click="mayClose() && emit('close')">닫기</button>
      <button class="primary" :disabled="!canSave || !!conflict" @click="save">{{ replacement ? '교체 저장' : '저장' }}</button>
    </footer>
  </dialog>
</template>

<style scoped>
.editor { width: min(920px, calc(100% - 24px)); overflow-wrap: anywhere; }
h2 { margin: 0; font-size: 17px; white-space: pre-wrap; }
.tools, .pager, footer, form { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; font-size: 12px; }
.tools, .pager { margin-bottom: 12px; }
.tools strong, footer span { margin-right: auto; }
.caution, .replacement { padding: 12px 14px; font-size: 13px; background: #fff6dd; color: #7d4c02; border-radius: 8px; }
.replacement { background: #f0f5fd; color: #27436a; }
textarea, .hex-grid, .hex-row input, code { font: 13px/1.6 Consolas, 'D2Coding', monospace; }
textarea { display: block; width: 100%; height: min(50dvh, 560px); padding: 14px; tab-size: 4; resize: vertical; }
form { margin-left: auto; }
form input { width: 108px; padding: 5px 8px; }
.hex-grid { max-height: 43dvh; overflow: auto; border: 1px solid #d8e0ea; border-radius: 8px; }
.hex-row { display: grid; align-items: center; grid-template-columns: 10ch minmax(51ch, 1fr) 17ch; gap: 8px; padding: 0 10px; min-width: 85ch; }
.hex-row span { white-space: pre; }
.hex-row input { width: 100%; background: transparent; padding: 3px 6px; border: 1px solid transparent; border-radius: 3px; }
.hex-row input:focus { border-color: #396ccc; }
.modified { background: #e8f2ff; }
.hex-row input[aria-invalid=true] { border-color: #d94848; background: #fff1ef; }
.labels { position: sticky; top: 0; padding-block: 6px; background: #eff3f9; color: #51627a; }
footer { margin-top: 16px; color: #52647f; }
@media(max-width: 650px) { .editor { padding: 14px; } form { margin-left: 0; } }
</style>
