<script setup>
import EditorDialog from './EditorDialog.vue'
import { computed, ref, watch, onMounted, toRaw } from 'vue'
import { auth, groupAccess, remu } from '../api'
import GpuFields from './GpuFields.vue'
import { bootFiles, rawFormat } from '../rawFiles'

const props = defineProps({ id: String, node: String, stopped: Boolean, unreachable: Boolean, busy: Boolean, section: String })
const emit = defineEmits(['busy', 'saved'])
const path = computed(() => `vms/${encodeURIComponent(props.id)}/settings`)
const response = ref(null)
const form = ref(null)
const title = computed(() => props.section === 'network' ? 'LAN 설정' : '하드웨어 설정')
const error = ref('')
const loading = ref(false)
const shares = ref([])
const networks = ref([])
const nodeGpus = ref([])
const bootChoices = ref([])
const nodeDxg = ref(false)
const nodeCuda = ref(false)
const arm64 = ref(false)
const diskUris = ref('')
const shareGroupUsers = ref('')
const resolution = ref('')
const canEdit = computed(() => groupAccess.enabled || auth.user.role !== 'viewer')
const readOnly = computed(() => !props.stopped || !response.value?.editable || props.unreachable || !canEdit.value)
const resolutions = [['1024x768',16],['1280x720',16],['1600x900',16],['1920x1080',16],['1920x1200',16],['2560x1440',32],['2560x1600',32],['3840x2160',64]]
const availableResolutions = computed(() => resolutions.filter(([, minimum]) => minimum <= form.value?.hardware.vram_mib))
let requestNumber = 0

function show(result) {
  response.value = result
  form.value = null
}
function open() {
  error.value = ''
  const result = response.value
  form.value = structuredClone(toRaw(result.settings))
  diskUris.value = result.settings.data_disks.join('\n')
  shareGroupUsers.value = (result.settings.share.shared_group_users ?? []).join('\n')
  resolution.value = `${result.settings.hardware.max_width}x${result.settings.hardware.max_height}`
}

async function load() {
  const number = ++requestNumber
  form.value = null
  loading.value = true
  error.value = ''
  try {
    const result = await remu(path.value)
    if (number === requestNumber) show(result)
  } catch (e) {
    if (number === requestNumber) error.value = e.message
  } finally {
    if (number === requestNumber) loading.value = false
  }
}

function changeShare() {
  if (!form.value.share.shared_folder) {
    form.value.share.shared_mount_path = ''
    shareGroupUsers.value = ''
  }
  else if (!form.value.share.shared_mount_path) form.value.share.shared_mount_path = '/mnt/remu-share'
}

async function save() {
  if (readOnly.value || props.busy) return
  const [max_width, max_height] = resolution.value.split('x').map(Number)
  const body = {
    ...form.value,
    hardware: { ...form.value.hardware, max_width, max_height },
    data_disks: diskUris.value.split('\n').map(uri => uri.trim()).filter(Boolean),
  }
  const share = form.value.share
  const users = share.shared_folder && share.shared_mount_path
    ? [...new Set(shareGroupUsers.value.split(/[,\s]+/).filter(Boolean))]
    : []
  if (users.length || share.shared_group_users !== undefined) {
    body.share = { ...share, shared_group_users: users }
  }
  error.value = ''
  emit('busy', true)
  try {
    show(await remu(path.value, {method: 'PUT', body}))
    emit('saved')
  } catch (e) {
    error.value = e.message
  } finally {
    emit('busy', false)
  }
}

