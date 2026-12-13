<script setup>
import { computed, onMounted, ref, watch } from 'vue'
import { auth, remu } from '../api'

const nodes = ref([]), status = ref(null), node = ref('')
const raw = ref([]), rbd = ref([]), shares = ref([]), iso = ref([])
const error = ref(''), notice = ref(''), busy = ref(false), loading = ref(true)
const rawName = ref(''), rawSize = ref(8), rbdName = ref(''), rbdSize = ref(8), shareName = ref('')
const resizing = ref(null), newSize = ref(8)
const isoFile = ref(null), isoName = ref(''), uploadProgress = ref(0)
const canEdit = computed(() => auth.user?.role !== 'viewer')
const gib = bytes => bytes == null ? '—' : (bytes / 1073741824).toFixed(1) + ' GiB'
const vmLink = query => ({ path: '/vms/new', query })
const path = (kind, name) => kind === 'raw'
  ? `storage/raw/${encodeURIComponent(node.value)}/${encodeURIComponent(name)}`
  : `storage/${kind}/${encodeURIComponent(name)}`

async function load() {
  try {
    const [s, n] = await Promise.all([remu('cluster/status'), remu('nodes')])
    status.value = s; nodes.value = n
    if (!n.some(item => item.name === node.value)) node.value = n[0]?.name || ''
    const results = await Promise.allSettled([remu('storage/rbd'), remu('storage/cephfs')])
    rbd.value = results[0].status === 'fulfilled' ? results[0].value : []
    shares.value = results[1].status === 'fulfilled' ? results[1].value : []
    error.value = results.filter(result => result.status === 'rejected').map(result => result.reason.message).join(' · ')
  } catch (e) { error.value = e.message }
  finally { loading.value = false }
}
async function loadRaw() {
  if (!node.value) { raw.value = []; return }
  try { raw.value = await remu(`storage/raw/${encodeURIComponent(node.value)}`) }
  catch (e) { raw.value = []; error.value = e.message }
}
async function loadIso() {
  if (!node.value) { iso.value = []; return }
  try { iso.value = await remu(`storage/iso/${encodeURIComponent(node.value)}`) }
  catch (e) { iso.value = []; error.value = e.message }
}
watch(node, () => { loadRaw(); loadIso() })
onMounted(load)
async function change(action, success) {
  busy.value = true; error.value = ''; notice.value = ''
  try { await action(); await load(); await loadRaw(); await loadIso(); notice.value = success }
  catch (e) { error.value = e.message }
  finally { busy.value = false }
}
function create(kind) {
  const name = kind === 'raw' ? rawName.value : kind === 'rbd' ? rbdName.value : shareName.value
  const size = kind === 'raw' ? rawSize.value : rbdSize.value
  const body = kind === 'cephfs' ? { name } : { name, size_gib: Number(size) }
  const collection = kind === 'raw' ? `storage/raw/${encodeURIComponent(node.value)}` : `storage/${kind}`
  change(() => remu(collection, { method: 'POST', body }), `${name} 생성 완료`)
}
function beginResize(kind, item) {
  resizing.value = { kind, item }
  newSize.value = Math.ceil(item.size_bytes / 1073741824)
}
function resize() {
  const { kind, item } = resizing.value
  change(() => remu(path(kind, item.name), { method: 'PUT', body: { size_gib: Number(newSize.value) } }), `${item.name} 확장 완료`)
  resizing.value = null
}
function remove(kind, item) {
  if (!window.confirm(`${item.name}을(를) 삭제할까요? 저장된 데이터는 복구할 수 없습니다.`)) return
  change(() => remu(path(kind, item.name), { method: 'DELETE' }), `${item.name} 삭제 완료`)
}
function selectIso(event) {
  isoFile.value = event.target.files?.[0] || null
  isoName.value = isoFile.value?.name.replace(/\.iso$/i, '').replace(/[^A-Za-z0-9_-]/g, '_').slice(0, 48) || ''
  uploadProgress.value = 0
}
async function uploadIso() {
  const file = isoFile.value, name = isoName.value, targetNode = node.value
  if (!file || !targetNode || !/^[A-Za-z0-9_-]{1,48}$/.test(name)) return
  busy.value = true; error.value = ''; notice.value = ''
  try {
    if (file.size < 34816 || file.size > 16 * 1073741824 || file.size % 2048) throw new Error('ISO 크기는 34 KiB 이상, 16 GiB 이하이며 2048바이트 배수여야 합니다.')
    const base = `storage/iso/${encodeURIComponent(targetNode)}/${encodeURIComponent(name)}`
    const chunk = 1 << 20
    for (let offset = 0; offset < file.size; offset += chunk) {
      await remu(`${base}/chunks/${offset}`, { method: 'PUT', body: file.slice(offset, offset + chunk), headers: { 'Content-Type': 'application/octet-stream' } })
      uploadProgress.value = Math.min(100, Math.round((offset + chunk) / file.size * 100))
    }
    await remu(`${base}/complete`, { method: 'POST', body: { size_bytes: file.size } })
    isoFile.value = null; uploadProgress.value = 0
    await loadIso(); notice.value = `${name} ISO 등록 완료`
  } catch (e) { error.value = e.message }
  finally { busy.value = false }
}
function removeIso(item) {
  if (!window.confirm(`${item.name} ISO를 삭제할까요?`)) return
  change(() => remu(`storage/iso/${encodeURIComponent(node.value)}/${encodeURIComponent(item.name)}`, { method: 'DELETE' }), `${item.name} 삭제 완료`)
}
</script>

