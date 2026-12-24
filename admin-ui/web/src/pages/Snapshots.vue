<script setup>
import { inject, computed, onMounted, onUnmounted, ref } from 'vue'
import { routerViewLocationKey } from 'vue-router'
import { remu, cachedRemu, canResource, groupAccess, matchesOwnership, resourceLabel } from '../api'
import ResourceShare from '../components/ResourceShare.vue'

const route = inject(routerViewLocationKey)
const cached = cachedRemu('snapshots')
const snapshots = ref(cached ?? []), search = ref(''), selected = ref(null)
const error = ref(''), notice = ref(''), loading = ref(cached === undefined), busy = ref(false)
let timer, loadRound=0
const vmFilter = computed(() => String(route.value.query.vm || ''))
const filtered = computed(() => snapshots.value.filter(item => {
  if (!matchesOwnership(item)) return false
  if (vmFilter.value && item.vm_id !== vmFilter.value) return false
  const text = [item.id, item.vm_id, item.vm_name, item.node, item.parent].join(' ').toLowerCase()
  return text.includes(search.value.toLowerCase())
}))
const used = computed(() => snapshots.value.reduce((sum, item) => sum + (item.stored_bytes || 0), 0))
function bytes(value) { return value == null ? '—' : (value / 1073741824).toFixed(2) + ' GiB' }
function date(value) { return value ? new Date(value).toLocaleString('ko-KR') : '기록 없음' }
function stateLabel(state) { return ({ saving: '저장 중', complete: '완료', failed: '실패' })[state] || state }
async function load(fresh = false) {
  const round=++loadRound
  try {
    const items = await remu('snapshots', { inventory: !fresh })
    if(round!==loadRound)return
    snapshots.value = items
    if (selected.value) selected.value = snapshots.value.find(item => item.id === selected.value.id) || null
    error.value = ''
  } catch (e) { if(round===loadRound){if([403,404].includes(e.status))snapshots.value=[];error.value=e.message} }
  finally { if(round===loadRound)loading.value = false }
}
async function remove(item) {
  if (!window.confirm(`${item.id} 스냅샷을 삭제할까요? 저장된 상태는 복구할 수 없습니다.`)) return
  busy.value = true; notice.value = ''; error.value = ''
  try {
    await remu('snapshots/' + encodeURIComponent(item.id), { method: 'DELETE' })
    selected.value = null
    await load(true)
    notice.value = '스냅샷을 삭제했습니다.'
  } catch (e) { error.value = e.message }
  finally { busy.value = false }
}
onMounted(() => { load(); timer = setInterval(load, 10000) })
onUnmounted(() => clearInterval(timer))
</script>

<template>
  <div class="page-head"><div><div class="eyebrow">SNAPSHOTS</div><h1>스냅샷 관리</h1><p>클러스터 전체 스냅샷의 상태, 저장 용량, 의존 관계를 확인합니다.</p></div><button class="button" @click="load(true)">↻ 새로고침</button></div>
  <p v-if="error" class="error-banner">{{ error }}</p><p v-if="notice" class="success-banner">{{ notice }}</p>
  <div class="metrics storage-metrics">
    <div class="metric"><span>전체 스냅샷</span><strong>{{ snapshots.length }}</strong><small>두 노드의 저장 목록과 진행 중 작업</small></div>
    <div class="metric"><span>완료</span><strong>{{ snapshots.filter(s => s.state === 'complete').length }}</strong><small>템플릿으로 사용할 수 있는 항목</small></div>
    <div class="metric"><span>실제 저장량</span><strong>{{ bytes(used) }}</strong><small>저장 파일의 할당 블록 합계</small></div>
  </div>
  <section class="panel"><div class="toolbar multi"><input v-model="search" placeholder="스냅샷 ID, VM, 노드 검색"><div v-if="vmFilter" class="actions"><span class="badge neutral">VM {{ vmFilter }} 필터</span><RouterLink class="button small" to="/snapshots">전체 보기</RouterLink></div><span v-else class="muted">생성은 각 VM 상세 화면에서 할 수 있습니다.</span></div>
    <div v-if="loading" class="empty">불러오는 중…</div><div v-else-if="!filtered.length" class="empty">표시할 스냅샷이 없습니다.</div>
    <div v-else class="table-scroll"><table><thead><tr><th>스냅샷</th><th>VM</th><th>노드</th><th>종류 / 상태</th><th>생성 시각</th><th>저장량</th><th>작업</th></tr></thead><tbody>
      <tr v-for="item in filtered" :key="item.id"><td><button class="storage-id-button mono" @click="selected=item">{{ item.id }}</button><small v-if="item.parent">부모 {{ item.parent }}</small><small v-if="item.system_managed">서비스 그룹 자동 스냅샷</small><small v-if="groupAccess.enabled">{{resourceLabel(item)}}</small></td><td><RouterLink v-if="item.vm_id" :to="'/vms/'+item.vm_id"><strong>{{ item.vm_name || item.vm_id }}</strong><small>{{ item.vm_id }}</small></RouterLink><span v-else class="muted">소유 VM 미기록</span></td><td>{{ item.node || '—' }}</td><td>{{ item.type === 'incremental' ? '증분' : '전체' }} <span :class="['badge', item.state==='complete'?'good':item.state==='failed'?'bad':'warn']">{{ stateLabel(item.state) }}</span></td><td>{{ date(item.created_at_unix_ms) }}</td><td>{{ bytes(item.stored_bytes) }}</td><td><div class="actions"><ResourceShare v-if="item.group_id&&item.vm_id" kind="vm" :item="{...item,id:item.vm_id,name:item.vm_name||item.vm_id}" @changed="load"/><ResourceShare v-else-if="!item.group_id&&item.vm_id" kind="snapshot" :item="item" @changed="load"/><RouterLink v-if="!item.system_managed && canResource(item,'use_resource') && item.state==='complete'" class="button small" :to="{path:'/vms/new',query:{snapshot:item.id,node:item.node}}">{{ item.cuda_memory_clone_available ? "CUDA 상태로 VM 복제" : "템플릿으로 VM 생성" }}</RouterLink><button v-if="!item.system_managed && canResource(item,'delete') && item.state!=='saving'" class="danger small" :disabled="busy" @click="remove(item)">삭제</button></div></td></tr>
    </tbody></table></div>
  </section>
  <div v-if="selected" class="modal-backdrop" @click.self="selected=null"><div class="modal"><div class="panel-head"><h2>스냅샷 상세</h2><button class="icon-button" @click="selected=null">×</button></div><div class="kv"><div v-for="[label,value] in [['ID',selected.id],['VM',selected.vm_name||selected.vm_id||'미기록'],['노드',selected.node],['상태',stateLabel(selected.state)],['종류',selected.type],['부모',selected.parent||'없음'],['생성',date(selected.created_at_unix_ms)],['저장량',bytes(selected.stored_bytes)],['일시 정지',selected.pause_ms+' ms'],['오류',selected.error||'없음']]" :key="label" class="kv-row"><span>{{ label }}</span><strong>{{ value }}</strong></div></div><div class="actions end"><RouterLink v-if="canResource(selected,'use_resource') && selected.state==='complete'" class="primary" :to="{path:'/vms/new',query:{snapshot:selected.id,node:selected.node}}">{{ selected.cuda_memory_clone_available ? "CUDA 상태로 VM 복제" : "템플릿으로 VM 생성" }}</RouterLink><button v-if="canResource(selected,'delete') && selected.state!=='saving'" class="danger" :disabled="busy" @click="remove(selected)">삭제</button></div></div></div>
</template>
