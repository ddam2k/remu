<script setup>
import { computed, ref, watch } from 'vue'

const props = defineProps({
  domain: String,
  savedDomain: String,
  savedMode: String,
  automatic: Boolean,
  admin: Boolean,
  registered: Boolean,
})
const policy = defineModel({ required: true })
const error = ref('')
const savedManual = computed(() => props.savedMode === 'manual' &&
  props.domain.trim().toLowerCase().replace(/\.$/, '') === props.savedDomain)
const http = computed({
  get: () => policy.value.http_mode !== 'disabled',
  set: enabled => { policy.value.http_mode = enabled ? 'redirect' : 'disabled' },
})
const redirect = computed({
  get: () => policy.value.http_mode === 'redirect',
  set: enabled => { policy.value.http_mode = enabled ? 'redirect' : 'serve' },
})

watch([() => props.domain, () => policy.value.certificate_mode], () => {
  delete policy.value.certificate_pem
  delete policy.value.private_key_pem
  error.value = ''
})

async function readFile(event, field) {
  const input = event.target
  const file = input.files[0]
  delete policy.value[field]
  error.value = ''
  if (!file) return
  try {
    if (file.size > 64 * 1024) throw new Error('PEM 파일은 64 KiB 이하여야 합니다.')
    const text = await file.text()
    if (input.files[0] === file) policy.value[field] = text
  } catch (cause) {
    input.value = ''
    error.value = cause.message
  }
}
</script>

<template>
  <div class="https-options">
    <div v-if="policy.certificate_mode !== 'registered'" class="http-options">
      <label><input v-model="http" type="checkbox"> HTTP 사용 (80)</label>
      <label><input v-model="redirect" type="checkbox" :disabled="!http"> HTTP → HTTPS 자동 전환</label>
    </div>
    <small v-if="admin && http && !redirect">HTTP에서는 HTTPS 접속 링크를 제공합니다. 로그인과 관리 작업에는 HTTPS가 필요합니다.</small>
    <label>인증서 방식
      <select v-model="policy.certificate_mode">
        <option v-if="automatic" value="auto">자동 (Let’s Encrypt)</option>
        <option v-if="automatic" value="manual">수동 (PEM 파일 업로드)</option>
        <option v-if="savedMode === 'static'" value="static">서버에 설정된 인증서</option>
        <option v-if="registered" value="registered">등록된 TLS 인증서 사용</option>
      </select>
    </label>
    <small v-if="policy.certificate_mode === 'auto'">자동 발급·갱신을 위해 80 포트에서 도메인 검증 요청을 받습니다.</small>
    <template v-if="policy.certificate_mode === 'manual'">
      <small v-if="savedManual">기존 인증서를 사용하려면 파일을 비워 두세요. 교체할 때는 두 파일을 모두 선택하세요.</small>
      <div :key="domain" class="field-grid">
        <label>인증서 체인 (PEM)
          <input type="file" accept=".pem,.crt,.cer" :required="!savedManual || !!policy.private_key_pem"
            @change="readFile($event, 'certificate_pem')">
        </label>
        <label>개인 키 (PEM)
          <input type="file" accept=".pem,.key" :required="!savedManual || !!policy.certificate_pem"
            @change="readFile($event, 'private_key_pem')">
        </label>
      </div>
    </template>
    <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
  </div>
</template>

<style scoped>
.https-options { min-width: 0; }
.http-options { display: flex; flex-wrap: wrap; gap: 0 24px; }
.http-options label { display: flex; align-items: center; gap: 8px; }
.http-options input { margin: 0; width: auto; min-height: 0; accent-color: #4777e7; }
small { display: block; color: #63758b; line-height: 1.6; margin-top: 7px; }
.field-grid { grid-template-columns: repeat(2, minmax(0, 1fr)); }
input[type="file"] { width: 100%; padding: 8px; }
@media (max-width: 700px) { .field-grid { grid-template-columns: minmax(0, 1fr); } }
</style>
