<script setup>
import { computed, onMounted, ref, watch } from 'vue'
import { auth, remu } from '../api'
import { isoUpload, isoUploadBusy, uploadIso } from '../isoUpload'
import { qcow2Import, qcow2ImportBusy, startQCOW2Import } from '../qcow2Import'

const nodes = ref([]), status = ref(null), node = ref(qcow2Import.value?.node ?? '')
const raw = ref([]), rbd = ref([]), shares = ref([]), iso = ref([])
const error = ref(''), notice = ref(''), busy = ref(false), loading = ref(true)
const listErrors = ref({})
const tab = ref('raw')
const storageTabs = [['raw', 'RAW'], ['rbd', 'RBD'], ['cephfs', 'CephFS'], ['iso', 'ISO']]
const rawName = ref(''), rawSize = ref(8), rbdName = ref(''), rbdSize = ref(8), shareName = ref('')
const resizing = ref(null), newSize = ref(8)
const isoFile = ref(null), isoName = ref(''), isoFileInput = ref(null)
const qcow2File = ref(null), qcow2Name = ref(''), qcow2Input = ref(null)
const qcow2Supported = ref(null), qcow2CheckError = ref('')
const canEdit = computed(() => auth.user?.role !== 'viewer')
const bytesPerGiB = 2 ** 30
const maxSizeGiB = 128
const gib = bytes => bytes == null ? '—' : (bytes / bytesPerGiB).toFixed(1) + ' GiB'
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
    listErrors.value.rbd = results[0].status === 'rejected' ? results[0].reason.message : ''
    listErrors.value.cephfs = results[1].status === 'rejected' ? results[1].reason.message : ''
  } catch (e) { error.value = e.message }
  finally { loading.value = false }
}
async function loadRaw() {
  const selected = node.value
  listErrors.value.raw = ''
  if (!selected) { raw.value = []; return }
  try {
    const images = await remu(`storage/raw/${encodeURIComponent(selected)}`)
    if (node.value === selected) raw.value = images
  } catch (e) {
    if (node.value === selected) { raw.value = []; listErrors.value.raw = e.message }
  }
}
async function loadIso() {
  listErrors.value.iso = ''
  try { iso.value = await remu('storage/iso') }
  catch (e) { iso.value = []; listErrors.value.iso = e.message }
}
async function loadQCOW2Support() {
  const selected = node.value
  qcow2Supported.value = null
  qcow2CheckError.value = ''
  if (!selected || !canEdit.value) return
  try {
    const status = await remu(`storage/raw/${encodeURIComponent(selected)}/qcow2/capabilities`)
    if (node.value === selected) qcow2Supported.value = status.supported === true
  } catch (e) {
    if (node.value === selected) qcow2CheckError.value = e.message
  }
}
watch(node, () => { raw.value = []; loadRaw(); loadQCOW2Support() }, { immediate: true })
watch(() => isoUpload.value?.phase, phase => { if (phase === 'complete') loadIso() })
watch(() => qcow2Import.value?.phase, phase => {
  if (phase === 'complete' && qcow2Import.value.node === node.value) loadRaw()
})
onMounted(async () => { await load(); await loadIso() })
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
function minimumResizeSize(item) {
  const current = item.size_bytes / bytesPerGiB
  return item.overlay_base ? Math.floor(current) + 1 : Math.ceil(current)
}
function beginResize(kind, item) {
  resizing.value = { kind, item }
  newSize.value = minimumResizeSize(item)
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
function selectQCOW2(event) {
  qcow2File.value = event.target.files?.[0] || null
  qcow2Name.value = qcow2File.value?.name.replace(/\.(qcow2|img)$/i, '').replace(/[^A-Za-z0-9_-]/g, '_').slice(0, 48) || ''
}
async function importQCOW2() {
  const file = qcow2File.value, name = qcow2Name.value
  if (!file || !node.value || busy.value || qcow2ImportBusy.value || !qcow2Supported.value) return
  error.value = ''; notice.value = ''
  if (raw.value.some(image => image.name === name)) {
    error.value = `${name} RAW 이미지가 이미 있습니다.`
    return
  }
  try {
    if (await startQCOW2Import(file, name, node.value)) {
      qcow2File.value = null
      qcow2Name.value = ''
      if (qcow2Input.value) qcow2Input.value.value = ''
    }
  } catch (e) { error.value = e.message }
}
function selectIso(event) {
  isoFile.value = event.target.files?.[0] || null
  isoName.value = isoFile.value?.name.replace(/\.iso$/i, '').replace(/[^A-Za-z0-9_-]/g, '_').slice(0, 48) || ''
}
async function submitIso() {
  error.value = ''; notice.value = ''
  try {
    if (await uploadIso(isoFile.value, isoName.value)) {
      isoFile.value = null
      if (isoFileInput.value) isoFileInput.value.value = ''
    }
  } catch (e) { error.value = e.message }
}
function removeIso(item) {
  if (!window.confirm(`${item.name} ISO를 삭제할까요?`)) return
  change(() => remu(`storage/iso/${encodeURIComponent(item.name)}`, { method: 'DELETE' }), `${item.name} 삭제 완료`)
}
</script>

<template>
  <div class="page-head"><div><div class="eyebrow">STORAGE</div><h1>디스크 및 공유 스토리지</h1><p>RAW, RBD, CephFS, ISO 자원을 만들고 VM에 할당합니다.</p></div><button class="button" :disabled="busy" @click="load();loadRaw();loadIso();loadQCOW2Support()">↻ 새로고침</button></div>
  <p v-if="error" class="error-banner">{{ error }}</p><p v-if="notice" class="success-banner">{{ notice }}</p>
  <div v-if="loading" class="empty">불러오는 중…</div>
  <template v-else>
    <div class="metrics storage-metrics">
      <div class="metric"><span>호스트 가용량</span><strong>{{ gib(status?.available?.disk_bytes) }}</strong><small>준비된 노드의 배치 가능 용량</small></div>
      <div class="metric"><span>Ceph 가용량</span><strong>{{ gib(status?.ceph?.available_bytes) }}</strong><small>RBD와 CephFS가 공유하는 공간</small></div>
      <div class="metric"><span>관리형 이미지</span><strong>{{ raw.length + rbd.length }}</strong><small>선택한 노드의 RAW와 클러스터 RBD</small></div>
    </div>

    <div class="tabs" role="group" aria-label="스토리지 종류">
      <button v-for="[kind, label] in storageTabs" :key="kind" type="button"
        :class="{ active: tab === kind }" :aria-pressed="tab === kind" @click="tab = kind">{{ label }}</button>
    </div>
    <p v-if="listErrors[tab]" class="error-banner" role="alert">{{ listErrors[tab] }}</p>

    <section v-show="tab === 'raw'" class="panel"><div class="panel-head"><div><div class="eyebrow">HOST STORAGE</div><h2>RAW 호스트 디스크</h2></div><label class="storage-node">노드<select v-model="node" :disabled="busy"><option v-for="n in nodes" :key="n.name" :value="n.name">{{ n.name }} · {{ n.state }}</option></select></label></div>
      <p class="storage-description">선택한 노드의 관리 디렉터리에 희소 RAW 이미지를 만듭니다. VM은 해당 노드에 배치됩니다.</p>
      <form v-if="canEdit" class="storage-create" @submit.prevent="create('raw')"><label>이름<input v-model.trim="rawName" required pattern="[A-Za-z0-9_-]{1,48}" placeholder="root-01"></label><label>크기 (GiB)<input v-model.number="rawSize" type="number" min="1" max="128" required></label><button class="primary" :disabled="busy || !node">RAW 생성</button></form>
      <form v-if="canEdit && qcow2Supported" class="storage-create" :aria-busy="qcow2ImportBusy" @submit.prevent="importQCOW2">
        <label>QCOW2 파일<input ref="qcow2Input" type="file" accept=".qcow2,.img" required :disabled="busy || qcow2ImportBusy" @change="selectQCOW2"></label>
        <label>새 RAW 이름<input v-model.trim="qcow2Name" required pattern="[A-Za-z0-9_\-]{1,48}" :disabled="busy || qcow2ImportBusy"></label>
        <button class="primary" :disabled="busy || qcow2ImportBusy || !node || !qcow2File">QCOW2 가져오기</button>
      </form>
      <p v-else-if="canEdit && node" class="storage-description" role="status">
        <template v-if="qcow2CheckError">QCOW2 지원 여부를 확인할 수 없습니다. {{ qcow2CheckError }}</template>
        <template v-else-if="qcow2Supported === false">{{ node }}에서는 QCOW2를 사용할 수 없습니다. 다른 노드를 선택하세요.</template>
        <template v-else>QCOW2 지원 여부를 확인하는 중…</template>
      </p>
      <div v-if="!raw.length" class="empty">관리형 RAW 이미지가 없습니다.</div>
      <div v-else class="table-scroll">
        <table>
          <thead><tr><th>이름</th><th>크기</th><th>실제 사용량</th><th>경로</th><th>작업</th></tr></thead>
          <tbody>
            <tr v-for="item in raw" :key="item.name">
              <td><strong>{{ item.name }}</strong><small v-if="item.overlay_base">오버레이 · {{ item.snapshot_base ? '스냅샷 ' : '' }}{{ item.overlay_base }}</small></td><td>{{ gib(item.size_bytes) }}</td>
              <td>{{ gib(item.allocated_bytes) }}</td><td class="mono storage-path">{{ item.path }}</td>
              <td><div v-if="canEdit" class="actions">
                <RouterLink class="button small" :to="vmLink({storage:'raw',rawPath:item.path,rawNode:node,rawOverlay:item.overlay_base?'1':undefined})">VM 부트로 사용</RouterLink>
                <a v-if="qcow2Supported" class="button small" :href="`/api/remu/${path('raw', item.name)}/qcow2`"
                  target="_blank" rel="noopener" title="VM에서 사용 중이지 않은 RAW 디스크를 다운로드합니다.">QCOW2 내보내기</a>
                <button class="button small" :disabled="busy || Boolean(item.overlay_base && minimumResizeSize(item) > maxSizeGiB)" @click="beginResize('raw',item)">확장</button>
                <button class="danger small" :disabled="busy" @click="remove('raw',item)">삭제</button>
              </div></td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>

    <section v-show="tab === 'iso'" class="panel"><div class="panel-head"><div><div class="eyebrow">INSTALL MEDIA</div><h2>공유 ISO 이미지</h2></div></div>
      <p class="storage-description">CephFS에 ISO 파일을 한 번 올리면 모든 노드의 VM에서 사용할 수 있습니다. VM 생성 시 부팅 미디어로 지정하거나 실행 중인 VM에 연결할 수 있습니다.</p>
      <form v-if="canEdit" class="storage-create" @submit.prevent="submitIso"><label>ISO 파일<input ref="isoFileInput" type="file" accept=".iso,application/x-iso9660-image" required :disabled="isoUploadBusy" @change="selectIso"></label><label>관리 이름<input v-model.trim="isoName" required pattern="[A-Za-z0-9_-]{1,48}" placeholder="installer-01" :disabled="isoUploadBusy"></label><button class="primary" :disabled="busy || isoUploadBusy || !isoFile">ISO 업로드</button></form>
      <div v-if="!iso.length" class="empty">등록된 ISO가 없습니다.</div><div v-else class="table-scroll"><table><thead><tr><th>이름</th><th>크기</th><th>경로</th><th>작업</th></tr></thead><tbody><tr v-for="item in iso" :key="item.name"><td><strong>{{ item.name }}</strong></td><td>{{ gib(item.size_bytes) }}</td><td class="mono storage-path">{{ item.path }}</td><td><div class="actions"><RouterLink v-if="canEdit" class="button small" :to="vmLink({isoPath:item.path})">VM 부팅에 사용</RouterLink><button v-if="canEdit" class="danger small" :disabled="busy" @click="removeIso(item)">삭제</button></div></td></tr></tbody></table></div>
    </section>

    <section v-show="tab === 'rbd'" class="panel"><div class="panel-head"><div><div class="eyebrow">CEPH BLOCK</div><h2>RBD 이미지</h2></div><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'rbd'})">RBD VM 생성</RouterLink></div>
      <p class="storage-description"><code>remu-vm</code> 풀의 이미지를 생성하고 VM 부트 또는 데이터 디스크로 할당합니다.</p>
      <form v-if="canEdit" class="storage-create" @submit.prevent="create('rbd')"><label>이름<input v-model.trim="rbdName" required pattern="[A-Za-z0-9._-]{1,128}" placeholder="root-01"></label><label>크기 (GiB)<input v-model.number="rbdSize" type="number" min="1" max="128" required></label><button class="primary" :disabled="busy">RBD 생성</button></form>
      <div v-if="!rbd.length" class="empty">관리형 RBD 이미지가 없습니다.</div><div v-else class="table-scroll"><table><thead><tr><th>이름</th><th>크기</th><th>URI</th><th>작업</th></tr></thead><tbody><tr v-for="item in rbd" :key="item.name"><td><strong>{{ item.name }}</strong></td><td>{{ gib(item.size_bytes) }}</td><td class="mono">{{ item.uri }}</td><td><div class="actions"><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'rbd',bootRbd:item.uri})">부트로 사용</RouterLink><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'rbd',dataRbd:item.uri})">데이터로 사용</RouterLink><button v-if="canEdit" class="button small" :disabled="busy" @click="beginResize('rbd',item)">확장</button><button v-if="canEdit" class="danger small" :disabled="busy" @click="remove('rbd',item)">삭제</button></div></td></tr></tbody></table></div>
    </section>

    <section v-show="tab === 'cephfs'" class="panel"><div class="panel-head"><div><div class="eyebrow">CEPH FILESYSTEM</div><h2>CephFS 공유 폴더</h2></div><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'cephfs'})">CephFS VM 생성</RouterLink></div>
      <p class="storage-description"><code>remu-share</code> 파일시스템에 VM용 하위 폴더를 만듭니다. VM 내부의 VirtIO-fs 태그는 <code>remu-share</code>입니다.</p>
      <form v-if="canEdit" class="storage-create" @submit.prevent="create('cephfs')"><label>공유 폴더 이름<input v-model.trim="shareName" required pattern="[A-Za-z0-9_-]{1,48}" placeholder="team-01"></label><button class="primary" :disabled="busy">폴더 생성</button></form>
      <div v-if="!shares.length" class="empty">관리형 공유 폴더가 없습니다.</div><div v-else class="table-scroll"><table><thead><tr><th>이름</th><th>VM 할당 값</th><th>작업</th></tr></thead><tbody><tr v-for="item in shares" :key="item.name"><td><strong>{{ item.name }}</strong></td><td class="mono">{{ item.export }}</td><td><div class="actions"><RouterLink v-if="canEdit" class="button small" :to="vmLink({storage:'cephfs',share:item.export})">VM에 연결</RouterLink><button v-if="canEdit" class="danger small" :disabled="busy" @click="remove('cephfs',item)">삭제</button></div></td></tr></tbody></table></div>
    </section>
  </template>
  <div v-if="resizing" class="modal-backdrop" @click.self="resizing=null">
    <form class="modal storage-resize-modal" @submit.prevent="resize">
      <div class="panel-head"><h2>{{ resizing.item.name }} 확장</h2><button type="button" class="icon-button" @click="resizing=null">×</button></div>
      <p v-if="resizing.item.overlay_base" class="muted">이 오버레이를 연결한 VM을 중지한 뒤 확장하세요. 기존 데이터와 {{ resizing.item.snapshot_base ? '원본 스냅샷' : '원본 RAW' }}는 유지됩니다.</p>
      <p v-else class="muted">디스크 크기는 늘릴 수만 있으며 사용 중에는 변경할 수 없습니다.</p>
      <label>새 크기 (GiB)<input v-model.number="newSize" type="number" :min="minimumResizeSize(resizing.item)" :max="maxSizeGiB" required></label>
      <div class="actions end"><button type="button" class="button" @click="resizing=null">취소</button><button class="primary" :disabled="busy">확장</button></div>
    </form>
  </div>
</template>