<template>
  <div class="page-head"><div><div class="eyebrow">STORAGE</div><h1>디스크 및 공유 스토리지</h1><p>RAW, RBD, CephFS, ISO 자원을 만들고 VM에 할당합니다.</p></div><button class="button" :disabled="busy" @click="load();loadRaw();loadIso()">↻ 새로고침</button></div>
  <p v-if="error" class="error-banner">{{ error }}</p><p v-if="notice" class="success-banner">{{ notice }}</p>
  <div v-if="loading" class="empty">불러오는 중…</div>
  <template v-else>
    <div class="metrics storage-metrics">
      <div class="metric"><span>호스트 가용량</span><strong>{{ gib(status?.available?.disk_bytes) }}</strong><small>준비된 노드의 배치 가능 용량</small></div>
      <div class="metric"><span>Ceph 가용량</span><strong>{{ gib(status?.ceph?.available_bytes) }}</strong><small>RBD와 CephFS가 공유하는 공간</small></div>
      <div class="metric"><span>관리형 이미지</span><strong>{{ raw.length + rbd.length }}</strong><small>선택한 노드의 RAW와 클러스터 RBD</small></div>
    </div>

    <section class="panel"><div class="panel-head"><div><div class="eyebrow">HOST STORAGE</div><h2>RAW 호스트 디스크</h2></div><label class="storage-node">노드<select v-model="node"><option v-for="n in nodes" :key="n.name" :value="n.name">{{ n.name }} · {{ n.state }}</option></select></label></div>
      <p class="storage-description">선택한 노드의 관리 디렉터리에 희소 RAW 이미지를 만듭니다. VM은 해당 노드에 배치됩니다.</p>
      <form v-if="canEdit" class="storage-create" @submit.prevent="create('raw')"><label>이름<input v-model.trim="rawName" required pattern="[A-Za-z0-9_-]{1,48}" placeholder="root-01"></label><label>크기 (GiB)<input v-model.number="rawSize" type="number" min="1" max="128" required></label><button class="primary" :disabled="busy || !node">RAW 생성</button></form>
      <div v-if="!raw.length" class="empty">관리형 RAW 이미지가 없습니다.</div><div v-else class="table-scroll"><table><thead><tr><th>이름</th><th>크기</th><th>실제 사용량</th><th>경로</th><th>작업</th></tr></thead><tbody><tr v-for="item in raw" :key="item.name"><td><strong>{{ item.name }}</strong></td><td>{{ gib(item.size_bytes) }}</td><td>{{ gib(item.allocated_bytes) }}</td><td class="mono storage-path">{{ item.path }}</td><td><div class="actions"><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'raw',rawPath:item.path,rawNode:node})">VM 부트로 사용</RouterLink><button v-if="canEdit" class="button small" :disabled="busy" @click="beginResize('raw',item)">확장</button><button v-if="canEdit" class="danger small" :disabled="busy" @click="remove('raw',item)">삭제</button></div></td></tr></tbody></table></div>
    </section>

    <section class="panel"><div class="panel-head"><div><div class="eyebrow">INSTALL MEDIA</div><h2>ISO 이미지 · {{ node || '노드 선택' }}</h2></div></div>
      <p class="storage-description">선택한 노드에 ISO 파일을 올립니다. VM 생성 시 부팅 미디어로 지정하거나 실행 중인 VM에 연결할 수 있습니다.</p>
      <form v-if="canEdit" class="storage-create" @submit.prevent="uploadIso"><label>ISO 파일<input type="file" accept=".iso,application/x-iso9660-image" required @change="selectIso"></label><label>관리 이름<input v-model.trim="isoName" required pattern="[A-Za-z0-9_-]{1,48}" placeholder="installer-01"></label><button class="primary" :disabled="busy || !node || !isoFile">{{ busy && isoFile ? `업로드 ${uploadProgress}%` : 'ISO 업로드' }}</button></form>
      <div v-if="!iso.length" class="empty">등록된 ISO가 없습니다.</div><div v-else class="table-scroll"><table><thead><tr><th>이름</th><th>크기</th><th>경로</th><th>작업</th></tr></thead><tbody><tr v-for="item in iso" :key="item.name"><td><strong>{{ item.name }}</strong></td><td>{{ gib(item.size_bytes) }}</td><td class="mono storage-path">{{ item.path }}</td><td><div class="actions"><RouterLink v-if="canEdit" class="button small" :to="vmLink({isoPath:item.path,isoNode:node})">VM 부팅에 사용</RouterLink><button v-if="canEdit" class="danger small" :disabled="busy" @click="removeIso(item)">삭제</button></div></td></tr></tbody></table></div>
    </section>

    <section class="panel"><div class="panel-head"><div><div class="eyebrow">CEPH BLOCK</div><h2>RBD 이미지</h2></div><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'rbd'})">RBD VM 생성</RouterLink></div>
      <p class="storage-description"><code>remu-vm</code> 풀의 이미지를 생성하고 VM 부트 또는 데이터 디스크로 할당합니다.</p>
      <form v-if="canEdit" class="storage-create" @submit.prevent="create('rbd')"><label>이름<input v-model.trim="rbdName" required pattern="[A-Za-z0-9._-]{1,128}" placeholder="root-01"></label><label>크기 (GiB)<input v-model.number="rbdSize" type="number" min="1" max="128" required></label><button class="primary" :disabled="busy">RBD 생성</button></form>
      <div v-if="!rbd.length" class="empty">관리형 RBD 이미지가 없습니다.</div><div v-else class="table-scroll"><table><thead><tr><th>이름</th><th>크기</th><th>URI</th><th>작업</th></tr></thead><tbody><tr v-for="item in rbd" :key="item.name"><td><strong>{{ item.name }}</strong></td><td>{{ gib(item.size_bytes) }}</td><td class="mono">{{ item.uri }}</td><td><div class="actions"><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'rbd',bootRbd:item.uri})">부트로 사용</RouterLink><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'rbd',dataRbd:item.uri})">데이터로 사용</RouterLink><button v-if="canEdit" class="button small" :disabled="busy" @click="beginResize('rbd',item)">확장</button><button v-if="canEdit" class="danger small" :disabled="busy" @click="remove('rbd',item)">삭제</button></div></td></tr></tbody></table></div>
    </section>

    <section class="panel"><div class="panel-head"><div><div class="eyebrow">CEPH FILESYSTEM</div><h2>CephFS 공유 폴더</h2></div><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'cephfs'})">CephFS VM 생성</RouterLink></div>
      <p class="storage-description"><code>remu-share</code> 파일시스템에 VM용 하위 폴더를 만듭니다. VM 내부의 VirtIO-fs 태그는 <code>remu-share</code>입니다.</p>
      <form v-if="canEdit" class="storage-create" @submit.prevent="create('cephfs')"><label>공유 폴더 이름<input v-model.trim="shareName" required pattern="[A-Za-z0-9_-]{1,48}" placeholder="team-01"></label><button class="primary" :disabled="busy">폴더 생성</button></form>
      <div v-if="!shares.length" class="empty">관리형 공유 폴더가 없습니다.</div><div v-else class="table-scroll"><table><thead><tr><th>이름</th><th>VM 할당 값</th><th>작업</th></tr></thead><tbody><tr v-for="item in shares" :key="item.name"><td><strong>{{ item.name }}</strong></td><td class="mono">{{ item.export }}</td><td><div class="actions"><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'cephfs',share:item.export})">VM에 연결</RouterLink><button v-if="canEdit" class="danger small" :disabled="busy" @click="remove('cephfs',item)">삭제</button></div></td></tr></tbody></table></div>
    </section>
  </template>
  <div v-if="resizing" class="modal-backdrop" @click.self="resizing=null"><form class="modal storage-resize-modal" @submit.prevent="resize"><div class="panel-head"><h2>{{ resizing.item.name }} 확장</h2><button type="button" class="icon-button" @click="resizing=null">×</button></div><p class="muted">디스크 크기는 늘릴 수만 있으며 사용 중에는 변경할 수 없습니다.</p><label>새 크기 (GiB)<input v-model.number="newSize" type="number" :min="Math.ceil(resizing.item.size_bytes/1073741824)" max="128" required></label><div class="actions end"><button type="button" class="button" @click="resizing=null">취소</button><button class="primary" :disabled="busy">확장</button></div></form></div>
</template>
