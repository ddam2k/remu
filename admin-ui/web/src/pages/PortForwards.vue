<script setup>
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { remu, cachedRemu, canCreate, canResource, groupAccess, matchesOwnership, resourceLabel } from '../api'
import ResourceShare from '../components/ResourceShare.vue'
import PortForwardForm from '../components/PortForwardForm.vue'
import { useAssistantEditor } from '../assistantEditor'
const assistantEditor = useAssistantEditor()

const route = useRoute()
const router = useRouter()
const basePath = '/network-forwards'
const id = computed(() => route.params.id)
const canEdit = computed(() => canCreate())
const cached = cachedRemu(id.value?`network-forwards/${encodeURIComponent(id.value)}`:'network-forwards')
const items = ref(id.value?[]:cached??[])
const detail = ref(id.value?cached??null:null)
const loading = ref(cached===undefined), refreshing = ref(false), removing = ref(false)
const editor = ref(false)
const initialName = ref('')
const search=computed({get:()=>String(route.query.q||''),set:value=>router.replace({query:{...route.query,q:value||undefined}})})
const error = ref(''), notice = ref('')
let timer

const itemPath = name => `${basePath}/${encodeURIComponent(name)}`
const listLink=computed(()=>({path:basePath,query:{q:route.query.q}}))
const detailLink=name=>({path:itemPath(name),query:{q:route.query.q}})
const external = rule => `${(rule.protocol||'').toUpperCase()} ${rule.external_port}`
const targetType = rule => rule.target?.type === 'service_group' ? '서비스 그룹' : 'LAN IP'
const targetAddress = rule => rule.target?.type === 'service_group'
  ? rule.target.name : `${rule.target?.ip}:${rule.target?.port}`
const readyNodes = rule => (rule.nodes||[]).filter(node => node.ready).length
const filtered = computed(() => {
  const query = search.value.trim().toLowerCase()
  return items.value.filter(rule => matchesOwnership(rule) &&
    [rule.display_name||rule.name, external(rule), targetAddress(rule), rule.target?.lan, targetType(rule), ruleState(rule).label]
      .some(value => value?.toLowerCase().includes(query)),
  )
})

function nodeState(node) {
  if (node.error) return { label: '오류', tone: 'bad' }
  if (node.ready) return { label: '적용 완료', tone: 'good' }
  return { label: '적용 대기', tone: 'warn' }
}

function ruleState(rule) {
  if (rule.deleting) return { label: '삭제 중', tone: 'neutral' }
  if ((rule.nodes||[]).some(node => node.error)) return { label: '적용 오류', tone: 'bad' }
  if ((rule.nodes||[]).length && readyNodes(rule) === (rule.nodes||[]).length) return { label: '적용 완료', tone: 'good' }
  return { label: '적용 대기', tone: 'warn' }
}

async function load() {
  if (refreshing.value) return
  refreshing.value = true
  try {
    if (id.value) {
      detail.value = await remu(itemPath(id.value).slice(1))
    } else {
      items.value = await remu('network-forwards')
    }
    error.value = ''
  } catch (e) {
    if (e.status === 404 && id.value) {
      detail.value = null
      error.value = '포트 포워딩 규칙을 찾을 수 없습니다.'
    } else {
      error.value = e.message
    }
  } finally {
    refreshing.value = false
    loading.value = false
  }
}

function openEditor(name = '') {
  initialName.value = name
  notice.value = ''
  editor.value = true
}

async function saved(rule) {
  editor.value = false
  if (id.value) {
    detail.value = rule
    notice.value = '대상을 저장했습니다. 노드별 적용 상태를 확인하세요.'
    return
  }
  await router.push(detailLink(rule.name))
}

async function remove() {
  if (removing.value || !window.confirm(`‘${id.value}’ 포트 포워딩 규칙을 삭제할까요?`)) return
  removing.value = true
  error.value = ''
  try {
    await remu(itemPath(id.value).slice(1), { method: 'DELETE' })
    await router.push(listLink.value)
  } catch (e) {
    error.value = e.message
  } finally {
    removing.value = false
  }
}

onMounted(async () => {
  timer = setInterval(() => { if (!editor.value && !removing.value) load() }, 10000)
  await load()
  await assistantEditor((mode, target) => {
    if (mode === 'create' && !id.value && canEdit.value) openEditor(target)
    if (mode === 'edit' && detail.value && canResource(detail.value,'manage')) openEditor()
  })
})
onUnmounted(() => clearInterval(timer))
</script>

