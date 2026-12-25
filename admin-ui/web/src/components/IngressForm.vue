<script setup>
import { computed, onMounted, ref, watch } from 'vue'
import { remu, request, groupAccess, ownershipHeaders } from '../api'
import DomainHTTPS from './DomainHTTPS.vue'
import CreationOwnership from './CreationOwnership.vue'

const props = defineProps({
  kind: { type: String, required: true },
  item: { type: Object, default: null },
  certificates: { type: Array, required: true },
  protocols: { type: Object, required: true },
  initialVM: Object,
  initialName: String,
  domains: { type: Object, default: () => ({ routes: {}, ports: {}, ingress_port: 0, automation: false }) },
})
const emit = defineEmits(['close', 'saved'])
const isRule = props.kind === 'rules'
const previous = props.item
const title = isRule ? (previous ? '인그레스 규칙 수정' : '인그레스 규칙 추가')
  : (previous ? 'TLS 인증서 교체' : 'TLS 인증서 등록')
const dialog = ref(null)
const busy = ref(false), loading = ref(false)
const error = ref(''), targetError = ref('')
const name = ref(previous?.name ?? props.initialName ?? '')
const domain = ref(previous?.domain ?? ''), port = ref(previous?.external_port ?? 80)
const path = ref(previous?.path ?? '/')
const host = computed(() => domain.value.toLowerCase().replace(/\.$/, ''))
const route = computed(() => props.domains.routes[host.value])
const internalPort = computed(() => props.domains.ports[host.value] || props.domains.ingress_port)
const published = computed(() => route.value && route.value.certificate_mode !== 'off' &&
  !previous?.certificate && (!previous || previous.external_port === internalPort.value))
const tls = ref(Boolean(previous?.certificate || (published.value && route.value.certificate_mode !== 'none')))
function initialPolicy() {
  if (published.value && route.value.certificate_mode !== 'none') {
    return { http_mode: route.value.http_mode, certificate_mode: route.value.certificate_mode }
  }
  const automatic = props.domains.automation && internalPort.value && !previous?.certificate
  return { http_mode: 'redirect', certificate_mode: automatic ? 'auto' : 'registered' }
}
const policy = ref(initialPolicy())
const managed = computed(() => tls.value && policy.value.certificate_mode !== 'registered')
const publicRoute = computed(() => managed.value || (published.value && !tls.value))
watch(host, () => {
  if (published.value) tls.value = route.value.certificate_mode !== 'none'
  policy.value = initialPolicy()
})
const uploaded = ref(false)
const savedRule = ref(null)
const certificate = ref(previous?.certificate ?? '')
const protocol = ref(previous?.backend_protocol ?? 'http')
const tlsName = ref(previous?.backend_tls_name ?? ''), ca = ref(previous?.backend_ca_pem ?? '')
const backendTls = computed(() => ['https', 'websocket_tls', 'grpcs'].includes(protocol.value))
const targetKind = ref(previous?.target.type ?? 'vm')
const vm = ref(previous?.target.id ?? props.initialVM?.id ?? ''), guestPort = ref(previous?.target.port ?? '')
const group = ref(previous?.target.type === 'service_group' ? previous.target.name : '')
const vms = ref([]), groups = ref([]), allowedCertificates = ref(props.certificates)
const ownerGroup = ref(previous?.group_id || groupAccess.selected || props.initialVM?.group_id || ''), visibility = ref('private')
const headers=()=>ownershipHeaders(ownerGroup.value,visibility.value)
watch(ownerGroup,()=>{vm.value='';group.value='';certificate.value='';loadTargets()})
const certPem = ref(''), keyPem = ref('')

watch(tls, value => {
  if (port.value === (value ? 80 : 443)) port.value = value ? 443 : 80
  if (!value) {
    delete policy.value.certificate_pem
    delete policy.value.private_key_pem
  }
})

async function loadTargets() {
  loading.value = true
  targetError.value = ''
  if(groupAccess.enabled&&!ownerGroup.value){vms.value=[];groups.value=[];allowedCertificates.value=[];loading.value=false;return}
  const [vmResult, groupResult, certResult] = await Promise.allSettled([remu('vms',{headers:headers()}), remu('service-groups',{headers:headers()}),remu('ingress-certificates',{headers:headers()})])
  const usable=item=>!groupAccess.enabled||previous||item.group_use===true
  if (vmResult.status === 'fulfilled') {
    vms.value = vmResult.value.filter(item => (item.lan||item.lans?.length)&&usable(item))
    if(!previous&&props.initialVM&&vms.value.some(item=>item.id===props.initialVM.id))vm.value=props.initialVM.id
    if(!previous&&!vms.value.some(item=>item.id===vm.value))vm.value=''
  }
  if (groupResult.status === 'fulfilled') groups.value = groupResult.value.filter(item => !item.deleting&&usable(item))
  if (certResult.status === 'fulfilled') allowedCertificates.value = certResult.value.filter(usable)
  if (vmResult.status === 'rejected' || groupResult.status === 'rejected' || certResult.status === 'rejected') {
    targetError.value = '일부 대상 목록을 불러오지 못했습니다.'
  }
  loading.value = false
}

