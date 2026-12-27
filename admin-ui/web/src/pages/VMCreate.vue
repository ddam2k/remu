<script setup>
import { computed,nextTick,onBeforeUnmount,onMounted,onUnmounted,ref,watch } from 'vue'
import { onBeforeRouteLeave,useRouter } from 'vue-router'
import { useRoute } from 'vue-router'
import { canResource,groupAccess, remu, request } from '../api'
import ContainerEnvironment from '../components/ContainerEnvironment.vue'
import AutostartFields from '../components/AutostartFields.vue'
import QuotaSummary from '../components/QuotaSummary.vue'
import PublicationPreview from '../components/PublicationPreview.vue'
import GpuFields from '../components/GpuFields.vue'
import ContainerVMCreate from '../components/ContainerVMCreate.vue'
import { bytes } from '../vmMetrics'
import { useSnapshotDemand } from '../snapshotDemand'
import { environmentRows, environmentValues } from '../containerEnv'
import { architectures, architectureLabel, nodeArchitecture, rawBootTarget, supportsArchitecture, volumeArchitectureLabel } from '../architecture'
import { cudaDevices, proxyLabel } from '../gpu'
import { bootFiles, isRawDisk, rawFormat } from '../rawFiles'
const emit = defineEmits(['open-assistant'])
const router=useRouter(),route=useRoute(),nodes=ref([]),networks=ref([]),rbdImages=ref([]),shares=ref([]),isoImages=ref([]),error=ref(''),busy=ref(false),advanced=ref(false),raw=ref('')
const dialog = ref(null)
const step=ref(0),formRef=ref(null),dirty=ref(false),containerDialog=ref(null),choicesLoading=ref(false)
const steps=['생성 방식','컴퓨팅','스토리지','네트워크','검토 및 생성']
const modes=[['existing','기존 디스크'],['iso','ISO 설치'],['new','새 RAW 디스크'],['overlay','RAW 오버레이'],['snapshot','스냅샷 복제'],['custom','사용자 지정 구성']]
const mode=ref(route.query.snapshot?'snapshot':route.query.isoPath?'iso':route.query.rawOverlay==='1'?'custom':'existing')
const reuseVMs=ref([]),reuseChoice=ref(String(route.query.reuse||'')),reuseBusy=ref(false),reuseNotice=ref('')
const rawChoices=ref([]),rawChoicesError=ref('')
const architecture=ref('x86_64')
const arm64=computed(()=>architecture.value==='aarch64')
function markDirty(){dirty.value=true}
function beforeUnload(event){if(dirty.value||busy.value){event.preventDefault();event.returnValue=''}}
onBeforeRouteLeave(()=>!(dirty.value||busy.value)||(!busy.value&&confirm('입력한 VM 생성 설정을 취소하고 이동할까요?')))
function close() {
  if (busy.value) return
  if (router.options.history.state.back) router.back()
  else router.replace('/vms')
}
onMounted(() => {
  dialog.value.showModal()
  window.addEventListener('beforeunload', beforeUnload)
})
onBeforeUnmount(() => dialog.value.close())
onUnmounted(()=>window.removeEventListener('beforeunload',beforeUnload))
let requestKey=crypto.randomUUID().replaceAll('-',''),submittedPayload=''
const linkedSnapshot = route.query.snapshot
  ? { id: String(route.query.snapshot), node: String(route.query.node || '') }
  : null
const source=ref(linkedSnapshot ? 'snapshot' : 'disk'),targetNode=ref(''),sourceNode=ref(''),name=ref(''),disk=ref(''),newDiskPath=ref(''),lan=ref('default'),cpus=ref(1),memory=ref(2048),firmware=ref('uefi'),cdrom=ref(''),seed=ref(''),kernel=ref(''),initrd=ref(''),append=ref(''),graphics=ref(true),serialLog=ref(false),vram=ref(16),maxResolution=ref('1920x1080'),shared=ref(false),shareExport=ref('remu-share'),dataDisks=ref(''),noNetwork=ref(false),fastBoot=ref(false),freePages=ref(false),memoryStats=ref(true),debugFirmware=ref(false),diskController=ref('virtio-blk'),nic=ref('virtio-net'),order=ref('disk'),createDisk=ref(0)
const snapshots = ref([]), snapshotChoice = ref('')
const snapshotMemoryClone = ref(false)
const cloneCount = ref(1)
const ownerGroup = ref(groupAccess.selected), visibility = ref('private')
const groupQuota=ref(null)
const targetNodes=computed(()=>nodes.value.filter(node=>node.placement_allowed!==false&&node.state==='ready'&&!node.network_only&&!node.vm_disabled&&nodeArchitecture(node)===architecture.value))
const sourceNodes=computed(()=>nodes.value.filter(node=>!node.network_only&&(node.vm_disabled||nodeArchitecture(node)===architecture.value)))
const rawSourceNode=computed(()=>nodes.value.find(node=>node.name===(sourceNode.value||targetNode.value)))
const compatibleRawChoices=computed(()=>rawChoices.value.filter(image=>isRawDisk(image)&&supportsArchitecture(image,'raw',architecture.value,rawSourceNode.value)))
const compatibleRbd=computed(()=>rbdImages.value.filter(image=>supportsArchitecture(image,'rbd',architecture.value)))
const selectedDataDisks=computed(()=>dataDisks.value.split('\n').map(value=>value.trim()).filter(Boolean))
const availableDataDisks=computed(()=>compatibleRbd.value.filter(image=>image.uri!==disk.value&&!selectedDataDisks.value.includes(image.uri)))
const compatibleIso=computed(()=>isoImages.value.filter(image=>supportsArchitecture(image,'iso',architecture.value)))
const compatibleShares=computed(()=>shares.value.filter(image=>supportsArchitecture(image,'cephfs',architecture.value)))
const compatibleModes=computed(()=>modes.filter(([value])=>!arm64.value||!['iso','overlay','snapshot'].includes(value)))
const gpuDevices = ref([])
const dxgProxy = ref(false)
const dxgVramMaxMib = ref(0), dxgVramFixedMib = ref(0)
const selectedTargetNode = computed(() => targetNodes.value.find(node => node.name === targetNode.value))
const nodeGpus = computed(() => selectedTargetNode.value?.gpu_devices ?? [])
const nodeDxg = computed(() => selectedTargetNode.value?.dxg_proxy_available === true)
watch([targetNode, source], () => { gpuDevices.value = []; dxgProxy.value = false })
watch(gpuDevices, devices => { if (devices.length) freePages.value = false })
watch(dxgProxy, enabled => { if (enabled) freePages.value = false; else { dxgVramMaxMib.value=0; dxgVramFixedMib.value=0 } })
const groupHeaders=()=>ownerGroup.value?{'X-Remu-View-Group':ownerGroup.value}:{}
const availableToGroup=item=>!groupAccess.enabled||(ownerGroup.value?item.group_use===true:item.permissions?.use_resource===true)
const bootChoices = computed(() => rawChoices.value.filter(item => supportsArchitecture(item,'raw',architecture.value,rawSourceNode.value)))
const fileTransfer = ref(false)
const guestAgent = ref(false)
const shareMountPath = ref('/mnt/remu-share')
const shareGroupUsers = ref('')
const snapshotKey = item => `${item.node}/${item.id}`
const selectedSnapshot = computed(() => snapshots.value.find(item => snapshotKey(item) === snapshotChoice.value))
const usingMemoryClone = computed(() => source.value === 'snapshot' && snapshotMemoryClone.value && selectedSnapshot.value?.cuda_memory_clone_available === true)
watch([snapshotChoice, () => selectedSnapshot.value?.cuda_memory_clone_available], ([, available]) => {
  snapshotMemoryClone.value = available === true
})
watch(usingMemoryClone, enabled => {
  if (enabled && selectedSnapshot.value) {
    targetNode.value = selectedSnapshot.value.node
    noNetwork.value = true
  }
})
const advancedBody = computed(() => {
  if (!advanced.value) return null
  try { return JSON.parse(raw.value) } catch { return null }
})
const previewSnapshot = computed(() => advanced.value
  ? (advancedBody.value?.snapshot_template_id ? { id:advancedBody.value.snapshot_template_id } : null)
  : selectedSnapshot.value)
