<script setup>
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import { auth, request, remu, cachedRemu, canCreate, canResource, groupAccess, matchesOwnership, resourceLabel } from '../api'
import ResourceShare from '../components/ResourceShare.vue'
import IngressForm from '../components/IngressForm.vue'
import { useRoute } from 'vue-router'
import { useAssistantEditor } from '../assistantEditor'
const assistantEditor = useAssistantEditor()

const cachedRules=cachedRemu('ingresses'),cachedCertificates=cachedRemu('ingress-certificates')
const rules = ref(cachedRules??[]), certificates = ref(cachedCertificates??[])
const vms = ref(cachedRemu('vms') ?? [])
const groups = ref(cachedRemu('service-groups') ?? [])
const vmNames = computed(() => new Map(vms.value.map(vm => [vm.id, vm.display_name || vm.name])))
const groupNames = computed(() => new Map(groups.value.map(group => [group.name, group.display_name || group.name])))
const domains = ref({ routes: {}, ports: {}, ingress_port: 0, automation: false })
const route = useRoute()
const tab = ref(route.query.kind==='certificate'?'certificates':'rules'), editor = ref(null)
watch(() => route.query.kind, kind => { tab.value = kind === 'certificate' ? 'certificates' : 'rules' })
const visibleRules=computed(()=>rules.value.filter(item=>matchesOwnership(item)&&(!route.query.resource||item.name===route.query.resource)))
const visibleCertificates=computed(()=>certificates.value.filter(item=>matchesOwnership(item)&&(!route.query.resource||item.name===route.query.resource)))
const ready=ref({rules:cachedRules!==undefined,certificates:cachedCertificates!==undefined})
const loading = computed(()=>!ready.value[tab.value]), refreshing = ref(false), removing = ref(false)
const loadError = ref(''), actionError = ref('')
const canEdit = computed(() => canCreate())
const protocols = {
  http: 'HTTP', https: 'HTTPS', websocket: 'WebSocket', websocket_tls: 'WebSocket (TLS)',
  grpc: 'gRPC (h2c)', grpcs: 'gRPC (TLS)',
}
let timer

const resources = { rules: 'ingresses', certificates: 'ingress-certificates' }
const resource = (kind, name) => resources[kind] + '/' + encodeURIComponent(name)
const used = name => rules.value.filter(rule => rule.certificate === name)

function endpoint(rule) {
  if (!rule.domain) return '—'
  const policy = domains.value.routes[rule.domain]
  const portNumber = domains.value.ports[rule.domain] || domains.value.ingress_port
  if (policy && policy.certificate_mode !== 'off' && !rule.certificate && rule.external_port === portNumber) {
    const scheme = policy.certificate_mode === 'none' ? 'http' : 'https'
    return `${scheme}://${rule.domain}${rule.path}`
  }
  const protocol = rule.certificate ? 'https' : 'http'
  const port = rule.external_port === (rule.certificate ? 443 : 80) ? '' : `:${rule.external_port}`
  return `${protocol}://${rule.domain}${port}${rule.path}`
}

function state(rule) {
  if (rule.error) return ['bad', '수신 오류']
  if (!rule.bound) return ['warn', '적용 대기']
  if (!rule.ready_backends) return ['warn', '백엔드 대기']
  return ['good', '수신 중']
}

async function loadBackendNames(fresh) {
  const types = new Set(rules.value.map(rule => rule.target?.type))
  const targets = [
    { type: 'vm', path: 'vms', items: vms },
    { type: 'service_group', path: 'service-groups', items: groups },
  ]
  const requests = targets.filter(({ type }) => types.has(type))
  await Promise.all(requests.map(async ({ path, items }) => {
    const cached = fresh ? undefined : cachedRemu(path)
    if (cached) {
      items.value = cached
      return
    }
    // Keep the rule visible even if the account cannot read a target.
    items.value = await remu(path).catch(() => [])
  }))
}

async function load(fresh = true) {
  if (refreshing.value) return
  refreshing.value = true
  try {
    const results = await Promise.allSettled([
      auth.user?.role === 'admin' && request('/domain-routes').then(value => { domains.value = value }),
      remu(resources.rules).then(value => {
        rules.value = value
        return loadBackendNames(fresh)
      }).finally(() => { ready.value.rules = true }),
      remu(resources.certificates).then(value=>{certificates.value=value}).finally(()=>{ready.value.certificates=true}),
    ])
    loadError.value = results.find(result=>result.status==='rejected')?.reason.message||''
  } catch (error) {
    loadError.value = error.message
  } finally {
    refreshing.value = false
  }
}

function edit(kind, item = null, initialName = '') {
  actionError.value = ''
  editor.value = { kind, item, initialName }
}

function saved() {
  editor.value = null
  load()
}

async function remove(kind, name) {
  if (!window.confirm(`‘${name}’${kind === 'rules' ? ' 규칙을' : ' 인증서를'} 삭제할까요?`)) return
  removing.value = true
  actionError.value = ''
  try {
    await remu(resource(kind, name), { method: 'DELETE' })
    const rule = rules.value.find(item => item.name === name)
    const policy = domains.value.routes[rule?.domain]
    if (kind === 'rules' && policy && policy.certificate_mode !== 'off' &&
        rule.external_port === (domains.value.ports[rule.domain] || domains.value.ingress_port) &&
        !rules.value.some(item => item.name !== name && item.domain === rule.domain && item.external_port === rule.external_port)) {
      await request('/domain-routes', { method: 'PUT', body: {
        domain: rule.domain, revision: policy.revision, http_mode: 'serve', certificate_mode: 'off',
      } })
    }
    await load()
  } catch (error) {
    actionError.value = error.message
  } finally {
    removing.value = false
  }
}