onMounted(() => {
  dialog.value.showModal()
  if (isRule) loadTargets()
})

function close() {
  if (!busy.value) emit('close')
}

async function readPem(event, field) {
  const file = event.target.files[0]
  if (!file) return
  if (file.size > 64 * 1024) {
    error.value = 'PEM 파일은 64 KiB 이하여야 합니다.'
    return
  }
  try {
    const value = await file.text()
    if (field === 'certificate') certPem.value = value
    else keyPem.value = value
    error.value = ''
  } catch (cause) {
    error.value = cause.message
  }
}

async function save() {
  busy.value = true
  error.value = ''
  const collection = isRule ? 'ingresses' : 'ingress-certificates'
  const existing = savedRule.value || previous
  const endpoint = existing ? `${collection}/${encodeURIComponent(existing.name)}` : collection
  const target = targetKind.value === 'vm'
    ? { type: 'vm', id: vm.value, port: guestPort.value }
    : { type: 'service_group', name: group.value }
  const body = isRule ? {
    name: name.value, domain: domain.value, external_port: publicRoute.value ? internalPort.value : port.value, path: path.value,
    certificate: tls.value && !managed.value ? certificate.value : null, target, backend_protocol: protocol.value,
    backend_tls_name: backendTls.value && tlsName.value ? tlsName.value : null,
    backend_ca_pem: backendTls.value && ca.value ? ca.value : null,
  } : { name: name.value, certificate_pem: certPem.value, private_key_pem: keyPem.value }
  try {
    let publication
    if (publicRoute.value) {
      if (!internalPort.value) throw new Error('도메인 수신 주소를 설정하세요.')
      const options = tls.value ? policy.value : { http_mode: 'serve', certificate_mode: 'none' }
      publication = { domain: host.value, revision: route.value?.revision || 0, ...options }
      await request('/domain-routes', { method: 'POST', body: publication })
    }
    if (isRule && tls.value && !managed.value && uploaded.value && !certificate.value) {
      const certName = name.value
      await remu('ingress-certificates', {
        method: 'POST', headers: headers(),
        body: { name: certName, certificate_pem: certPem.value, private_key_pem: keyPem.value },
      })
      certificate.value = certName
      uploaded.value = false
      allowedCertificates.value = [...allowedCertificates.value, { name: certName }]
      body.certificate = certName
    }
    const unchanged = isRule && existing && Object.keys(body).every(key => {
      if (key === 'target') {
        return Object.keys(target).every(field => existing.target[field] === target[field])
      }
      return (existing[key] ?? null) === body[key]
    })
    if (!unchanged) {
      const saved = await remu(endpoint, { method: existing ? 'PUT' : 'POST', headers: headers(), body })
      if (isRule) savedRule.value = saved
    }
    if (publication) await request('/domain-routes', { method: 'PUT', body: publication })
    emit('saved')
  } catch (cause) {
    error.value = savedRule.value ? '규칙을 저장했습니다. 도메인 설정을 확인하고 다시 저장하세요. ' + cause.message : cause.message
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <dialog ref="dialog" class="modal ingress-dialog" aria-labelledby="ingress-form-title" @cancel.prevent="close">
    <form autocomplete="off" @submit.prevent="save">
      <div class="panel-head">
        <h2 id="ingress-form-title">{{ title }}</h2>
        <button type="button" class="icon-button" aria-label="닫기" :disabled="busy" @click="close">×</button>
      </div>
      <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
      <CreationOwnership v-if="!previous" v-model:group="ownerGroup" v-model:visibility="visibility" :name="name"/>
      <fieldset :disabled="busy">
        <legend>{{ isRule ? '수신 설정' : '인증서 정보' }}</legend>
        <div class="field-grid">
          <label class="wide">이름
            <input v-model.trim="name" :readonly="Boolean(previous || savedRule)" pattern="[A-Za-z0-9_\-]+" maxlength="48" required>
          </label>
          <template v-if="isRule">
            <label>도메인
              <input v-model.trim="domain" :readonly="Boolean(savedRule || (previous && published))" placeholder="app.example.com" maxlength="253" required>
            </label>
            <label v-if="publicRoute">수신 포트
              <input :value="tls ? 443 : 80" readonly>
            </label>
            <label v-else>수신 포트
              <input v-model.number="port" type="number" min="1" max="65535" required>
            </label>
            <label>경로 접두사
              <input v-model.trim="path" placeholder="/api" maxlength="1024" required>
            </label>
            <label>수신 프로토콜
              <select v-model="tls"><option :value="false">HTTP</option><option :value="true">HTTPS</option></select>
            </label>
            <div v-if="tls" class="wide">
              <DomainHTTPS v-model="policy" :domain="domain" :saved-domain="host"
                :saved-mode="route?.certificate_mode" :automatic="domains.automation && !!internalPort"
                :registered="!published || policy.certificate_mode === 'registered'" />
              <small v-if="managed">도메인의 모든 경로에 적용됩니다. 내부 인그레스 포트 {{ internalPort }}</small>
            </div>
            <label v-if="tls && !managed" class="wide">TLS 인증서
              <select v-if="!uploaded" v-model="certificate" required>
                <option value="" disabled>인증서 선택</option>
                <option v-for="cert in allowedCertificates" :key="cert.name" :value="cert.name">{{ cert.name }}</option>
              </select>
              <button type="button" class="button small" @click="uploaded = !uploaded; certificate = ''">
                {{ uploaded ? '등록된 인증서 선택' : '새 인증서 업로드' }}
              </button>
            </label>
          </template>
          <template v-if="!isRule || (tls && !managed && uploaded)">
            <label class="wide">인증서 체인 PEM
              <textarea v-model.trim="certPem" rows="4" class="mono" spellcheck="false" required></textarea>
            </label>
            <label class="wide">인증서 파일에서 불러오기
              <input type="file" accept=".pem,.crt,.cer" @change="readPem($event, 'certificate')">
            </label>
            <label class="wide">개인 키 PEM
              <textarea v-model.trim="keyPem" rows="4" class="mono" spellcheck="false" required></textarea>
            </label>
            <label class="wide">키 파일에서 불러오기
              <input type="file" accept=".pem,.key" @change="readPem($event, 'key')">
            </label>
          </template>
        </div>
      </fieldset>
      <fieldset v-if="isRule" :disabled="busy || loading">
        <legend>백엔드</legend>
        <p v-if="targetError" class="muted">{{ targetError }} <button type="button" class="button small" @click="loadTargets">다시 불러오기</button></p>
        <div class="field-grid">
          <label>백엔드 프로토콜
            <select v-model="protocol">
              <option v-for="(label, value) in protocols" :key="value" :value="value">{{ label }}</option>
            </select>
          </label>
          <label>대상 유형
            <select v-model="targetKind">
              <option value="vm">가상 머신</option>
              <option value="service_group">서비스 그룹</option>
            </select>
          </label>
          <template v-if="targetKind === 'vm'">
            <label>가상 머신
              <select v-model="vm" required>
                <option value="" disabled>VM 선택</option>
                <option v-if="previous?.target.id && !vms.some(item => item.id === previous.target.id)" :value="previous.target.id">{{ previous.target.id }}</option>
                <option v-for="item in vms" :key="item.id" :value="item.id">{{ item.display_name || item.name || item.id }} · {{ item.lan.address }}</option>
              </select>
            </label>
            <label>VM 포트 <input v-model.number="guestPort" type="number" min="1" max="65535" required></label>
          </template>
          <label v-else class="wide">서비스 그룹
            <select v-model="group" required>
              <option value="" disabled>서비스 그룹 선택</option>
              <option v-if="previous?.target.type === 'service_group' && !groups.some(item => item.name === previous.target.name)" :value="previous.target.name">{{ previous.target.name }}</option>
              <option v-for="item in groups" :key="item.name" :value="item.name">{{ item.display_name || item.name }} · 포트 {{ item.guest_port }}</option>
            </select>
          </label>
          <template v-if="backendTls">
            <label class="wide">백엔드 TLS 서버 이름
              <input v-model.trim="tlsName" :placeholder="domain || '수신 도메인 사용'" maxlength="253">
            </label>
            <label class="wide">백엔드 CA 인증서 PEM
              <textarea v-model.trim="ca" rows="3" class="mono" spellcheck="false" placeholder="사설 CA를 사용하는 경우 입력"></textarea>
            </label>
          </template>
        </div>
      </fieldset>
      <div class="actions end">
        <button type="button" class="button" :disabled="busy" @click="close">취소</button>
        <button class="primary" :disabled="busy || loading">{{ busy ? '저장 중…' : '저장' }}</button>
      </div>
    </form>
  </dialog>
</template>

<style scoped>
small { display:block; margin-top: 7px; color:#63758b; }
.ingress-dialog { border: 0; max-width: calc(100vw - 32px); }
.ingress-dialog::backdrop { background: #1022378f; }
fieldset { border: 1px solid #e5eaf0; border-radius: 8px; padding: 0 16px 6px; margin: 0 0 12px; min-width: 0; }
legend { padding: 0 6px; font-size: 12px; font-weight: 750; }
label small { display: block; margin-top: 6px; color: #63758b; }
@media (max-width: 540px) { .field-grid { grid-template-columns: minmax(0, 1fr); } }
</style>