const previewName = computed(() => advanced.value ? advancedBody.value?.name : name.value)
const snapshotDemand = useSnapshotDemand(previewSnapshot, ownerGroup)
const loadingSnapshots = ref(false), snapshotsError = ref('')
const resolutionOptions=[['1024x768',16],['1280x720',16],['1600x900',16],['1920x1080',16],['1920x1200',16],['2560x1440',32],['2560x1600',32],['3840x2160',64]]
const availableResolutions=computed(()=>resolutionOptions.filter(([,minimum])=>minimum<=Number(vram.value)))
watch(vram,()=>{if(!availableResolutions.value.some(([size])=>size===maxResolution.value))maxResolution.value='1920x1080'})
const diskSuffix=crypto.randomUUID().slice(0,8)
const overlayEnabled=ref(false), overlayBase=ref(''), overlayImages=ref([]), loadingBases=ref(false), baseError=ref('')
const overlaySizeGiB=ref('')
const cloudInitEnabled = ref(false), cloudPassword = ref(''), cloudKey = ref(0), sshPasswordAuth = ref(false)
const sshKeys = ref([]), loadingKeys = ref(false), sshKeysError = ref('')
const dockerEnv = ref(null), dockerEnvRows = ref(null), dockerEnvError = ref('')
const defaultStartup = () => ({ enabled: false, restart_on_failure: false, container: false, entrypoint: [], command: [] })
const startup = ref(defaultStartup()), startupError = ref(''), startupLoading = ref(false)

watch(architecture, () => {
  if(!targetNodes.value.some(node=>node.name===targetNode.value))targetNode.value=''
  if(!sourceNodes.value.some(node=>node.name===sourceNode.value))sourceNode.value=''
  rawChoices.value=[]
  disk.value=''
  newDiskPath.value=''
  kernel.value=''
  initrd.value=''
  append.value=''
  cdrom.value=''
  dataDisks.value=''
  snapshotChoice.value=''
  overlayBase.value=''
  if(arm64.value){
    if(!compatibleModes.value.some(([value])=>value===mode.value)){
      chooseMode('custom')
      createDisk.value=0
    }
    overlayEnabled.value=false
    shared.value=false
    cloudInitEnabled.value=false
    graphics.value=false
    memoryStats.value=false
    serialLog.value=false
    fastBoot.value=false
    firmware.value='uefi'
    diskController.value='virtio-blk'
    nic.value='virtio-net'
    order.value='disk'
    fileTransfer.value=false
    freePages.value=false
    debugFirmware.value=false
    seed.value=''
    dxgVramMaxMib.value=0
    dxgVramFixedMib.value=0
    gpuDevices.value=[]
  }
}, {flush:'sync'})

function chooseMode(value){
  if(mode.value===value)return
  if(['iso','overlay','snapshot'].includes(value))architecture.value='x86_64'
  mode.value=value;dirty.value=true;advanced.value=false
  source.value=value==='snapshot'?'snapshot':'disk'
  overlayEnabled.value=value==='overlay'
  if(value==='iso'){order.value='cdrom';if(!createDisk.value)createDisk.value=20}
  else if(value==='new'){order.value='disk';if(!createDisk.value)createDisk.value=20}
  else if(value!=='custom'){createDisk.value=0;order.value='disk'}
}
function openJSON(){
  advanced.value=true;dirty.value=true;step.value=4
}
async function loadReusable(){
  try{reuseVMs.value=(await remu('vms',{headers:groupHeaders()})).filter(vm=>canResource(vm,'use_resource')&&vm.vm_type!=='container')}
  catch{reuseVMs.value=[]}
}
async function reuseConfiguration(){
  if(!reuseChoice.value||reuseBusy.value)return
  reuseBusy.value=true;reuseNotice.value='';error.value=''
  try{
    const vm=await remu('vms/'+encodeURIComponent(reuseChoice.value),{headers:groupHeaders()})
    if(!canResource(vm,'use_resource'))throw new Error('이 VM을 사용할 권한이 없습니다.')
    architecture.value=nodeArchitecture(nodes.value.find(node=>node.name===vm.node))||'x86_64'
    let settings
    try{settings=(await remu('vms/'+encodeURIComponent(vm.id)+'/settings',{headers:groupHeaders()})).settings}catch(e){reuseNotice.value='일부 설정 조회 실패 · 확인 가능한 자원 설정을 가져왔습니다.'}
    const hardware=settings?.hardware||vm,boot=settings?.boot
    for(const [field,value] of [[cpus,hardware.cpus],[memory,hardware.memory_mib],[graphics,hardware.graphics],[vram,hardware.vram_mib],[memoryStats,hardware.memory_stats??vm.memory_stats_enabled],[serialLog,hardware.serial_log],[nic,hardware.nic],[firmware,boot?.firmware],[diskController,boot?.disk_controller]])if(value!=null)field.value=value
    const resolution=hardware.max_width+'x'+hardware.max_height
    if(resolutionOptions.some(([size,min])=>size===resolution&&min<=vram.value))maxResolution.value=resolution
    if(settings?.lan!==undefined&&networks.value.some(network=>network.name===settings.lan)){lan.value=settings.lan;noNetwork.value=false}
    name.value=name.value||((vm.display_name||vm.name)+'-copy').slice(0,128)
    dirty.value=true
    reuseNotice.value=(reuseNotice.value?reuseNotice.value+' · ':'')+'CPU, 메모리, 그래픽, 부팅 및 NIC 설정을 가져왔습니다. 새 부팅 원본과 GPU 할당을 선택하세요.'
  }catch(e){error.value=e.message}
  finally{reuseBusy.value=false}
}
function invalidField(index){
  const sections=[...formRef.value.querySelectorAll('[data-step]')].filter(section=>Number(section.dataset.step)===index)
  return sections.flatMap(section=>[...section.querySelectorAll('input,select,textarea')]).find(field=>field.willValidate&&!field.validity.valid)
}
async function goStep(index){
  if(busy.value||(index>step.value&&choicesLoading.value))return
  if(advanced.value&&index<4){
    if(!confirm('JSON 직접 편집을 종료하고 입력 폼으로 돌아갈까요?'))return
    advanced.value=false
  }
  if(index>step.value&&!advanced.value){
    for(let current=0;current<index;current++){
      const bad=invalidField(current)
      if(bad){step.value=current;await nextTick();bad.closest('details')?.setAttribute('open','');bad.reportValidity();return}
      if(current===2){
        const problem=storageProblem()
        if(problem){error.value=problem;step.value=2;return}
      }
    }
  }
  step.value=index
  error.value=''
  await nextTick()
  dialog.value?.scrollTo(0, 0)
}
async function validateForm(){
  const relevant=advanced.value?[0]:[0,1,2,3]
  for(const index of relevant){
    const bad=invalidField(index)
    if(bad){step.value=index;await nextTick();bad.closest('details')?.setAttribute('open','');bad.reportValidity();return false}
  }
  const problem=storageProblem()
  if(problem){error.value=problem;step.value=2;return false}
  return true
}
function storageProblem(){
  if(!targetNodes.value.length)return '선택한 아키텍처를 지원하는 배치 가능 노드가 없습니다.'
  if(targetNode.value&&!targetNodes.value.some(node=>node.name===targetNode.value))return '선택한 배치 노드의 아키텍처가 일치하지 않습니다.'
  if(sourceNode.value&&!sourceNodes.value.some(node=>node.name===sourceNode.value))return '부팅 파일 원본 노드의 아키텍처가 일치하지 않습니다.'
  if(source.value==='disk'){
    const managed=rawChoices.value.find(image=>image.path===disk.value)
    if(managed&&!isRawDisk(managed))return '커널과 initrd는 직접 부팅 설정에서 선택하세요.'
    if(managed&&!supportsArchitecture(managed,'raw',architecture.value,rawSourceNode.value))return '선택한 RAW 디스크는 이 아키텍처에서 지원되지 않습니다.'
    if(disk.value.startsWith('rbd:')&&(arm64.value||rbdImages.value.some(image=>image.uri===disk.value&&!supportsArchitecture(image,'rbd',architecture.value))))return '선택한 RBD 디스크는 이 아키텍처에서 지원되지 않습니다.'
    if(selectedDataDisks.value.some(uri=>rbdImages.value.some(image=>image.uri===uri&&!supportsArchitecture(image,'rbd',architecture.value))))return '선택한 RBD 데이터 디스크는 이 아키텍처에서 지원되지 않습니다.'
    if(!kernel.value&&(initrd.value||append.value))return 'initrd와 커널 인수를 사용하려면 커널을 선택하세요.'
    if(arm64.value&&!kernel.value&&!bootDisk.value)return 'ARM64 VM에 직접 부팅 커널 또는 UEFI RAW 디스크를 지정하세요.'
  }
  if(mode.value==='existing'&&!bootDisk.value&&!kernel.value)return '기존 부트 디스크를 선택하거나 경로를 입력하세요.'
  if(mode.value==='iso'&&!cdrom.value)return '설치 ISO를 선택하거나 경로를 입력하세요.'
  if(mode.value==='new'&&!creatingDisk.value)return '새 RAW 디스크 용량을 입력하세요.'
  if(mode.value==='overlay'&&!selectedBase.value)return '원본 RAW 디스크를 선택하세요.'
  return ''
}

