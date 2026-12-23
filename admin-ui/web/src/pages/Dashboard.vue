<script setup>
import { architectureLabel, nodeArchitecture } from '../architecture'
import { cudaDevices, proxyLabel } from '../gpu'
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { auth, groupAccess, remu, request, cachedRemu, cachedRequest } from '../api'
import QuotaSummary from '../components/QuotaSummary.vue'
import { bytes, vmResourceTotals } from '../vmMetrics'
import { abnormalVM, vmStateLabel } from '../vmOperations'
import { containerJobs, containerJobTerminal } from '../containerJobs'
import { isoUpload, isoUploadBusy } from '../isoUpload'
import { qcow2Import, qcow2ImportBusy } from '../qcow2Import'

const cachedStatus = cachedRemu('cluster/status'), cachedNodes = cachedRemu('nodes'), cachedVMs = cachedRemu('vms')
const status=ref(cachedStatus??null), nodes=ref(cachedNodes??[]), vms=ref(cachedVMs??[]), error=ref(''), loading=ref(cachedStatus===undefined)
const nodesLoading=ref(cachedNodes===undefined), vmsLoading=ref(cachedVMs===undefined)
const refreshing = ref(false)
const healthSources = {
  'service-groups':ref(cachedRemu('service-groups')??[]),
  'network-forwards':ref(cachedRemu('network-forwards')??[]),
  ingresses:ref(cachedRemu('ingresses')??[]),
  snapshots:ref(cachedRemu('snapshots')??[]),
  archives:ref([]),
}
const settlements=ref([])
const visibleSettlements=computed(()=>settlements.value.filter(item=>!groupAccess.selected||item.group_id===groupAccess.selected))
const attention = computed(()=>{
  const list=[]
  const add=(key,name,detail,to)=>list.push({key,name,detail,to})
  for(const vm of vms.value.filter(abnormalVM))add('vm:'+vm.id,vm.display_name||vm.name,vm.unreachable?'VM 연결 끊김':vm.error||vmStateLabel(vm),{path:'/vms/'+vm.id,query:{tab:'overview'}})
  for(const node of nodes.value.filter(node=>node.state!=='ready'))add('node:'+node.name,node.name,'노드 '+node.state,'/nodes/'+encodeURIComponent(node.name))
  for(const group of healthSources['service-groups'].value) {
    const ready=group.members?.filter(member=>member.ready&&!member.draining).length||0
    if(!group.deleting&&(group.error||ready<(group.autoscale?.min??1)))add('group:'+group.name,group.display_name||group.name,group.error||'서비스 그룹 준비 대기','/service-groups/'+encodeURIComponent(group.name))
  }
  for(const rule of healthSources['network-forwards'].value)if(!rule.deleting&&(!rule.nodes?.length||rule.nodes.some(node=>!node.ready||node.error)))add('forward:'+rule.name,rule.display_name||rule.name,rule.nodes?.find(node=>node.error)?.error||'포트 포워딩 적용 대기','/network-forwards/'+encodeURIComponent(rule.name))
  for(const rule of healthSources.ingresses.value)if(rule.error||!rule.bound||!rule.ready_backends)add('ingress:'+rule.name,rule.display_name||rule.name,rule.error||'인그레스 준비 대기',{path:'/ingresses',query:{resource:rule.name}})
  for(const node of nodes.value)if(node.state==='ready'&&node.total?.disk_bytes>0&&node.available?.disk_bytes/node.total.disk_bytes<0.1)add('disk:'+node.name,node.name,'디스크 가용량 10% 미만',{path:'/storage',query:{kind:'raw',node:node.name}})
  if(status.value?.ceph?.total_bytes>0&&status.value.ceph.available_bytes/status.value.ceph.total_bytes<0.1)add('ceph','Ceph','저장 공간 10% 미만',{path:'/storage',query:{kind:'rbd'}})
  return list
})
const gpuNodes=computed(()=>nodes.value.filter(node=>node.gpu_devices?.length||proxyLabel(node)))
const GPUCount=computed(()=>gpuNodes.value.reduce((counts,node)=>({total:counts.total+(node.gpu_devices?.length||0),available:counts.available+(node.gpu_devices?.filter(device=>device.available&&node.state==='ready').length||0)}),{total:0,available:0}))
const cudaGPUCount=computed(()=>gpuNodes.value.reduce((counts,node)=>({total:counts.total+cudaDevices(node).length,available:counts.available+(node.dxg_proxy_available&&node.state==='ready'?cudaDevices(node).length:0)}),{total:0,available:0}))
const activeJobs=computed(()=>containerJobs.value.filter(job=>!containerJobTerminal(job)).length+Number(isoUploadBusy.value)+Number(qcow2ImportBusy.value)+healthSources.snapshots.value.filter(item=>item.state==='saving').length+healthSources.archives.value.filter(item=>!item.error&&['backing_up','cleanup','restoring'].includes(item.state)).length+vms.value.filter(vm=>!vm.unreachable&&['starting','stopping','pausing','resuming'].includes(vm.state)).length+visibleSettlements.value.filter(item=>!item.last_error).length)
const failedJobs=computed(()=>containerJobs.value.filter(job=>['failed','delete_failed'].includes(job.state)).length+healthSources.snapshots.value.filter(item=>item.state==='failed').length+healthSources.archives.value.filter(item=>item.state==='failed'||item.error).length+visibleSettlements.value.filter(item=>item.last_error).length+Number(Boolean(isoUpload.value?.error&&!isoUploadBusy.value))+Number(Boolean(qcow2Import.value?.error&&!qcow2ImportBusy.value)))
const selectedGroups=()=>groupAccess.groups.filter(group=>!groupAccess.selected||group.id===groupAccess.selected)
const quotaPath=group=>`/groups/${encodeURIComponent(group.id)}/quota`
const quotas=ref(selectedGroups().map(group=>({group,quota:cachedRequest(quotaPath(group))})).filter(item=>item.quota!==undefined))
const cpuFormat = new Intl.NumberFormat('ko-KR', { maximumFractionDigits: 2 })
const resourceGroups = computed(() => {
  const totals = vmResourceTotals(vms.value)
  return [
    {
      title: 'CPU',
      metrics: [
        { label: '예약 vCPU', metric: totals.reservedCpus, format: vcpus },
        { label: '실제 CPU 사용량', metric: totals.usedCpus, format: vcpus },
      ],
    },
    {
      title: '메모리',
      metrics: [
        { label: '예약 메모리', metric: totals.reservedMemoryMiB, format: memoryMiB },
        { label: '실제 메모리 사용량', detail: '호스트 상주 RAM', metric: totals.residentMemory, format: bytes },
        { label: '게스트 메모리 사용량', metric: totals.guestMemory, format: bytes },
      ],
    },
  ]
})

