<script setup>
import EditorDialog from '../components/EditorDialog.vue'
import { useAssistantEditor } from '../assistantEditor'
import { applyScale, memberCounts, policyLabel, scaleChange } from '../serviceScale'
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { auth, remu, cachedRemu, canCreate, canResource, groupAccess, matchesOwnership, resourceLabel } from '../api'
import ResourceShare from '../components/ResourceShare.vue'
import ServiceRollout from '../components/ServiceRollout.vue'
import ResourceRegistration from '../components/ResourceRegistration.vue'
import { bytes } from '../vmMetrics'
import { vmStateLabel } from '../vmOperations'
import { architectureLabel, nodeArchitecture } from '../architecture'
import { cudaDevices, proxyLabel, cudaVersion } from '../gpu'

const route=useRoute(),router=useRouter()
const assistantEditor = useAssistantEditor()
const initialName = ref('')
const config={
  nodes:{title:'노드',subtitle:'클러스터 호스트의 연결과 자원을 관리합니다.',id:'name',create:true,edit:true,remove:true,template:{name:'node-c',url:'https://node-c.example:8081',token:'',underlay_ip:'10.1.0.11'},hint:'등록 시 노드 API 토큰을 입력하세요. 저장 후 토큰은 다시 표시되지 않습니다.'},
  networks:{title:'네트워크',subtitle:'클러스터 LAN과 NAT 게이트웨이를 관리합니다.',id:'name',create:true,edit:false,remove:true},
  routers:{title:'가상 라우터',subtitle:'LAN 연결과 방화벽 정책을 관리합니다.',id:'name',create:true,edit:true,remove:true},
  'service-groups':{title:'서비스 그룹',subtitle:'기존 VM을 직접 연결하거나 VM과 스냅샷으로 리플리카를 구성합니다.',id:'name',create:true,edit:false,remove:true}
}
const c=computed(()=>config[route.params.resource]);const resource=computed(()=>route.params.resource);const id=computed(()=>route.params.id)
const kinds={networks:'network',routers:'router','service-groups':'service_group'}
const initialList=cachedRemu(resource.value),initialDetail=id.value?cachedRemu(`${resource.value}/${encodeURIComponent(id.value)}`):undefined
const initialNodes=resource.value==='routers'&&id.value?cachedRemu(`routers/${encodeURIComponent(id.value)}/nodes`):undefined
const initialVMs=cachedRemu('vms'),vmsKnown=ref(initialVMs!==undefined)
const items=ref(initialList??[]),detail=ref(initialDetail??null),nodes=ref(initialNodes??null),nodeVms=ref(initialVMs??[]),error=ref(''),notice=ref(''),loading=ref((id.value?initialDetail:initialList)===undefined),dialog=ref(''),draft=ref(''),busy=ref(false)
const search=computed({get:()=>String(route.query.q||''),set:value=>router.replace({query:{...route.query,q:value||undefined}})})
const listPath=computed(()=>({path:'/'+resource.value,query:{q:route.query.q,gpu:route.query.gpu}}))
const detailPath=name=>({path:'/'+resource.value+'/'+encodeURIComponent(name),query:{q:route.query.q,gpu:route.query.gpu}})
let timer
const filtered=computed(()=>items.value.filter(x=>(resource.value==='nodes'||matchesOwnership(x))&&
  (resource.value!=='nodes'||route.query.gpu!=='1'||x.gpu_devices?.length||proxyLabel(x))&&
  JSON.stringify(x).toLowerCase().includes(search.value.toLowerCase())))