watch(() => [props.id, props.stopped], load, { immediate: true })
watch(() => [props.node, props.stopped, groupAccess.selected], async ([node, stopped], _, onCleanup) => {
  bootChoices.value = []
  if (!node || !stopped) return
  const controller = new AbortController()
  onCleanup(() => controller.abort())
  try {
    const images = await remu('storage/raw/' + encodeURIComponent(node), { signal: controller.signal })
    if (!controller.signal.aborted) bootChoices.value = images.filter(item => !groupAccess.enabled || item.permissions?.use_resource)
  } catch {
    // Preserve the current settings if the node is offline.
  }
}, { immediate: true })
watch(() => [props.node, props.stopped], async ([node], _, onCleanup) => {
  nodeGpus.value = []
  nodeDxg.value = false
  nodeCuda.value = false
  arm64.value = false
  if (!node) return
  const controller = new AbortController()
  onCleanup(() => controller.abort())
  try {
    const result = await remu(`nodes/${encodeURIComponent(node)}`, {signal: controller.signal})
    if (!controller.signal.aborted) {
      nodeGpus.value = result.gpu_devices ?? []
      nodeDxg.value = result.dxg_proxy_available === true
      nodeCuda.value = result.gpu_proxy?.backend === 'cuda' || result.architecture === 'aarch64'
      arm64.value = result.architecture === 'aarch64'
    }
  } catch { /* Node inventory may be unavailable. Existing assignments remain editable. */ }
}, {immediate: true})
watch(() => form.value?.hardware.gpu_devices, devices => {
  if (devices?.length) form.value.hardware.free_page_reporting = false
})
watch(() => form.value?.hardware.dxg_proxy, enabled => {
  if (enabled) form.value.hardware.free_page_reporting = false
  else if (enabled === false && form.value) {
    form.value.hardware.dxg_vram_max_mib = 0
    form.value.hardware.dxg_vram_fixed_mib = 0
  }
})
watch(() => form.value?.hardware.vram_mib, () => {
  if (!availableResolutions.value.some(([value]) => value === resolution.value)) resolution.value = '1920x1080'
})
onMounted(async () => {
  const [exports, lans] = await Promise.allSettled([remu('storage/cephfs'), remu('networks')])
  if (exports.status === 'fulfilled') shares.value = exports.value
  if (lans.status === 'fulfilled') networks.value = lans.value
})
</script>