function addDataDisk(event){
  const uri=event.target.value
  if(uri&&selectedDataDisks.value.length<7)dataDisks.value=[...selectedDataDisks.value,uri].join('\n')
  event.target.value=''
}

let snapshotRequest=0
async function loadSnapshots() {
  const generation=++snapshotRequest
  loadingSnapshots.value = true
  snapshotsError.value = ''
  try {
    const items = await remu('snapshots',{headers:groupHeaders()})
    if(generation!==snapshotRequest)return
    snapshots.value = items.filter(item => item.state === 'complete' && !item.system_managed && item.node && availableToGroup(item) && nodeArchitecture(nodes.value.find(node=>node.name===item.node))==='x86_64')
    if(!snapshots.value.some(item=>snapshotKey(item)===snapshotChoice.value))snapshotChoice.value=''
    if (linkedSnapshot) {
      const match = snapshots.value.find(item => item.id === linkedSnapshot.id &&
        (!linkedSnapshot.node || item.node === linkedSnapshot.node))
      if (match) snapshotChoice.value = snapshotKey(match)
    }
  } catch (e) {
    if(generation===snapshotRequest)snapshotsError.value = e.message
  } finally {
    if(generation===snapshotRequest)loadingSnapshots.value = false
  }
}
watch(source, type => {
  if (type === 'snapshot' && !snapshots.value.length) loadSnapshots()
}, { immediate: true })

async function loadSSHKeys() {
  if (loadingKeys.value) return
  loadingKeys.value = true
  sshKeysError.value = ''
  try {
    sshKeys.value = await request('/ssh-keys')
    if (!sshKeys.value.some(key => key.id === cloudKey.value)) cloudKey.value = 0
  } catch (e) {
    sshKeysError.value = e.message
  } finally {
    loadingKeys.value = false
  }
}
watch(cloudInitEnabled, enabled => { if (enabled) loadSSHKeys() })
watch(cloudPassword, password => { if (!password) sshPasswordAuth.value = false })
const bytesPerGiB=2**30
const usingOverlay=computed(()=>!arm64.value&&source.value==='disk' && (overlayEnabled.value || (
  !sourceNode.value && route.query.rawOverlay === '1' && disk.value === route.query.rawPath
)))
const creatingDisk=computed(()=>!usingOverlay.value && Number(createDisk.value)>0)
const diskFilename=computed(()=>{
  const label=name.value.trim().replace(/[^A-Za-z0-9_-]/g,'-').replace(/^-+|-+$/g,'').slice(0,32)||'vm'
  return `${label}-${diskSuffix}.raw`
})
const suggestedDiskPath=computed(()=>`/var/lib/remu/volumes/${diskFilename.value}`)
const selectedBase=computed(()=>overlayImages.value.find(image=>image.name===overlayBase.value))
const baseSizeGiB=computed(()=>(selectedBase.value?.size_bytes??0)/bytesPerGiB)
const overlaySizeBytes=computed(()=>typeof overlaySizeGiB.value==='number'
  ? Math.ceil(overlaySizeGiB.value*bytesPerGiB/512)*512 : undefined)
watch(selectedBase, base=>{overlaySizeGiB.value=base ? base.size_bytes/bytesPerGiB : ''})
const bootDisk=computed(()=>{
  if (overlayEnabled.value) return selectedBase.value?.path.replace(/[^/]+$/,diskFilename.value) ?? ''
  return creatingDisk.value ? (newDiskPath.value.trim()||suggestedDiskPath.value) : disk.value.trim()
})
const dockerDiskNode = computed(() => usingOverlay.value ? targetNode.value : (sourceNode.value || targetNode.value))
const dockerDisk = computed(() => overlayEnabled.value ? selectedBase.value?.path : bootDisk.value)
watch([source, dockerDisk, dockerDiskNode, creatingDisk, ownerGroup], ([type, path, node, create], _, onCleanup) => {
  dockerEnv.value = null
  dockerEnvRows.value = null
  dockerEnvError.value = ''
  startup.value = defaultStartup()
  startupError.value = ''
  startupLoading.value = false
  if (arm64.value || type !== 'disk' || !path || !node || create || path.startsWith('rbd:')) return
  startupLoading.value = true
  const request = new AbortController()
  const timer = setTimeout(async () => {
    try {
      const config = await remu(`storage/autostart/${encodeURIComponent(node)}`, {
        method: 'POST', body: { disk: path }, headers: groupHeaders(), signal: request.signal,
      })
      if (!request.signal.aborted && config) startup.value = config
    } catch (e) {
      if (!request.signal.aborted && e.status !== 404) startupError.value = e.message
    } finally {
      if (!request.signal.aborted) startupLoading.value = false
    }
    if (request.signal.aborted) return
    try {
      const env = await remu(`storage/container-env/${encodeURIComponent(node)}`, {
        method: 'POST', body: { disk: path }, signal: request.signal,
      })
      if (!request.signal.aborted && env) {
        dockerEnv.value = env
        dockerEnvRows.value = environmentRows(env)
      }
    } catch (e) {
      if (!request.signal.aborted && path === route.query.rawPath && e.status !== 404) dockerEnvError.value = e.message
    }
  }, 250)
  onCleanup(() => { clearTimeout(timer); request.abort() })
})
let baseRequest=0
watch([overlayEnabled,targetNode,ownerGroup],async ([enabled,node])=>{
  const request=++baseRequest
  const previous=overlayBase.value
  overlayImages.value=[]
  overlayBase.value=''
  loadingBases.value=Boolean(enabled&&node)
  baseError.value=''
  if(!loadingBases.value)return
  try{
    const images=await remu(`storage/raw/${encodeURIComponent(node)}`,{headers:groupHeaders()})
    if(request!==baseRequest)return
    overlayImages.value=images.filter(image=>isRawDisk(image)&&availableToGroup(image)&&supportsArchitecture(image,'raw',architecture.value,nodes.value.find(item=>item.name===node)))
    overlayBase.value=overlayImages.value.find(image=>image.name===previous)?.name
      ?? overlayImages.value.find(image=>node===route.query.rawNode&&image.path===route.query.rawPath)?.name
      ?? ''
  }catch(e){if(request===baseRequest)baseError.value=e.message}
  finally{if(request===baseRequest)loadingBases.value=false}
})
let choiceRequest=0
async function loadChoices(){
  const generation=++choiceRequest, headers=groupHeaders()
  groupQuota.value=null
  choicesLoading.value=true
  try{
  const [nodeList,lanList,storage,quota]=await Promise.all([
    remu('nodes',{headers}),remu('networks',{headers}),Promise.allSettled(['storage/rbd','storage/cephfs','storage/iso'].map(path=>remu(path,{headers}))),
    ownerGroup.value?request(`/groups/${encodeURIComponent(ownerGroup.value)}/quota`):null
  ])
  if(generation!==choiceRequest)return
  nodes.value=nodeList;networks.value=lanList.filter(availableToGroup);groupQuota.value=quota
  if(!targetNodes.value.some(node=>node.name===targetNode.value))targetNode.value=''
  if(groupAccess.enabled&&!networks.value.some(item=>item.name===lan.value)){lan.value=networks.value[0]?.name||'';noNetwork.value=!lan.value}
  if(storage[0].status==='fulfilled')rbdImages.value=storage[0].value
  if(storage[1].status==='fulfilled')shares.value=storage[1].value
  if(storage[2].status==='fulfilled')isoImages.value=storage[2].value
  rbdImages.value=rbdImages.value.filter(availableToGroup);shares.value=shares.value.filter(availableToGroup);isoImages.value=isoImages.value.filter(availableToGroup)
  if(groupAccess.enabled&&!shares.value.some(item=>item.export===shareExport.value))shareExport.value=shares.value[0]?.export||''
  }finally{if(generation===choiceRequest)choicesLoading.value=false}
}
watch(ownerGroup,async()=>{try{await loadChoices();await loadReusable();if(source.value==='snapshot')await loadSnapshots()}catch(e){error.value=e.message}})
watch([sourceNode,targetNode,ownerGroup,architecture],async([sourceNodeValue,targetNodeValue],_,onCleanup)=>{
  rawChoices.value=[];rawChoicesError.value=''
  const node=sourceNodeValue||targetNodeValue
  if(!node)return
  const controller=new AbortController()
  onCleanup(()=>controller.abort())
  try{
    const images=await remu('storage/raw/'+encodeURIComponent(node),{headers:groupHeaders(),signal:controller.signal})
    if(!controller.signal.aborted)rawChoices.value=images.filter(availableToGroup)
  }catch(e){if(!controller.signal.aborted)rawChoicesError.value=e.message}
})
onMounted(async()=>{try{
  await loadChoices()
  if(route.query.rawPath||route.query.kernel||route.query.initrd){
    const node=nodes.value.find(item=>item.name===route.query.rawNode)
    architecture.value=architectures.includes(route.query.rawArchitecture) ? route.query.rawArchitecture : nodeArchitecture(node)||'x86_64'
    await nextTick()
    disk.value=String(route.query.rawPath||'')
    if(node?.vm_disabled) {
      sourceNode.value=node.name
      targetNode.value=rawBootTarget(node,architecture.value,nodes.value)
      if(disk.value) {
        mode.value='existing'
        if(route.query.rawName)name.value=String(route.query.rawName).slice(0,40)+'-'+diskSuffix
      }
    } else targetNode.value=String(route.query.rawNode||'')
    if(route.query.kernel||route.query.initrd){
      kernel.value=String(route.query.kernel||'')
      initrd.value=String(route.query.initrd||'')
    }
  }
  if(route.query.isoPath){cdrom.value=String(route.query.isoPath);order.value='cdrom'}
  if(route.query.bootRbd)disk.value=String(route.query.bootRbd)
  if(route.query.dataRbd)dataDisks.value=String(route.query.dataRbd)
  if(route.query.share){shared.value=true;shareExport.value=String(route.query.share)}
  else if(route.query.storage==='cephfs')shared.value=true
  await loadReusable()
  if(reuseChoice.value)await reuseConfiguration()
  if(source.value==='snapshot')await loadSnapshots()
}catch(e){error.value=e.message}})
const copiedDiskSize = ref(null)
watch([sourceNode, targetNode, disk, ownerGroup, usingOverlay], async ([source, target, path, group, overlay], _, onCleanup) => {
  copiedDiskSize.value = null
  const node = source || (overlay ? target : '')
  if (!groupAccess.enabled || !group || !node || !path || path.startsWith('rbd:')) return
  const controller = new AbortController()
  onCleanup(() => controller.abort())
  try {
    const images = await remu(`storage/raw/${encodeURIComponent(node)}`, { headers:groupHeaders(), signal:controller.signal })
    if (!controller.signal.aborted) copiedDiskSize.value = images.find(image => image.path === path)?.size_bytes ?? null
  } catch { /* The node may be unavailable during preview. */ }
})
const requestedInstances = computed(() => !advanced.value && usingMemoryClone.value ? (Number(cloneCount.value) || 1) : 1)
const snapshotQuota = key => snapshotDemand.value?.[key] == null ? null : snapshotDemand.value[key] * requestedInstances.value
const requestedQuota=computed(()=>previewSnapshot.value||(!advanced.value&&source.value==='snapshot')
  ? { cpus:snapshotQuota('cpus'), memory_mib:snapshotQuota('memory_mib'), disk_bytes:snapshotQuota('disk_bytes'), vms:requestedInstances.value }
  : advanced.value
  ? { cpus:advancedBody.value?.boot?.cpus??null, memory_mib:advancedBody.value?.boot?.memory_mib??null,
    disk_bytes:advancedBody.value?.boot?.create_disk_gib?advancedBody.value.boot.create_disk_gib*bytesPerGiB
      : advancedBody.value?.boot?.overlay_size_bytes??null, vms:1 }
  : { cpus:Number(cpus.value), memory_mib:Number(memory.value), disk_bytes:usingOverlay.value
    ? overlaySizeBytes.value??selectedBase.value?.size_bytes??copiedDiskSize.value
    : creatingDisk.value?Number(createDisk.value)*bytesPerGiB
    : sourceNode.value&&sourceNode.value!==targetNode.value&&!disk.value.startsWith('rbd:')?copiedDiskSize.value:0, vms:1 })
