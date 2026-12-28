<script setup>
import EditorDialog from '../components/EditorDialog.vue'
import { inject, computed, nextTick, onMounted, onUnmounted, ref, watch } from 'vue'
import { remu, request, cachedRemu, groupAccess, canCreate, canResource, resourceLabel, matchesOwnership } from '../api'
import { isoUpload, isoUploadBusy, uploadIso } from '../isoUpload'
import { qcow2Import, qcow2ImportBusy, startQCOW2Import, qcow2ImportBytes } from '../qcow2Import'
import { architectureLabel, dockerArchitectures, nodeArchitecture, rawBootTarget, supportsArchitecture, volumeArchitectureLabel } from '../architecture'
import { containerJobs, submitContainerJob } from '../containerJobs'
import StorageVMs from '../components/StorageVMs.vue'
import VolumeFiles from '../components/VolumeFiles.vue'
import InitrdEditor from '../components/InitrdEditor.vue'
import MoreActions from '../components/MoreActions.vue'
import { fileSize, volumeBusy } from '../volumeFiles'
import { isRawDisk, rawFormat, rawUpload, uploadRawFiles } from '../rawFiles'
import StorageActions from '../components/StorageActions.vue'
import QuotaSummary from '../components/QuotaSummary.vue'
import PublicationPreview from '../components/PublicationPreview.vue'
import { useSnapshotDemand } from '../snapshotDemand'
import { routerViewLocationKey, useRouter } from 'vue-router'
import { useAssistantEditor } from '../assistantEditor'
const assistantEditor = useAssistantEditor()

const route = inject(routerViewLocationKey), router=useRouter()
const cachedNodes=cachedRemu('nodes'), nodesReady=ref(cachedNodes!==undefined)
const nodes = ref(cachedNodes??[]), status = ref(cachedRemu('cluster/status')??null), node = ref(String(route.value.query.node||qcow2Import.value?.node||nodes.value[0]?.name||''))
const selectedStorageNode=computed(()=>nodes.value.find(item=>item.name===node.value))
const cachedRaw = node.value ? cachedRemu(`storage/raw/${encodeURIComponent(node.value)}`) : undefined
const cachedRbd = cachedRemu('storage/rbd'), cachedShares = cachedRemu('storage/cephfs'), cachedIso = cachedRemu('storage/iso')
const raw = ref(cachedRaw??[]), rbd = ref(cachedRbd??[]), shares = ref(cachedShares??[]), iso = ref(cachedIso??[])
const error = ref(''), loadError=ref(''), notice = ref(''), busy = ref(false)
const listReady = ref({raw:cachedRaw!==undefined,rbd:cachedRbd!==undefined,cephfs:cachedShares!==undefined,iso:cachedIso!==undefined})
const listErrors = ref({})
const attachments = ref(cachedRemu('storage/attachments')??[]), attachmentError = ref('')
let attachmentTimer, attachmentRequest
let inventoryRound=0,rawRound=0
const listRounds={}
const tab = ref(['raw','rbd','cephfs','iso'].includes(route.value.query.kind)?route.value.query.kind:'raw')
watch(()=>route.value.query.kind,kind=>{if(['raw','rbd','cephfs','iso'].includes(kind))tab.value=kind;else tab.value='raw'})
watch(()=>route.value.query.node,value=>{if(value)node.value=String(value)})
const search=computed({get:()=>String(route.value.query.q||''),set:value=>router.replace({query:{...route.value.query,q:value||undefined}})})
const visibleItems=(items,kind)=>items.filter(item=>(route.value.query.vm||matchesOwnership(item))&&
  (!route.value.query.resource||item.id===route.value.query.resource||item.name===route.value.query.resource||item.display_name===route.value.query.resource||`${node.value}/${item.name}`===route.value.query.resource)&&
  (!route.value.query.vm||attachedVMs(kind,kind==='rbd'?item.uri:kind==='cephfs'?item.export:item.path)?.some(attachment=>attachment.vm_id===route.value.query.vm))&&
  [item.display_name,item.name,item.path,item.uri,item.export,item.format,item.kind].some(value=>String(value||'').toLowerCase().includes(search.value.toLowerCase())))
