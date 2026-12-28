<script setup>
import { inject, computed, onMounted, onUnmounted, ref, toRef, watch } from 'vue'
import { routerViewLocationKey, useRouter } from 'vue-router'
import { auth, remu, groupAccess, canCreate, canResource, matchesOwnership, resourceLabel } from '../api'
import { bytes, guestMemory, rawDisk } from '../vmMetrics'
import { abnormalVM, canVMAction, vmActionLabels, vmStateLabel, vmStates } from '../vmOperations'
import VMDeleteDialog from '../components/VMDeleteDialog.vue'
import VMArchiveDialog from '../components/VMArchiveDialog.vue'
import ContainerVMCreate from '../components/ContainerVMCreate.vue'
import UsageMeter from '../components/UsageMeter.vue'
import ReadWarnings from '../components/ReadWarnings.vue'
import MoreActions from '../components/MoreActions.vue'
import { listMessage, readState } from '../readState'

const route = inject(routerViewLocationKey), router = useRouter()
const source = readState('VM 현황', 'vms')
const vms = toRef(source, 'data'), actionError = ref(''), notice = ref('')
const deleteDialog = ref(null), archiveDialog = ref(null), containerDialog = ref(null)
const selected = ref([]), pending = ref(new Set()), submitted = ref(new Map())
const defaults = ['cpu', 'memory']
const extraColumns = [['type','타입'],['vcpu','vCPU'],['cpu','CPU 사용률'],['memory','게스트 메모리'],['host','호스트 상주 RAM'],['disk','RAW 디스크'],['network','RX / TX']]
function queryField(key, fallback = '') {
  return computed({
    get: () => String(route.value.query[key] ?? fallback),
    set: value => router.replace({ query: { ...route.value.query, [key]: value || undefined } }),
  })
}
const search = queryField('q'), state = queryField('state'), node = queryField('node'), sort = queryField('sort','name'), direction = queryField('order','asc')
const columns = computed({
  get: () => route.value.query.columns === undefined ? defaults : String(route.value.query.columns).split(','),
  set: value => router.replace({query:{...route.value.query,columns:value.join(',')}}),
})
const shown = key => columns.value.includes(key)
const nodes = computed(() => [...new Set(vms.value.map(v=>v.node).filter(Boolean))].sort())
const canOperate = computed(() => groupAccess.enabled || auth.user?.role !== 'viewer')
const filtered = computed(() => {
  const items = vms.value.filter(v => matchesOwnership(v) &&
    (!state.value || (state.value==='abnormal'?abnormalVM(v):state.value==='unreachable'?v.unreachable:v.state===state.value)) &&
    (!node.value || v.node===node.value) &&
    [v.display_name||v.name,v.id,v.node,...(v.lans||[]).map(l=>l.address),v.lan?.address].join(' ').toLowerCase().includes(search.value.toLowerCase()))
  const sortValue = vm => ({
    name:vm.display_name||vm.name, state:vm.unreachable?'unreachable':vm.state, node:vm.node,
    vcpu:vm.cpus, cpu:vm.cpu_percent, memory:vm.memory_percent, disk:vm.disk_allocated_bytes, host:vm.host_memory_resident_bytes,
  })[sort.value]
  return items.sort((a,b) => {
    const x=sortValue(a), y=sortValue(b)
    if(x==null||y==null) return x==null ? (y==null?0:1) : -1
    return (typeof x==='number'&&typeof y==='number'?x-y:String(x).localeCompare(String(y),'ko',{numeric:true}))*(direction.value==='desc'?-1:1)
  })
})
const selectedVMs = computed(() => filtered.value.filter(vm => selected.value.includes(vm.id)))
const eligible = action => selectedVMs.value.filter(vm => available(vm,action))
const selectable = vm => ['start','stop','reboot','resume'].some(action=>available(vm,action))
const selectableVMs = computed(()=>filtered.value.filter(selectable))
const allSelected = computed(() => selectableVMs.value.length>0 && selectableVMs.value.every(vm=>selected.value.includes(vm.id)))
function toggleAll(event) {
  selected.value = event.target.checked ? selectableVMs.value.map(vm=>vm.id) : []
}
watch([search,state,node,()=>groupAccess.ownership],()=>{selected.value=[]})
const available = (vm,action) => source.confirmed && !pending.value.has(vm.id) && !submitted.value.has(vm.id) && canVMAction(vm,action)
const canReuse = vm => canCreate() && canResource(vm, 'use_resource')
const detail = (vm, tab) => ({path:'/vms/'+encodeURIComponent(vm.id),query:{tab,back:route.value.fullPath}})
const sortable = (key) => {
  router.replace({query:{...route.value.query,sort:key,order:sort.value===key&&direction.value==='asc'?'desc':'asc'}})
}
const sortMark = key => sort.value===key?(direction.value==='asc'?' ↑':' ↓'):''
const emptyMessage = computed(() => listMessage(source, filtered.value.length))
function resetFilters() {
  groupAccess.ownership = 'all'
  router.replace({query:{...route.value.query,q:undefined,state:undefined,node:undefined}})
}
let timer
const load = source.refresh
watch(() => source.confirmed, confirmed => {
  if (!confirmed) selected.value = []
})
watch(vms, items => {
  const now = Date.now()
  for (const [id, operation] of submitted.value) {
    const vm = items.find(item => item.id === id)
    if (!vm || vm.state !== operation.state || now - operation.at > 30000) submitted.value.delete(id)
  }
})
async function runAction(action, targets) {
  const items=targets.filter(vm=>available(vm,action))
  if(!items.length)return
  if(['stop','reboot'].includes(action)&&!confirm(items.map(vm=>vm.display_name||vm.name||vm.id).join(', ')+' · '+vmActionLabels[action]+' 요청을 보낼까요?'))return
  items.forEach(vm=>pending.value.add(vm.id))
  actionError.value='';notice.value=''
  const results=[]
  for(let offset=0;offset<items.length;offset+=8){
    const batch=await Promise.allSettled(items.slice(offset,offset+8).map(async vm=>{
      await remu('vms/'+encodeURIComponent(vm.id)+'/'+action,{method:'POST',body:{}})
      submitted.value.set(vm.id,{state:vm.state,at:Date.now()})
    }))
    results.push(...batch)
  }
  items.forEach(vm=>pending.value.delete(vm.id))
  const failures=results.flatMap((result,index)=>result.status==='rejected'?[items[index].display_name||items[index].name||items[index].id,
    result.reason?.message||String(result.reason)].join(' · '):[])
  if(failures.length)actionError.value=failures.join('\n')
  if(items.length>failures.length)notice.value=`${items.length-failures.length}대 ${vmActionLabels[action]} 요청 접수. 실행 상태가 갱신될 때까지 기다려 주세요.`
  const succeeded=items.filter((_,index)=>results[index].status==='fulfilled').map(vm=>vm.id)
  selected.value=selected.value.filter(id=>!succeeded.includes(id))
  await load()
}
onMounted(()=>{load();timer=setInterval(load,5000)})
onUnmounted(()=>clearInterval(timer))
</script>