let timer
async function load(fresh = false) {
  if (refreshing.value) return
  refreshing.value = true
  error.value = ''
  const groups = groupAccess.enabled ? selectedGroups() : []
  quotas.value = quotas.value.filter(item=>groups.some(group=>group.id===item.group.id))
  const tasks = [
    remu('cluster/status', {inventory: !fresh}).then(value=>{status.value=value}).finally(()=>{loading.value=false}),
    remu('nodes').then(value=>{nodes.value=value}).finally(()=>{nodesLoading.value=false}),
    remu('vms').then(value=>{vms.value=value}).finally(()=>{vmsLoading.value=false}),
    ...Object.entries(healthSources).filter(([path])=>path!=='archives'||groupAccess.enabled||auth.user?.role!=='viewer').map(([path,store])=>remu(path).then(value=>{store.value=value})),
    ...(groupAccess.enabled&&auth.user?.role==='admin'?[request('/operations').then(value=>{settlements.value=value})]:[]),
    ...groups.map(group=>request(quotaPath(group)).then(quota=>{
      quotas.value = groups.map(item=>item.id===group.id?{group,quota}:quotas.value.find(current=>current.group.id===item.id)).filter(Boolean)
    })),
  ]
  const results = await Promise.allSettled(tasks)
  error.value = results.find(result=>result.status==='rejected')?.reason.message || ''
  refreshing.value = false
}
onMounted(() => { load(); timer = setInterval(load, 10000) })
onUnmounted(() => clearInterval(timer))

function vcpus(value) {
  if (value == null) return '—'
  return `${value > 0 && value < 0.01 ? '<0.01' : cpuFormat.format(value)} vCPU`
}