onMounted(async () => {
  timer = setInterval(() => { if (!editor.value && !removing.value) load(false) }, 5000)
  await load()
  await assistantEditor((mode, target) => {
    const item = (tab.value === 'rules' ? visibleRules : visibleCertificates).value.find(item => item.name === route.query.resource)
    if (mode === 'create' && canEdit.value) edit(tab.value, null, target)
    if (mode === 'edit' && item && canResource(item,'manage')) edit(tab.value,item)
  })
})
onUnmounted(() => clearInterval(timer))
</script>

<template>
  <RouterLink v-if="route.query.resource" class="button small" to="/ingresses">전체 인그레스 보기</RouterLink>
  <div class="page-head">
    <div>
      <h1>인그레스</h1>
      <p>도메인과 경로를 VM 또는 서비스 그룹에 연결합니다.</p>
    </div>
    <div class="actions">
      <button class="button" :disabled="refreshing" @click="load()">새로고침</button>
      <button v-if="canEdit" class="primary" :disabled="loading" @click="edit(tab)">
        {{ tab === 'rules' ? '규칙 추가' : '인증서 등록' }}
      </button>
    </div>
  </div>

  <div class="tabs" aria-label="인그레스 관리">
    <button :class="{ active: tab === 'rules' }" :aria-pressed="tab === 'rules'" @click="tab = 'rules'">규칙</button>
    <button :class="{ active: tab === 'certificates' }" :aria-pressed="tab === 'certificates'" @click="tab = 'certificates'">TLS 인증서</button>
  </div>

  <p v-if="actionError || loadError" class="error-banner" role="alert">{{ actionError || loadError }}</p>
  <div v-if="loading" class="empty" role="status">인그레스를 불러오는 중…</div>
  <section v-else-if="tab === 'rules'" class="panel" aria-label="인그레스 규칙">
    <div v-if="!visibleRules.length && !loadError" class="empty">등록된 규칙이 없습니다.</div>
    <div v-if="visibleRules.length" class="table-scroll">
      <table>
        <thead>
          <tr><th scope="col">규칙과 주소</th><th scope="col">백엔드</th><th scope="col">상태</th><th scope="col">관리</th></tr>
        </thead>
        <tbody>
          <tr v-for="rule in visibleRules" :key="rule.name">
            <td><strong>{{ rule.display_name||rule.name }}</strong><small v-if="groupAccess.enabled">{{resourceLabel(rule)}}</small><small class="mono">{{ endpoint(rule) }}</small></td>
            <td>
              <RouterLink v-if="rule.target?.type === 'vm'" class="resource-link" :to="'/vms/' + rule.target.id" :title="rule.target.id">
                VM {{ vmNames.get(rule.target.id) || '이름 확인 불가' }}<span class="mono">:{{ rule.target.port }}</span>
              </RouterLink>
              <RouterLink v-else-if="rule.target" class="resource-link" :to="'/service-groups/' + encodeURIComponent(rule.target.name)" :title="rule.target.name">
                서비스 그룹 {{ groupNames.get(rule.target.name) || '이름 확인 불가' }}
              </RouterLink>
              <small>{{ protocols[rule.backend_protocol] }}</small>
            </td>
            <td>
              <span :class="['badge', state(rule)[0]]">{{ state(rule)[1] }}</span>
              <small>{{ rule.error || `준비된 백엔드 ${rule.ready_backends}개` }}</small>
            </td>
            <td>
              <div class="actions">
                <ResourceShare kind="ingress" :item="rule" @changed="load" /><button v-if="canResource(rule,'manage')" class="button small" @click="edit('rules', rule)">수정</button>
                <button v-if="canResource(rule,'delete')" class="danger small" :disabled="removing" @click="remove('rules', rule.name)">삭제</button>
              </div>
            </td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>
  <section v-else class="panel" aria-label="TLS 인증서">
    <div v-if="!visibleCertificates.length && !loadError" class="empty">등록된 인증서가 없습니다.</div>
    <div v-if="visibleCertificates.length" class="table-scroll">
      <table>
        <thead>
          <tr><th scope="col">인증서 이름</th><th scope="col">SHA-256 지문</th><th scope="col">사용 중인 규칙</th><th scope="col">관리</th></tr>
        </thead>
        <tbody>
          <tr v-for="cert in visibleCertificates" :key="cert.name">
            <td><strong>{{ cert.display_name||cert.name }}</strong><small v-if="groupAccess.enabled">{{resourceLabel(cert)}}</small></td>
            <td class="mono fingerprint">{{ cert.fingerprint }}</td>
            <td>{{ used(cert.name).map(rule => rule.name).join(', ') || '—' }}</td>
            <td>
              <div class="actions">
                <ResourceShare kind="certificate" :item="cert" @changed="load" /><button v-if="canResource(cert,'manage')" class="button small" @click="edit('certificates', cert)">교체</button>
                <button v-if="canResource(cert,'delete')" class="danger small" :disabled="removing || used(cert.name).length > 0" @click="remove('certificates', cert.name)">삭제</button>
              </div>
            </td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>

  <IngressForm
    v-if="editor" :kind="editor.kind" :item="editor.item" :initial-name="editor.initialName" :domains="domains" :certificates="certificates" :protocols="protocols"
    @close="editor = null" @saved="saved"
  />
</template>

<style scoped>
tbody tr { cursor: default; }
td { overflow-wrap: anywhere; }
.resource-link { color: #315db3; font-weight: 700; }
.resource-link:hover { text-decoration: underline; }
.fingerprint { max-width: 380px; }
</style>