<template>
  <div class="page-head">
    <div>
      <h1>{{ id ? id : '포트 포워딩' }}</h1>
      <p v-if="!id">클러스터로 들어오는 연결을 가상 머신이나 서비스 그룹으로 전달합니다.</p>
    </div>
    <div class="actions">
      <button class="button" :disabled="refreshing" @click="load">새로고침</button>
      <button v-if="!id && canEdit" class="primary" @click="openEditor()">규칙 추가</button>
    </div>
  </div>
  <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
  <p v-if="notice" class="success-banner" role="status">{{ notice }}</p>
  <div v-if="loading" class="empty" role="status">포트 포워딩을 불러오는 중…</div>

  <template v-else-if="id">
    <div class="detail-actions">
      <RouterLink class="button" :to="listLink">← 목록</RouterLink>
      <div v-if="detail && !detail.deleting" class="actions"><ResourceShare kind="forward" :item="detail" @changed="load" />
        <button v-if="canResource(detail,'manage')" class="primary" :disabled="removing || refreshing" @click="openEditor()">대상 수정</button>
        <button v-if="canResource(detail,'delete')" class="danger" :disabled="removing || refreshing" @click="remove">삭제</button>
      </div>
    </div>
    <template v-if="detail?.target && detail?.nodes">
      <section class="panel">
        <div class="panel-head">
          <h2>연결 설정</h2>
          <span :class="['badge', ruleState(detail).tone]">{{ ruleState(detail).label }}</span>
        </div>
        <dl class="forward-endpoints">
          <div><dt>수신 포트</dt><dd>{{ external(detail) }}</dd></div>
          <span class="forward-arrow" aria-hidden="true">→</span>
          <div>
            <dt>전달 대상 · {{ targetType(detail) }}</dt>
            <dd v-if="detail.target.type === 'service_group'">
              <RouterLink class="forward-link" :to="'/service-groups/' + encodeURIComponent(detail.target.name)">{{ targetAddress(detail) }}</RouterLink>
            </dd>
            <dd v-else>{{ targetAddress(detail) }} <small>{{ detail.target.lan }}</small></dd>
          </div>
        </dl>
      </section>
      <section class="panel">
        <div class="panel-head">
          <h2>노드별 적용 상태</h2>
          <span class="muted">{{ readyNodes(detail) }}/{{ detail.nodes.length }}개 노드 적용</span>
        </div>
        <div v-if="!detail.nodes.length" class="empty">아직 노드에서 적용 상태를 보고하지 않았습니다.</div>
        <div v-else class="table-scroll">
          <table>
            <thead><tr><th scope="col">노드</th><th scope="col">상태</th><th scope="col">수신 주소</th><th scope="col">현재 전달 주소</th></tr></thead>
            <tbody>
              <tr v-for="node in detail.nodes" :key="node.name">
                <td><strong>{{ node.name }}</strong></td>
                <td><span :class="['badge', nodeState(node).tone]">{{ nodeState(node).label }}</span><small v-if="node.error" class="error">{{ node.error }}</small></td>
                <td class="mono">{{ node.bind_ip ? `${node.bind_ip}:${detail.external_port}` : '—' }}</td>
                <td class="mono">{{ node.targets.join(', ') || '—' }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </section>
    </template>
  </template>

  <section v-else class="panel" aria-label="포트 포워딩 규칙">
    <div v-if="items.length" class="toolbar">
      <input v-model="search" type="search" aria-label="규칙 검색" placeholder="이름, 포트 또는 대상 검색">
      <span class="muted">{{ filtered.length }}개 규칙</span>
    </div>
    <div v-if="!items.length && !error" class="empty">포트 포워딩 규칙이 없습니다.</div>
    <div v-else-if="items.length && !filtered.length" class="empty">검색 조건에 맞는 규칙이 없습니다.</div>
    <div v-else-if="filtered.length" class="table-scroll">
      <table>
        <thead><tr><th scope="col">규칙 이름</th><th scope="col">수신 포트</th><th scope="col">전달 대상</th><th scope="col">상태</th></tr></thead>
        <tbody>
          <tr v-for="rule in filtered" :key="rule.name">
            <td><RouterLink class="forward-link" :to="detailLink(rule.name)">{{ rule.display_name||rule.name }}</RouterLink><small v-if="groupAccess.enabled">{{resourceLabel(rule)}}</small></td>
            <td class="mono">{{ external(rule) }}</td>
            <td><strong>{{ targetAddress(rule) }}</strong><small>{{ rule.target?.lan || targetType(rule) }}</small></td>
            <td><span :class="['badge', ruleState(rule).tone]">{{ ruleState(rule).label }}</span><small>{{ readyNodes(rule) }}/{{ (rule.nodes||[]).length }}개 노드 적용</small></td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>

  <PortForwardForm v-if="editor" :rule="id ? detail : null" :initial-name="initialName" @close="editor = false" @saved="saved" />
</template>

<style scoped>
.forward-link { color: #315db3; font-weight: 750; overflow-wrap: anywhere; }
.forward-link:hover { text-decoration: underline; }
.forward-endpoints { display: flex; align-items: center; flex-wrap: wrap; gap: 14px 24px; margin: 0; padding: 22px 24px; }
.forward-endpoints dt { margin-bottom: 7px; color: #5a687a; font-size: 12px; }
.forward-endpoints dd { margin: 0; color: #19283b; font-size: 17px; font-weight: 700; overflow-wrap: anywhere; }
.forward-endpoints small, .forward-arrow { color: #62758e; }
tbody tr { cursor: default; }
.table-scroll td { overflow-wrap: anywhere; }
</style>