const vmCounts=computed(()=>{
  const counts=new Map()
  for(const vm of nodeVms.value){
    if(!vm.node)continue
    const count=counts.get(vm.node)||{total:0,abnormal:0}
    count.total++
    if(vm.state==='failed'||(vm.unreachable&&!['stopped','failed'].includes(vm.state)))count.abnormal++
    counts.set(vm.node,count)
  }
  return counts
})
const scaleSource = ref(null), replicaTarget = ref(null)
const counts = computed(() => memberCounts(detail.value))
const readyMembers = item => memberCounts(item).ready
const scalePreview = computed(() => {
  try {
    return scaleChange(scaleSource.value, dialog.value === 'resume' ? null : replicaTarget.value)
  } catch (e) {
    return {error:e.message}
  }
})
const replicaRange=item=>item.vm_ids ? String(item.vm_ids.length) : item.autoscale?.min===item.autoscale?.max?String(item.autoscale?.min??0):`${item.autoscale?.min??0}–${item.autoscale?.max??0}`
const phaseLabel=item=>item.vm_ids ? '기존 VM' : item.source_vm_id && item.snapshot_phase === 'warming' ? '복제 원본 준비 중' : ({warming:'최초 VM 헬스체크 대기',capturing:'자동 스냅샷 생성 중',stopping:'최초 VM 정지 중',restoring:'스냅샷 복원 및 헬스체크',ready:'복제 준비 완료'})[item.snapshot_phase]||(item.live_snapshot?'최초 VM 준비 중':'콜드 부팅')
const cowTotals=computed(()=>{
  const members=detail.value?.members?.filter(member=>member.state==='running')??[]
  if(!members.length||members.some(member=>member.cow_ram_pss_bytes==null||member.cow_ram_private_bytes==null))return null
  const ram=members.reduce((sum,member)=>sum+member.cow_ram_pss_bytes,0)
  const privateRam=members.reduce((sum,member)=>sum+member.cow_ram_private_bytes,0)
  return {ram,privateRam,sharedRam:Math.max(0,ram-privateRam),disk:members.reduce((sum,member)=>sum+(member.disk_allocated_bytes??0),0)}
})
async function scaleGroup(){
  if (busy.value || scalePreview.value.error) return
  busy.value=true;error.value='';notice.value=''
  try{
    const change = scalePreview.value
    await applyScale(scaleSource.value, change)
    dialog.value='';notice.value=change.summary+' 변경을 요청했습니다.';await load()
  }catch(e){error.value=e.message}finally{busy.value=false}
}
const resourceValue=(value,key)=>{
  if(value==null)return '—'
  if(key==='cpus')return `${value} vCPU`
  if(key==='memory_mib')return value>=1024?`${(value/1024).toFixed(1)} GiB`:`${value} MiB`
  return value>=1099511627776?`${(value/1099511627776).toFixed(2)} TiB`:`${(value/1073741824).toFixed(1)} GiB`
}
const used=(node,key)=>Math.max(0,(node.total?.[key]||0)-(node.available?.[key]||0))
async function load(){
  error.value=''
  if(id.value){
    try{detail.value=await remu(`${resource.value}/${encodeURIComponent(id.value)}`)}catch(e){detail.value=null;nodes.value=null;error.value=e.message;return}finally{loading.value=false}
    if(resource.value==='routers'&&canResource(detail.value,'manage')){
      try{nodes.value=await remu(`routers/${encodeURIComponent(id.value)}/nodes`)}catch(e){nodes.value=null;error.value=e.message}
    }else nodes.value=null
    return
  }
  const tasks=[remu(resource.value).then(list=>{items.value=list}).finally(()=>{loading.value=false})]
  if(resource.value==='nodes')tasks.push(remu('vms').then(vms=>{nodeVms.value=vms;vmsKnown.value=true}).catch(e=>{vmsKnown.value=false;throw e}))
  const results=await Promise.allSettled(tasks)
  error.value=results.find(result=>result.status==='rejected')?.reason.message||''
}
function open(mode, name = '') {
  initialName.value = name
  error.value = ''
  if (mode === 'scale' || mode === 'resume') {
    scaleSource.value = detail.value
    replicaTarget.value = Math.max(detail.value.source_vm_id ? 0 : 1, detail.value.autoscale.min)
  }
  dialog.value = mode
  notice.value = ''
  if (resource.value === 'nodes') {
    draft.value = JSON.stringify(mode === 'create' ? {...c.value.template, name: name || c.value.template.name} : detail.value, null, 2)
  }
}
async function saved(name) {
  dialog.value = ''
  draft.value = ''
  if (!id.value && name) {
    await router.push(detailPath(name))
    return
  }
  notice.value = '설정을 저장했습니다. 적용 상태를 확인하세요.'
  await load()
}
async function saveNode() {
  busy.value = true
  error.value = ''
  try {
    const body = JSON.parse(draft.value)
    if (dialog.value === 'edit') {
      await remu(`nodes/${encodeURIComponent(id.value)}`, { method: 'PUT', body: { ingress_bind_ip: body.ingress_bind_ip } })
    } else {
      await remu('nodes', { method: 'POST', body })
    }
    await saved(body.name)
  } catch (e) {
    error.value = e.message
  } finally {
    busy.value = false
  }
}
async function remove(){
  const message = detail.value?.source_vm_id ? '서비스 그룹과 복제본을 삭제할까요? 원본 VM은 유지됩니다.' :
    detail.value?.vm_ids ? '서비스 그룹을 삭제할까요? 연결된 VM은 유지됩니다.' : `${id.value} 항목을 삭제하시겠습니까?`
  if(!confirm(message))return
  busy.value=true;try{await remu(resource.value+'/'+encodeURIComponent(id.value),{method:'DELETE'});router.push(listPath.value)}catch(e){error.value=e.message}finally{busy.value=false}}