<template>
  <section v-if="loading && !response?.settings" class="panel padded">설정을 불러오는 중…</section>
  <section v-else-if="!response?.settings" class="panel padded">
    <p v-if="error" class="error-banner" role="alert">{{error}}</p>
    <p v-else class="muted">이 VM의 개별 부팅 설정을 사용할 수 없습니다.</p>
    <button v-if="error" class="button" @click="load">다시 불러오기</button>
  </section>
  <section v-else class="panel padded vm-settings-form">
    <div class="panel-head">
      <h2>{{ title }}</h2>
      <button class="button" :disabled="busy || loading" @click="open">{{ readOnly ? '설정 보기' : '설정 수정' }}</button>
    </div>
    <div class="kv" v-if="section === 'network'">
      <div class="kv-row"><span>LAN</span><strong>{{ response.settings.lan || '네트워크 없음' }}</strong></div>
      <div class="kv-row"><span>NIC</span><strong>{{ response.settings.hardware.nic }}</strong></div>
    </div>
    <div class="kv" v-else>
      <div class="kv-row"><span>VM 이름</span><strong>{{ response.settings.name }}</strong></div>
      <div class="kv-row"><span>vCPU</span><strong>{{ response.settings.hardware.cpus }}</strong></div>
      <div class="kv-row"><span>메모리</span><strong>{{ response.settings.hardware.memory_mib }} MiB</strong></div>
      <div class="kv-row"><span>펌웨어</span><strong>{{ response.settings.boot.firmware }}</strong></div>
      <div class="kv-row"><span>공유 폴더</span><strong>{{ response.settings.share.shared_folder || '—' }}</strong></div>
    </div>
    <p v-if="error && !form" class="error-banner" role="alert">{{ error }}</p>
    <p v-if="!stopped" class="muted">VM을 중지하면 설정을 변경할 수 있습니다.</p>
    <p v-else-if="!response.editable" class="muted">이 VM의 설정은 개별 변경할 수 없습니다.</p>
  </section>
  <EditorDialog v-if="form" :title="title" :class="{ 'wide-editor': section !== 'network' }"
    :busy="busy" :error="error" :read-only="readOnly" @close="form = null; error = ''" @submit="save">
    <div :class="{ 'grid-two': section !== 'network' }">
      <section v-if="section!=='network'" class="panel padded">
        <h2>일반 및 자원</h2>
        <fieldset>
          <div class="field-grid">
            <label class="wide">VM 이름<input v-model.trim="form.name" maxlength="128"></label>
            <label>vCPU<input v-model.number="form.hardware.cpus" type="number" min="1" max="16" required></label>
            <label>메모리 (MiB)<input v-model.number="form.hardware.memory_mib" type="number" min="256" max="65536" required></label>
          </div>
          <div class="checks">
            <label><input v-model="form.hardware.memory_stats" type="checkbox" :disabled="arm64 && !form.hardware.guest_agent"> 게스트 메모리 사용량 계측</label>
            <label><input v-model="form.hardware.free_page_reporting" type="checkbox" :disabled="form.hardware.gpu_devices?.length || form.hardware.dxg_proxy"> 빈 페이지 회수</label>
            <label v-if="form.hardware.serial_log!==undefined"><input v-model="form.hardware.serial_log" type="checkbox"> 추가 시리얼 로그 포트 (ttyS1)</label>
          </div>
        </fieldset>
      </section>
      <section v-if="section!=='network'" class="panel padded">
        <h2>그래픽 및 GPU</h2>
        <fieldset>
          <label class="inline-check"><input v-model="form.hardware.graphics" type="checkbox"> 그래픽 화면·키보드·마우스</label>
          <GpuFields v-if="form.hardware.gpu_devices!==undefined" v-model="form.hardware.gpu_devices"
            v-model:dxg-proxy="form.hardware.dxg_proxy" v-model:dxg-vram-max-mib="form.hardware.dxg_vram_max_mib"
            v-model:dxg-vram-fixed-mib="form.hardware.dxg_vram_fixed_mib" :dxg-available="nodeDxg" :cuda-proxy="nodeCuda" :devices="nodeGpus" :node="node" />
          <div class="field-grid">
            <label v-if="form.hardware.graphics">VRAM (MiB)
              <select v-model.number="form.hardware.vram_mib"><option :value="16">16</option><option :value="32">32</option><option :value="64">64</option></select>
            </label>
            <label v-if="form.hardware.graphics">최대 해상도
              <select v-model="resolution"><option v-for="[size] in availableResolutions" :key="size" :value="size">{{size.replace('x',' × ')}}</option></select>
            </label>
          </div>
        </fieldset>
      </section>
      <section v-if="section!=='hardware'" class="panel padded">
        <h2>LAN 설정</h2>
        <fieldset>
          <div class="field-grid">
            <label v-if="response.lan_editable">LAN
              <select v-model="form.lan">
                <option value="">네트워크 없음</option>
                <option v-if="form.lan && !networks.some(net => net.name === form.lan)" :value="form.lan">{{form.lan}}</option>
                <option v-for="net in networks" :key="net.name" :value="net.name">{{net.name}} ({{net.cidr}})</option>
              </select>
            </label>
            <label>NIC<select v-model="form.hardware.nic"><option value="virtio-net">VirtIO 네트워크</option><option value="rtl8139">RTL8139</option></select></label>
          </div>
        </fieldset>
      </section>
      <section v-if="section!=='network'" class="panel padded">
        <h2>부팅 옵션</h2>
        <fieldset>
          <div class="field-grid">
            <label>펌웨어<select v-model="form.boot.firmware"><option value="uefi">UEFI</option><option value="bios">BIOS</option></select></label>
            <label>부팅 순서<select v-model="form.boot.order"><option value="disk">디스크</option><option value="cdrom">CD-ROM</option></select></label>
            <label>디스크 컨트롤러<select v-model="form.boot.disk_controller" :disabled="response.rbd_data_disks"><option value="virtio-blk">VirtIO 블록</option><option value="ide">IDE</option></select></label>
            <label>Seed 이미지 경로<input v-model.trim="form.boot.seed" placeholder="/srv/remu/seed.iso"></label>
          </div>
          <details>
            <summary>커널 및 펌웨어 고급 설정</summary>
            <div class="field-grid">
              <label>사용자 정의 BIOS<input v-model.trim="form.boot.bios"></label>
              <label>직접 부팅 커널<input v-model.trim="form.boot.kernel" list="vm-kernels"></label>
              <label>initrd<input v-model.trim="form.boot.initrd" list="vm-initrds"></label>
              <datalist id="vm-kernels"><option v-for="item in bootFiles(bootChoices,'kernel')" :key="item.name" :value="item.path">{{item.display_name}} · {{rawFormat(item)}}</option></datalist>
              <datalist id="vm-initrds"><option v-for="item in bootFiles(bootChoices,'initrd')" :key="item.name" :value="item.path">{{item.display_name}} · {{rawFormat(item)}}</option></datalist>
              <label class="wide">커널 인수<input v-model="form.boot.append"></label>
            </div>
            <label class="inline-check"><input v-model="form.boot.debug_firmware" type="checkbox"> 펌웨어 디버그</label>
          </details>
        </fieldset>
      </section>
      <section v-if="section!=='network'" class="panel padded">
        <h2>CephFS 공유</h2>
        <fieldset>
          <div class="field-grid">
            <label>공유 폴더
              <select v-model="form.share.shared_folder" @change="changeShare">
                <option value="">연결 안 함</option>
                <option value="remu-share">기존 공용 루트 (remu-share)</option>
                <option v-if="form.share.shared_folder && form.share.shared_folder !== 'remu-share' && !shares.some(item => item.export === form.share.shared_folder)" :value="form.share.shared_folder">{{form.share.shared_folder}}</option>
                <option v-for="item in shares" :key="item.export" :value="item.export">{{item.name}}</option>
              </select>
            </label>
            <label v-if="form.share.shared_folder">게스트 마운트 경로
              <input v-model.trim="form.share.shared_mount_path" maxlength="1024" placeholder="/mnt/remu-share">
              <small>부팅 시 자동으로 마운트합니다. 일반 Linux에서는 cloud-init이 필요합니다. 수동으로 마운트하려면 비워 두세요.</small>
            </label>
            <label v-if="form.share.shared_folder && form.share.shared_mount_path" class="wide">공유 그룹에 추가할 게스트 사용자
              <textarea v-model="shareGroupUsers" rows="2" placeholder="nginx, deploy"></textarea>
              <small>쉼표나 줄바꿈으로 구분하세요. 게스트에 없는 계정은 건너뜁니다.</small>
            </label>
          </div>
          <label class="inline-check"><input v-model="form.share.file_transfer" type="checkbox"> 로컬 파일 전송 장치</label>
          <label class="inline-check"><input v-model="form.hardware.guest_agent" type="checkbox" @change="arm64 && (form.hardware.memory_stats = form.hardware.guest_agent)"> Guest Agent 및 프로세스 조회{{ arm64 ? '' : ' · 디스크 핫플러그' }}</label>
          <p class="muted">다음 시작부터 파일 관리 탭에서 VM 실행 중 연결·분리할 수 있습니다. 이 장치 사용 시 VM 스냅샷이 제한됩니다.</p>
          <label v-if="response.rbd_data_disks">RBD 데이터 디스크 URI (줄마다 하나)
            <textarea v-model="diskUris" rows="2" placeholder="rbd:remu-vm/data-1"></textarea>
          </label>
        </fieldset>
      </section>
    </div>
    <p v-if="!readOnly" class="muted">저장한 설정은 다음 시작에 적용됩니다.</p>
  </EditorDialog>
</template>

<style scoped>
.vm-settings-form { grid-column: 1 / -1; }
.wide { grid-column: 1 / -1; }
fieldset { border: 0; margin: 0; min-width: 0; padding: 0; }
details { margin-top: 12px; }
details summary { cursor: pointer; margin-bottom: 8px; }
</style>
