<script setup>
import EditorDialog from '../components/EditorDialog.vue'
import { onMounted, ref } from 'vue'
import DomainHTTPS from '../components/DomainHTTPS.vue'
import { request } from '../api'
import { useAssistantEditor } from '../assistantEditor'
const assistantEditor = useAssistantEditor()

const settings = ref(null)
const domain = ref('')
const policy = ref({})
const editing = ref(false)
const busy = ref(false)
const error = ref('')
const notice = ref('')

async function load() {
  busy.value = true
  error.value = ''
  try {
    settings.value = await request('/server-settings')
  } catch (e) {
    error.value = e.message
  } finally {
    busy.value = false
  }
}

function open() {
  notice.value = ''
  domain.value = settings.value.domain
  const { http_mode, certificate_mode } = settings.value.policy
  policy.value = { http_mode, certificate_mode }
  error.value = ''
  editing.value = true
}

async function save(name) {
  if (!name && !confirm('관리자 도메인 연결을 해제할까요?')) return
  busy.value = true
  notice.value = ''
  error.value = ''
  try {
    settings.value = await request('/server-settings', {
      method: 'PUT', body: { domain: name, revision: settings.value.revision, ...(name ? policy.value : {}) },
    })
    editing.value = false
    notice.value = settings.value.domain ? '도메인을 저장했습니다.' : '도메인 연결을 해제했습니다.'
  } catch (e) {
    error.value = e.message
  } finally {
    busy.value = false
  }
}

onMounted(async () => {
  await load()
  await assistantEditor(mode => { if (mode === 'edit' && settings.value) open() })
})
</script>

<template>
  <div class="page-head">
    <div>
      <h1>서버 설정</h1>
      <p>관리자 화면의 접속 주소를 지정합니다.</p>
    </div>
  </div>
  <p v-if="error && !editing" class="error-banner" role="alert">{{ error }}</p>
  <p v-if="notice" class="success-banner" role="status">{{ notice }}</p>
  <div v-if="!settings && busy" class="empty" role="status">서버 설정을 불러오는 중…</div>
  <button v-else-if="!settings" class="button" @click="load">다시 시도</button>
  <section v-else class="panel padded domain-form">
    <div class="panel-head">
      <h2>관리자 도메인</h2>
      <button class="button" :disabled="busy" @click="open">{{ settings.domain ? '수정' : '등록' }}</button>
    </div>
    <p v-if="!settings.domain" class="muted">등록된 도메인이 없습니다.</p>
    <p v-else-if="settings.mode === 'off'">{{ settings.domain }}</p>
    <p v-else class="domain-link">
      <a :href="'https://' + settings.domain + '/'" target="_blank" rel="noopener noreferrer">https://{{ settings.domain }}/</a>
    </p>
    <p v-if="settings.mode === 'off'" class="muted">이 서버에서는 도메인 수신이 꺼져 있습니다.</p>
    <div v-else-if="settings.domain && settings.mode === 'direct'" class="kv">
      <div class="kv-row"><span>HTTP</span><strong>{{ { disabled:'사용 안 함', redirect:'HTTPS로 전환', serve:'사용' }[settings.policy.http_mode] }}</strong></div>
      <div class="kv-row"><span>인증서</span><strong>{{ { manual:'직접 등록', automatic:'자동 발급' }[settings.policy.certificate_mode] || settings.policy.certificate_mode }}</strong></div>
    </div>
  </section>
  <EditorDialog v-if="editing" class="domain-form" title="관리자 도메인 설정" :busy="busy" :error="error"
    :submit-disabled="!domain.trim()" @close="editing = false; error = ''" @submit="save(domain.trim())">
    <label for="admin-domain">관리자 도메인
      <input id="admin-domain" v-model="domain" :disabled="busy" maxlength="253"
        placeholder="admin.example.com" autocapitalize="off" autocomplete="off" spellcheck="false"
        aria-describedby="domain-help" @input="notice = ''">
    </label>
    <p id="domain-help" class="muted">DNS가 이 서버를 가리켜야 합니다.</p>
    <fieldset v-if="settings.mode === 'direct'" :disabled="busy">
      <legend>HTTPS (443)</legend>
      <DomainHTTPS v-model="policy" admin :domain="domain" :saved-domain="settings.domain"
        :saved-mode="settings.policy.certificate_mode" :automatic="settings.automation" />
    </fieldset>
    <p v-if="settings.mode === 'off'" class="muted">
      이 서버에서는 도메인 수신이 꺼져 있습니다. 저장한 도메인은 수신을 활성화한 서버에 적용됩니다.
    </p>
    <template #actions>
      <button v-if="settings.domain" type="button" class="button" :disabled="busy" @click="save('')">연결 해제</button>
    </template>
  </EditorDialog>
</template>

<style scoped>
.domain-form { max-width: 640px; }
.domain-form label { font-size: 14px; }
#admin-domain { display: block; width: 100%; }
.domain-form fieldset { border: 1px solid #e5eaf0; border-radius: 8px; padding: 0 16px 16px; min-width: 0; }
.domain-form legend { font-size: 14px; font-weight: 700; padding: 0 6px; }
.domain-form p { line-height: 1.6; }
.domain-link { font-size: 14px; color: #295ac3; overflow-wrap: anywhere; }
.domain-link a:hover { text-decoration: underline; }
</style>
