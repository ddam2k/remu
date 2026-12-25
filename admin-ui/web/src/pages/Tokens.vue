<script setup>
import { onMounted, ref } from 'vue'
import { request, cachedRequest } from '../api'
import EditorDialog from '../components/EditorDialog.vue'
import { useAssistantEditor } from '../assistantEditor'
const assistantEditor = useAssistantEditor()

const tokens = ref(cachedRequest('/auth/tokens') ?? [])
const draft = ref(null), secret = ref(''), error = ref(''), formError = ref(''), busy = ref(false)
async function load() {
  try { tokens.value = await request('/auth/tokens') }
  catch (e) { error.value = e.message }
}
function open() {
  formError.value = ''
  draft.value = { name: '', days: 30 }
}
async function create() {
  busy.value = true
  formError.value = ''
  try {
    const token = await request('/auth/tokens', { method: 'POST', body: draft.value })
    secret.value = token.token
    draft.value = null
    await load()
  } catch (e) { formError.value = e.message }
  finally { busy.value = false }
}
async function revoke(id) {
  try { await request('/auth/tokens/' + id, { method: 'DELETE' }); await load() }
  catch (e) { error.value = e.message }
}
onMounted(async () => {
  await load()
  await assistantEditor((mode, target) => {
    if (mode === 'issue') {
      open()
      draft.value.name = target || ''
    }
  })
})
</script>

<template>
  <div class="page-head">
    <div><h1>API 토큰</h1><p>Remu CLI 및 사용자 API 인증용 개인 토큰을 관리합니다.</p></div>
    <button class="primary" :disabled="busy" @click="open">+ 토큰 발급</button>
  </div>
  <p v-if="error" class="error-banner">{{ error }}</p>
  <p v-if="secret" class="success-banner">새 토큰은 한 번만 표시됩니다. <code>{{ secret }}</code>
    <button class="button small" @click="secret = ''">닫기</button>
  </p>
  <section class="panel"><div class="table-scroll"><table>
    <thead><tr><th>이름</th><th>만료</th><th>작업</th></tr></thead>
    <tbody><tr v-for="t in tokens" :key="t.id">
      <td>{{ t.name }}</td><td>{{ new Date(t.expires_at * 1000).toLocaleString() }}</td>
      <td><button class="danger small" @click="revoke(t.id)">회수</button></td>
    </tr></tbody>
  </table></div></section>
  <EditorDialog v-if="draft" title="API 토큰 발급" submit-label="발급" :busy="busy" :error="formError"
    @close="draft = null" @submit="create">
    <label>토큰 이름<input v-model="draft.name" required maxlength="100"></label>
    <label>만료 (일)<input v-model.number="draft.days" type="number" min="1" max="365" required></label>
  </EditorDialog>
</template>

<style scoped>
code { overflow-wrap: anywhere; }
</style>