const storageTabs = [['raw', 'RAW'], ['rbd', 'RBD'], ['cephfs', 'CephFS'], ['iso', 'ISO']]
const rawUploads = ref([]), uploadingName = ref('')
const uploadLocked = computed(() => busy.value || (creation.value === 'upload' && rawUploads.value.some(row => row.uploaded)))
const resizing = ref(null), newSize = ref(8)
const fileTarget = ref(null)
const editingInitrd = ref(null)
function editInitrd(item) {
  const name = item.display_name || item.name
  editingInitrd.value = { item: { ...item, name }, path: name, url: path('raw', item.name) + '/boot' }
}
async function savedInitrd(result) {
  editingInitrd.value = null
  notice.value = result.copy ? result.display_name + ' 파일로 저장했습니다. VM 부팅 설정에서 편집본을 선택할 수 있습니다.' : result.display_name + ' 파일을 다시 압축해 저장했습니다.'
  await loadRaw(true)
}
function browse(kind, item) {
  const location = kind === 'raw' ? 'RAW · ' + node.value : 'RBD'
  fileTarget.value = { endpoint: path(kind, item.name), title: location + ' · ' + (item.display_name || item.name) }
}
const createDialog = ref(null), creation = ref(''), createError = ref('')
const createName = ref(''), createSize = ref(8), createFile = ref(null)
const createGroup=ref(groupAccess.selected), createVisibility=ref('private'), createNode=ref('')
const createNodes=ref([]), createRaw=ref([]), createQuota=ref(null), createQCOW2=ref(false)
const createRbd=ref([]), rbdCloneFrom=ref('')
let nodeOptionsVersion=0, rawOptionsVersion=0
const localCreation=computed(()=>['raw','overlay','docker','qcow2','upload'].includes(creation.value))
const createHeaders=()=>createGroup.value?{'X-Remu-Group':createGroup.value,'X-Remu-View-Group':createGroup.value,'X-Remu-Visibility':createVisibility.value}:{}
const creationPath=name=>`storage/raw/${encodeURIComponent(createNode.value)}/${encodeURIComponent(name)}`
const qcow2Bytes=ref(null)
watch(createFile, async (file, _, onCleanup) => {
  qcow2Bytes.value = null
  let cancelled = false
  onCleanup(() => { cancelled = true })
  if (creation.value !== 'qcow2') return
  try {
    const size = await qcow2ImportBytes(file)
    if (!cancelled) qcow2Bytes.value = size
  } catch { /* Invalid files will be rejected by the controller. */ }
})
const creationRequest=computed(()=>({cpus:0,memory_mib:0,vms:0,disk_bytes:creation.value==='upload'?rawUploads.value.filter(row=>!row.uploaded).reduce((sum,row)=>sum+row.file.size,0):creation.value==='iso'?createFile.value?.size:creation.value==='qcow2'?qcow2Bytes.value:(createSize.value===''?(overlayType.value==='snapshot'?snapshotDemand.value?.disk_bytes:selectedRawBase.value?.size_bytes):Math.ceil(Number(createSize.value)*bytesPerGiB))}))
async function loadCreationNodes(){
  const version=++nodeOptionsVersion
  ++rawOptionsVersion
  createQuota.value=null;createNodes.value=[];createRaw.value=[];createRbd.value=[]
  if(groupAccess.enabled&&!createGroup.value){createNode.value='';return}
  try{
    const [list,quota,images]=await Promise.all([remu('nodes',{headers:createHeaders()}),createGroup.value?request(`/groups/${encodeURIComponent(createGroup.value)}/quota`):null,creation.value==='rbd'?remu('storage/rbd',{headers:createHeaders()}):[]])
    if(version!==nodeOptionsVersion)return
    createQuota.value=quota
    createRbd.value=images.filter(item=>!groupAccess.enabled||item.group_use===true)
    if(!createRbd.value.some(item=>item.name===rbdCloneFrom.value))rbdCloneFrom.value=''
    createNodes.value=list.filter(n=>n.placement_allowed!==false&&n.state==='ready'&&!n.network_only&&
      (creation.value!=='overlay'||n.vm_disabled||nodeArchitecture(n)==='x86_64'))
    if(!createNodes.value.some(n=>n.name===createNode.value))createNode.value=createNodes.value.some(n=>n.name===node.value)?node.value:createNodes.value[0]?.name||''
    await loadCreationRaw()
  }catch(e){createError.value=e.message}
}
async function loadCreationRaw(){
  const version=++rawOptionsVersion
  createRaw.value=[];createQCOW2.value=false;rawBase.value='';snapshotChoice.value='';snapshots.value=[]
  if(!localCreation.value||!createNode.value)return
  try{
    const [images,support]=await Promise.all([remu(`storage/raw/${encodeURIComponent(createNode.value)}`,{headers:createHeaders()}),remu(`storage/raw/${encodeURIComponent(createNode.value)}/qcow2/capabilities`,{headers:createHeaders()}).catch(()=>({supported:false}))])
    if(version!==rawOptionsVersion)return
    createRaw.value=images.filter(item=>!groupAccess.enabled||item.group_use===true)
    createQCOW2.value=support.supported===true
    if(overlayType.value==='snapshot')await loadSnapshots()
  }catch(e){createError.value=e.message}
}
watch(createGroup,()=>{if(creation.value)loadCreationNodes()})
watch(createNode,()=>{if(creation.value)loadCreationRaw()})
const defaultSharePermissions = { uid: 1000, gid: 1000, mode: '2770' }
const sharePermissions = ref({ ...defaultSharePermissions })
const dockerImage = ref(''), dockerEnv = ref(''), dockerArchitecture = ref('amd64')
const overlayType = ref('raw'), rawBase = ref(''), snapshotChoice = ref('')
const snapshots = ref([]), snapshotsLoading = ref(false), snapshotsError = ref('')
const qcow2Supported = ref(null), qcow2CheckError = ref('')
const createTitles = { raw: 'RAW 생성', upload: 'RAW 파일 업로드', overlay: '오버레이 생성', docker: 'Docker 이미지 가져오기', qcow2: 'QCOW2 가져오기', rbd: 'RBD 생성', cephfs: '폴더 생성', iso: 'ISO 업로드' }
const rawNamePattern = '[A-Za-z0-9_\\-]{1,48}', rbdNamePattern = '[A-Za-z0-9._\\-]{1,128}'
const canEdit = computed(() => canCreate())
const bytesPerGiB = 2 ** 30
const maxSizeGiB = 128
const gib = bytes => bytes == null ? '—' : (bytes / bytesPerGiB).toFixed(1) + ' GiB'
const rawBases = computed(() => (creation.value?createRaw.value:raw.value).filter(item => isRawDisk(item) && !item.overlay_base && supportsArchitecture(item,'raw','x86_64',creation.value?createNodes.value.find(n=>n.name===createNode.value):selectedStorageNode.value)))
const containerBaseNames = computed(() => dockerArchitecture.value === 'arm64'
  ? ['container-base-arm64', 'ubuntu-24.04-uki-base-arm64']
  : ['container-base', 'ubuntu-24.04-uki-base', 'ubuntu-oci-24-04-uki-base'])
const containerBase = computed(() => containerBaseNames.value
  .map(name => createRaw.value.find(item => (item.display_name||item.name) === name)).find(Boolean))
const dockerBootHost = computed(() => {
  const source = createNodes.value.find(item => item.name === createNode.value)
  if (!source?.vm_disabled) return null
  const target = rawBootTarget(source, dockerArchitectures[dockerArchitecture.value], createNodes.value)
  return createNodes.value.find(item => item.name === target)
})
watch(dockerArchitecture, (arch, previous) => {
  if (creation.value === 'docker' && dockerBootHost.value && createSize.value === (previous === 'arm64' ? 1 : 8)) {
    createSize.value = arch === 'arm64' ? 1 : 8
  }
})
watch(containerBase, base => {
  if (creation.value === 'docker' && base) {
    createSize.value = Math.max(Number(createSize.value), Math.ceil(base.size_bytes / bytesPerGiB))
  }
})
const selectedRawBase = computed(() => rawBases.value.find(item => item.name === rawBase.value))
const selectedRbdBase = computed(() => createRbd.value.find(item => item.name === rbdCloneFrom.value))
watch(selectedRbdBase, item => { if (item) createSize.value = Math.ceil(item.size_bytes / bytesPerGiB) })
const snapshotKey = item => `${item.node}/${item.id}`
const selectedSnapshot = computed(() => snapshots.value.find(item => snapshotKey(item) === snapshotChoice.value))
const snapshotDemand = useSnapshotDemand(selectedSnapshot, createGroup)
let snapshotOptionsVersion=0
const uploadCreation = computed(() => creation.value === 'iso' || creation.value === 'qcow2')
const vmLink = query => ({ path: '/vms/new', query })
function rawBootLink(item) {
  return vmLink({
    storage: 'raw', rawPath: item.path, rawNode: node.value,
    rawName: selectedStorageNode.value?.vm_disabled ? item.display_name || item.name : undefined,
    rawArchitecture: item.supported_architectures?.[0],
    rawOverlay: item.overlay_base && !selectedStorageNode.value?.vm_disabled ? '1' : undefined,
  })
}
function rawBootLabel(item) {
  if (!selectedStorageNode.value?.vm_disabled) return 'VM 부트로 사용'
  const host = rawBootTarget(selectedStorageNode.value, item.supported_architectures?.[0], nodes.value)
  return host ? 'VM 실행 · ' + host : 'VM 부트로 사용'
}
function canBootRaw(item) {
  if (!canResource(item, 'use_resource')) return false
  const host = selectedStorageNode.value
  return host?.vm_disabled ? item.supported_architectures?.length : supportsArchitecture(item, 'raw', nodeArchitecture(host), host)
}
const path = (kind, name) => kind === 'raw'
  ? `storage/raw/${encodeURIComponent(node.value)}/${encodeURIComponent(name)}`
  : `storage/${kind}/${encodeURIComponent(name)}`

