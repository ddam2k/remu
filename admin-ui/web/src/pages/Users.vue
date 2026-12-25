<script setup>
import { onMounted, ref } from 'vue'
import { groupAccess, request, cachedRequest } from '../api'
import EditorDialog from '../components/EditorDialog.vue'
import { useAssistantEditor } from '../assistantEditor'
const assistantEditor = useAssistantEditor()

const users = ref(cachedRequest('/users') ?? [])
const error = ref(''), notice = ref(''), busy = ref(false)
const editor = ref(null), formError = ref('')
const roles = { admin: '관리자', operator: '운영자', viewer: groupAccess.enabled ? '일반 사용자' : '조회자' }
const titles = { create: '사용자 추가', edit: '사용자 수정', password: '암호 재설정' }

async function load() {
  try {
    users.value = await request('/users')
    error.value = ''
  } catch (e) { error.value = e.message }
}
onMounted(async () => {
  await load()
  await assistantEditor((mode, target) => {
    if (mode === 'create') {
      open(mode)
      editor.value.username = target || ''
    }
    const user = users.value.find(item => String(item.id) === target)
    if (mode === 'edit' && user) open(mode,user)
  })
})

function open(mode, user) {
  formError.value = ''
  notice.value = ''
  editor.value = {
    mode, id: user?.id, username: user?.username ?? '', display_name: user?.display_name ?? '',
    role: user?.role ?? 'viewer', active: user?.active ?? true, password: '',
  }
}

async function save() {
  const { mode, id, username, display_name, role, active, password } = editor.value
  busy.value = true
  formError.value = ''
  try {
    if (mode === 'create') {
      await request('/users', { method: 'POST', body: { username, display_name, role, password } })
      notice.value = '사용자를 생성했습니다.'
    } else if (mode === 'edit') {
      await request('/users/' + id, { method: 'PATCH', body: { display_name, role, active } })
      notice.value = '사용자를 수정했습니다.'
    } else {
      await request('/users/' + id + '/password', { method: 'POST', body: { password } })
      notice.value = '비밀번호를 변경하고 기존 세션을 폐기했습니다.'
    }
    editor.value = null
    if (mode !== 'password') await load()
  } catch (e) { formError.value = e.message }
  finally { busy.value = false }
}

async function revoke(user) {
  if (!confirm(`${user.username}의 모든 세션을 종료하시겠습니까?`)) return
  try {
    await request('/users/' + user.id + '/revoke-sessions', { method: 'POST' })
    notice.value = '세션을 폐기했습니다.'
  } catch (e) { error.value = e.message }
}
</script>

<template>
  <div class="page-head">
    <div><div class="eyebrow">ACCESS CONTROL</div><h1>사용자 관리</h1><p>계정과 권한, 로그인 세션을 관리합니다.</p></div>
    <button class="primary" :disabled="busy" @click="open('create')">+ 사용자 추가</button>
  </div>
  <p v-if="error" class="error-banner">{{ error }}</p>
  <p v-if="notice" class="success-banner">{{ notice }}</p>
  <section class="panel"><div class="table-scroll"><table>
    <thead><tr><th>계정</th><th>표시 이름</th><th>역할</th><th>상태</th><th>최근 로그인</th><th>작업</th></tr></thead>
    <tbody><tr v-for="u in users" :key="u.id">
      <td><strong>{{ u.username }}</strong></td><td>{{ u.display_name }}</td><td>{{ roles[u.role] }}</td>
      <td>{{ u.active ? '활성' : '비활성' }}</td><td>{{ u.last_login || '—' }}</td>
      <td><div class="actions">
        <button class="button small" :disabled="busy" @click="open('edit', u)">수정</button>
        <button class="button small" :disabled="busy" @click="open('password', u)">암호 재설정</button>
        <button class="button small" @click="revoke(u)">세션 종료</button>
      </div></td>
    </tr></tbody>
  </table></div></section>
  <EditorDialog v-if="editor" :title="titles[editor.mode]" :busy="busy" :error="formError"
    :submit-label="editor.mode === 'create' ? '추가' : '저장'" @close="editor = null" @submit="save">
    <label v-if="editor.mode === 'create'">계정<input v-model="editor.username" required minlength="3" maxlength="48"></label>
    <p v-else class="muted">{{ editor.username }}</p>
    <template v-if="editor.mode !== 'password'">
      <label>표시 이름<input v-model="editor.display_name" required maxlength="100"></label>
      <label>역할<select v-model="editor.role">
        <option value="viewer">{{ roles.viewer }}</option>
        <option v-if="!groupAccess.enabled" value="operator">{{ roles.operator }}</option>
        <option value="admin">{{ roles.admin }}</option>
      </select></label>
      <label v-if="editor.mode === 'edit'" class="inline-check"><input v-model="editor.active" type="checkbox">활성</label>
    </template>
    <label v-if="editor.mode !== 'edit'">{{ editor.mode === 'create' ? '초기 비밀번호' : '새 비밀번호' }} (12자 이상)
      <input v-model="editor.password" type="password" minlength="12" required autocomplete="new-password">
    </label>
  </EditorDialog>
</template>
