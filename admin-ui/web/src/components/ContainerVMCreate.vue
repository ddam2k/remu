<script setup>
import { architectureLabel, dockerArchitectures, nodeArchitecture } from '../architecture'
import { computed, ref, watch } from 'vue'
import { groupAccess, ownershipHeaders, remu, request } from '../api'
import { submitContainerJob } from '../containerJobs'
import { cudaDevices } from '../gpu'
import AutostartFields from './AutostartFields.vue'
import ContainerEnvironment from './ContainerEnvironment.vue'
import QuotaSummary from './QuotaSummary.vue'
import GpuFields from './GpuFields.vue'

const emit = defineEmits(['submitted'])
const dialog = ref(null), group = ref(''), visibility = ref('private')
const nodes = ref([]), networks = ref([]), shares = ref([]), quota = ref(null)
const node = ref(''), name = ref(''), image = ref(''), size = ref(8)
const architecture = ref('amd64')
const versions = ref([]), versionId = ref('')
const availableVersions = computed(() => versions.value.filter(item => item.resolved_image.architecture === architecture.value))
const selectedVersion = computed(() => availableVersions.value.find(item => item.image_version_id === versionId.value))
const arm64 = computed(() => architecture.value === 'arm64')
const targets = computed(() => nodes.value.filter(item => nodeArchitecture(item) === dockerArchitectures[architecture.value]))
const cpus = ref(2), memory = ref(1024), lan = ref(''), fileTransfer = ref(true)
const gpuDevices = ref([])
const dxgProxy = ref(false), dxgVramMaxMib = ref(0), dxgVramFixedMib = ref(0)
const selectedNode = computed(() => targets.value.find(item => item.name === node.value))
const nodeGpus = computed(() => selectedNode.value?.gpu_devices?.filter(device => device.available) ?? [])
const nodeDxg = computed(() => selectedNode.value?.dxg_proxy_available === true)
const nodeCuda = computed(() => selectedNode.value?.gpu_proxy?.backend === 'cuda')
watch(targets, list => {
  if (!list.some(item => item.name === node.value)) node.value = list[0]?.name || ''
})
watch(architecture, () => {
  fileTransfer.value = !arm64.value
  volume.value = 'none'
  if (arm64.value) cpus.value = Math.min(cpus.value, 8)
})
watch([node, architecture], () => { gpuDevices.value = []; dxgProxy.value = false })
watch(dxgProxy, enabled => {
  if (!enabled) { dxgVramMaxMib.value = 0; dxgVramFixedMib.value = 0 }
})
const defaultStartup = () => ({ enabled: true, restart_on_failure: false, container: true, entrypoint: [], command: [] })
const envRows = ref([]), startup = ref(defaultStartup())
const loadedImage = ref(''), overrideEnv = ref(false), overrideStartup = ref(false)
const resolvedImage = ref(null)
const ports = ref([]), volume = ref('none'), exportName = ref(''), mountPath = ref('/data'), volumeGiB = ref(1)
const error = ref(''), busy = ref(false), inspecting = ref(false), loading = ref(false)
const headers = () => ownershipHeaders(group.value, visibility.value)
const gib = 2 ** 30
const demand = computed(() => ({cpus:cpus.value, memory_mib:memory.value, vms:1,
  disk_bytes:(selectedVersion.value?.size_bytes ?? Number(size.value)*gib) + (volume.value==='new'?Number(volumeGiB.value)*gib:0)}))