const placementPreview=computed(()=>{
  const candidates=targetNode.value?targetNodes.value.filter(node=>node.name===targetNode.value):targetNodes.value
  return candidates.map(node=>{
    const demand=requestedQuota.value,available=node.available||{}
    const insufficient=['cpus','memory_mib','disk_bytes'].filter(key=>demand[key]!=null&&available[key]!=null&&demand[key]>available[key])
    const unknown=['cpus','memory_mib','disk_bytes'].some(key=>demand[key]==null||available[key]==null)
    return {node,insufficient,unknown}
  })
})
const payload=computed(()=>{
  const request={name:name.value,network:noNetwork.value?'':'lan',lan:noNetwork.value?'':lan.value}
  if (source.value === 'snapshot') {
    if (selectedSnapshot.value) {
      request.snapshot_template_id = selectedSnapshot.value.id
      request.source_node = selectedSnapshot.value.node
      if (usingMemoryClone.value) {
        request.snapshot_memory_clone = true
        request.network = ''
        request.lan = ''
      }
    }
    return request
  }
  if(sourceNode.value&&!creatingDisk.value&&!usingOverlay.value)request.source_node=sourceNode.value
  request.boot={architecture:architecture.value,disk:bootDisk.value,data_disks:arm64.value||usingOverlay.value?[]:dataDisks.value.split('\n').map(s=>s.trim()).filter(Boolean),shared_folder:!arm64.value&&shared.value?shareExport.value:'',disk_controller:arm64.value?'virtio-blk':diskController.value,create_disk_gib:creatingDisk.value?Number(createDisk.value):0,cdrom:arm64.value?'':cdrom.value,seed:arm64.value?'':seed.value,order:arm64.value?'disk':order.value,firmware:arm64.value?'uefi':firmware.value,bios:'',kernel:kernel.value,initrd:initrd.value,append:append.value,fast_boot:!arm64.value&&fastBoot.value&&!usingOverlay.value,memory_mib:Number(memory.value),cpus:Number(cpus.value),nic:arm64.value?'virtio-net':nic.value,no_network:noNetwork.value,free_page_reporting:!arm64.value&&freePages.value,memory_stats:!arm64.value&&memoryStats.value,debug_firmware:!arm64.value&&debugFirmware.value,graphics:!arm64.value&&graphics.value,...(!arm64.value&&serialLog.value?{serial_log:true}:{}),vram_mib:Number(vram.value),max_width:Number(maxResolution.value.split('x')[0]),max_height:Number(maxResolution.value.split('x')[1])}
  if (!arm64.value&&fileTransfer.value) request.boot.file_transfer=true
  if (guestAgent.value) {
    request.boot.guest_agent=true
    if (arm64.value) request.boot.memory_stats=true
  }
  if (!arm64.value&&gpuDevices.value.length) request.boot.gpu_devices = gpuDevices.value
  if (dxgProxy.value) {
    request.boot.dxg_proxy = true
    if (!arm64.value&&dxgVramMaxMib.value) request.boot.dxg_vram_max_mib = dxgVramMaxMib.value
    if (!arm64.value&&dxgVramFixedMib.value) request.boot.dxg_vram_fixed_mib = dxgVramFixedMib.value
  }
  if (!arm64.value&&shared.value && shareMountPath.value) {
    request.boot.shared_mount_path = shareMountPath.value
    const users = [...new Set(shareGroupUsers.value.split(/[,\s]+/).filter(Boolean))]
    if (users.length) request.boot.shared_group_users = users
  }
  if(overlayEnabled.value){
    request.boot.overlay_base=overlayBase.value
    if(overlaySizeBytes.value!==selectedBase.value?.size_bytes)request.boot.overlay_size_bytes=overlaySizeBytes.value
  }
  if(!arm64.value&&(startup.value.enabled || startup.value.container)) request.boot.autostart = startup.value
  return request
})
watch(advanced,on=>{if(on)raw.value=JSON.stringify(payload.value,null,2)})
async function submit(){
  if(busy.value||choicesLoading.value)return
  if(step.value<4){await goStep(step.value+1);return}
  if(!advanced.value&&!(await validateForm()))return
  busy.value=true;error.value='';try{
  if(!advanced.value && startupLoading.value)throw new Error('디스크의 실행 설정을 불러오는 중입니다.')
  const body=advanced.value?JSON.parse(raw.value):{...payload.value}
  if(!body.name?.trim())throw new Error('VM 이름을 입력하세요.')
  if(body.boot&&targetNode.value&&nodeArchitecture(nodes.value.find(item=>item.name===targetNode.value))!==(body.boot.architecture||'x86_64'))throw new Error('VM과 배치 노드의 CPU 아키텍처가 일치하지 않습니다.')
  if(!advanced.value&&source.value==='snapshot'&&!selectedSnapshot.value)throw new Error('완료된 스냅샷을 선택하세요.')
  if(!advanced.value&&source.value==='disk'&&overlayEnabled.value){
    if(!targetNode.value||!selectedBase.value)throw new Error('원본 RAW가 있는 노드와 디스크를 선택하세요.')
    if(!Number.isFinite(overlaySizeGiB.value)||overlaySizeGiB.value<baseSizeGiB.value||overlaySizeGiB.value>128)
      throw new Error('가상 디스크 용량은 원본 용량부터 128 GiB까지 입력하세요.')
  }
  if(body.snapshot_template_id&&!body.source_node)throw new Error('스냅샷 템플릿에는 원본 노드가 필요합니다.')
  if(body.snapshot_memory_clone && (!body.snapshot_template_id || !body.source_node || (targetNode.value && targetNode.value !== body.source_node)))throw new Error('CUDA 상태 복제는 스냅샷의 원본 노드에서 실행해야 합니다.')
  if((body.boot?.gpu_devices?.length || body.boot?.dxg_proxy) && !targetNode.value)throw new Error('GPU 할당에는 배치 노드가 필요합니다.')
  if((body.boot?.initrd||body.boot?.append)&&!body.boot?.kernel)throw new Error('initrd와 커널 인수는 직접 부팅 커널을 지정한 경우에만 사용할 수 있습니다. ISO 부팅 인수는 여기서 전달되지 않습니다.')
  if(body.boot?.create_disk_gib){
    if(!Number.isInteger(body.boot.create_disk_gib)||body.boot.create_disk_gib<1||body.boot.create_disk_gib>128)throw new Error('새 RAW 디스크 용량은 1–128 GiB로 입력하세요.')
    if(!body.boot.disk?.startsWith('/'))throw new Error('새 RAW 디스크 경로는 절대 경로로 입력하세요.')
    if(body.boot.data_disks?.length)throw new Error('RAW 부트 디스크에는 RBD 데이터 디스크를 연결할 수 없습니다.')
    if(body.boot.fast_boot)throw new Error('새 RAW 디스크는 빠른 부팅을 사용할 수 없습니다.')
  }
  if(source.value==='disk' && !arm64.value && cloudInitEnabled.value){
    if(!body.boot?.disk || body.boot.seed)throw new Error('cloud-init에는 부트 디스크가 필요하며 직접 지정한 Seed 이미지와 함께 사용할 수 없습니다.')
    if(!cloudPassword.value&&!cloudKey.value)throw new Error('기본 계정 비밀번호를 입력하거나 SSH 공개키를 선택하세요.')
    body.cloud_init={
      password: cloudPassword.value,
      ssh_key_id: cloudKey.value || undefined,
      ssh_password_auth: sshPasswordAuth.value,
    }
  }
  if (dockerEnvRows.value && body.boot?.disk === bootDisk.value &&
      (body.source_node || targetNode.value) === dockerDiskNode.value && body.boot.container_env === undefined) {
    const env = environmentValues(dockerEnvRows.value)
    const names = Object.keys(env)
    if (names.length !== Object.keys(dockerEnv.value).length ||
        names.some(name => !Object.hasOwn(dockerEnv.value, name) || env[name] !== dockerEnv.value[name])) {
      body.boot = { ...body.boot, container_env: env }
    }
  }
  const count = requestedInstances.value
  if (!Number.isInteger(count) || count < 1 || count > 32) throw new Error('복제 대수는 1~32대 사이의 정수여야 합니다.')
  const names = count === 1 ? [body.name] : Array.from({length:count}, (_, index) => `${body.name}-${String(index + 1).padStart(2, '0')}`)
  if(names.some(value=>!value||value.length>128))throw new Error('생성할 VM 이름은 128자 이하여야 합니다.')
  const encoded=new TextEncoder().encode(JSON.stringify([body, targetNode.value, ownerGroup.value, visibility.value, count]))
  const fingerprint=String.fromCharCode(...new Uint8Array(await crypto.subtle.digest('SHA-256',encoded)))
  if(submittedPayload&&submittedPayload!==fingerprint)requestKey=crypto.randomUUID().replaceAll('-','')
  submittedPayload=fingerprint
  const headers={'Idempotency-Key':requestKey}
  if(groupAccess.enabled){if(!ownerGroup.value)throw new Error('소유 그룹을 선택하세요.');headers['X-Remu-Group']=ownerGroup.value;headers['X-Remu-View-Group']=ownerGroup.value;headers['X-Remu-Visibility']=visibility.value}
  if(targetNode.value)headers['X-Remu-Target-Node']=targetNode.value
  if (count > 1) {
    const results = await Promise.allSettled(names.map((vmName, index) => remu('vms', {
      method:'POST', body:{...body,name:vmName}, headers:{...headers,'Idempotency-Key':`${requestKey}-${index+1}`}
    })))
    const failed = results.flatMap((result,index)=> result.status === 'rejected' ? [`${names[index]}: ${result.reason?.message || String(result.reason)}`] : [])
    if (failed.length) throw new Error(`${count-failed.length}/${count}대 생성 요청 접수. ${failed.join(' / ')}. 같은 설정으로 다시 시도하면 이미 접수된 VM은 중복 생성되지 않습니다.`)
    dirty.value=false;busy.value=false
    if(groupAccess.enabled)groupAccess.selected=ownerGroup.value
    router.replace('/vms')
    return
  }
  const result=await remu('vms',{method:'POST',body,headers})
  cloudPassword.value=''
  dirty.value=false;busy.value=false
  if(groupAccess.enabled)groupAccess.selected=ownerGroup.value
  router.replace('/vms/'+result.id)
}catch(e){error.value=e.message;await nextTick();dialog.value?.querySelector('.creation-error')?.scrollIntoView({block:'nearest'})}finally{busy.value=false}}
</script>
<template>
  <dialog ref="dialog" class="modal vm-create-dialog" aria-labelledby="vm-create-title" @cancel.prevent="close">
    <div class="panel-head">
      <h2 id="vm-create-title">VM 생성</h2>
      <div class="actions">
        <button type="button" class="button small" aria-haspopup="dialog" @click="emit('open-assistant')">에이전트</button>
        <button type="button" class="icon-button" aria-label="닫기" :disabled="busy" @click="close">×</button>
      </div>
    </div>
    <p v-if="error" class="error-banner creation-error" role="alert">{{error}}</p>
    <div class="wizard-steps" aria-label="VM 생성 단계"><button v-for="(label,index) in steps" :key="label" class="wizard-step" :class="{active:step===index,complete:index<step}" :aria-current="step===index?'step':undefined" :disabled="busy" type="button" @click="goStep(index)"><span>{{index+1}}</span>{{label}}</button></div><form ref="formRef" class="form-layout" novalidate @input.capture="markDirty" @change.capture="markDirty" @submit.prevent="submit"><datalist id="raw-seeds"><option v-for="item in bootFiles(bootChoices,'seed')" :key="item.name" :value="item.path">{{item.display_name}} · {{item.node}}</option></datalist>
      <div class="form-main">
        <section v-if="groupAccess.enabled" v-show="step===0" data-step="0" class="panel padded"><h2>소유권 및 공개 범위</h2><div class="field-grid"><label>소유 그룹<select v-model="ownerGroup" required :disabled="busy"><option value="">그룹 선택</option><option v-for="group in groupAccess.groups" :key="group.id" :value="group.id">{{group.name}}</option></select></label><label>공개 범위<select v-model="visibility"><option value="private">개인 전용</option><option value="group">그룹 공유</option><option value="public">공개</option></select></label></div><QuotaSummary :quota="groupQuota" :requested="requestedQuota"/><PublicationPreview :name="previewName" :visibility="visibility"/></section>
        <section v-show="step===0" data-step="0" class="panel padded">
          <h2>생성 방식</h2>
          <label>VM 이름<input v-model.trim="name" required maxlength="128" placeholder="web-01"></label>
          <div class="creation-modes">
            <button v-for="[key,label] in compatibleModes" :key="key" class="button mode-button" :aria-pressed="mode===key" type="button" @click="chooseMode(key)">{{label}}</button>
            <button class="button mode-button" type="button" @click="containerDialog.open()">컨테이너 이미지</button>
            <button class="button mode-button" type="button" @click="openJSON">API 요청 JSON</button>
          </div>
          <details class="reuse-panel" :open="!!route.query.reuse">
            <summary>기존 VM 설정 재사용</summary>
            <div class="actions"><select v-model="reuseChoice" aria-label="재사용할 VM"><option value="">VM 선택</option><option v-if="reuseChoice&&!reuseVMs.some(vm=>vm.id===reuseChoice)" :value="reuseChoice">{{reuseChoice}}</option><option v-for="vm in reuseVMs" :key="vm.id" :value="vm.id">{{vm.display_name||vm.name}} · {{vm.node}}</option></select><button class="button" type="button" :disabled="!reuseChoice||reuseBusy" @click="reuseConfiguration">설정 가져오기</button></div>
            <p v-if="reuseNotice" class="muted" role="status">{{reuseNotice}}</p>
          </details>
        </section>
        <section v-show="step===2" data-step="2" class="panel padded">
          <h2>{{source==='snapshot'?'스냅샷 원본':'부팅 원본 및 디스크'}}</h2>
          <div v-if="source==='disk'" class="field-grid">
            <label v-if="mode==='custom'&&!arm64" class="wide"><input v-model="overlayEnabled" type="checkbox"> 영구 RAW 오버레이 만들기</label>
            <template v-if="overlayEnabled">
              <label>원본 노드<select v-model="targetNode" required>
                <option value="">노드 선택</option>
                <option v-for="n in targetNodes" :key="n.name" :value="n.name">{{n.name}} · {{architectureLabel(nodeArchitecture(n))}}</option>
              </select></label>
              <label>원본 RAW 디스크<select v-model="overlayBase" required :disabled="!targetNode||loadingBases||!overlayImages.length">
                <option value="">디스크 선택</option>
                <option v-for="image in overlayImages" :key="image.name" :value="image.name">{{image.name}} · {{(image.size_bytes/bytesPerGiB).toFixed(1)}} GiB · {{volumeArchitectureLabel(image,'raw',rawSourceNode)}}{{ image.overlay_base ? ' · 오버레이' : '' }}</option>
              </select></label>
              <label v-if="selectedBase">가상 디스크 용량 (GiB)
                <input v-model.number="overlaySizeGiB" type="number" :min="baseSizeGiB" max="128" step="any" required>
                <small>원본 용량부터 128 GiB까지 지정할 수 있습니다.</small>
              </label>
              <p v-if="baseError" class="error wide" role="alert">{{baseError}}</p>
              <p v-else-if="loadingBases" class="muted wide" role="status">원본 RAW 디스크를 불러오는 중…</p>
              <p v-else-if="targetNode&&!overlayImages.length" class="muted wide">이 노드에 원본으로 사용할 RAW 이미지가 없습니다.</p>
              <p v-if="selectedBase?.overlay_base" class="muted wide">원본을 사용 중인 VM을 먼저 중지하세요. 자식 디스크가 있는 동안 원본 오버레이는 읽기 전용입니다.</p>
              <p v-else class="muted wide">VM이 변경한 블록만 별도 디스크에 저장하며 중지 후에도 보존됩니다.</p>
            </template>
            <template v-if="!overlayEnabled&&!creatingDisk">
               <label>부팅 파일 원본 노드<select v-model="sourceNode"><option value="">배치 노드의 파일 사용</option><option v-for="n in sourceNodes" :key="n.name" :value="n.name">{{n.name}} · {{architectureLabel(nodeArchitecture(n))}}</option></select></label>
               <label>관리형 RAW 부트 디스크<select v-model="disk" :disabled="!compatibleRawChoices.length"><option value="">직접 입력 / 선택 안 함</option><option v-for="image in compatibleRawChoices" :key="image.name" :value="image.path">{{image.display_name||image.name}} · {{bytes(image.size_bytes)}} · {{volumeArchitectureLabel(image,'raw',rawSourceNode)}}</option></select><small v-if="rawSourceNode&&!compatibleRawChoices.length">이 아키텍처에서 선택할 수 있는 RAW 디스크가 없습니다.</small></label>
               <p v-if="rawSourceNode?.vm_disabled && disk && targetNode" class="muted wide">{{sourceNode}}의 원본을 {{targetNode}}에 VM 전용 디스크로 복사해 부팅합니다.</p>
               <p v-if="rawChoicesError" class="muted wide">RAW 목록 조회 실패 · {{rawChoicesError}}</p>
             </template>
             <label v-if="!overlayEnabled&&!creatingDisk">{{arm64?'RAW 부트 디스크 경로':'부트 디스크 경로 또는 RBD URI'}}<input v-model="disk" :placeholder="arm64?'/var/lib/remu/volumes/arm64.raw':'/srv/remu/alpine.img 또는 rbd:pool/image'"></label>
            <label v-if="!arm64&&!overlayEnabled&&!creatingDisk">관리형 RBD 부트 이미지<select v-model="disk"><option value="">직접 입력 / 선택 안 함</option><option v-for="image in compatibleRbd" :key="image.uri" :value="image.uri">{{image.name}} · {{(image.size_bytes/1073741824).toFixed(1)}} GiB · {{volumeArchitectureLabel(image,'rbd')}}</option></select></label>
            <details class="wide advanced-fields" :open="!!kernel || !!initrd">
              <summary>커널 및 initrd 직접 부팅</summary>
              <div class="field-grid">
                <label>커널
                  <select v-model="kernel">
                    <option value="">선택 안 함</option>
                    <option v-if="kernel && !bootFiles(bootChoices,'kernel').some(item=>item.path===kernel)" :value="kernel">{{kernel}}</option>
                    <option v-for="item in bootFiles(bootChoices,'kernel')" :key="item.name" :value="item.path">{{item.display_name||item.name}} · {{rawFormat(item)}}</option>
                  </select>
                  <input v-if="!groupAccess.enabled" v-model.trim="kernel" placeholder="커널 경로 직접 입력">
                </label>
                <label>initrd
                  <select v-model="initrd">
                    <option value="">선택 안 함</option>
                    <option v-if="initrd && !bootFiles(bootChoices,'initrd').some(item=>item.path===initrd)" :value="initrd">{{initrd}}</option>
                    <option v-for="item in bootFiles(bootChoices,'initrd')" :key="item.name" :value="item.path">{{item.display_name||item.name}} · {{rawFormat(item)}}</option>
                  </select>
                  <input v-if="!groupAccess.enabled" v-model.trim="initrd" placeholder="initrd 경로 직접 입력">
                </label>
                <label class="wide">커널 인수<input v-model="append" placeholder="직접 커널 부팅에서만 사용"></label>
              </div>
              <small v-if="!rawSourceNode">배치 노드 또는 부팅 파일 원본 노드를 선택하세요.</small>
            </details>
            <label v-if="!usingOverlay">새 RAW 디스크 용량 (GiB)<input v-model.number="createDisk" type="number" min="0" max="128"></label>
            <label v-if="creatingDisk" class="wide">새 RAW 디스크 경로<input v-model.trim="newDiskPath" :placeholder="suggestedDiskPath"><small>비워두면 {{suggestedDiskPath}}에 생성합니다.</small></label>
            <template v-if="!arm64">
              <label>CD-ROM ISO 경로<input v-model="cdrom" placeholder="/var/lib/remu/iso/installer.iso"></label>
              <label>공유 ISO<select v-model="cdrom"><option value="">없음 / 직접 입력</option><option v-for="image in compatibleIso" :key="image.name" :value="image.path">{{image.name}} · {{(image.size_bytes/1048576).toFixed(1)}} MiB · {{volumeArchitectureLabel(image,'iso')}}</option></select></label>
              <label>Seed 이미지<input v-model="seed" list="raw-seeds" placeholder="/srv/remu/seed.iso" :disabled="cloudInitEnabled"></label>
              <label v-if="!usingOverlay" class="wide">RBD 데이터 디스크 URI (줄마다 하나, 최대 7개)<textarea v-model="dataDisks" rows="2" placeholder="rbd:remu-vm/data-1"></textarea></label>
              <label v-if="!usingOverlay">관리형 RBD 데이터 디스크<select :disabled="!availableDataDisks.length||selectedDataDisks.length>=7" @change="addDataDisk"><option value="">데이터 디스크 추가</option><option v-for="image in availableDataDisks" :key="image.uri" :value="image.uri">{{image.name}} · {{bytes(image.size_bytes)}} · {{volumeArchitectureLabel(image,'rbd')}}</option></select></label>
              <p class="muted wide">CD-ROM에서 설치하려면 부팅 순서를 CD-ROM으로 지정합니다.</p>
            </template>
          </div>
          <div v-else class="field-grid">
            <label>스냅샷 ID
              <select v-model="snapshotChoice" :required="!advanced" :disabled="loadingSnapshots || !snapshots.length">
                <option value="" disabled>완료된 스냅샷 선택</option>
                <option v-for="item in snapshots" :key="snapshotKey(item)" :value="snapshotKey(item)">
                  {{ item.id }} · {{ item.node }}{{ item.vm_name ? ` · ${item.vm_name}` : '' }}
                </option>
              </select>
            </label>
            <label>원본 노드
              <input :value="selectedSnapshot?.node || ''" placeholder="스냅샷 선택 시 표시" readonly>
            </label>
            <label v-if="selectedSnapshot?.cuda_memory_clone_available" class="wide">복제 방식
              <select v-model="snapshotMemoryClone">
                <option :value="true">CUDA 전체 실행 상태 복제</option>
                <option :value="false">디스크 템플릿으로 새로 부팅</option>
              </select>
              <small v-if="usingMemoryClone">원본 노드에서 RAM, CPU, CUDA 객체 및 VRAM 상태를 복원합니다. VM별 루트 디스크와 VRAM은 독립적이며 네트워크는 비활성화됩니다.</small>
            </label>
            <label v-if="usingMemoryClone&&!advanced">생성할 VM 대수<input v-model.number="cloneCount" type="number" min="1" max="32" step="1" required><small v-if="cloneCount>1">VM 이름 뒤에 -01, -02 등의 번호가 추가됩니다.</small></label>
            <div v-if="snapshotsError" class="actions wide">
              <p class="error" role="alert">스냅샷 목록을 불러오지 못했습니다. {{ snapshotsError }}</p>
              <button class="button small" type="button" @click="loadSnapshots">다시 불러오기</button>
            </div>
            <p v-else-if="loadingSnapshots" class="muted wide" role="status">스냅샷 목록을 불러오는 중…</p>
            <p v-else-if="!snapshots.length" class="muted wide">선택할 수 있는 완료된 스냅샷이 없습니다.</p>
            <p v-else-if="linkedSnapshot && !selectedSnapshot" class="muted wide">링크의 스냅샷을 사용할 수 없습니다. 목록에서 다른 스냅샷을 선택하세요.</p>
          </div>
        </section>
        <section v-show="step===3" data-step="3" class="panel padded">
          <h2>네트워크 및 접속</h2>
          <div class="field-grid"><label>LAN<select v-model="lan" :disabled="noNetwork||usingMemoryClone"><option v-for="n in networks" :key="n.name" :value="n.name">{{n.name}} ({{n.cidr}})</option></select></label></div>
          <label class="inline-check"><input v-model="noNetwork" type="checkbox" :disabled="usingMemoryClone"> 네트워크 없음</label>
          <p class="muted">VM 생성 후 상세의 네트워크 탭에서 포트 포워딩과 인그레스를 연결할 수 있습니다.</p>
        </section>
        <section v-if="dockerEnvRows || dockerEnvError" v-show="step===3" data-step="3" class="panel padded">
          <h2>Docker 환경 변수</h2>
          <p v-if="dockerEnvError" class="error-banner" role="alert">{{ dockerEnvError }}</p>
          <template v-if="dockerEnvRows">
            <p class="muted">이미지의 환경 변수를 불러왔습니다. 여기서 변경한 값은 이 VM에 적용됩니다.</p>
            <ContainerEnvironment v-model="dockerEnvRows" />
          </template>
        </section>
        <section v-if="source==='disk'&&!arm64" v-show="step===3" data-step="3" class="panel padded">
          <h2>자동 실행</h2>
          <p v-if="startupError" class="error-banner" role="alert">{{ startupError }}</p>
          <p v-if="startupLoading" class="muted">디스크의 실행 설정을 불러오는 중…</p>
          <AutostartFields v-else v-model="startup" />
        </section>
        <section v-if="source==='disk'&&!arm64" v-show="step===3" data-step="3" class="panel padded">
          <h2>cloud-init</h2>
          <label><input v-model="cloudInitEnabled" type="checkbox" :disabled="Boolean(seed)"> 기본 계정 로그인 설정</label>
          <p v-if="seed" class="muted">직접 지정한 Seed 이미지가 연결되어 있습니다.</p>
          <template v-if="cloudInitEnabled">
            <p class="muted">cloud-init이 설치된 이미지의 기본 계정에 적용됩니다. Rocky Linux의 기본 계정은 <code>rocky</code>입니다.</p>
            <div class="field-grid">
              <label>기본 계정 비밀번호
                <input v-model="cloudPassword" type="password" autocomplete="new-password" maxlength="128" placeholder="설정하지 않음">
              </label>
              <label>SSH 공개키
                <select v-model="cloudKey" aria-label="SSH 공개키" :disabled="loadingKeys">
                  <option :value="0">선택 안 함</option>
                  <option v-for="key in sshKeys" :key="key.id" :value="key.id">{{ key.name }} · {{ key.key_type }}</option>
                </select>
              </label>
            </div>
            <label><input v-model="sshPasswordAuth" type="checkbox" :disabled="!cloudPassword"> SSH 비밀번호 로그인 허용</label>
            <p v-if="sshKeysError" class="error" role="alert">{{ sshKeysError }}</p>
            <div class="actions">
              <RouterLink class="button small" to="/settings/ssh-keys" target="_blank" rel="noopener">SSH 키 관리</RouterLink>
              <button class="button small" type="button" :disabled="loadingKeys" @click="loadSSHKeys">키 목록 새로고침</button>
            </div>
          </template>
        </section>
        <section v-show="step===1" data-step="1" class="panel padded">
          <h2>컴퓨팅 및 배치</h2>
          <div class="field-grid">
            <label>CPU 아키텍처<select v-model="architecture" :disabled="usingMemoryClone"><option v-for="value in architectures" :key="value" :value="value">{{architectureLabel(value)}}</option></select></label>
            <label v-if="usingMemoryClone">배치 노드<input :value="selectedSnapshot.node" readonly></label>
            <label v-else>배치 노드<select v-model="targetNode" :required="overlayEnabled"><option value="">자동 배치</option><option v-for="n in targetNodes" :key="n.name" :value="n.name">{{n.name}} · {{architectureLabel(nodeArchitecture(n))}}</option></select></label>
            <template v-if="source==='disk'">
              <label>vCPU<input v-model.number="cpus" type="number" min="1" :max="arm64?8:16" required></label>
              <label>메모리 (MiB)<input v-model.number="memory" type="number" min="256" max="65536" required></label>
            </template>
          </div>
          <p v-if="source==='snapshot'" class="muted">스냅샷의 CPU 및 메모리 설정을 사용합니다.</p>
          <template v-if="source==='disk'">
            <p v-if="arm64" class="muted">ARM64 VM은 UEFI RAW 디스크 또는 직접 커널 부팅과 시리얼 콘솔을 사용합니다.</p>
            <label v-else class="inline-check"><input v-model="graphics" type="checkbox"> 그래픽 화면·키보드·마우스</label>
            <GpuFields v-if="!arm64" v-model="gpuDevices" v-model:dxg-proxy="dxgProxy" v-model:dxg-vram-max-mib="dxgVramMaxMib" v-model:dxg-vram-fixed-mib="dxgVramFixedMib" :dxg-available="nodeDxg" :cuda-proxy="selectedTargetNode?.gpu_proxy?.backend==='cuda'" :devices="nodeGpus" :node="targetNode"/>
            <label v-else-if="nodeDxg" class="inline-check"><input v-model="dxgProxy" type="checkbox"> CUDA GPU 프록시{{cudaDevices(selectedTargetNode).length?' · '+cudaDevices(selectedTargetNode).map(gpu=>gpu.name).join(', '): ''}}</label>
            <details class="advanced-fields">
              <summary>그래픽, 부팅 및 장치 고급 설정</summary>
              <div class="field-grid">
                <label v-if="!arm64&&graphics">VRAM (MiB)<select v-model.number="vram"><option :value="16">16</option><option :value="32">32</option><option :value="64">64</option></select></label>
                <label v-if="!arm64&&graphics">최대 해상도<select v-model="maxResolution"><option v-for="[size] in availableResolutions" :key="size" :value="size">{{size.replace('x',' × ')}}</option></select></label>
                <label v-if="!arm64">펌웨어<select v-model="firmware"><option value="uefi">UEFI</option><option value="bios">BIOS</option></select></label>
                <label v-if="!arm64">디스크 컨트롤러<select v-model="diskController"><option value="virtio-blk">VirtIO 블록</option><option value="ide">IDE</option></select></label>
                <label v-if="!arm64">부팅 순서<select v-model="order"><option value="disk">디스크</option><option value="cdrom">CD-ROM</option></select></label>
                <label v-if="!arm64">NIC<select v-model="nic"><option value="virtio-net">VirtIO 네트워크</option><option value="rtl8139">RTL8139</option></select></label>
              </div>
              <div class="checks"><template v-if="!arm64"><label><input v-model="serialLog" type="checkbox"> 추가 시리얼 로그 (ttyS1)</label><label v-if="!usingOverlay"><input v-model="fastBoot" type="checkbox"> 빠른 부팅</label><label><input v-model="freePages" type="checkbox" :disabled="gpuDevices.length || dxgProxy"> 빈 페이지 회수</label><label><input v-model="memoryStats" type="checkbox"> 메모리 통계</label><label><input v-model="debugFirmware" type="checkbox"> 펌웨어 디버그</label><label><input v-model="fileTransfer" type="checkbox"> 로컬 파일 전송 장치 (스냅샷 제한)</label></template><label><input v-model="guestAgent" type="checkbox"> Guest Agent · 프로세스 조회{{arm64?' 및 메모리 계측':' 및 디스크 핫플러그'}} (스냅샷 제한)</label></div>
            </details>
          </template>
        </section>
        <section v-if="source==='disk'&&!arm64" v-show="step===2" data-step="2" class="panel padded">
          <h2>CephFS 공유 폴더</h2><label><input v-model="shared" type="checkbox"> 공유 폴더 연결</label>
          <label v-if="shared" class="storage-share-label">CephFS 공유 폴더<select v-model="shareExport"><option v-if="!groupAccess.enabled" value="remu-share">기존 공용 루트 (remu-share)</option><option v-for="item in compatibleShares" :key="item.export" :value="item.export">{{item.name}} · {{volumeArchitectureLabel(item,'cephfs')}}</option></select></label>
          <label v-if="shared" class="storage-share-label">게스트 마운트 경로<input v-model.trim="shareMountPath" maxlength="1024" placeholder="/mnt/remu-share"><small>부팅 시 자동으로 마운트합니다. 일반 Linux에서는 cloud-init이 필요합니다.</small></label>
          <label v-if="shared && shareMountPath" class="storage-share-label">공유 그룹에 추가할 게스트 사용자<textarea v-model="shareGroupUsers" rows="2" placeholder="nginx, deploy"></textarea><small>쉼표나 줄바꿈으로 구분하세요. 게스트에 없는 계정은 건너뜁니다.</small></label>
        </section>
        <section v-show="step===4" data-step="4" class="panel padded">
          <h2>생성 설정 검토</h2>
          <dl class="review-list">
            <div><dt>이름</dt><dd>{{previewName||'입력 필요'}}</dd></div>
            <div v-if="groupAccess.enabled"><dt>소유 그룹 · 공개 범위</dt><dd>{{groupAccess.groups.find(group=>group.id===ownerGroup)?.name||'선택 필요'}} · {{({private:'개인 전용',group:'그룹 공유',public:'공개'})[visibility]}}</dd></div>
            <div><dt>컴퓨팅</dt><dd>{{requestedQuota.cpus??'미확정'}} vCPU · {{requestedQuota.memory_mib==null?'미확정':bytes(requestedQuota.memory_mib*1048576)}}</dd></div>
            <div><dt>CPU 아키텍처</dt><dd>{{architectureLabel(advancedBody?.boot?.architecture||architecture)}}</dd></div>
            <div><dt>원본</dt><dd>{{source==='snapshot'?selectedSnapshot?.id||'선택 필요':bootDisk||cdrom||kernel||'선택 필요'}}</dd></div>
            <div v-if="source==='disk'&&cdrom"><dt>설치 ISO</dt><dd>{{cdrom}}</dd></div>
            <div v-if="source==='disk'&&creatingDisk"><dt>새 RAW 용량</dt><dd>{{createDisk}} GiB</dd></div>
            <div v-if="source==='disk'&&shared"><dt>공유 폴더</dt><dd>{{shareExport}} · {{shareMountPath}}</dd></div>
            <div v-if="source==='disk'&&cloudInitEnabled"><dt>로그인 초기 설정</dt><dd>cloud-init · {{[cloudPassword?'비밀번호':'',cloudKey?'SSH 키':''].filter(Boolean).join(' · ')||'선택 필요'}}</dd></div>
            <div><dt>배치</dt><dd>{{targetNode||'자동 배치'}} · {{architectureLabel(architecture)}}</dd></div>
            <div><dt>LAN</dt><dd>{{noNetwork?'네트워크 없음':lan}}</dd></div>
            <div><dt>GPU</dt><dd>{{gpuDevices.join(', ')||(dxgProxy?proxyLabel(selectedTargetNode)||'GPU 프록시':'사용 안 함')}}</dd></div>
          </dl>
          <details class="advanced-fields" :open="advanced">
            <summary>API 요청 JSON</summary>
            <label class="inline-check"><input v-model="advanced" type="checkbox"> JSON 직접 편집</label>
            <textarea v-if="advanced" v-model="raw" class="code-input" rows="18" spellcheck="false"></textarea><pre v-else class="json-view">{{JSON.stringify(payload,null,2)}}</pre>
          </details>
          <p class="muted">원본 복사 또는 복원은 시간이 걸릴 수 있습니다. 생성 요청의 진행 상태는 작업 센터에서 확인할 수 있습니다.</p>
        </section>
      </div>
      <aside class="form-side"><div class="panel padded sticky">
        <h2>{{name||'새 가상 머신'}}</h2><p class="muted">{{steps[step]}} · {{targetNode||'자동 배치'}}</p>
        <QuotaSummary :quota="groupQuota" :requested="requestedQuota"/>
        <details class="advanced-fields" :open="step===4"><summary>배치 후보 노드 {{placementPreview.length}}개</summary>
          <div v-if="!placementPreview.length" class="muted">배치할 준비 노드가 없습니다.</div>
          <div v-for="{node,insufficient,unknown} in placementPreview" :key="node.name" class="placement-node"><strong>{{node.name}} · {{architectureLabel(nodeArchitecture(node))}}</strong><span :class="['badge',insufficient.length||unknown?'warn':'good']">{{insufficient.length?'가용량 부족':unknown?'일부 확인 필요':'가용량 충족'}}</span><small>{{node.available?.cpus??'—'}} vCPU · {{node.available?.memory_mib!=null?bytes(node.available.memory_mib*1048576):'—'}} · {{bytes(node.available?.disk_bytes)}}</small></div>
        </details>
        <div class="wizard-actions">
          <button class="button" type="button" :disabled="busy" @click="close">취소</button>
          <button v-if="step>0" class="button" :disabled="busy" type="button" @click="goStep(step-1)">이전</button>
          <button class="primary" :disabled="busy||reuseBusy||choicesLoading" type="submit">{{busy?'생성 중…':choicesLoading?'목록 조회 중…':step<4?'다음':requestedInstances>1?'VM '+requestedInstances+'대 생성':'VM 생성'}}</button>
        </div>
      </div></aside>
    </form>
  </dialog>
  <ContainerVMCreate ref="containerDialog" @submitted="dirty=false;router.replace('/operations')"/>
</template>

<style scoped>
.vm-create-dialog {
  width: min(1120px, calc(100% - 32px));
  max-height: 92dvh;
  padding: clamp(12px, 3vw, 24px);
  background: #f4f6f9;
  overscroll-behavior: contain;
}
.vm-create-dialog h2 { margin: 0; font-size: 18px; }
.vm-create-dialog .panel-head { border-color: #dce4ed; }
.vm-create-dialog :deep(.form-main label) { margin-top: 0; }
@media (max-width: 1000px) {
  .vm-create-dialog .form-side { position: sticky; bottom: 0; z-index: 2; }
  .vm-create-dialog .wizard-actions button { padding-inline: 6px; }
  .vm-create-dialog .form-side > .panel { margin-bottom: 0; padding: 14px; }
  .vm-create-dialog .form-side .advanced-fields, .vm-create-dialog .form-side .quota-summary { display: none; }
}
</style>
