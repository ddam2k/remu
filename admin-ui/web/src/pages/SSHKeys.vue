<script setup>
import { computed, onMounted, ref } from 'vue'
import { auth, request, cachedRequest } from '../api'

const endpoint = '/ssh-keys'
const cached = cachedRequest(endpoint)
const keys = ref(cached??[])
const loading = ref(cached===undefined), busy = ref(false), loadFailed = ref(false)
const error = ref(''), notice = ref('')
const editor = ref(null), formError = ref('')
const viewing = ref(null), keyField = ref(null), copyStatus = ref('')
const canEdit = computed(() => ['admin', 'operator'].includes(auth.user?.role))
const sortedKeys = computed(() => [...keys.value].sort((a, b) => a.name.localeCompare(b.name)))
const editorLabels = {
  register: { title: 'SSH 공개키 등록', submit: '등록', success: 'SSH 공개키를 등록했습니다.' },
  rename: { title: 'SSH 키 이름 변경', submit: '저장', success: 'SSH 키 이름을 변경했습니다.' },
  generate: { title: 'SSH 키 생성', submit: '생성 및 다운로드', success: '키를 생성했습니다. 다운로드한 개인키를 보관하세요.' },
}

async function load() {
  if (!keys.value.length && cached === undefined) loading.value = true
  loadFailed.value = false
  error.value = ''
  try {
    keys.value = await request(endpoint)
  } catch (e) {
    loadFailed.value = true
    error.value = e.message
  } finally {
    loading.value = false
  }
}
onMounted(load)

function openEditor(mode, key = null) {
  formError.value = ''
  editor.value = { mode, id: key?.id, name: key?.name ?? '', publicKey: '' }
}
function closeEditor() {
  if (!busy.value) editor.value = null
}
function downloadPrivateKey(file) {
  const url = URL.createObjectURL(file)
  const link = document.createElement('a')
  link.href = url
  link.download = 'id_ed25519'
  document.body.append(link)
  link.click()
  link.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}
async function save() {
  if (busy.value) return
  const { mode, id, name, publicKey } = editor.value
  busy.value = true
  formError.value = ''
  notice.value = ''
  try {
    if (mode === 'rename') {
      await request(`${endpoint}/${id}`, { method: 'PATCH', body: { name } })
      keys.value = keys.value.map(key => key.id === id ? { ...key, name: name.trim() } : key)
    } else if (mode === 'generate') {
      const file = await request(`${endpoint}/generate`, { method: 'POST', body: { name }, responseType: 'blob' })
      downloadPrivateKey(file)
    } else {
      const key = await request(endpoint, { method: 'POST', body: { name, public_key: publicKey } })
      keys.value.push(key)
    }
    notice.value = editorLabels[mode].success
    error.value = ''
    editor.value = null
    if (mode === 'generate') await load()
  } catch (e) {
    formError.value = e.status === 409 ? '이미 등록된 공개키 또는 이름입니다.' : e.message
  } finally {
    busy.value = false
  }
}

async function remove(key) {
  if (busy.value || !window.confirm(`SSH 키 ‘${key.name}’을(를) 삭제할까요?`)) return
  busy.value = true
  error.value = ''
  notice.value = ''
  try {
    await request(`${endpoint}/${key.id}`, { method: 'DELETE' })
    keys.value = keys.value.filter(item => item.id !== key.id)
    notice.value = 'SSH 키를 삭제했습니다.'
  } catch (e) {
    error.value = e.message
  } finally {
    busy.value = false
  }
}

function viewKey(key) {
  copyStatus.value = ''
  viewing.value = key
}
async function copyKey() {
  const field = keyField.value
  try {
    await navigator.clipboard.writeText(field.value)
    copyStatus.value = '공개키를 복사했습니다.'
  } catch {
    field.select()
    copyStatus.value = '공개키를 선택했습니다. 키보드 단축키로 복사하세요.'
  }
}
</script>