const available = item => !groupAccess.enabled || item.group_use === true
let generation = 0
async function loadChoices() {
  const current = ++generation
  loading.value = true; error.value = ''
  nodes.value = []; networks.value = []; shares.value = []; quota.value = null
  versions.value = []; versionId.value = ''
  if (groupAccess.enabled && !group.value) { loading.value = false; return }
  try {
    const [n, l, s, q, images] = await Promise.all([
      remu('nodes', {headers: headers()}), remu('networks', {headers: headers()}),
      remu('storage/cephfs', {headers: headers()}).catch(() => []),
      group.value ? request('/groups/'+encodeURIComponent(group.value)+'/quota') : null,
      remu('container-images', {headers: headers()}).catch(() => [])
    ])
    if (current !== generation) return
    nodes.value = n.filter(item => item.state==='ready' && item.container_vms===true && !item.network_only && !item.vm_disabled && item.placement_allowed!==false)
    networks.value = l.filter(available); shares.value = s.filter(available); quota.value = q
    versions.value = images.filter(item => !groupAccess.enabled || item.group_id === group.value)
    if (!networks.value.some(item=>item.name===lan.value)) lan.value = networks.value.find(item=>item.name==='default')?.name || networks.value[0]?.name || ''
    if (!shares.value.some(item=>item.export===exportName.value)) exportName.value = shares.value[0]?.export || ''
  } catch(e) { if (current===generation) error.value=e.message }
  finally { if(current===generation) loading.value=false }
}
watch(group, () => { if (dialog.value?.open) loadChoices() })
function clearImageSettings() {
  loadedImage.value=''; resolvedImage.value=null
  overrideEnv.value=false; overrideStartup.value=false; envRows.value=[]; startup.value=defaultStartup()
}
watch([image,node,architecture,versionId], clearImageSettings)
watch(architecture, () => { versionId.value = '' })
async function open() {
  architecture.value='amd64'
  name.value=''; image.value=''; size.value=8; fileTransfer.value=true; cpus.value=2; memory.value=1024; group.value=groupAccess.selected || groupAccess.groups[0]?.id || ''; visibility.value='private'
  node.value=''; lan.value=''; ports.value=[]; volume.value='none'; mountPath.value='/data'; volumeGiB.value=1
  gpuDevices.value=[]
  dxgProxy.value=false; dxgVramMaxMib.value=0; dxgVramFixedMib.value=0
  clearImageSettings()
  dialog.value.showModal()
  await loadChoices()
}
function imageSettings(reference, selectedNode, selectedArch) {
  return remu('container-jobs/image/'+encodeURIComponent(selectedNode), {
    method: 'POST', headers: headers(), body: { image: reference, architecture: selectedArch },
  })
}
async function inspect() {
  const reference=image.value, selectedNode=node.value, selectedArch=architecture.value
  inspecting.value=true; error.value=''
  try {
    const config=await imageSettings(reference, selectedNode, selectedArch)
    if(image.value!==reference || node.value!==selectedNode || architecture.value!==selectedArch) return
    resolvedImage.value=config.resolved_image
    envRows.value=Object.entries(config.env).map(([name,value])=>({key:Symbol(),name,value}))
    startup.value={...config.autostart, restart_on_failure: startup.value.restart_on_failure}; loadedImage.value=reference
    overrideEnv.value=true; overrideStartup.value=!arm64.value
  } catch(e) { error.value=e.message }
  finally { inspecting.value=false }
}
function addPort() { ports.value.push({protocol:'tcp',external_port:8080,guest_port:80}) }
async function submit() {
  busy.value=true; error.value=''
  try {
    const vars=envRows.value
    if(overrideEnv.value && (vars.some(row=>!row.name||row.name.includes('=')) || new Set(vars.map(row=>row.name)).size!==vars.length)) throw new Error('환경변수 이름을 입력하고 중복을 제거하세요.')
    const env=Object.fromEntries(vars.map(row=>[row.name,row.value]))
    const reference=resolvedImage.value?.reference || image.value
    const body={kind:'vm',name:name.value,node:node.value,cpus:cpus.value,memory_mib:memory.value,file_transfer:fileTransfer.value,lan:lan.value,ports:ports.value}
    if (selectedVersion.value) body.image_version_id = selectedVersion.value.image_version_id
    else body.image = {image:reference,architecture:architecture.value,size_bytes:Number(size.value)*gib}
    if (gpuDevices.value.length) body.gpu_devices = gpuDevices.value
    if (dxgProxy.value) {
      if (!nodeDxg.value) throw new Error('선택한 노드에서 GPU 프록시를 사용할 수 없습니다.')
      body.dxg_proxy = true
      if (!nodeCuda.value) {
        if (dxgVramMaxMib.value && dxgVramFixedMib.value > dxgVramMaxMib.value) throw new Error('고정 GPU VRAM은 최대 GPU VRAM을 초과할 수 없습니다.')
        if (dxgVramMaxMib.value) body.dxg_vram_max_mib = dxgVramMaxMib.value
        if (dxgVramFixedMib.value) body.dxg_vram_fixed_mib = dxgVramFixedMib.value
      }
    }
    if(overrideEnv.value) {
      if(selectedVersion.value || (!arm64.value && loadedImage.value===image.value)) body.env=env
      else body.image.env=env
    }
    if(overrideStartup.value) body.autostart=startup.value
    else if (!selectedVersion.value && !arm64.value && startup.value.restart_on_failure) {
      const { autostart, resolved_image } = await imageSettings(reference, body.node, body.image.architecture)
      if (resolved_image) body.image.image=resolved_image.reference
      body.autostart = { ...autostart, restart_on_failure: true }
    }
    if(volume.value==='existing') body.volume={type:'existing',export:exportName.value,mount_path:mountPath.value}
    if(volume.value==='new') body.volume={type:'new',quota_bytes:Number(volumeGiB.value)*gib,mount_path:mountPath.value}
    await submitContainerJob(body,headers())
    dialog.value.close(); emit('submitted')
  } catch(e) {error.value=e.message}
  finally {busy.value=false}
}
defineExpose({open})
</script>

