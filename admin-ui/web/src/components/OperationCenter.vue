<script setup>
import { computed, onMounted, onUnmounted, ref, toRef, watch } from 'vue'
import { useRoute } from 'vue-router'
import { auth, groupAccess, request } from '../api'
import { readState } from '../readState'
import ReadWarnings from './ReadWarnings.vue'
import { containerJobSource, containerJobs, containerJobTerminal, containerJobText } from '../containerJobs'
import { isoUpload, isoUploadBusy } from '../isoUpload'
import { qcow2Import, qcow2ImportBusy } from '../qcow2Import'
import { vmStateLabel } from '../vmOperations'

const props=defineProps({vmId:String,compact:Boolean,status:String})
const route=useRoute()
const vmSource = readState('VM 현황', 'vms')
const snapshotSource = readState('스냅샷', 'snapshots')
const archiveSource = readState('아카이브', 'archives')
const operationSource = readState('정산 작업', '/operations')
const auditSource = readState('감사 기록', '/audit')
const vms = toRef(vmSource,'data'), snapshots = toRef(snapshotSource,'data'), archives = toRef(archiveSource,'data')
const operations = toRef(operationSource,'data'), audit = toRef(auditSource,'data')
const jobs = [vmSource, snapshotSource, containerJobSource]
if (groupAccess.enabled || auth.user?.role !== 'viewer') jobs.push(archiveSource)
if (groupAccess.enabled && auth.user?.role === 'admin') jobs.push(operationSource)
const sources = [...jobs, auditSource]
const incomplete = computed(() => jobs.some(item => !item.known))
const loading = computed(() => sources.some(item => item.loading))
const actionError=ref(''),retrying=ref(''),filter=ref('all'),search=ref('')
watch(() => props.status || route.query.status, status => {
  filter.value = ['pending','failed','complete'].includes(status) ? status : 'all'
}, { immediate: true })
let timer
const sameGroup=item=>!groupAccess.selected||!item.group_id||item.group_id===groupAccess.selected
const matchVM=item=>!props.vmId||item.vmId===props.vmId
const vmLink=(id,tab)=>({path:'/vms/'+encodeURIComponent(id),query:{tab}})
const records=computed(()=>{
  const result=[]
  const add=(key,kind,item,status,detail,link,vmId,progress)=>result.push({key,kind,name:item.display_name||item.name||item.vm_name||item.id, status, detail, link,vmId,progress})
  for(const vm of vms.value) if(['starting','pausing','resuming','stopping','failed'].includes(vm.state)||vm.unreachable)
    add('vm:'+vm.id,'VM',vm,vm.state==='failed'||vm.unreachable?'failed':'pending',vm.error||(vm.unreachable?'노드 연결 끊김':vmStateLabel(vm)),vmLink(vm.id,'overview'),vm.id)
  for(const item of snapshots.value) add('snapshot:'+item.id,'스냅샷',{...item,name:item.id+(item.vm_name?' · '+item.vm_name:'')},item.state==='failed'?'failed':item.state==='saving'?'pending':'complete',item.error||item.state,{path:'/snapshots',query:{vm:item.vm_id}},item.vm_id)
  for(const item of archives.value) add('archive:'+item.id,'아카이브',item,item.error||item.state==='failed'?'failed':['complete','restored'].includes(item.state)?'complete':'pending',item.error||item.state,{path:'/archives',query:{vm:item.vm_id}},item.vm_id)
  for(const item of containerJobs.value.filter(sameGroup)) {
    const details = [item.error || containerJobText(item), item.resolved_image?.reference,
      ...(item.retained || []).map(reason => '보존 · ' + reason)].filter(Boolean)
    const link = item.kind === 'deployment' ? '/service-groups/' + encodeURIComponent(item.name)
      : item.vm_id ? vmLink(item.vm_id,'overview') : {path:'/storage',query:{kind:'raw',node:item.node}}
    const status = !containerJobTerminal(item) ? 'pending' : ['failed','delete_failed'].includes(item.state) ? 'failed' : 'complete'
    add('container:'+item.id,'컨테이너',item,status,details.join(' / '),link,item.vm_id)
  }
  for(const item of operations.value.filter(sameGroup)) {
    add('operation:'+item.kind+':'+item.id,'정산',item,item.last_error?'failed':'pending',item.last_error||item.operation||'정산 대기',{path:'/settings/groups'},item.kind==='vm'?item.id:undefined)
    result[result.length-1].operation=item
  }
  for(const [kind,item,busy,link] of [['ISO 업로드',isoUpload.value,isoUploadBusy.value,{path:'/storage',query:{kind:'iso'}}],['QCOW2 가져오기',qcow2Import.value,qcow2ImportBusy.value,{path:'/storage',query:{kind:'raw',node:qcow2Import.value?.node}}]])
    if(item)add(kind,kind,item,busy?'pending':item.error?'failed':item.phase==='cancelled'?'cancelled':'complete',item.error||({uploading:'업로드 중',registering:'등록 중',converting:'변환 중',complete:'완료',cancelled:'취소됨',cancelling:'취소 중'})[item.phase]||item.phase,link,undefined,busy?item.progress:undefined)
  return result.filter(matchVM).sort((a,b)=>({failed:0,pending:1,complete:2,cancelled:3}[a.status]-({failed:0,pending:1,complete:2,cancelled:3}[b.status])))
})
const labels={failed:'오류',pending:'진행 중',complete:'완료',cancelled:'취소됨'}
const counts=computed(()=>Object.fromEntries(Object.keys(labels).map(status=>[status,records.value.filter(item=>item.status===status).length])))
const visible=computed(()=>records.value.filter(item=>(filter.value==='all'||item.status===filter.value)&&[item.kind,item.name,item.detail].some(value=>String(value||'').toLowerCase().includes(search.value.toLowerCase()))))
const auditVM = event => {
  if(!props.vmId)return true
  const parts=String(event.resource||'').split(/[/?]/).filter(Boolean)
  return parts.some((part,index)=>part==='vms'&&parts[index+1]===props.vmId)
}
const recent=computed(()=>audit.value.filter(event=>
  (!groupAccess.selected||[event.group_id,event.target_group_id,event.previous_group_id].includes(groupAccess.selected))&&auditVM(event)
  &&[event.username,event.action,event.resource,event.result].some(value=>String(value||'').toLowerCase().includes(search.value.toLowerCase()))
).slice(0,props.compact?15:50))
function auditFailed(event){return !['ok','success','succeeded','complete','completed'].includes(event.result)&&!/^2\d\d$/.test(String(event.result))}
function load(){
  return Promise.all(sources.map(item => item.refresh()))
}
async function retry(item){
  if(retrying.value || !operationSource.confirmed)return
  retrying.value=item.key;actionError.value=''
  try{await request('/operations/retry',{method:'POST',body:{kind:item.operation.kind,id:item.operation.id}});await load()}
  catch(e){actionError.value=e.message}
  finally{retrying.value=''}
}
onMounted(()=>{load();timer=setInterval(load,10000)})
onUnmounted(()=>clearInterval(timer))
</script>
<template>
  <div v-if="!compact" class="page-head"><div><h1>작업 센터</h1><p>진행 중인 작업, 오류 및 최근 관리 이력을 확인합니다.</p></div><button class="button" :disabled="loading" @click="load">↻ 새로고침</button></div>
  <ReadWarnings :sources="sources" />
  <p v-if="actionError" class="error-banner" role="alert">{{actionError}}</p>
  <div class="metrics operation-metrics"><button v-for="status in ['failed','pending','complete']" :key="status" type="button" class="metric metric-button" :class="{active:filter===status}" @click="filter=filter===status?'all':status"><span>{{labels[status]}}</span><strong>{{incomplete ? '—' : counts[status]}}</strong></button></div>
  <section class="panel"><div class="panel-head"><h2>{{compact?'VM 작업 상태':'작업 상태'}}</h2><div class="actions"><button v-if="compact" class="button small" @click="load">새로고침</button><RouterLink v-if="compact" to="/operations">전체 작업 센터</RouterLink></div></div>
    <div class="toolbar multi"><input v-model="search" aria-label="작업 검색" placeholder="작업 또는 리소스 검색"><select v-model="filter" aria-label="작업 상태"><option value="all">모든 상태</option><option v-for="(label,key) in labels" :key="key" :value="key">{{label}}</option></select></div>
    <div v-if="!visible.length" class="empty">{{jobs.some(item=>item.initial)?'불러오는 중…':jobs.some(item=>item.error)?'일부 작업 상태 확인 불가':'표시할 작업이 없습니다.'}}</div>
    <div v-else class="table-scroll"><table class="operation-table"><thead><tr><th>종류</th><th>리소스</th><th>상태</th><th>내용</th><th>작업</th></tr></thead><tbody><tr v-for="item in visible" :key="item.key"><td>{{item.kind}}</td><td><RouterLink class="resource-link" :to="item.link">{{item.name}}</RouterLink></td><td><span :class="['badge',item.status==='failed'?'bad':item.status==='pending'?'warn':'good']">{{labels[item.status]}}</span></td><td>{{item.detail}}<progress v-if="Number.isFinite(item.progress)" :value="item.progress" max="100"></progress></td><td><button v-if="item.operation?.operation" class="button small" :disabled="!!retrying||!operationSource.confirmed" @click="retry(item)">정산 재시도</button><RouterLink v-else class="button small" :to="item.link">상세</RouterLink></td></tr></tbody></table></div>
  </section>
  <section class="panel"><div class="panel-head"><h2>최근 관리 이력</h2><RouterLink to="/settings/audit">감사 기록 →</RouterLink></div>
    <div v-if="!recent.length" class="empty">{{auditSource.initial?'불러오는 중…':auditSource.error?'관리 이력 확인 불가':'관리 이력이 없습니다.'}}</div>
    <div v-else class="table-scroll"><table class="operation-table"><thead><tr><th>시각</th><th>계정</th><th>작업</th><th>리소스</th><th>응답</th></tr></thead><tbody><tr v-for="event in recent" :key="event.id"><td>{{event.at}}</td><td>{{event.username||'—'}}</td><td>{{event.action}}</td><td class="mono">{{event.resource}}</td><td><span :class="['badge',auditFailed(event)?'bad':'neutral']">{{event.result}}</span></td></tr></tbody></table></div>
  </section>
</template>