<template>
  <div class="page-head">
    <div><h1>SSH 키</h1><p>내 REmu 계정에 저장된 SSH 공개키를 관리합니다.</p></div>
    <div v-if="canEdit" class="actions">
      <button class="button" :disabled="busy || loading" @click="openEditor('register')">공개키 등록</button>
      <button class="primary" :disabled="busy || loading" @click="openEditor('generate')">키 생성</button>
    </div>
  </div>
  <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
  <p v-if="notice" class="success-banner" role="status">{{ notice }}</p>
  <section class="panel" aria-label="등록된 SSH 키">
    <div v-if="loading" class="empty" role="status">SSH 키를 불러오는 중…</div>
    <div v-else-if="loadFailed" class="empty"><button class="button" @click="load">다시 불러오기</button></div>
    <div v-else-if="!keys.length" class="empty">등록된 SSH 공개키가 없습니다.</div>
    <div v-else class="table-scroll">
      <table>
        <thead><tr><th scope="col">이름</th><th scope="col">유형</th><th scope="col">SHA-256 지문</th><th scope="col">작업</th></tr></thead>
        <tbody>
          <tr v-for="key in sortedKeys" :key="key.id">
            <td><strong>{{ key.name }}</strong></td>
            <td class="mono">{{ key.key_type }}</td>
            <td class="mono">{{ key.fingerprint }}</td>
            <td>
              <div class="actions">
                <button class="button small" :disabled="busy" @click="viewKey(key)">공개키 보기</button>
                <template v-if="canEdit">
                  <button class="button small" :disabled="busy" @click="openEditor('rename', key)">이름 변경</button>
                  <button class="danger small" :disabled="busy" @click="remove(key)">삭제</button>
                </template>
              </div>
            </td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>

  <div v-if="editor" class="modal-backdrop" @click.self="closeEditor" @keydown.esc="closeEditor">
    <form class="modal" role="dialog" aria-modal="true" aria-labelledby="ssh-key-editor-title" @submit.prevent="save">
      <div class="panel-head">
        <h2 id="ssh-key-editor-title">{{ editorLabels[editor.mode].title }}</h2>
        <button type="button" class="icon-button" aria-label="닫기" :disabled="busy" @click="closeEditor">×</button>
      </div>
      <label>이름<input v-model.trim="editor.name" required maxlength="80" :disabled="busy"></label>
      <label v-if="editor.mode === 'register'">공개키 (.pub)
        <textarea v-model.trim="editor.publicKey" class="mono" rows="4" required maxlength="16384" spellcheck="false"
          placeholder="ssh-ed25519 AAAA…" :disabled="busy"></textarea>
      </label>
      <p v-if="editor.mode === 'generate'" class="muted">Ed25519 공개키를 등록하고 개인키를 OpenSSH 파일로 다운로드합니다. 개인키는 생성할 때 한 번 받을 수 있습니다.</p>
      <p v-if="formError" class="error-banner" role="alert">{{ formError }}</p>
      <div class="actions end">
        <button type="button" class="button" :disabled="busy" @click="closeEditor">취소</button>
        <button class="primary" :disabled="busy">{{ editorLabels[editor.mode].submit }}</button>
      </div>
    </form>
  </div>
  <div v-if="viewing" class="modal-backdrop" @click.self="viewing = null" @keydown.esc="viewing = null">
    <section class="modal" role="dialog" aria-modal="true" aria-labelledby="ssh-key-view-title">
      <div class="panel-head">
        <h2 id="ssh-key-view-title">{{ viewing.name }}</h2>
        <button class="icon-button" aria-label="닫기" @click="viewing = null">×</button>
      </div>
      <label>공개키<textarea ref="keyField" class="mono" rows="4" readonly :value="viewing.public_key"></textarea></label>
      <p v-if="copyStatus" class="muted" role="status">{{ copyStatus }}</p>
      <div class="actions end"><button class="button" @click="copyKey">공개키 복사</button></div>
    </section>
  </div>
</template>