<template>
  <dialog ref="dialog" class="modal container-create" aria-labelledby="container-create-title" @cancel="(busy||inspecting)&&$event.preventDefault()">
    <form @submit.prevent="submit">
      <h2 id="container-create-title">컨테이너 이미지에서 VM 생성</h2>
      <p class="muted">이미지를 RAW 디스크로 가져와 VM을 생성합니다. 생성 작업은 백그라운드에서 진행됩니다.</p>
      <fieldset :disabled="busy||inspecting||loading">
        <div v-if="groupAccess.enabled" class="field-grid">
          <label>소유 그룹<select v-model="group" required><option value="">선택</option><option v-for="g in groupAccess.groups" :key="g.id" :value="g.id">{{g.name}}</option></select></label>
          <label>공개 범위<select v-model="visibility"><option value="private">개인 전용</option><option value="group">그룹 공유</option><option value="public">공개</option></select></label>
        </div>
        <div class="field-grid">
          <label>VM 이름<input v-model.trim="name" required maxlength="100" placeholder="my-nginx"></label>
          <label>이미지 아키텍처<select v-model="architecture">
            <option v-for="(_, arch) in dockerArchitectures" :key="arch" :value="arch">{{ arch }}</option>
          </select></label>
          <label>배치 노드<select v-model="node" required><option value="">선택</option><option v-for="n in targets" :key="n.name" :value="n.name">{{n.name}} · {{architectureLabel(nodeArchitecture(n))}}</option></select></label>
          <label v-if="availableVersions.length">이미지 버전
            <select v-model="versionId">
              <option value="">레지스트리에서 가져오기</option>
              <option v-for="v in availableVersions" :key="v.image_version_id" :value="v.image_version_id">
                {{v.resolved_image.requested}} · {{v.resolved_image.manifest_digest.slice(7,19)}} · {{v.node}}
              </option>
            </select>
          </label>
          <template v-if="!selectedVersion">
            <label>컨테이너 이미지<input v-model.trim="image" required maxlength="512" placeholder="nginx:alpine"></label>
            <label>RAW 디스크 (GiB)<input v-model.number="size" type="number" min="1" max="128" required></label>
          </template>
        </div>
        <p v-if="!loading && !targets.length" class="muted">{{architecture}} 컨테이너 VM을 실행할 수 있는 노드가 없습니다.</p>
        <button v-if="!selectedVersion" type="button" class="button" :disabled="!image||!node" @click="inspect">{{inspecting?'이미지 설정 불러오는 중…':arm64?'이미지의 환경변수 불러오기':'이미지의 환경변수 및 실행 명령 불러오기'}}</button>
        <p v-else class="mono" style="overflow-wrap:anywhere">{{selectedVersion.resolved_image.reference}}</p>
        <p v-if="loadedImage" class="muted">{{loadedImage}} 설정을 불러왔습니다.</p>
        <p v-if="resolvedImage" class="mono" style="overflow-wrap:anywhere">{{resolvedImage.reference}}</p>
        <section v-if="!selectedVersion || !arm64">
          <h3>환경변수</h3>
          <label class="inline-check"><input v-model="overrideEnv" type="checkbox"> 환경변수 설정</label>
          <ContainerEnvironment v-if="overrideEnv" v-model="envRows" />
        </section>
        <section>
          <h3>자동 실행</h3>
          <label v-if="!arm64" class="inline-check"><input v-model="overrideStartup" type="checkbox"> 이미지의 실행 명령 변경</label>
          <AutostartFields v-if="overrideStartup" v-model="startup" />
          <template v-else>
            <p class="muted">이미지의 ENTRYPOINT 및 CMD를 사용합니다.</p>
            <label v-if="!arm64 && !selectedVersion" class="inline-check">
              <input v-model="startup.restart_on_failure" type="checkbox"> 비정상 종료 시 5초 뒤 다시 실행
            </label>
            <p v-if="!startup.restart_on_failure" class="muted">프로그램이 종료되면 VM도 종료됩니다.</p>
          </template>
        </section>
        <section>
          <h3>컴퓨팅</h3>
          <div class="field-grid"><label>vCPU<input v-model.number="cpus" type="number" min="1" :max="arm64 ? 8 : 16" required></label><label>메모리 (MiB)<input v-model.number="memory" type="number" min="256" max="65536" required></label></div>
          <label v-if="!arm64" class="inline-check"><input v-model="fileTransfer" type="checkbox"> 로컬 파일 전송 장치 (스냅샷 제한)</label>
          <GpuFields v-if="!arm64" v-model="gpuDevices" v-model:dxg-proxy="dxgProxy" v-model:dxg-vram-max-mib="dxgVramMaxMib"
            v-model:dxg-vram-fixed-mib="dxgVramFixedMib" :dxg-available="nodeDxg" :cuda-proxy="nodeCuda"
            :cuda-devices="cudaDevices(selectedNode)" :devices="nodeGpus" :node="node" />
        </section>
        <section>
          <h3>네트워크 및 포트 포워딩</h3>
          <label>LAN<select v-model="lan" :required="ports.length>0"><option value="">네트워크 없음</option><option v-for="n in networks" :key="n.name" :value="n.name">{{n.display_name||n.name}} ({{n.cidr}})</option></select></label>
          <div v-for="(port,index) in ports" :key="index" class="port-row">
            <label>프로토콜<select v-model="port.protocol"><option value="tcp">TCP</option><option value="udp">UDP</option></select></label>
            <label>외부 포트<input v-model.number="port.external_port" type="number" min="1" max="65535" required></label>
            <label>VM 포트<input v-model.number="port.guest_port" type="number" min="1" max="65535" required></label>
            <button class="danger small" type="button" @click="ports.splice(index,1)">삭제</button>
          </div>
          <button type="button" class="button" :disabled="!lan||ports.length>=32" @click="addPort">+ 포트 포워딩 추가</button>
        </section>
        <section v-if="!arm64">
          <h3>볼륨 (CephFS)</h3>
          <label>볼륨<select v-model="volume"><option value="none">사용 안 함</option><option value="existing">기존 공유 폴더 연결</option><option value="new">새 공유 폴더 생성</option></select></label>
          <div v-if="volume!=='none'" class="field-grid">
            <label v-if="volume==='existing'">공유 폴더<select v-model="exportName" required><option value="">선택</option><option v-for="s in shares" :key="s.export" :value="s.export">{{s.display_name||s.name}}</option></select></label>
            <label v-else>용량 (GiB)<input v-model.number="volumeGiB" type="number" min="1" max="128" required></label>
            <label>VM 마운트 경로<input v-model.trim="mountPath" required placeholder="/data"></label>
          </div>
        </section>
      </fieldset>
      <QuotaSummary :quota="quota" :requested="demand" />
      <p v-if="error" class="error-banner" role="alert">{{error}}</p>
      <div class="actions end"><button type="button" class="button" :disabled="busy||inspecting" @click="dialog.close()">취소</button><button type="submit" class="primary" :disabled="busy||inspecting||loading||!node||(groupAccess.enabled&&!group)">{{busy?'작업 등록 중…':'생성'}}</button></div>
    </form>
  </dialog>
</template>

<style scoped>
.container-create { width: min(760px, calc(100% - 24px)); max-height: calc(100dvh - 32px); overflow: auto; }
fieldset { border: 0; padding: 0; margin: 0; min-width: 0; }
section { border-top: 1px solid var(--line, #d8dee5); margin-top: 18px; padding-top: 12px; }
h3 { margin: 0 0 10px; font-size: 16px; }
.port-row { display: grid; grid-template-columns: 1fr 1fr 1fr auto; gap: 8px; align-items: end; }
.port-row label { margin-bottom: 0; }
.port-row { margin-bottom: 8px; }
@media (max-width: 520px) { .port-row { grid-template-columns: 1fr 1fr; } }
</style>