<template>
  <div class="page-head">
    <div><h1>가상 머신</h1><p>상태, 사용 자원과 실행 작업을 확인합니다.</p></div>
    <div class="actions"><button class="button" :disabled="source.loading" @click="load">↻ 새로고침</button><button v-if="canCreate()" class="button" @click="containerDialog.open()">컨테이너 VM 생성</button><RouterLink v-if="canCreate()" class="primary" to="/vms/new">+ VM 생성</RouterLink></div>
  </div>
  <ReadWarnings :sources="[source]" />
  <p v-if="source.known&&!source.confirmed" class="muted">마지막 조회 결과입니다. 최신 상태를 확인하면 VM을 제어할 수 있습니다.</p>
  <p v-if="actionError" class="error-banner preserve-lines" role="alert">{{actionError}}</p>
  <p v-if="notice" class="success-banner" role="status">{{notice}}</p>
  <section class="panel">
    <div class="toolbar multi vm-filters">
      <input v-model="search" aria-label="VM 검색" placeholder="VM 이름, ID, IP 검색">
      <select v-model="state" aria-label="VM 상태"><option value="">모든 상태</option><option value="abnormal">장애 및 연결 끊김</option><option value="unreachable">연결 끊김</option><option v-for="(label,key) in vmStates" :key="key" :value="key">{{label}}</option></select>
      <select v-model="node" aria-label="VM 노드"><option value="">모든 노드</option><option v-if="node&&!nodes.includes(node)" :value="node">{{node}}</option><option v-for="x in nodes" :key="x">{{x}}</option></select>
      <details class="column-picker"><summary class="button">표시 열</summary><div class="column-options"><label v-for="[key,label] in extraColumns" :key="key" class="inline-check"><input v-model="columns" type="checkbox" :value="key">{{label}}</label></div></details>
      <span class="muted">{{source.known ? filtered.length+'개 VM' : 'VM —'}}</span>
      <button v-if="search||state||node||groupAccess.ownership!=='all'" class="button small" @click="resetFilters">필터 초기화</button>
    </div>
    <div v-if="selectedVMs.length" class="toolbar bulk-toolbar"><strong>{{selectedVMs.length}}대 선택</strong><div class="actions"><button v-for="action in ['start','resume','stop','reboot']" :key="action" :class="action==='stop'?'danger':'button'" :disabled="!eligible(action).length" @click="runAction(action,eligible(action))">{{vmActionLabels[action]}} {{eligible(action).length}}대</button><button class="button" @click="selected=[]">선택 해제</button></div></div>
    <div v-if="emptyMessage" class="empty">{{emptyMessage}}</div>
    <div v-else class="table-scroll"><table class="vm-list-table"><thead><tr>
      <th v-if="canOperate" class="select-cell"><input type="checkbox" aria-label="모든 제어 가능한 VM 선택" :checked="allSelected" :disabled="!selectableVMs.length" @change="toggleAll"></th>
      <th><button class="sort-button" @click="sortable('name')">이름{{sortMark('name')}}</button></th><th v-if="shown('type')">타입</th>
      <th><button class="sort-button" @click="sortable('state')">상태{{sortMark('state')}}</button></th><th><button class="sort-button" @click="sortable('node')">노드{{sortMark('node')}}</button></th>
      <th v-for="[key,label] in extraColumns.filter(([key])=>key!=='type'&&shown(key))" :key="key"><button v-if="key!=='network'" class="sort-button" @click="sortable(key)">{{label}}{{sortMark(key)}}</button><template v-else>{{label}}</template></th>
      <th>작업</th>
    </tr></thead><tbody>
      <tr v-for="vm in filtered" :key="vm.id">
        <td v-if="canOperate" class="select-cell"><input v-model="selected" type="checkbox" :value="vm.id" :disabled="!selectable(vm)" :aria-label="(vm.display_name||vm.name)+' 선택'"></td>
        <td class="vm-name-cell"><RouterLink class="resource-link" :to="detail(vm)"><strong>{{vm.display_name||vm.name}}</strong></RouterLink><small v-if="groupAccess.enabled">{{resourceLabel(vm)}}</small><small>{{vm.id}}</small></td>
        <td v-if="shown('type')">{{vm.vm_type==='container'?'컨테이너':'VM'}}</td>
        <td><span :class="['badge',abnormalVM(vm)?'bad':vm.state==='running'?'good':'neutral']">{{vmStateLabel(vm)}}</span><small v-if="vm.unreachable" class="error">연결 끊김</small><small v-if="pending.has(vm.id)||submitted.has(vm.id)">요청 처리 중</small></td>
        <td><RouterLink v-if="vm.node" class="resource-link" :to="'/nodes/'+encodeURIComponent(vm.node)">{{vm.node}}</RouterLink><span v-else>—</span></td>
        <td v-if="shown('vcpu')">{{vm.cpus??'—'}}</td>
        <td v-if="shown('cpu')"><UsageMeter :value="vm.state==='running'&&!vm.unreachable?vm.cpu_percent:undefined"/></td>
        <td v-if="shown('memory')"><UsageMeter :value="vm.state==='running'&&!vm.unreachable?vm.memory_percent:undefined" :label="vm.state==='running'&&!vm.unreachable?guestMemory(vm):'—'"/></td>
        <td v-if="shown('host')">{{vm.state==='running'&&!vm.unreachable?bytes(vm.host_memory_resident_bytes):'—'}}</td>
        <td v-if="shown('disk')">{{vm.unreachable?'—':rawDisk(vm)}}</td>
        <td v-if="shown('network')">{{Math.round((vm.network_stats?.rx_bytes||0)/1024)}} / {{Math.round((vm.network_stats?.tx_bytes||0)/1024)}} KiB</td>
        <td class="vm-row-actions"><span v-if="!source.confirmed" class="muted">상태 확인 필요</span><div v-else class="actions">
          <RouterLink v-if="!groupAccess.enabled||canResource(vm,'use_resource')" class="button small" :to="detail(vm,vm.graphics?'screen':'console')">콘솔</RouterLink>
          <button v-if="available(vm,'start')||available(vm,'resume')" class="primary small" @click="runAction(vm.state==='paused'?'resume':'start',[vm])">{{vm.state==='paused'?'재개':'시작'}}</button>
          <button v-if="available(vm,'stop')" class="button small" @click="runAction('stop',[vm])">중지</button>
          <MoreActions v-if="available(vm,'pause') || available(vm,'reboot') || canReuse(vm) || canResource(vm,'delete')"
            small :label="(vm.display_name || vm.name) + ' 추가 작업'">
            <button v-if="available(vm,'pause')" class="button" @click="runAction('pause',[vm])">일시 정지</button>
            <button v-if="available(vm,'reboot')" class="button" @click="runAction('reboot',[vm])">재부팅</button>
            <RouterLink v-if="canReuse(vm)" class="button" :to="{path:'/vms/new',query:{reuse:vm.id}}">설정 재사용</RouterLink>
            <button v-if="vm.vm_type!=='container'&&canResource(vm,'delete')" class="button" :disabled="vm.unreachable||vm.state!=='stopped'||pending.has(vm.id)||submitted.has(vm.id)" @click="archiveDialog.open(vm)">아카이브</button>
            <button v-if="canResource(vm,'delete')" class="danger" :disabled="vm.unreachable||!['stopped','failed'].includes(vm.state)||pending.has(vm.id)||submitted.has(vm.id)" @click="deleteDialog.open(vm)">삭제</button>
          </MoreActions>
        </div></td>
      </tr>
    </tbody></table></div>
    <p class="muted vm-metrics-note">CPU는 할당된 vCPU 대비 사용률입니다. 게스트 메모리는 VirtIO 드라이버 또는 Guest Agent의 통계를 사용합니다. RAW 할당량은 호스트 파일의 사용량이며 RBD 실제 할당량은 제공되지 않습니다.</p>
  </section>
  <ContainerVMCreate ref="containerDialog" @submitted="load" />
  <VMArchiveDialog v-if="source.confirmed" ref="archiveDialog" />
  <VMDeleteDialog v-if="source.confirmed" ref="deleteDialog" @deleted="load" />
</template>
