<script setup>
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { auth, remu, cachedRemu, canCreate, canResource, groupAccess, matchesOwnership, resourceLabel } from '../api'
import ResourceShare from '../components/ResourceShare.vue'
import ResourceRegistration from '../components/ResourceRegistration.vue'

const route=useRoute(),router=useRouter()
const config={
  nodes:{title:'노드',subtitle:'클러스터 호스트의 연결과 자원을 관리합니다.',id:'name',create:true,edit:true,remove:true,template:{name:'node-c',url:'https://node-c.example:8081',token:'',underlay_ip:'10.1.0.11'},hint:'등록 시 노드 API 토큰을 입력하세요. 저장 후 토큰은 다시 표시되지 않습니다.'},
  networks:{title:'네트워크',subtitle:'클러스터 LAN과 NAT 게이트웨이를 관리합니다.',id:'name',create:true,edit:false,remove:true},
  routers:{title:'가상 라우터',subtitle:'LAN 연결과 방화벽 정책을 관리합니다.',id:'name',create:true,edit:true,remove:true},
  'service-groups':{title:'서비스 그룹',subtitle:'TCP 서비스의 VM 수와 자동 확장 정책을 관리합니다.',id:'name',create:true,edit:false,remove:true}
}
const c=computed(()=>config[route.params.resource]);const resource=computed(()=>route.params.resource);const id=computed(()=>route.params.id)
const kinds={networks:'network',routers:'router','service-groups':'service_group'}
const initialList=cachedRemu(resource.value),initialDetail=id.value?cachedRemu(`${resource.value}/${encodeURIComponent(id.value)}`):undefined
const initialNodes=resource.value==='routers'&&id.value?cachedRemu(`routers/${encodeURIComponent(id.value)}/nodes`):undefined
const initialVMs=cachedRemu('vms'),vmsKnown=ref(initialVMs!==undefined)
const items=ref(initialList??[]),detail=ref(initialDetail??null),nodes=ref(initialNodes??null),nodeVms=ref(initialVMs??[]),error=ref(''),notice=ref(''),loading=ref((id.value?initialDetail:initialList)===undefined),dialog=ref(''),draft=ref(''),busy=ref(false),search=ref('')
let timer
const filtered=computed(()=>items.value.filter(x=>(resource.value==='nodes'||matchesOwnership(x))&&JSON.stringify(x).toLowerCase().includes(search.value.toLowerCase())))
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
function open(mode) {
  dialog.value = mode
  notice.value = ''
  if (resource.value === 'nodes') {
    draft.value = JSON.stringify(mode === 'create' ? c.value.template : detail.value, null, 2)
  }
}
async function saved(name) {
  dialog.value = ''
  draft.value = ''
  if (!id.value && name) {
    await router.push(`/${resource.value}/${encodeURIComponent(name)}`)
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
async function remove(){if(!confirm(`${id.value} 항목을 삭제하시겠습니까?`))return;busy.value=true;try{await remu(resource.value+'/'+encodeURIComponent(id.value),{method:'DELETE'});router.push('/'+resource.value)}catch(e){error.value=e.message}finally{busy.value=false}}
onMounted(()=>{load();timer=setInterval(()=>{if(!dialog.value)load()},10000)})
onUnmounted(()=>clearInterval(timer))
</script>
<template>
  <div class="page-head"><div><div class="eyebrow">CLUSTER RESOURCE</div><h1>{{c.title}}<span v-if="id"> / {{id}}</span></h1><p>{{c.subtitle}}</p></div><div class="actions"><button class="button" @click="load">↻ 새로고침</button><button v-if="!id&&c.create&&(resource==='nodes'?auth.user.role==='admin':canCreate())" class="primary" @click="open('create')">+ 새 {{c.title}}</button></div></div>
  <p v-if="error" class="error-banner">{{error}}</p><p v-if="notice" class="success-banner">{{notice}}</p>
  <div v-if="loading" class="empty">불러오는 중…</div>
  <template v-else-if="id">
    <div class="detail-actions"><RouterLink class="button" :to="'/'+resource">← 목록</RouterLink><div class="actions"><ResourceShare v-if="detail&&kinds[resource]" :kind="kinds[resource]" :item="detail" @changed="load"/><button v-if="detail&&c.edit&&(resource==='nodes'?auth.user.role==='admin':canResource(detail,'manage'))" class="button" @click="open('edit')">설정 수정</button><button v-if="detail&&c.remove&&(resource==='nodes'?auth.user.role==='admin':canResource(detail,'delete'))" class="danger" :disabled="busy" @click="remove">삭제</button></div></div>
    <section class="panel"><div class="panel-head"><h2>상세 정보</h2><span v-if="detail?.state" :class="['badge',detail.state==='ready'?'good':'neutral']">{{detail.state}}</span></div><div class="kv"><template v-for="(value,key) in detail" :key="key"><div v-if="typeof value!=='object'" class="kv-row"><span>{{key}}</span><strong>{{value??'—'}}</strong></div></template></div><pre class="json-view">{{JSON.stringify(detail,null,2)}}</pre></section>
    <section v-if="resource==='nodes' && detail" class="panel"><div class="panel-head"><h2>PCI GPU 장치</h2></div><div v-if="!detail.gpu_devices?.length" class="empty">감지된 GPU가 없습니다.</div><div v-else class="table-scroll"><table><thead><tr><th>PCI 주소</th><th>장치 ID</th><th>드라이버</th><th>IOMMU 그룹</th><th>할당 상태</th></tr></thead><tbody><tr v-for="gpu in detail.gpu_devices" :key="gpu.address"><td>{{gpu.address}}</td><td><strong v-if="gpu.name">{{gpu.name}}</strong><small>{{gpu.vendor}}:{{gpu.device}}</small></td><td>{{gpu.driver||'—'}}</td><td>{{gpu.iommu_group||'—'}}</td><td><span :class="['badge',gpu.available?'good':'neutral']">{{gpu.available?'할당 가능':'할당 불가'}}</span><small v-if="!gpu.available">{{gpu.reason}}</small></td></tr></tbody></table></div></section>
    <section v-if="nodes" class="panel"><div class="panel-head"><h2>노드별 적용 상태</h2></div><pre class="json-view">{{JSON.stringify(nodes,null,2)}}</pre></section>
  </template>
  <section v-else class="panel"><div class="toolbar"><input v-model="search" placeholder="이름 또는 상태 검색"><span class="muted">{{filtered.length}}개 항목</span></div><div v-if="!filtered.length" class="empty">표시할 항목이 없습니다.</div>
    <div v-else-if="resource==='nodes'" class="table-scroll"><table class="node-list-table"><thead><tr><th>노드</th><th>상태</th><th>CPU</th><th>메모리</th><th>호스트 디스크</th><th>GPU</th><th>VM</th><th>비정상 VM</th></tr></thead><tbody><tr v-for="item in filtered" :key="item.name" @click="$router.push('/nodes/'+encodeURIComponent(item.name))"><td><strong>{{item.name}}</strong><small>{{item.url}}</small></td><td><span :class="['badge',item.state==='ready'?'good':item.state==='unreachable'?'bad':'warn']">{{item.state}}</span></td><td v-for="key in ['cpus','memory_mib','disk_bytes']" :key="key"><div v-if="item.state==='ready'" class="node-resource"><span>사용·예약 {{resourceValue(used(item,key),key)}}</span><strong>가용 {{resourceValue(item.available?.[key],key)}}</strong><small>전체 {{resourceValue(item.total?.[key],key)}}</small></div><span v-else class="muted">상태 확인 불가</span></td><td><strong>{{item.gpu_devices?.filter(gpu=>gpu.available).length||0}} / {{item.gpu_devices?.length||0}}</strong><small>가용 / 전체</small></td><td><strong>{{vmsKnown?(vmCounts.get(item.name)?.total||0):'—'}}</strong><small>실행 중 {{item.active_vms}}</small></td><td><span :class="['badge',(vmCounts.get(item.name)?.abnormal||0)>0?'bad':'good']">{{vmsKnown?(vmCounts.get(item.name)?.abnormal||0):'—'}}</span></td></tr></tbody></table><p class="node-list-note">사용·예약 = 전체 − VM 배치 가능량입니다. VM 수에는 중지된 VM 기록도 포함합니다. 비정상 VM은 실패 상태 또는 실행 중 노드 연결이 끊긴 VM입니다.</p></div>
    <RouterLink v-else v-for="item in filtered" :key="item[c.id]" class="list-row" :to="'/'+resource+'/'+item[c.id]"><span class="row-title">{{item.display_name||item[c.id]}}<small v-if="groupAccess.enabled">{{resourceLabel(item)}}</small><small>{{item.url||item.cidr||item.protocol||item.lan||item.owner_node||''}}</small></span><span :class="['badge',item.state==='ready'||item.gateway_ready?'good':item.error?'bad':'neutral']">{{item.state|| (item.deleting?'deleting':item.error?'error':'상세 보기')}}</span></RouterLink></section>
  <ResourceRegistration v-if="dialog && resource !== 'nodes'" :resource="resource" :title="c.title"
    :initial="dialog === 'edit' ? detail : null" @close="dialog = ''" @saved="saved" />
  <div v-else-if="dialog" class="modal-backdrop" @click.self="dialog=''" @keydown.esc="dialog=''" tabindex="-1"><section class="modal"><div class="panel-head"><div><div class="eyebrow">{{dialog==='create'?'CREATE':'UPDATE'}}</div><h2>{{c.title}} {{dialog==='create'?'생성':'수정'}}</h2></div><button class="icon-button" @click="dialog=''">×</button></div><p class="muted">{{c.hint}}</p><p v-if="error" class="error-banner">{{error}}</p><label>설정 JSON<textarea v-model="draft" class="code-input" spellcheck="false" rows="16"></textarea></label><div class="actions end"><button class="button" @click="dialog=''">취소</button><button class="primary" :disabled="busy" @click="saveNode">{{busy?'처리 중…':'요청 보내기'}}</button></div></section></div>
</template>
