<script setup>
import { computed, onMounted, ref } from 'vue'
import { auth, groupAccess, loadGroups, remu, request, cachedRequest } from '../api'
import VMDeleteDialog from '../components/VMDeleteDialog.vue'
import ResourceShare from '../components/ResourceShare.vue'
import QuotaTable from '../components/QuotaTable.vue'

const selected = ref(''), name = ref(''), creating = ref(false), error = ref(''), notice = ref(''), busy = ref(false)
const quota = ref(null), members = ref([]), users = ref(cachedRequest('/users')??[]), nodes = ref(cachedRequest('/remu/nodes')??[]), policy = ref({mode:'all',node_ids:[]})
const networkPolicy = ref({nat_allowed:false,external_ports:[],ingress_domains:[]}), ports = ref(''), domains = ref('')
const principal = ref(''), memberRole = ref('member'), search = ref(''), eligible = ref([])
const resources=ref([]), transferSelected=ref([]), transferGroup=ref(''), transferOwner=ref(''), transferMembers=ref([])
const deleteDialog=ref(null), operations=ref(cachedRequest('/operations')??[]), blockers=ref(null)
const limits = ref({cpus:null,memory_mib:null,disk_bytes:null,vms:null})
const fields = [['cpus','vCPU',1],['memory_mib','메모리 (GiB)',1024],['disk_bytes','디스크 (GiB)',2**30],['vms','VM 대수',1]]
const admin = computed(() => auth.user?.role === 'admin')
const group = computed(() => groupAccess.groups.find(g => g.id === selected.value))
const manages = computed(() => admin.value || group.value?.role === 'group_admin')
const base = () => `/groups/${encodeURIComponent(selected.value)}`
const readable = (key, value) => value==null ? '무제한' : `${Number((value / fields.find(f=>f[0]===key)[2]).toFixed(3))}`
function editValue(key, value) { limits.value[key] = value === '' ? null : Number(value)*fields.find(f=>f[0]===key)[2] }
function setLimit(key,event) { limits.value[key]=event.target.checked?null:0 }
let activeRuns=0
async function run(task,message) {activeRuns++;busy.value=true;error.value='';notice.value='';try{await task();notice.value=message||''}catch(e){error.value=e.message}finally{busy.value=--activeRuns>0}}
async function select(id) {
  selected.value=id;creating.value=false;quota.value=null;blockers.value=null;members.value=[];resources.value=[];transferSelected.value=[];eligible.value=[];principal.value='';memberRole.value='member'
  if (!id) return
  const path=base()
  name.value=cachedRequest(path)?.name??group.value?.name??''
  quota.value=cachedRequest(path+'/quota')??null
  limits.value=Object.fromEntries(fields.map(([key])=>[key,quota.value?.[key]?.limit??null]))
  policy.value=cachedRequest(path+'/nodes')??{mode:'all',node_ids:[]}
  networkPolicy.value=cachedRequest(path+'/network-policy')??{nat_allowed:false,external_ports:[],ingress_domains:[]}
  ports.value=networkPolicy.value.external_ports.join(', ');domains.value=networkPolicy.value.ingress_domains.join(', ')
  if(manages.value){members.value=cachedRequest(path+'/members')??[];resources.value=cachedRequest(path+'/resources')??[]}
  if(admin.value)blockers.value=cachedRequest(path+'/deletion-blockers')??null
  await run(async()=>{
    const tasks=[
      request(path).then(details=>{if(selected.value===id)name.value=details.name}),
      request(path+'/quota').then(q=>{if(selected.value===id){quota.value=q;limits.value=Object.fromEntries(fields.map(([key])=>[key,q[key].limit]))}}),
      request(path+'/nodes').then(n=>{if(selected.value===id)policy.value=n}),
      request(path+'/network-policy').then(network=>{if(selected.value===id){networkPolicy.value=network;ports.value=network.external_ports.join(', ');domains.value=network.ingress_domains.join(', ')}}),
    ]
    if (manages.value) tasks.push(request(path+'/members').then(value=>{if(selected.value===id)members.value=value}),request(path+'/resources').then(value=>{if(selected.value===id)resources.value=value}))
    if(admin.value) tasks.push(request(path+'/deletion-blockers').then(value=>{if(selected.value===id)blockers.value=value}))
    const results=await Promise.allSettled(tasks)
    const failed=results.find(result=>result.status==='rejected')
    if(failed)throw failed.reason
  })
}
async function refresh(){
  const initial=selected.value||groupAccess.selected||groupAccess.groups[0]?.id||''
  const tasks=[select(initial),loadGroups().then(()=>{if(!groupAccess.groups.some(group=>group.id===selected.value))return select(groupAccess.selected||groupAccess.groups[0]?.id||'')})]
  if(admin.value)tasks.push(request('/users').then(value=>{users.value=value}),request('/remu/nodes').then(value=>{nodes.value=value}),request('/operations').then(value=>{operations.value=value}))
  const results=await Promise.allSettled(tasks),failed=results.find(result=>result.status==='rejected')
  if(failed)throw failed.reason
}
onMounted(()=>run(refresh))
function begin(){creating.value=true;selected.value='';name.value='';quota.value=null;limits.value={cpus:null,memory_mib:null,disk_bytes:null,vms:null}}
async function saveGroup(){await run(async()=>{
  if (creating.value) {const g=await request('/groups',{method:'POST',body:{name:name.value,limits:limits.value}});await loadGroups();await select(g.id)}
  else {await request(base(),{method:'PATCH',body:{name:name.value}});await request(base()+'/quota',{method:'PUT',body:limits.value});await request(base()+'/nodes',{method:'PUT',body:policy.value.mode==='all'?{mode:'all',node_ids:[]}:policy.value});await request(base()+'/network-policy',{method:'PUT',body:{nat_allowed:networkPolicy.value.nat_allowed,external_ports:ports.value.split(/[,\s]+/).filter(Boolean).map(Number),ingress_domains:domains.value.split(/[,\s]+/).filter(Boolean)}});await loadGroups();await select(selected.value)}
},'그룹 설정을 저장했습니다.')}
async function removeGroup(){
  await run(async()=>{
    blockers.value=await request(base()+'/deletion-blockers')
    if(!blockers.value.can_delete)throw new Error('그룹 삭제 전에 아래 리소스, 멤버십 및 수신 공유를 정리하세요.')
    if(!confirm(`${name.value} 그룹을 삭제할까요?`))return
    await request(base(),{method:'DELETE'});selected.value='';await refresh();notice.value='그룹을 삭제했습니다.'
  })
}
async function removeIncoming(item){
  await run(async()=>{
    await request(`/resources/${item.kind}/${encodeURIComponent(item.id)}/shares/${encodeURIComponent(selected.value)}`,{method:'DELETE'})
    blockers.value=await request(base()+'/deletion-blockers')
  },'수신 공유를 회수했습니다.')
}
async function searchUsers(){await run(async()=>{eligible.value=await request(`${base()}/eligible-users?username=${encodeURIComponent(search.value)}`)})}
async function addMember(){await run(async()=>{await request(`${base()}/members/${encodeURIComponent(principal.value)}`,{method:'PUT',body:{role:memberRole.value}});members.value=await request(base()+'/members');principal.value=''},'멤버를 저장했습니다.')}
async function removeMember(member){await run(async()=>{await request(`${base()}/members/${encodeURIComponent(member.user_id)}`,{method:'DELETE'});members.value=await request(base()+'/members');if(admin.value)blockers.value=await request(base()+'/deletion-blockers')},'멤버를 제거했습니다.')}
function userName(id){return users.value.find(u=>u.principal===id)?.display_name||eligible.value.find(u=>u.principal===id)?.display_name||id}
const resourcePaths={vm:'vms',snapshot:'snapshots',raw:'storage/raw',rbd:'storage/rbd',cephfs:'storage/cephfs',iso:'storage/iso',network:'networks',router:'routers',forward:'network-forwards',ingress:'ingresses',certificate:'ingress-certificates',service_group:'service-groups',artifact:'artifacts'}
const resourcePath=item=>`${resourcePaths[item.kind]}/${item.kind==='raw'?item.id.split(':').map(encodeURIComponent).join('/'):encodeURIComponent(item.id)}`
const resourceKey=item=>`${item.kind}/${item.id}`
const transferQuota=ref(null), transferNodes=ref(null)
const transferItems=computed(()=>{
  const selected=new Set(transferSelected.value)
  const members=resources.value.filter(item=>item.kind==='vm'&&item.service_group&&selected.has(`service_group/${item.service_group}`))
  for(const member of members)selected.add(resourceKey(member))
  return resources.value.filter(item=>selected.has(resourceKey(item))||(item.parent_vm&&selected.has(`vm/${item.parent_vm}`)))
})
const defaultOnly=computed(()=>transferItems.value.length===1&&transferItems.value[0].kind==='network'&&transferItems.value[0].id==='default')
const transferAmount=computed(()=>Object.fromEntries(fields.map(([key])=>[key,transferItems.value.filter(item=>item.group_id!==transferGroup.value).reduce((total,item)=>total+(item.amount?.[key]||0),0)])))
const transferDependencies=computed(()=>{
  const refs=new Map()
  for(const item of transferItems.value)for(const dep of item.dependencies||[]){
    const key=`${dep.consumer_kind}/${dep.consumer_id} → ${dep.target_kind}/${dep.target_id}`
    refs.set(key,dep)
  }
  return [...refs.keys()]
})
const blockedNodes=computed(()=>transferNodes.value?.mode==='selected'?transferItems.value.filter(item=>['vm','raw'].includes(item.kind)&&item.node&&!transferNodes.value.node_ids.includes(item.node)):[])
async function refreshResources(){resources.value=await request(base()+'/resources');quota.value=await request(base()+'/quota');if(admin.value)blockers.value=await request(base()+'/deletion-blockers')}
async function stopVM(item){await run(async()=>{await remu(resourcePath(item)+'/stop',{method:'POST',body:{}});await refreshResources()},'VM을 중지했습니다.')}
async function deleteItem(item){
  if(item.kind==='vm'){deleteDialog.value.open(item);return}
  if(!confirm(`${item.name||item.id} 리소스를 삭제할까요?`))return
  await run(async()=>{if(item.kind==='artifact')await request('/resources/'+resourcePath(item),{method:'DELETE'});else await remu(resourcePath(item),{method:'DELETE'});await refreshResources()},'리소스를 삭제했습니다.')
}
async function retryOperation(item){await run(async()=>{await request('/operations/retry',{method:'POST',body:{kind:item.kind,id:item.id}});operations.value=await request('/operations')},'정산 재시도를 요청했습니다.')}
async function loadTransferMembers(){
  transferOwner.value='';transferQuota.value=null;transferNodes.value=null;transferMembers.value=[]
  if(!transferGroup.value)return
  const path=`/groups/${encodeURIComponent(transferGroup.value)}`
  ;[transferMembers.value,transferQuota.value,transferNodes.value]=await Promise.all([request(path+'/members'),request(path+'/quota'),request(path+'/nodes')])
}
async function transfer(){await run(async()=>{const resource_ids=resources.value.filter(item=>transferSelected.value.includes(resourceKey(item))).map(item=>({kind:item.kind,id:item.id}));await request('/resources/transfer',{method:'POST',body:{resource_ids,target_group_id:transferGroup.value,target_owner_id:defaultOnly.value?'system':transferOwner.value}});await select(selected.value)},'소유권을 이전했습니다.')}
</script>

