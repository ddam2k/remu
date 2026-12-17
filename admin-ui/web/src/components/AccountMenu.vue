<script setup>
import { ref } from 'vue'
import { auth, request } from '../api'

const emit = defineEmits(['logout', 'password-changed'])
const menu = ref(null), dialog = ref(null)
const current = ref(''), password = ref(''), confirmation = ref(''), error = ref(''), busy = ref(false)

function reset() {
  current.value = ''
  password.value = ''
  confirmation.value = ''
  error.value = ''
}

function openPassword() {
  reset()
  menu.value.open = false
  menu.value.querySelector('summary').focus()
  dialog.value.showModal()
}

function closeMenu(event) {
  if (!menu.value.contains(event.relatedTarget)) menu.value.open = false
}

async function savePassword() {
  error.value = ''
  if (password.value !== confirmation.value) {
    error.value = '새 비밀번호와 확인 값이 일치하지 않습니다.'
    return
  }
  busy.value = true
  try {
    await request('/auth/password', { method: 'PUT', body: { current_password: current.value, new_password: password.value } })
    dialog.value.close()
    emit('password-changed')
  } catch (e) {
    error.value = e.message
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <details ref="menu" class="account" @focusout="closeMenu" @keydown.esc="menu.open = false; menu.querySelector('summary').focus()">
    <summary class="account-toggle">
      <span class="account-avatar" aria-hidden="true">{{ (auth.user.display_name || auth.user.username)[0] }}</span>
      <span class="account-name"><strong>{{ auth.user.display_name || auth.user.username }}</strong><small>{{ auth.user.role }}</small></span>
    </summary>
    <div class="account-actions">
      <button type="button" class="button" @click="openPassword">비밀번호 변경</button>
      <button type="button" class="button" @click="emit('logout')">로그아웃</button>
    </div>
  </details>
  <dialog ref="dialog" class="modal account-dialog" aria-labelledby="password-title" @close="reset" @cancel="busy && $event.preventDefault()">
    <form @submit.prevent="savePassword">
      <h2 id="password-title">비밀번호 변경</h2>
      <label>현재 비밀번호<input v-model="current" type="password" autocomplete="current-password" required :disabled="busy" autofocus></label>
      <label>새 비밀번호<input v-model="password" type="password" autocomplete="new-password" minlength="12" required :disabled="busy"></label>
      <label>새 비밀번호 확인<input v-model="confirmation" type="password" autocomplete="new-password" required :disabled="busy"></label>
      <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
      <div class="actions end">
        <button type="button" class="button" :disabled="busy" @click="dialog.close()">취소</button>
        <button type="submit" class="primary" :disabled="busy">{{ busy ? '변경 중…' : '비밀번호 변경' }}</button>
      </div>
    </form>
  </dialog>
</template>

<style scoped>
.account { position: relative; flex-shrink: 0; letter-spacing: normal; }
.account-toggle { display: flex; align-items: center; gap: 9px; list-style: none; cursor: pointer; border-radius: 8px; padding: 4px 7px; }
.account-toggle::-webkit-details-marker { display: none; }
.account-toggle::after { content: '▾'; color: #66778e; }
.account-toggle:hover, .account[open] .account-toggle { background: #f4f6f9; }
.account-avatar { display: grid; place-items: center; width: 32px; height: 32px; border-radius: 9px; background: #e5edfb; color: #305576; font-size: 14px; }
.account-name { display: grid; gap: 2px; max-width: min(25vw, 180px); }
.account-name strong { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; color: #30445d; font-size: 12px; }
.account-name small { text-transform: uppercase; font-size: 9px; }
.account-actions { position: absolute; right: 0; top: calc(100% + 8px); z-index: 5; display: grid; gap: 4px; min-width: 152px; padding: 6px; background: #fff; border: 1px solid #e5eaf0; border-radius: 10px; box-shadow: 0 5px 20px #152b4826; }
.account-actions button { justify-content: flex-start; border-color: transparent; }
.account-dialog { width: min(420px, calc(100% - 32px)); letter-spacing: normal; }
.account-dialog h2 { margin: 0; font-size: 18px; }
</style>
