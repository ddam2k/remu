<script setup>
import EditorDialog from '../components/EditorDialog.vue'
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { useRoute } from 'vue-router'
import { remu } from '../api'
import { bytes } from '../vmMetrics'

const archives = ref([]), loading = ref(true), error = ref(''), search = ref(''), busy = ref(''), edit = ref(null), memo = ref('')
const route = useRoute()
let timer
const labels = { backing_up:'백업 중', cleanup:'원본 정리 중', complete:'보관 완료', restoring:'복원 중', restored:'복원 완료', failed:'백업 실패' }
const filtered = computed(() => archives.value.filter(a => (!route.query.vm||a.vm_id===route.query.vm)&&`${a.name} ${a.vm_id} ${a.memo}`.toLowerCase().includes(search.value.toLowerCase())))
async function load() {
  try { archives.value = await remu('archives'); error.value = '' }
  catch (e) { error.value = e.message }
  finally { loading.value = false }
}
async function action(item, type) {
  if (type === 'restore' && !confirm(`${item.name} VM을 ${item.node} 노드에 복원할까요?`)) return
  busy.value = item.id
  try { await remu(`archives/${item.id}/${type}`, { method:'POST', body:{} }); await load() }
  catch (e) { error.value = e.message }
  finally { busy.value = '' }
}
function editMemo(item) { error.value = ''; edit.value = item; memo.value = item.memo || '' }
async function saveMemo() {
  const item = edit.value
  busy.value = item.id
  try { await remu(`archives/${item.id}`, { method:'PUT', body:{memo:memo.value} }); edit.value = null; await load() }
  catch (e) { error.value = e.message }
  finally { busy.value = '' }
}
onMounted(() => { load(); timer = setInterval(() => { if (!edit.value) load() }, 5000) })
onUnmounted(() => clearInterval(timer))
</script>

<template>
  <div class="page-head"><div><h1>아카이브</h1><p>Ceph에 보관된 VM 백업을 확인하고 복원합니다.</p></div><button class="button" @click="load">↻ 새로고침</button></div>
  <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
  <section class="panel">
    <div class="toolbar multi"><input v-model="search" placeholder="VM 이름, ID 또는 메모 검색"><RouterLink v-if="route.query.vm" class="button small" to="/archives">전체 보기</RouterLink><span class="muted">{{ filtered.length }}개 아카이브</span></div>
    <div v-if="loading" class="empty">불러오는 중…</div>
    <div v-else-if="!filtered.length" class="empty">보관된 VM이 없습니다.</div>
    <div v-else class="table-scroll"><table><thead><tr><th>VM</th><th>상태</th><th>노드</th><th>백업 시각</th><th>저장량</th><th>스냅샷</th><th>메모</th><th>작업</th></tr></thead><tbody>
      <tr v-for="item in filtered" :key="item.id">
        <td><strong>{{ item.name }}</strong><small class="mono">{{ item.vm_id }}</small></td>
        <td><span :class="['badge', item.error?'bad':['complete','restored'].includes(item.state)?'good':'warn']">{{ item.error ? '오류' : labels[item.state] || item.state }}</span><small v-if="item.error" class="error-banner">{{ item.error }}</small></td>
        <td>{{ item.node }}</td><td>{{ new Date(item.created_at).toLocaleString('ko-KR') }}</td><td>{{ bytes(item.size_bytes) }}</td><td>{{ item.snapshot_count }}</td>
        <td><div class="archive-memo">{{ item.memo || '—' }}</div><button class="button small" @click="editMemo(item)">메모 수정</button></td>
        <td><div class="actions"><button v-if="item.state==='complete'" class="primary small" :disabled="busy===item.id" @click="action(item,'restore')">복원</button><button v-if="['backing_up','cleanup','restoring'].includes(item.state)" class="button small" :disabled="busy===item.id" @click="action(item,'retry')">작업 재개</button><RouterLink v-if="item.state==='restored' || item.state==='failed'" :to="`/vms/${item.vm_id}`" class="button small">VM 보기</RouterLink></div></td>
      </tr>
    </tbody></table></div>
  </section>
  <EditorDialog v-if="edit" :title="edit.name + ' 메모 수정'" :busy="!!busy" :error="error"
    @close="edit = null" @submit="saveMemo">
    <label>메모<textarea v-model="memo" rows="4" maxlength="4096"></textarea></label>
  </EditorDialog>
</template>
<style scoped>
.archive-memo { white-space: pre-wrap; overflow-wrap: anywhere; max-width: 24rem; margin-bottom: 6px; }
</style>