onMounted(async()=>{
  timer=setInterval(()=>{if(!dialog.value)load()},10000)
  await load()
  await assistantEditor((mode, target)=>{
    const allowed = resource.value==='nodes' ? auth.user.role==='admin' : canCreate()
    if (mode==='create' && !id.value && c.value.create && allowed) open(mode,target)
    if (mode==='edit' && detail.value && (c.value.edit || (resource.value==='service-groups' && (detail.value.vm_ids || detail.value.source_vm_id) && !detail.value.deleting))
        && (resource.value==='nodes' ? allowed : canResource(detail.value,'manage'))) open(mode)
  })
})
onUnmounted(()=>clearInterval(timer))
</script>
<template>
  <div class="page-head"><div><div class="eyebrow">CLUSTER RESOURCE</div><h1>{{resource==='nodes'&&route.query.gpu==='1'&&!id?'GPU 장치':c.title}}<span v-if="id"> / {{id}}</span></h1><p>{{c.subtitle}}</p></div><div class="actions"><button class="button" @click="load">↻ 새로고침</button><button v-if="!id&&c.create&&(resource==='nodes'?auth.user.role==='admin':canCreate())" class="primary" @click="open('create')">+ 새 {{c.title}}</button></div></div>
  <p v-if="error" class="error-banner">{{error}}</p><p v-if="notice" class="success-banner">{{notice}}</p>
  <div v-if="loading" class="empty">불러오는 중…</div>
  <template v-else-if="id">
    <div class="detail-actions"><RouterLink class="button" :to="listPath">← 목록</RouterLink><div class="actions"><ResourceShare v-if="detail&&kinds[resource]" :kind="kinds[resource]" :item="detail" @changed="load"/><button v-if="detail&&(c.edit || (resource==='service-groups' && (detail.vm_ids || detail.source_vm_id) && !detail.deleting))&&(resource==='nodes'?auth.user.role==='admin':canResource(detail,'manage'))" class="button" @click="open('edit')">설정 수정</button><button v-if="detail&&c.remove&&(resource==='nodes'?auth.user.role==='admin':canResource(detail,'delete'))" class="danger" :disabled="busy" @click="remove">삭제</button></div></div>
    <template v-if="resource==='service-groups'&&detail">
      <ServiceRollout v-if="detail.active_revision" :group="detail" @refresh="load" />
      <section class="panel padded">
        <div class="panel-head"><div><h2>{{detail.vm_ids ? '직접 연결 ' + detail.vm_ids.length + '대' : '목표 · ' + policyLabel(detail.autoscale)}}</h2>
          <p>준비 완료 {{counts.ready}}대 · 축소 중 {{counts.draining}}대 · 대기 중 {{counts.waiting}}대</p>
          <p class="muted">{{detail.vm_ids ? detail.lan + ' · TCP ' + detail.guest_port : phaseLabel(detail)}}</p></div><span :class="['badge',detail.error?'bad':detail.snapshot_phase==='ready'?'good':'neutral']">{{detail.deleting?'삭제 중':detail.error?'오류':detail.vm_ids?'기존 VM':detail.live_snapshot?'실행 상태 CoW':'콜드 부팅'}}</span></div>
        <div v-if="!detail.vm_ids && canResource(detail,'manage') && !detail.deleting && !detail.rollout_id" class="actions">
          <button class="button" :disabled="busy" @click="open('scale')">고정 대수 변경</button>
          <button v-if="detail.saved_autoscale" class="button" :disabled="busy" @click="open('resume')">{{policyLabel(detail.saved_autoscale)}}로 복귀</button>
        </div>
        <p v-if="detail.error" class="error-banner">{{detail.error}}</p>
        <div class="kv"><div v-if="detail.source_vm_id" class="kv-row"><span>복제 원본 VM</span><RouterLink class="resource-link" :to="'/vms/'+detail.source_vm_id">{{ detail.source_vm_id }}</RouterLink></div>
        <div v-if="!detail.vm_ids" class="kv-row"><span>노드</span><strong>{{detail.source_node}}</strong></div><div class="kv-row"><span>헬스체크</span><strong>{{detail.readiness?.type==='http_get'?'HTTP GET '+detail.readiness.path:'TCP 연결'}} · {{detail.readiness?.port||detail.guest_port}}</strong></div><div v-if="detail.live_snapshot || detail.automatic_snapshot_id" class="kv-row"><span>자동 스냅샷</span><strong>{{detail.automatic_snapshot_id||'생성 대기'}}</strong></div><div v-if="detail.live_snapshot" class="kv-row"><span>RAM / Disk CoW</span><strong>{{detail.snapshot_phase==='ready'?'활성':'준비 중'}}</strong></div></div>
      </section>
      <section v-if="detail.live_snapshot&&cowTotals" class="panel padded"><h2>CoW 자원 사용량</h2><div class="kv"><div class="kv-row"><span>물리 RAM (PSS 합계)</span><strong>{{bytes(cowTotals.ram)}}</strong></div><div class="kv-row"><span>공유 RAM 추정</span><strong>{{bytes(cowTotals.sharedRam)}}</strong></div><div class="kv-row"><span>개별 RAM</span><strong>{{bytes(cowTotals.privateRam)}}</strong></div><div class="kv-row"><span>개별 디스크 변경분</span><strong>{{bytes(cowTotals.disk)}}</strong></div></div></section>
      <section class="panel"><div class="panel-head"><h2>멤버 VM</h2></div><div v-if="!detail.members?.length" class="empty">{{ detail.source_vm_id && detail.autoscale?.min === 0 ? (detail.autoscale.max === 0 ? '리플리카 0대로 설정되어 있습니다.' : '요청이 들어오면 리플리카를 시작합니다.') : 'VM 생성 대기 중입니다.' }}</div><div v-else class="table-scroll"><table><thead><tr><th>VM</th><th v-if="detail.live_snapshot">역할</th><th>노드</th><th>IP</th><th>실행 상태</th><th>헬스체크</th></tr></thead><tbody><tr v-for="member in detail.members" :key="member.vm_id"><td><RouterLink :to="'/vms/'+member.vm_id">{{member.vm_id}}</RouterLink></td><td v-if="detail.live_snapshot">{{!detail.source_vm_id && member.vm_id===(detail.original_vm_id||detail.members[0]?.vm_id)?'원본':'복제본'}}</td><td>{{member.node}}</td><td>{{member.address||'—'}}</td><td>{{vmStateLabel(member)}}</td><td><span :class="['badge',member.ready?'good':'neutral']">{{member.draining?'축소 중':member.ready?'준비 완료':'대기'}}</span></td></tr></tbody></table></div></section>
    </template>
    <section v-else class="panel"><div class="panel-head"><h2>상세 정보</h2><span v-if="detail?.state" :class="['badge',detail.state==='ready'?'good':'neutral']">{{detail.state}}</span></div><div class="kv"><template v-for="(value,key) in detail" :key="key"><div v-if="typeof value!=='object'" class="kv-row"><span>{{key==='architecture'?'CPU 아키텍처':key}}</span><strong>{{key==='architecture'?architectureLabel(value):value??'—'}}</strong></div></template></div><details class="panel-details"><summary>API 상세 정보</summary><pre class="json-view">{{JSON.stringify(detail,null,2)}}</pre></details></section>
    <section v-if="resource==='nodes'&&detail" class="panel padded">
      <div class="panel-head"><h2>노드 자원 및 VM</h2><div class="actions"><RouterLink class="button" :to="{path:'/vms',query:{node:id}}">노드 VM 목록</RouterLink><RouterLink class="button" :to="{path:'/vms',query:{node:id,state:'abnormal'}}">장애 VM</RouterLink><RouterLink class="button" :to="{path:'/storage',query:{kind:'raw',node:id}}">RAW 관리</RouterLink></div></div>
      <div v-if="detail.state==='ready'" class="grid-two"><div v-for="key in ['cpus','memory_mib','disk_bytes']" :key="key" class="node-resource"><span>{{({cpus:'CPU',memory_mib:'메모리',disk_bytes:'디스크'})[key]}}</span><strong>가용 {{resourceValue(detail.available?.[key],key)}}</strong><small>전체 {{resourceValue(detail.total?.[key],key)}}</small></div></div>
      <p v-else class="muted">노드 연결 상태를 확인하세요.</p>
      <p v-if="proxyLabel(detail)" class="muted">{{proxyLabel(detail)}} · {{detail.dxg_proxy_available?'사용 가능':'사용 불가'}}</p>
    </section>
    <section v-if="resource==='nodes'&&detail&&proxyLabel(detail)" class="panel">
      <div class="panel-head"><div><h2>{{proxyLabel(detail)}}</h2><p v-if="detail.gpu_proxy?.cuda" class="muted">CUDA {{cudaVersion(detail.gpu_proxy.cuda.driver_version)}}</p></div><span :class="['badge',detail.dxg_proxy_available?'good':'warn']">{{detail.dxg_proxy_available?'사용 가능':'사용 불가'}}</span></div>
      <div v-if="cudaDevices(detail).length" class="table-scroll"><table><thead><tr><th>장치</th><th>GPU 메모리</th><th>Compute Capability</th></tr></thead><tbody><tr v-for="(gpu,index) in cudaDevices(detail)" :key="index"><td><strong>{{gpu.name}}</strong><small>{{gpu.integrated?'통합 GPU':'외장 GPU'}}</small></td><td>{{bytes(gpu.total_memory_bytes)}}<small v-if="gpu.integrated">시스템 공유 메모리</small></td><td>{{gpu.compute_capability}}</td></tr></tbody></table></div>
    </section>
    <section v-if="resource==='nodes' && detail" class="panel"><div class="panel-head"><h2>PCI GPU 장치</h2></div><div v-if="!detail.gpu_devices?.length" class="empty">감지된 PCI GPU가 없습니다.</div><div v-else class="table-scroll"><table><thead><tr><th>PCI 주소</th><th>장치 ID</th><th>드라이버</th><th>IOMMU 그룹</th><th>할당 상태</th></tr></thead><tbody><tr v-for="gpu in detail.gpu_devices" :key="gpu.address"><td>{{gpu.address}}</td><td><strong v-if="gpu.name">{{gpu.name}}</strong><small>{{gpu.vendor}}:{{gpu.device}}</small></td><td>{{gpu.driver||'—'}}</td><td>{{gpu.iommu_group||'—'}}</td><td><span :class="['badge',gpu.available?'good':'neutral']">{{gpu.available?'할당 가능':'할당 불가'}}</span><small v-if="!gpu.available">{{gpu.reason}}</small></td></tr></tbody></table></div></section>
    <section v-if="nodes" class="panel"><div class="panel-head"><h2>노드별 적용 상태</h2></div><pre class="json-view">{{JSON.stringify(nodes,null,2)}}</pre></section>
  </template>
  <section v-else class="panel"><div class="toolbar"><input v-model="search" placeholder="이름 또는 상태 검색"><span class="muted">{{filtered.length}}개 항목</span></div><div v-if="!filtered.length" class="empty">표시할 항목이 없습니다.</div>
    <div v-else-if="resource==='nodes'" class="table-scroll"><table class="node-list-table"><thead><tr><th>노드</th><th>아키텍처</th><th>상태</th><th>CPU</th><th>메모리</th><th>호스트 디스크</th><th>GPU</th><th>VM</th><th>비정상 VM</th></tr></thead><tbody><tr v-for="item in filtered" :key="item.name" ><td><RouterLink class="resource-link" :to="detailPath(item.name)"><strong>{{item.name}}</strong></RouterLink><small>{{item.url}}</small></td><td>{{architectureLabel(nodeArchitecture(item))}}</td><td><span :class="['badge',item.state==='ready'?'good':item.state==='unreachable'?'bad':'warn']">{{item.state}}</span></td><td v-for="key in ['cpus','memory_mib','disk_bytes']" :key="key"><div v-if="item.state==='ready'" class="node-resource"><span>사용·예약 {{resourceValue(used(item,key),key)}}</span><strong>가용 {{resourceValue(item.available?.[key],key)}}</strong><small>전체 {{resourceValue(item.total?.[key],key)}}</small></div><span v-else class="muted">상태 확인 불가</span></td><td><template v-if="cudaDevices(item).length"><strong v-for="(gpu,index) in cudaDevices(item)" :key="index">{{gpu.name}}<small>{{bytes(gpu.total_memory_bytes)}}{{gpu.integrated?' · 공유 메모리':''}}</small></strong></template><template v-if="item.gpu_devices?.length||!proxyLabel(item)"><strong>{{item.gpu_devices?.filter(gpu=>gpu.available).length||0}} / {{item.gpu_devices?.length||0}}</strong><small>PCI GPU 가용 / 전체</small></template><small v-if="proxyLabel(item)">{{proxyLabel(item)}} · {{item.dxg_proxy_available?'사용 가능':'사용 불가'}}</small></td><td><RouterLink class="resource-link" :to="{path:'/vms',query:{node:item.name}}"><strong>{{vmsKnown?(vmCounts.get(item.name)?.total||0):'—'}}</strong><small>실행 중 {{item.active_vms}}</small></RouterLink></td><td><RouterLink :to="{path:'/vms',query:{node:item.name,state:'abnormal'}}"><span :class="['badge',(vmCounts.get(item.name)?.abnormal||0)>0?'bad':'good']">{{vmsKnown?(vmCounts.get(item.name)?.abnormal||0):'—'}}</span></RouterLink></td></tr></tbody></table><p class="node-list-note">사용·예약 = 전체 − VM 배치 가능량입니다. VM 수에는 중지된 VM 기록도 포함합니다. 비정상 VM은 실패 상태 또는 실행 중 노드 연결이 끊긴 VM입니다.</p></div>
    <div v-else-if="resource==='service-groups'" class="table-scroll"><table><thead><tr><th>이름</th><th>노드</th><th>VM (준비 / 목표)</th><th>구성</th><th>상태</th></tr></thead><tbody><tr v-for="item in filtered" :key="item.name" ><td><RouterLink class="resource-link" :to="detailPath(item.name)"><strong>{{item.display_name||item.name}}</strong></RouterLink><small v-if="groupAccess.enabled">{{resourceLabel(item)}}</small></td><td>{{item.vm_ids ? [...new Set(item.members.map(m=>m.node))].join(', ') : item.source_node}}</td><td>{{readyMembers(item)}} / {{replicaRange(item)}}</td><td>{{item.vm_ids?'기존 VM':item.live_snapshot?'실행 상태 CoW':item.source_vm_id?'VM 복제':'콜드 부팅'}}</td><td><span :class="['badge',item.error?'bad':readyMembers(item)>0?'good':'neutral']">{{item.deleting?'삭제 중':item.error?'오류':phaseLabel(item)}}</span></td></tr></tbody></table></div>
    <RouterLink v-else v-for="item in filtered" :key="item[c.id]" class="list-row" :to="detailPath(item[c.id])"><span class="row-title">{{item.display_name||item[c.id]}}<small v-if="groupAccess.enabled">{{resourceLabel(item)}}</small><small>{{item.url||item.cidr||item.protocol||item.lan||item.owner_node||''}}</small></span><span :class="['badge',item.state==='ready'||item.gateway_ready?'good':item.error?'bad':'neutral']">{{item.state|| (item.deleting?'deleting':item.error?'error':'상세 보기')}}</span></RouterLink></section>
  <EditorDialog v-if="dialog === 'scale' || dialog === 'resume'" :title="dialog==='resume' ? '자동 확장 복귀' : '고정 대수 변경'" :error="error" :busy="busy"
    :submit-disabled="!!scalePreview.error"
    submit-label="적용" @close="dialog = ''; error = ''" @submit="scaleGroup">
    <p>{{scaleSource.display_name || scaleSource.name}}</p>
    <label v-if="dialog==='scale'">목표 리플리카 수<input v-model.number="replicaTarget" type="number" :min="scaleSource.source_vm_id ? 0 : 1" max="128" required></label>
    <p aria-live="polite"><strong>{{scalePreview.error || scalePreview.summary}}</strong></p>
    <p class="muted">{{scalePreview.impact}}</p>
  </EditorDialog>
  <ResourceRegistration v-else-if="dialog && resource !== 'nodes'" :resource="resource" :title="c.title"
    :initial="dialog === 'edit' ? detail : null" :initial-name="initialName" @close="dialog = ''" @saved="saved" />
  <EditorDialog v-else-if="dialog" class="wide-editor" :title="c.title + (dialog === 'create' ? ' 생성' : ' 수정')"
    :busy="busy" :error="error" submit-label="요청 보내기" @close="dialog = ''; error = ''" @submit="saveNode">
    <p class="muted">{{ c.hint }}</p>
    <label>설정 JSON<textarea v-model="draft" class="code-input" spellcheck="false" rows="16"></textarea></label>
  </EditorDialog>
</template>