function memoryMiB(value) {
  return value == null ? '—' : bytes(value * 1048576)
}
function gib(bytes){return bytes==null?'—':(bytes/1073741824).toFixed(1)+' GiB'}
</script>
<template>
  <div class="page-head"><div><div class="eyebrow">OVERVIEW</div><h1>클러스터 현황</h1><p>노드와 가상 머신 상태를 한곳에서 확인합니다.</p></div><button class="button" :disabled="refreshing" @click="load(true)">↻ 새로고침</button></div>
  <p v-if="error" class="error-banner">{{error}}</p>
  <div v-if="loading" class="empty">불러오는 중…</div>
  <div v-if="status" class="metrics">
    <RouterLink class="metric metric-link" to="/nodes"><span>등록 노드</span><strong>{{status.nodes}}</strong><small>{{status.ready_nodes}}개 준비됨</small></RouterLink>
    <RouterLink class="metric metric-link" to="/vms"><span>가상 머신</span><strong>{{status.vms}}</strong><small>{{status.active_vms}}개 실행 중</small></RouterLink>
    <RouterLink class="metric metric-link" to="/nodes"><span>사용 가능 vCPU</span><strong>{{status.available?.cpus ?? '—'}}</strong><small>전체 준비 노드</small></RouterLink>
    <RouterLink class="metric metric-link" to="/nodes"><span>사용 가능 메모리</span><strong>{{status.available?.memory_mib==null?'—':Math.round(status.available.memory_mib/1024)}}<em v-if="status.available?.memory_mib!=null">GiB</em></strong><small>배치 가능 용량</small></RouterLink>
  </div>
  <div class="grid-two dashboard-health">
    <section class="panel"><div class="panel-head"><h2>조치 필요 <span :class="['badge',attention.length?'warn':'good']">{{attention.length}}</span></h2><RouterLink :to="{path:'/vms',query:{state:'abnormal'}}">장애 VM →</RouterLink></div>
      <div v-if="!attention.length" class="empty">{{refreshing?'상태 확인 중…':error?'일부 상태 확인 불가':'확인된 이상 항목이 없습니다.'}}</div>
      <RouterLink v-for="item in attention" :key="item.key" class="list-row health-row" :to="item.to"><span class="row-title">{{item.name}}<small>{{item.detail}}</small></span><span class="badge warn">확인</span></RouterLink>
    </section>
    <section class="panel"><div class="panel-head"><h2>작업 및 GPU</h2><RouterLink to="/operations">작업 센터 →</RouterLink></div>
      <RouterLink class="list-row" :to="{path:'/operations',query:{status:'pending'}}"><span>진행 중인 작업</span><strong>{{activeJobs}}건</strong></RouterLink>
      <RouterLink class="list-row" :to="{path:'/operations',query:{status:'failed'}}"><span>실패한 작업</span><strong :class="{'error':failedJobs}">{{failedJobs}}건</strong></RouterLink>
      <RouterLink class="list-row" :to="{path:'/nodes',query:{gpu:'1'}}"><span class="row-title">PCI GPU<small>가용 / 전체</small></span><strong>{{GPUCount.available}} / {{GPUCount.total}}</strong></RouterLink>
      <RouterLink v-if="cudaGPUCount.total" class="list-row" :to="{path:'/nodes',query:{gpu:'1'}}"><span class="row-title">CUDA GPU<small>가용 / 전체</small></span><strong>{{cudaGPUCount.available}} / {{cudaGPUCount.total}}</strong></RouterLink>
      <RouterLink v-for="node in gpuNodes" :key="node.name" class="list-row" :to="'/nodes/'+encodeURIComponent(node.name)"><span class="row-title">{{node.name}}<small v-if="cudaDevices(node).length">{{cudaDevices(node).map(gpu=>gpu.name).join(', ')}}</small><small v-if="proxyLabel(node)">{{proxyLabel(node)}} · {{node.dxg_proxy_available?'사용 가능':'사용 불가'}}</small><small v-if="node.gpu_devices?.length">PCI GPU {{node.gpu_devices?.filter(device=>device.available&&node.state==='ready').length||0}} / {{node.gpu_devices?.length||0}}</small></span><span class="badge" :class="node.state==='ready'?'good':'warn'">{{node.state}}</span></RouterLink>
    </section>
  </div>
  <section v-if="groupAccess.enabled && quotas.length" class="panel" aria-labelledby="group-quota-heading">
    <div class="panel-head">
      <h2 id="group-quota-heading">그룹별 잔여 쿼터</h2>
      <RouterLink to="/settings/groups">그룹 관리 →</RouterLink>
    </div>
    <div v-for="item in quotas" :key="item.group.id" class="list-row quota-row">
      <strong class="row-title">{{ item.group.name }}</strong>
      <QuotaSummary :quota="item.quota"/>
    </div>
  </section>
  <section class="panel" aria-labelledby="vm-resources-heading">
    <div class="panel-head">
      <div>
        <h2 id="vm-resources-heading">VM 자원</h2>
        <p class="muted resource-note">예약량은 중지된 VM을 포함한 전체 VM 설정의 합계입니다.</p>
      </div>
    </div>
    <div v-if="vmsLoading" class="empty">불러오는 중…</div><div v-else class="resource-grid">
      <div v-for="group in resourceGroups" :key="group.title" class="resource-group">
        <h3>{{ group.title }}</h3>
        <dl>
          <div v-for="{ label, detail, metric, format } in group.metrics" :key="label" class="resource-metric">
            <dt>{{ label }}<small v-if="detail">{{ detail }}</small></dt>
            <dd>
              <strong>{{ format(metric.value) }}</strong>
              <small v-if="metric.measured < metric.count">
                {{ metric.measured }}/{{ metric.count }}대 집계
              </small>
            </dd>
          </div>
        </dl>
      </div>
    </div>
  </section>
  <div class="grid-two">
    <section class="panel"><div class="panel-head"><div><div class="eyebrow">INFRASTRUCTURE</div><h2>노드</h2></div><RouterLink to="/nodes">전체 보기 →</RouterLink></div><div v-if="nodesLoading" class="empty">불러오는 중…</div><div v-else-if="!nodes.length" class="empty">등록된 노드가 없습니다.</div><RouterLink v-for="n in nodes" :key="n.name" class="list-row" :to="'/nodes/'+n.name"><span class="row-title">{{n.name}}<small>{{architectureLabel(nodeArchitecture(n))}} · {{n.url}}</small></span><span :class="['badge',n.state==='ready'?'good':'warn']">{{n.state}}</span></RouterLink></section>
    <section class="panel"><div class="panel-head"><div><div class="eyebrow">WORKLOADS</div><h2>가상 머신</h2></div><RouterLink to="/vms">전체 보기 →</RouterLink></div><div v-if="vmsLoading" class="empty">불러오는 중…</div><div v-else-if="!vms.length" class="empty">가상 머신이 없습니다.</div><RouterLink v-for="v in vms.slice(0,8)" :key="v.id" class="list-row" :to="'/vms/'+v.id"><span class="row-title">{{v.display_name||v.name}}<small>{{v.node || v.id}}</small></span><span :class="['badge',abnormalVM(v)?'bad':v.state==='running'?'good':'neutral']">{{v.unreachable?'연결 끊김':vmStateLabel(v)}}</span></RouterLink></section>
  </div>
  <section v-if="status" class="panel"><div class="panel-head"><div><div class="eyebrow">CAPACITY</div><h2>저장 공간</h2></div></div><div class="capacity"><div><span>배치 가능 디스크</span><strong>{{gib(status.available?.disk_bytes)}}</strong></div><div v-if="status.ceph"><span>Ceph 사용 가능</span><strong>{{gib(status.ceph.available_bytes)}}</strong></div></div></section>
</template>

<style scoped>
.quota-row { justify-content: flex-start; flex-wrap: wrap; gap: 6px 24px; }
.resource-note {
  margin: 6px 0 0;
}
.resource-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 20px;
  padding: 20px 24px;
}
.resource-group {
  padding: 16px;
  background: #f9fbfd;
  border: 1px solid #edf0f5;
  border-radius: 8px;
}
.resource-group h3 {
  margin: 0 0 6px;
  font-size: 14px;
}
.resource-group dl,
.resource-metric dd {
  margin: 0;
}
.resource-metric {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 8px;
  padding: 10px 0;
  font-size: 13px;
}
.resource-metric + .resource-metric {
  border-top: 1px solid #e5eaf0;
}
.resource-metric dd {
  text-align: right;
  white-space: nowrap;
}
.resource-metric strong {
  font-size: 18px;
  font-variant-numeric: tabular-nums;
}
.resource-metric small {
  display: block;
  margin-top: 3px;
  color: #66778e;
  font-size: 11px;
}
@media (max-width: 700px) {
  .resource-grid {
    grid-template-columns: 1fr;
    gap: 12px;
    padding: 16px;
  }
}
</style>