<template>
  <div class="page-head"><div><h1>그룹 관리</h1><p>그룹별 리소스 쿼터, 허용 노드와 멤버십을 관리합니다.</p></div><button v-if="admin" class="primary" @click="begin">+ 그룹 생성</button></div>
  <p v-if="error" class="error-banner">{{error}}</p><p v-if="notice" class="success-banner">{{notice}}</p>
  <section class="panel padded"><label>관리 그룹<select :value="selected" @change="select($event.target.value)"><option value="">그룹 선택</option><option v-for="g in groupAccess.groups" :key="g.id" :value="g.id">{{g.name}}</option></select></label></section>
  <form v-if="creating||group" class="panel padded" @submit.prevent="saveGroup">
    <h2>{{creating?'새 그룹':'그룹 설정'}}</h2><label>그룹 이름<input v-model="name" :disabled="!admin" required maxlength="100"></label>
    <h3>리소스 쿼터</h3><div class="table-scroll"><table><thead><tr><th>항목</th><th>제한</th><th>할당</th><th>예약</th><th>잔여</th></tr></thead><tbody><tr v-for="[key,label,scale] in fields" :key="key"><td>{{label}}</td><td><div class="actions"><label class="inline-check"><input type="checkbox" :checked="limits[key]===null" :disabled="!admin" @change="setLimit(key,$event)">무제한</label><input v-if="limits[key]!==null" type="number" min="0" :step="scale===1?1:0.001" :value="limits[key]/scale" :disabled="!admin" @input="editValue(key,$event.target.value)" required></div></td><td>{{quota?readable(key,quota[key].allocated):'—'}}</td><td>{{quota?readable(key,quota[key].reserved):'—'}}</td><td>{{quota?readable(key,quota[key].available):'—'}}</td></tr></tbody></table></div>
    <template v-if="!creating"><h3>허용 노드</h3><label>배치 모드<select v-model="policy.mode" :disabled="!admin"><option value="all">전체 노드</option><option value="selected">지정 노드</option></select></label><div v-if="policy.mode==='selected'" class="checks"><template v-if="admin"><label v-for="n in nodes" :key="n.name"><input type="checkbox" v-model="policy.node_ids" :value="n.name">{{n.name}}</label></template><span v-else>{{policy.node_ids.join(', ')}}</span></div></template>
    <template v-if="!creating"><h3>외부 네트워크 정책</h3><label class="inline-check"><input type="checkbox" v-model="networkPolicy.nat_allowed" :disabled="!admin">NAT 허용</label><div class="field-grid"><label>허용 외부 포트<input v-model="ports" :disabled="!admin" placeholder="80, 443, 8080"></label><label>허용 인그레스 도메인<input v-model="domains" :disabled="!admin" placeholder="example.com, *.example.com"></label></div></template>
    <div v-if="admin" class="actions end"><button v-if="!creating" type="button" class="danger" :disabled="busy" @click="removeGroup">그룹 삭제</button><button class="primary" :disabled="busy">저장</button></div>
  </form>
  <section v-if="group&&admin&&blockers&&!blockers.can_delete" class="panel padded">
    <h2>그룹 삭제 전 정리</h2>
    <p>소유 리소스 {{blockers.resources.length}}개 · 멤버 {{blockers.members.length}}명 · 수신 공유 {{blockers.incoming_shares.length}}개</p>
    <div v-if="blockers.incoming_shares.length" class="table-scroll"><table><thead><tr><th>수신 리소스</th><th>권한</th><th>관리</th></tr></thead><tbody><tr v-for="item in blockers.incoming_shares" :key="resourceKey(item)"><td>{{item.kind}} / {{item.name}}<small>{{item.id}}</small></td><td>{{item.permission==='use'?'조회 + 사용':'조회'}}</td><td><button type="button" class="danger small" :disabled="busy" @click="removeIncoming(item)">공유 회수</button></td></tr></tbody></table></div>
  </section>
  <section v-if="group&&manages" class="panel padded"><h2>멤버십</h2><div class="table-scroll"><table><thead><tr><th>사용자</th><th>역할</th><th>작업</th></tr></thead><tbody><tr v-for="member in members" :key="member.user_id"><td>{{userName(member.user_id)}}</td><td>{{member.role==='group_admin'?'그룹 관리자':'일반 사용자'}}</td><td><button v-if="admin||member.role==='member'" class="danger small" :disabled="busy" @click="removeMember(member)">제거</button></td></tr></tbody></table></div><form class="field-grid" @submit.prevent="addMember"><label v-if="admin">사용자<select v-model="principal" required><option value="">사용자 선택</option><option v-for="u in users.filter(u=>u.active)" :key="u.id" :value="u.principal">{{u.display_name}} ({{u.username}})</option></select></label><template v-else><label>사용자 계정<div class="actions"><input v-model="search" placeholder="사용자 이름"><button class="button" type="button" @click="searchUsers">검색</button></div></label><label>사용자<select v-model="principal" required><option value="">사용자 선택</option><option v-for="u in eligible" :key="u.principal" :value="u.principal">{{u.display_name}} ({{u.username}})</option></select></label></template><label>역할<select v-model="memberRole"><option value="member">일반 사용자</option><option v-if="admin" value="group_admin">그룹 관리자</option></select></label><button class="primary" :disabled="busy||!principal">멤버 추가 / 변경</button></form></section>
  <section v-if="group&&manages" class="panel padded"><h2>그룹 소유 리소스</h2><div class="table-scroll"><table><thead><tr><th v-if="admin">이전</th><th>종류</th><th>이름 · 식별자</th><th>상태</th><th>작업</th></tr></thead><tbody><tr v-for="item in resources" :key="resourceKey(item)"><td v-if="admin"><input v-model="transferSelected" :value="resourceKey(item)" type="checkbox" :disabled="item.kind==='snapshot'||!!item.service_group||item.state==='pending'"></td><td>{{item.kind}}</td><td>{{item.name||item.id}}<small v-if="item.name">{{item.id}}</small></td><td>{{item.state}}<small v-if="item.placement_allowed===false">허용 노드 밖 {{item.node||""}}</small></td><td><div class="actions"><ResourceShare v-if="item.kind==='vm'&&item.state==='retained'" kind="vm" :item="item" @changed="refreshResources"/><button v-if="item.kind==='vm'&&item.permissions.stop&&['running','paused'].includes(item.state)" class="button small" @click="stopVM(item)">중지</button><button v-if="item.permissions.delete&&resourcePaths[item.kind]&&item.state!=='retained'" class="danger small" :disabled="busy||item.dependent||item.state==='pending'||(item.kind==='vm'&&!['stopped','failed'].includes(item.state))" @click="deleteItem(item)">삭제</button></div></td></tr></tbody></table></div><form v-if="admin&&transferSelected.length" class="field-grid" @submit.prevent="transfer"><label>이전할 그룹<select v-model="transferGroup" required @change="loadTransferMembers"><option value="">그룹 선택</option><option v-for="g in groupAccess.groups" :key="g.id" :value="g.id">{{g.name}}</option></select></label><label v-if="!defaultOnly">새 소유자<select v-model="transferOwner" required><option value="">소유자 선택</option><option v-for="m in transferMembers" :key="m.user_id" :value="m.user_id">{{userName(m.user_id)}}</option></select></label><p v-else class="muted">기본 LAN 관리 소유자 · 시스템</p><button class="primary" :disabled="busy||(!defaultOnly&&!transferOwner)||blockedNodes.length">선택한 {{transferSelected.length}}개 이전</button></form><template v-if="admin&&transferSelected.length&&transferGroup"><p>이전 대상 {{transferItems.length}}개 (종속 스냅샷 및 서비스 멤버 포함)</p><QuotaTable :quota="transferQuota" :requested="transferAmount"/><details v-if="transferDependencies.length"><summary>연결 리소스 및 의존 관계 {{transferDependencies.length}}개</summary><ul><li v-for="dep in transferDependencies" :key="dep">{{dep}}</li></ul></details><p v-if="blockedNodes.length" class="error-banner">대상 그룹에서 허용하지 않는 노드에 위치한 VM 또는 RAW가 {{blockedNodes.length}}개 있습니다.</p></template></section>
  <section v-if="admin" class="panel padded">
    <div class="panel-head"><h2>정산 대기 작업</h2><button class="button" @click="refresh">새로고침</button></div>
    <div v-if="!operations.length" class="empty">정산 대기 작업이 없습니다.</div>
    <div v-else class="table-scroll"><table><thead><tr><th>리소스</th><th>그룹 · 노드</th><th>작업</th><th>시도 및 최근 오류</th><th>작업</th></tr></thead>
      <tbody><tr v-for="item in operations" :key="resourceKey(item)"><td>{{item.kind}} / {{item.name}}<small>{{item.id}}</small></td><td>{{item.group_id}}<small>{{item.node||'—'}}</small></td><td>{{item.operation||'작업 기록 없음'}}<small>{{item.next_attempt||'확인 대기'}}</small></td><td>{{item.attempts??'—'}}<small>{{item.last_error||'백엔드 확인 대기'}}</small></td><td><button v-if="item.operation" class="button small" :disabled="busy" @click="retryOperation(item)">재시도</button></td></tr></tbody>
    </table></div>
  </section>
  <VMDeleteDialog ref="deleteDialog" @deleted="refreshResources"/>
</template>