const attachmentKey = (kind, path, node) => JSON.stringify([kind, path, kind === 'raw' ? node : ''])
const attachmentsByVolume = computed(() => {
  const volumes = new Map()
  for (const attachment of attachments.value) {
    const key = attachmentKey(attachment.kind, attachment.path, attachment.node)
    if (!volumes.has(key)) volumes.set(key, [])
    volumes.get(key).push(attachment)
  }
  return volumes
})
function attachedVMs(kind, path) {
  return attachmentsByVolume.value.get(attachmentKey(kind, path, node.value))
}

function loadAttachments() {
  if (!attachmentRequest) {
    attachmentRequest = remu('storage/attachments').then(items => {
      attachments.value = items
      attachmentError.value = ''
    }).catch(e => {
      attachments.value = []
      attachmentError.value = e.message
    }).finally(() => { attachmentRequest = null })
  }
  return attachmentRequest
}

async function load(fresh = false) {
  const round=++inventoryRound
  const inventory = !fresh
  const tasks = [
    remu('cluster/status', {inventory}).then(value=>{if(round===inventoryRound)status.value=value}),
    remu('nodes').then(value=>{
      if(round!==inventoryRound)return
      nodes.value=value.filter(item=>!item.network_only)
      nodesReady.value=true
      if (!nodes.value.some(item=>item.name===node.value)) node.value=nodes.value[0]?.name||''
      if (!node.value) listReady.value.raw=true
    }).catch(e=>{if(round===inventoryRound){nodesReady.value=true;if(!node.value)listReady.value.raw=true}throw e}),
    loadStorageList('rbd', rbd, inventory),
    loadStorageList('cephfs', shares, inventory),
  ]
  const results=await Promise.allSettled(tasks)
  if(round===inventoryRound)loadError.value=results.find(result=>result.status==='rejected')?.reason.message||''
}
async function loadStorageList(kind, target, inventory) {
  const round=listRounds[kind]=(listRounds[kind]||0)+1
  try { const items=await remu(`storage/${kind}`, {inventory}); if(round===listRounds[kind]){target.value=items;listErrors.value[kind]=''} }
  catch (e) { if(round===listRounds[kind]){target.value=[];listErrors.value[kind]=e.message} }
  finally { if(round===listRounds[kind])listReady.value[kind]=true }
}
async function loadRaw(fresh = false) {
  const round=++rawRound
  const selected = node.value
  listErrors.value.raw = ''
  if (!selected) { raw.value = []; listReady.value.raw=nodesReady.value; return }
  try {
    const images = await remu(`storage/raw/${encodeURIComponent(selected)}`, {inventory: !fresh})
    if (round===rawRound && node.value === selected) raw.value = images
  } catch (e) {
    if (round===rawRound && node.value === selected) { raw.value = []; listErrors.value.raw = e.message }
  } finally { if (round===rawRound && node.value === selected) listReady.value.raw=true }
}
function loadIso(fresh = false) {
  return loadStorageList('iso', iso, !fresh)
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
watch(node, selected => { const cached=selected?cachedRemu(`storage/raw/${encodeURIComponent(selected)}`):undefined; raw.value=cached??[]; listReady.value.raw=cached!==undefined; loadRaw(); loadQCOW2Support() }, { immediate: true })
watch(() => containerJobs.value.filter(job => job.node === node.value && ['complete','deleted'].includes(job.state)).map(job => job.id + job.state).join(','), () => { loadRaw(true); load(true); loadAttachments() })
watch(() => isoUpload.value?.phase, phase => { if (phase === 'complete') loadIso(true) })
watch(() => qcow2Import.value?.phase, phase => {
  if (phase === 'complete' && qcow2Import.value.node === node.value) loadRaw(true)
})
watch([creation, overlayType], ([kind, type]) => {
  if (kind === 'overlay' && type === 'snapshot' && !snapshots.value.length) loadSnapshots()
})
onMounted(() => {
  load()
  loadIso()
  loadAttachments()
  assistantEditor((mode, target) => {
    if (mode !== 'create' || !canEdit.value) return
    if (tab.value === 'raw') openCreate('upload')
    if (tab.value === 'cephfs' || tab.value === 'iso' && !isoUploadBusy.value) {
      openCreate(tab.value)
      createName.value = target || ''
    }
  })
  attachmentTimer = setInterval(()=>{if(!busy.value){load();loadRaw();loadIso();loadAttachments()}}, 10000)
})
onUnmounted(() => clearInterval(attachmentTimer))
async function change(action, success, closeDialog = false) {
  busy.value = true; error.value = ''; notice.value = ''
  try {
    await action()
    if (closeDialog) createDialog.value?.close()
    await Promise.all([load(true), loadRaw(true), loadIso(true), loadAttachments()]); notice.value = success
  } catch (e) {
    (closeDialog ? createError : error).value = e.message
  }
  finally { busy.value = false }
}
async function loadSnapshots() {
  const version=++snapshotOptionsVersion
  snapshotsLoading.value = true
  snapshotsError.value = ''
  try {
    const items = await remu('snapshots',{headers:createHeaders()})
    if(version!==snapshotOptionsVersion)return
    snapshots.value = items.filter(item => item.state === 'complete' && !item.system_managed && item.node===createNode.value && (!groupAccess.enabled||item.group_use===true))
  } catch (e) { if(version===snapshotOptionsVersion)snapshotsError.value = e.message }
  finally { if(version===snapshotOptionsVersion)snapshotsLoading.value = false }
}
async function openCreate(kind) {
  creation.value = kind
  createGroup.value=groupAccess.selected;createVisibility.value='private';createNode.value=node.value
  rawUploads.value = []; uploadingName.value = ''
  createName.value = ''; createFile.value = null; createError.value = ''
  rbdCloneFrom.value = ''
  sharePermissions.value = { ...defaultSharePermissions }
  dockerImage.value = ''; dockerEnv.value = ''; dockerArchitecture.value = 'amd64'
  createSize.value = kind === 'overlay' ? '' : kind === 'docker' ? Math.max(8, Math.ceil((containerBase.value?.size_bytes || 0) / bytesPerGiB)) : 8
  overlayType.value = kind === 'overlay' && !rawBases.value.length ? 'snapshot' : 'raw'
  rawBase.value = ''; snapshotChoice.value = ''; snapshots.value = []
  await nextTick()
  createDialog.value.showModal()
  await loadCreationNodes()
}
function closeCreate() {
  if (!busy.value) createDialog.value.close()
}
async function selectRawFiles(event) {
  const files = Array.from(event.target.files)
  createError.value = ''
  try { rawUploads.value = await Promise.all(files.map(rawUpload)) }
  catch (e) { rawUploads.value = []; createError.value = e.message }
}
function selectCreateFile(event) {
  createFile.value = event.target.files?.[0] || null
  const extension = creation.value === 'iso' ? /\.iso$/i : /\.(qcow2|img)$/i
  createName.value = createFile.value?.name.replace(extension, '').replace(/[^A-Za-z0-9_-]/g, '_').slice(0, 48) || ''
}
async function submitCreate() {
  if (busy.value) return
  const kind = creation.value, name = createName.value
  createError.value = ''
  if(groupAccess.enabled&&!createGroup.value){createError.value='소유 그룹을 선택하세요.';return}
  if(localCreation.value&&!createNode.value){createError.value='허용된 생성 노드를 선택하세요.';return}
  const selection={group:createGroup.value,visibility:createVisibility.value}
  if (kind === 'upload') {
    busy.value = true
    try {
      await uploadRawFiles(rawUploads.value, createNode.value, createHeaders(), remu, name => { uploadingName.value = name })
      notice.value = rawUploads.value.length + '개 파일을 업로드했습니다.'
      node.value = createNode.value
      createDialog.value.close()
    } catch (e) {
      createError.value = uploadingName.value ? uploadingName.value + ' · ' + e.message : e.message
    } finally {
      uploadingName.value = ''
      busy.value = false
      await loadRaw(true)
    }
    return
  }
  if (uploadCreation.value) {
    try {
      if (kind === 'qcow2' && createRaw.value.some(image => (image.display_name||image.name) === name)) {
        throw new Error(`${name} RAW 이미지가 이미 있습니다.`)
      }
      if (!createFile.value || (kind === 'iso' ? isoUploadBusy.value : qcow2ImportBusy.value || !createQCOW2.value || !createNode.value)) return
      busy.value = true
      const onStart = () => {
        busy.value = false
        createDialog.value?.close()
      }
      if (kind === 'iso') await uploadIso(createFile.value, name, selection, onStart)
      else await startQCOW2Import(createFile.value, name, createNode.value, selection, onStart)
    } catch (e) {
      busy.value = false
      createError.value = e.message
    }
    return
  }
  if (kind === 'overlay') {
    const source = overlayType.value === 'snapshot'
      ? selectedSnapshot.value && { type: 'snapshot', id: selectedSnapshot.value.id, node: selectedSnapshot.value.node }
      : selectedRawBase.value && { type: 'raw', name: selectedRawBase.value.name }
    if (!source || !createNode.value) return
    const size_bytes = createSize.value === '' ? undefined : Math.ceil(createSize.value * bytesPerGiB / 512) * 512
    await change(() => remu(creationPath(name) + '/overlay', { method: 'POST', headers:createHeaders(), body: { source, size_bytes } }), `${name} 오버레이 생성 완료`, true)
    return
  }
  if (kind === 'docker') {
    const variables = dockerEnv.value.split(/\r?\n/).filter(line => line.trim())
    if (variables.some(line => !/^[^\s=]+=/u.test(line))) {
      createError.value = '환경변수는 한 줄에 NAME=VALUE 형식으로 입력하세요.'
      return
    }
    const env = Object.fromEntries(variables.map(line => {
      const separator = line.indexOf('=')
      return [line.slice(0, separator), line.slice(separator + 1)]
    }))
    const body = { image: dockerImage.value, architecture: dockerArchitecture.value, size_bytes: Number(createSize.value) * bytesPerGiB, env }
    await change(() => submitContainerJob({kind:'raw', node:createNode.value, name, image:body}, createHeaders()), `${name} Docker RAW 가져오기 시작`, true)
    return
  }
  const body = kind === 'cephfs' ? { name, ...sharePermissions.value, ...(groupAccess.enabled?{quota_bytes:Number(createSize.value)*bytesPerGiB}:{}) } : { name, size_gib: Number(createSize.value) }
  if (kind === 'rbd' && rbdCloneFrom.value) body.clone_from = rbdCloneFrom.value
  const collection = kind === 'raw' ? `storage/raw/${encodeURIComponent(createNode.value)}` : `storage/${kind}`
  await change(() => remu(collection, { method: 'POST', headers:createHeaders(), body }),
    kind === 'cephfs' ? `${name} 생성 및 연결 확인 완료` : `${name} 생성 완료`, true)
}
function minimumResizeSize(item) {
  const current = item.size_bytes / bytesPerGiB
  return item.overlay_base ? Math.floor(current) + 1 : Math.ceil(current)
}
function beginResize(kind, item) {
  createError.value = ''
  resizing.value = { kind, item }
  newSize.value = minimumResizeSize(item)
}
async function resize() {
  const { kind, item } = resizing.value
  busy.value = true
  createError.value = ''
  try {
    await remu(path(kind, item.name), { method: 'PUT', body: { size_gib: Number(newSize.value) } })
    resizing.value = null
    notice.value = `${item.name} 확장 완료`
    await Promise.all([load(true), loadRaw(true), loadAttachments()])
  } catch (e) { createError.value = e.message }
  finally { busy.value = false }
}
function remove(kind, item) {
  if (kind === 'raw' && !isRawDisk(item)) {
    if (!window.confirm((item.display_name || item.name) + ' 부팅 파일을 RAW 목록에서 삭제할까요?')) return
    change(() => remu(path('raw', item.name) + '/boot', { method: 'DELETE' }), '부팅 파일을 삭제했습니다.')
    return
  }
  if (!window.confirm(`${item.name}을(를) 삭제할까요? 저장된 데이터는 복구할 수 없습니다.`)) return
  change(() => remu(path(kind, item.name), { method: 'DELETE' }), `${item.name} 삭제 완료`)
}
function removeIso(item) {
  if (!window.confirm(`${item.name} ISO를 삭제할까요?`)) return
  change(() => remu(`storage/iso/${encodeURIComponent(item.name)}`, { method: 'DELETE' }), `${item.name} 삭제 완료`)
}
</script>

<template>
  <div class="page-head"><div><div class="eyebrow">STORAGE</div><h1>디스크 및 공유 스토리지</h1><p>RAW, RBD, CephFS, ISO 자원을 만들고 VM에 할당합니다.</p></div><button class="button" :disabled="busy" @click="load(true);loadRaw(true);loadIso(true);loadQCOW2Support();loadAttachments()">↻ 새로고침</button></div>
  <div v-if="route.query.resource||route.query.vm" class="actions"><span class="badge neutral">{{route.query.vm?'VM '+route.query.vm:route.query.resource}}</span><RouterLink v-if="route.query.vm" class="button small" :to="{path:'/vms/'+route.query.vm,query:{tab:'hardware'}}">← VM 하드웨어</RouterLink><RouterLink class="button small" :to="{path:'/storage',query:{kind:tab,node}}">전체 스토리지 보기</RouterLink></div><p v-if="error || loadError" class="error-banner">{{ error || loadError }}</p><p v-if="notice" class="success-banner">{{ notice }}</p>
  <div class="metrics storage-metrics">
    <div class="metric"><span>VM 배치 가능 용량</span><strong>{{ gib(status?.available?.disk_bytes) }}</strong><small>준비된 노드의 디스크 예약 반영</small></div>
    <div class="metric"><span>Ceph 가용량</span><strong>{{ gib(status?.ceph?.available_bytes) }}</strong><small>RBD와 CephFS가 공유하는 공간</small></div>
    <div class="metric"><span>관리형 파일</span><strong>{{ listReady.raw && listReady.rbd ? raw.length + rbd.length : '—' }}</strong><small>선택한 노드의 RAW와 클러스터 RBD</small></div>
  </div>

  <div class="tabs" role="group" aria-label="스토리지 종류">
    <button v-for="[kind, label] in storageTabs" :key="kind" type="button"
      :class="{ active: tab === kind }" :aria-pressed="tab === kind" @click="tab = kind;router.replace({query:{...route.query,kind,resource:undefined}})">{{ label }}</button>
  </div>
  <div class="toolbar storage-search"><input v-model="search" aria-label="스토리지 검색" placeholder="이름, 형식, 경로, URI 검색"></div>
  <p v-if="listErrors[tab]" class="error-banner" role="alert">{{ listErrors[tab] }}</p>
  <p v-if="attachmentError" class="error-banner" role="alert">VM 연결 정보를 불러오지 못했습니다. {{ attachmentError }}</p>
  <div v-if="!listReady[tab]" class="empty">불러오는 중…</div>

  <section v-show="tab === 'raw' && listReady.raw" class="panel">
    <div class="panel-head storage-panel-head">
      <div><div class="eyebrow">HOST STORAGE</div><h2>RAW 디스크 및 부팅 파일</h2></div>
      <div class="actions raw-toolbar">
        <label class="storage-node">노드<select v-model="node" :disabled="busy" @change="router.replace({query:{...route.query,node}})"><option v-for="n in nodes" :key="n.name" :value="n.name">{{ n.name }} · {{ architectureLabel(nodeArchitecture(n)) }} · {{ n.state }}{{ n.vm_disabled ? ' · VM 실행 꺼짐' : '' }}</option></select></label>
        <template v-if="canEdit">
          <button class="button" type="button" :disabled="busy || !node" @click="openCreate('upload')">파일 업로드</button>
          <button class="primary" type="button" :disabled="busy || !node" @click="openCreate('raw')">RAW 생성</button>
          <MoreActions label="RAW 디스크 및 부팅 파일 추가 작업" :disabled="busy || !node">
            <button v-if="qcow2Supported" class="button" type="button" :disabled="qcow2ImportBusy" @click="openCreate('qcow2')">QCOW2 가져오기</button>
            <button class="button" type="button" @click="openCreate('docker')">Docker 이미지 가져오기</button>
            <button class="button" type="button" @click="openCreate('overlay')">오버레이 생성</button>
          </MoreActions>
        </template>
      </div>
    </div>
    <p v-if="selectedStorageNode?.vm_disabled" class="storage-description">스토리지 여유 {{ gib(selectedStorageNode.storage_free_bytes) }} · 다른 노드의 VM에서 이 노드의 부팅 파일을 사용할 수 있습니다.</p>
    <p class="storage-description">RAW 디스크, 커널, initrd를 한 번에 업로드할 수 있습니다. 볼륨 안의 파일을 관리하려면 VM을 중지하거나 디스크를 분리하세요.</p>
    <p v-if="canEdit && node && !qcow2Supported" class="storage-description" role="status">
      <template v-if="qcow2CheckError">QCOW2 지원 여부를 확인할 수 없습니다. {{ qcow2CheckError }}</template>
      <template v-else-if="qcow2Supported === false">{{ node }}에서는 QCOW2를 사용할 수 없습니다. 다른 노드를 선택하세요.</template>
      <template v-else>QCOW2 지원 여부를 확인하는 중…</template>
    </p>
    <div v-if="!visibleItems(raw,'raw').length" class="empty">관리형 RAW 파일이 없습니다.</div>
    <div v-else class="table-scroll">
      <table>
        <thead><tr><th>이름</th><th>형식</th><th>지원 아키텍처</th><th>크기</th><th>호스트 할당량</th><th>경로</th><th>연결된 VM</th><th>작업</th></tr></thead>
        <tbody>
          <tr v-for="item in visibleItems(raw,'raw')" :key="item.name">
            <td>
              <strong>{{ item.display_name||item.name }}</strong>
              <small v-if="groupAccess.enabled">{{resourceLabel(item)}}</small>
              <small v-if="item.overlay_base">오버레이 · {{ item.snapshot_base ? '스냅샷 ' : '' }}{{ item.overlay_base }}</small>
              <small v-if="item.resolved_image" class="mono" style="overflow-wrap:anywhere">{{item.resolved_image.reference}}</small>
            </td><td>{{ rawFormat(item) }}</td><td>{{volumeArchitectureLabel(item,'raw',selectedStorageNode)}}</td><td>{{ fileSize(item.size_bytes) }}</td>
            <td>{{ isRawDisk(item) ? fileSize(item.allocated_bytes) : '—' }}</td><td class="mono storage-path">{{ item.path }}</td>
            <td><StorageVMs v-if="isRawDisk(item)" :items="attachedVMs('raw', item.path)" /><span v-else>—</span></td>
            <td><StorageActions :kind="isRawDisk(item) ? 'raw' : 'artifact'" :item="item" :node="node" :busy="busy"
              @changed="loadRaw" @remove="remove('raw',item)">
              <template v-if="isRawDisk(item)">
                <button v-if="canResource(item,'manage')" class="button small"
                  :disabled="busy || volumeBusy(attachedVMs('raw', item.path))" @click="browse('raw', item)">파일 관리</button>
                <RouterLink v-if="canBootRaw(item)" class="button small" :to="rawBootLink(item)">{{rawBootLabel(item)}}</RouterLink>
              </template>
              <template v-else>
                <button v-if="item.kind === 'initrd' && canResource(item,'manage')" type="button" class="button small"
                  :disabled="busy" @click="editInitrd(item)">initrd 편집</button>
                <a v-else-if="canResource(item,'manage')" class="button small" :href="'/api/remu/' + path('raw', item.name) + '/boot'" :download="item.display_name || item.name">다운로드</a>
                <RouterLink v-if="canResource(item,'use_resource') && ['kernel','initrd'].includes(item.kind)"
                  class="button small" :to="vmLink({ rawNode:node, [item.kind]:item.path })">VM 부팅에 사용</RouterLink>
              </template>
              <template v-if="canResource(item,'manage') && (isRawDisk(item) || item.kind === 'initrd')" #more>
                <template v-if="isRawDisk(item)">
                  <a v-if="qcow2Supported" class="button" :href="`/api/remu/${path('raw', item.name)}/qcow2`"
                    target="_blank" rel="noopener" title="VM에서 사용 중이지 않은 RAW 디스크를 다운로드합니다.">QCOW2 내보내기</a>
                  <button class="button" type="button" :disabled="busy || Boolean(item.overlay_base && minimumResizeSize(item) > maxSizeGiB)"
                    @click="beginResize('raw',item)">확장</button>
                </template>
                <a v-else class="button" :href="'/api/remu/' + path('raw', item.name) + '/boot'"
                  :download="item.display_name || item.name">다운로드</a>
              </template>
            </StorageActions></td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>

  <section v-show="tab === 'iso' && listReady.iso" class="panel"><div class="panel-head storage-panel-head"><div><div class="eyebrow">INSTALL MEDIA</div><h2>공유 ISO 이미지</h2></div><button v-if="canEdit" class="primary" type="button" :disabled="busy || isoUploadBusy" @click="openCreate('iso')">ISO 업로드</button></div>
    <p class="storage-description">CephFS에 ISO 파일을 한 번 올리면 x86-64 VM에서 사용할 수 있습니다. VM 생성 시 부팅 미디어로 지정하거나 실행 중인 VM에 연결할 수 있습니다.</p>
    <div v-if="!visibleItems(iso,'iso').length" class="empty">등록된 ISO가 없습니다.</div>
    <div v-else class="table-scroll">
      <table>
        <thead><tr><th>이름</th><th>지원 아키텍처</th><th>크기</th><th>경로</th><th>연결된 VM</th><th>작업</th></tr></thead>
        <tbody>
          <tr v-for="item in visibleItems(iso,'iso')" :key="item.name">
            <td>
              <strong>{{ item.display_name||item.name }}</strong>
              <small v-if="groupAccess.enabled">{{resourceLabel(item)}}</small>
            </td>
            <td>{{ volumeArchitectureLabel(item,'iso') }}</td>
            <td>{{ gib(item.size_bytes) }}</td>
            <td class="mono storage-path">{{ item.path }}</td>
            <td><StorageVMs :items="attachedVMs('iso', item.path)" /></td>
            <td><StorageActions kind="iso" :item="item" :busy="busy" @changed="loadIso" @remove="removeIso(item)">
              <RouterLink v-if="canResource(item,'use_resource')" class="button small" :to="vmLink({isoPath:item.path})">VM 부팅에 사용</RouterLink>
            </StorageActions></td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>

  <section v-show="tab === 'rbd' && listReady.rbd" class="panel"><div class="panel-head storage-panel-head"><div><div class="eyebrow">CEPH BLOCK</div><h2>RBD 이미지</h2></div><div v-if="canEdit" class="actions"><RouterLink class="button" :to="vmLink({storage:'rbd'})">RBD VM 생성</RouterLink><button class="primary" type="button" :disabled="busy" @click="openCreate('rbd')">RBD 생성</button></div></div>
    <p class="storage-description"><code>remu-vm</code> 풀의 이미지를 부트 또는 데이터 디스크로 할당합니다. 볼륨 안의 파일을 관리하려면 VM을 중지하거나 디스크를 분리하세요.</p>
    <div v-if="!visibleItems(rbd,'rbd').length" class="empty">관리형 RBD 이미지가 없습니다.</div>
    <div v-else class="table-scroll">
      <table>
        <thead><tr><th>이름</th><th>지원 아키텍처</th><th>크기</th><th>URI</th><th>연결된 VM</th><th>작업</th></tr></thead>
        <tbody>
          <tr v-for="item in visibleItems(rbd,'rbd')" :key="item.name">
            <td>
              <strong>{{ item.display_name||item.name }}</strong>
              <small v-if="groupAccess.enabled">{{resourceLabel(item)}}</small>
              <small v-if="item.parent">Linked Clone · {{ item.parent }}</small>
            </td>
            <td>{{ volumeArchitectureLabel(item,'rbd') }}</td>
            <td>{{ gib(item.size_bytes) }}</td>
            <td class="mono">{{ item.uri }}</td>
            <td><StorageVMs :items="attachedVMs('rbd', item.uri)" /></td>
            <td><StorageActions kind="rbd" :item="item" :busy="busy" @changed="load" @remove="remove('rbd',item)">
              <button v-if="canResource(item,'manage')" class="button small" type="button"
                :disabled="busy || volumeBusy(attachedVMs('rbd', item.uri))" @click="browse('rbd', item)">파일 관리</button>
              <RouterLink v-if="canResource(item,'use_resource')" class="button small" :to="vmLink({storage:'rbd',bootRbd:item.uri})">부트로 사용</RouterLink>
              <template v-if="canResource(item,'use_resource') || canResource(item,'manage')" #more>
                <RouterLink v-if="canResource(item,'use_resource')" class="button" :to="vmLink({storage:'rbd',dataRbd:item.uri})">데이터로 사용</RouterLink>
                <button v-if="canResource(item,'manage')" class="button" type="button" :disabled="busy" @click="beginResize('rbd',item)">확장</button>
              </template>
            </StorageActions></td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>

  <section v-show="tab === 'cephfs' && listReady.cephfs" class="panel"><div class="panel-head storage-panel-head"><div><div class="eyebrow">CEPH FILESYSTEM</div><h2>CephFS 공유 폴더</h2></div><div v-if="canEdit" class="actions"><RouterLink class="button" :to="vmLink({storage:'cephfs'})">CephFS VM 생성</RouterLink><button class="primary" type="button" :disabled="busy" @click="openCreate('cephfs')">폴더 생성</button></div></div>
    <p class="storage-description"><code>remu-share</code> 파일시스템에 VM용 하위 폴더를 만듭니다. VM 내부의 VirtIO-fs 태그는 <code>remu-share</code>입니다.</p>
    <div v-if="!visibleItems(shares,'cephfs').length" class="empty">관리형 공유 폴더가 없습니다.</div>
    <div v-else class="table-scroll">
      <table>
        <thead><tr><th>이름</th><th>지원 아키텍처</th><th>VM 할당 값</th><th>연결된 VM</th><th>작업</th></tr></thead>
        <tbody>
          <tr v-for="item in visibleItems(shares,'cephfs')" :key="item.name">
            <td>
              <strong>{{ item.display_name||item.name }}</strong>
              <small v-if="groupAccess.enabled">{{resourceLabel(item)}}</small>
            </td>
            <td>{{ volumeArchitectureLabel(item,'cephfs') }}</td>
            <td class="mono">{{ item.export }}</td>
            <td><StorageVMs :items="attachedVMs('cephfs', item.export)" /></td>
            <td><StorageActions kind="cephfs" :item="item" :busy="busy" @changed="load" @remove="remove('cephfs',item)">
              <RouterLink v-if="canResource(item,'use_resource')" class="button small" :to="vmLink({storage:'cephfs',share:item.export})">새 VM에 연결</RouterLink>
            </StorageActions></td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>
  <VolumeFiles v-if="fileTarget" v-bind="fileTarget" @close="fileTarget = null"
    @changed="fileTarget?.endpoint.startsWith('storage/raw/') && loadRaw(true)" />
  <InitrdEditor v-if="editingInitrd" v-bind="editingInitrd" @close="editingInitrd = null" @saved="savedInitrd" />
  <dialog ref="createDialog" class="modal storage-create-dialog" aria-labelledby="storage-create-title" @cancel.prevent="closeCreate" @click.self="closeCreate" @close="creation = '';nodeOptionsVersion++;rawOptionsVersion++;snapshotOptionsVersion++">
    <form v-if="creation" @submit.prevent="submitCreate">
      <div v-if="groupAccess.enabled" class="field-grid">
        <label>소유 그룹<select v-model="createGroup" required :disabled="!!groupAccess.selected || uploadLocked"><option value="">그룹 선택</option><option v-for="g in groupAccess.groups" :key="g.id" :value="g.id">{{g.name}}</option></select></label>
        <label>공개 범위<select v-model="createVisibility" :disabled="uploadLocked"><option value="private">개인 전용</option><option value="group">그룹 공유</option><option value="public">공개</option></select></label>
      </div>
      <label v-if="localCreation">생성 노드<select v-model="createNode" required :disabled="uploadLocked"><option value="">허용된 노드 선택</option><option v-for="n in createNodes" :key="n.name" :value="n.name">{{n.name}} · {{architectureLabel(nodeArchitecture(n))}}</option></select></label>
      <QuotaSummary v-if="groupAccess.enabled" :quota="createQuota" :requested="creationRequest"/>
      <PublicationPreview v-if="groupAccess.enabled" :name="createName" :visibility="createVisibility"/>

      <div class="panel-head">
        <h2 id="storage-create-title">{{ createTitles[creation] }}</h2>
        <button class="icon-button" type="button" aria-label="닫기" :disabled="busy" @click="closeCreate">×</button>
      </div>
      <p v-if="localCreation" class="muted">배치 노드 {{ createNode }} · {{architectureLabel(nodeArchitecture(createNodes.find(n=>n.name===createNode)))}}</p>
      <label v-if="uploadCreation">{{ creation === 'iso' ? 'ISO 파일' : 'QCOW2 파일' }}
        <input type="file" :accept="creation === 'iso' ? '.iso,application/x-iso9660-image' : '.qcow2,.img'" :disabled="busy" required autofocus @change="selectCreateFile">
      </label>
      <template v-if="creation === 'upload'">
        <label>RAW 디스크, 커널, initrd 선택
          <input type="file" multiple required :disabled="uploadLocked" @change="selectRawFiles">
        </label>
        <div v-for="(row, i) in rawUploads" :key="i" class="field-grid">
          <p class="wide muted">{{ row.file.name }} · {{ fileSize(row.file.size) }}{{ row.uploaded ? ' · 업로드 완료' : '' }}</p>
          <label>형식<select v-model="row.kind" :disabled="busy || row.uploaded">
            <option value="disk">RAW 디스크</option><option value="kernel">Kernel</option><option value="initrd">initrd</option>
          </select></label>
          <label>이름<input v-model.trim="row.name" :pattern="rawNamePattern" maxlength="48" required :disabled="busy || row.uploaded"></label>
        </div>
        <p v-if="uploadingName" role="status">{{ uploadingName }} 업로드 중…</p>
      </template>
      <label v-else>{{ creation === 'cephfs' ? '공유 폴더 이름' : '이름' }}
        <input v-model.trim="createName" :pattern="creation === 'rbd' ? rbdNamePattern : rawNamePattern" :maxlength="creation === 'rbd' ? 128 : 48" :autofocus="!uploadCreation" :disabled="busy" required>
      </label>
      <div v-if="creation === 'cephfs'" class="field-grid">
        <label v-if="groupAccess.enabled">폴더 용량 제한 (GiB)<input v-model.number="createSize" type="number" min="1" required></label>
        <label>UID <input v-model.number="sharePermissions.uid" type="number" min="0" max="4294967294" step="1" :disabled="busy" required></label>
        <label>GID <input v-model.number="sharePermissions.gid" type="number" min="0" max="4294967294" step="1" :disabled="busy" required></label>
        <label class="wide">디렉터리 모드 (8진수)
          <input v-model.trim="sharePermissions.mode" type="text" inputmode="numeric" pattern="[0-7]{3,4}" maxlength="4" :disabled="busy" required>
        </label>
      </div>
      <label v-if="creation === 'rbd'">원본 RBD 이미지
        <select v-model="rbdCloneFrom" :disabled="busy">
          <option value="">새 빈 이미지</option>
          <option v-for="image in createRbd" :key="image.name" :value="image.name">Linked Clone · {{ image.display_name || image.name }} · {{ gib(image.size_bytes) }} · {{volumeArchitectureLabel(image,'rbd')}}</option>
        </select>
      </label>
      <label v-if="creation === 'raw' || creation === 'rbd'">크기 (GiB)
        <input v-model.number="createSize" type="number" :min="selectedRbdBase ? Math.ceil(selectedRbdBase.size_bytes / bytesPerGiB) : 1" :max="maxSizeGiB" :disabled="busy" required>
      </label>
      <template v-if="creation === 'docker'">
        <label>이미지 아키텍처
          <select v-model="dockerArchitecture" :disabled="busy">
            <option v-for="(_, arch) in dockerArchitectures" :key="arch" :value="arch">{{ arch }}</option>
          </select>
        </label>
        <p class="muted">베이스 RAW · <code>{{ containerBaseNames[0] }}</code><template v-if="containerBase && containerBase.name !== containerBaseNames[0]"> · 첫 가져오기에서 등록</template></p>
        <label>Docker 이미지 주소
          <input v-model.trim="dockerImage" placeholder="nginx:alpine" maxlength="512" :disabled="busy" required>
        </label>
        <label>최대 볼륨 크기 (GiB)
          <input v-model.number="createSize" type="number" :min="Math.ceil((containerBase?.size_bytes || 1) / bytesPerGiB)" :max="maxSizeGiB" :disabled="busy" required>
          <small v-if="dockerBootHost">VM 배치 노드 {{ dockerBootHost.name }} · 디스크 여유 {{ gib(dockerBootHost.available?.disk_bytes) }}</small>
        </label>
        <label>환경변수 (선택)
          <textarea v-model="dockerEnv" rows="3" placeholder="APP_ENV=production" :disabled="busy"></textarea>
        </label>
      </template>
      <template v-if="creation === 'overlay'">
        <label>원본 종류<select v-model="overlayType" :disabled="busy"><option value="raw">관리형 RAW 이미지</option><option value="snapshot">스냅샷</option></select></label>
        <label v-if="overlayType === 'raw'">원본 RAW 이미지
          <select v-model="rawBase" :disabled="busy" required>
            <option value="" disabled>{{ rawBases.length ? 'RAW 이미지 선택' : '이 노드에 원본 RAW 이미지가 없습니다' }}</option>
            <option v-for="image in rawBases" :key="image.name" :value="image.name">{{ image.name }} · {{ gib(image.size_bytes) }} · {{ volumeArchitectureLabel(image,'raw',createNodes.find(n=>n.name===createNode)) }}</option>
          </select>
        </label>
        <template v-else>
          <label>스냅샷
            <select v-model="snapshotChoice" :disabled="busy || snapshotsLoading" required>
              <option value="" disabled>{{ snapshots.length ? '스냅샷 선택' : '선택 가능한 스냅샷이 없습니다' }}</option>
              <option v-for="item in snapshots" :key="snapshotKey(item)" :value="snapshotKey(item)">{{ item.id }} · {{ item.node }}{{ item.vm_name ? ` · ${item.vm_name}` : '' }}</option>
            </select>
          </label>
          <p v-if="snapshotsLoading" class="muted" role="status">스냅샷 목록을 불러오는 중…</p>
          <div v-else-if="snapshotsError" class="actions" role="alert"><p class="error">{{ snapshotsError }}</p><button class="button small" type="button" @click="loadSnapshots">다시 불러오기</button></div>
        </template>
        <label>크기 (GiB)
          <input v-model.number="createSize" type="number" :min="(overlayType === 'raw' && selectedRawBase ? selectedRawBase.size_bytes : 512) / bytesPerGiB" :max="maxSizeGiB" step="any" :disabled="busy" placeholder="원본과 동일">
        </label>
      </template>
      <p v-if="createError" class="error-banner" role="alert">{{ createError }}</p>
      <div class="actions end">
        <button class="button" type="button" :disabled="busy" @click="closeCreate">취소</button>
        <button class="primary"  :disabled="busy || (groupAccess.enabled&&!createGroup) || (localCreation&&!createNode) || (creation==='qcow2'&&!createQCOW2) || (creation === 'upload' && !rawUploads.length) || (uploadCreation && !createFile) || (creation === 'overlay' && !(overlayType === 'raw' ? selectedRawBase : selectedSnapshot))">{{ busy ? (uploadCreation ? '업로드 준비 중…' : creation === 'upload' ? '업로드 중…' : '생성 중…') : createTitles[creation] }}</button>
      </div>
    </form>
  </dialog>
  <EditorDialog v-if="resizing" :title="resizing.item.name + ' 확장'" submit-label="확장" :busy="busy"
    :error="createError" @close="resizing = null" @submit="resize">
      <p v-if="resizing.item.overlay_base" class="muted">이 오버레이를 연결한 VM을 중지한 뒤 확장하세요. 기존 데이터와 {{ resizing.item.snapshot_base ? '원본 스냅샷' : '원본 RAW' }}는 유지됩니다.</p>
      <p v-else class="muted">디스크 크기는 늘릴 수만 있으며 사용 중에는 변경할 수 없습니다.</p>
      <label>새 크기 (GiB)<input v-model.number="newSize" type="number" :min="minimumResizeSize(resizing.item)" :max="maxSizeGiB" required></label>
  </EditorDialog>
</template>

<style scoped>
.storage-panel-head { flex-wrap: wrap; }
.storage-panel-head .actions { align-items: end; }
.raw-toolbar { justify-content: flex-end; }
.raw-toolbar .storage-node { flex: 1 1 190px; }
.storage-create-dialog { border: 0; padding: 0; width: min(520px, calc(100% - 32px)); }
.storage-create-dialog::backdrop { background: #1022378f; }
.storage-create-dialog form { padding: 24px; }
</style>
