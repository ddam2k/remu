<script setup>
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { groupAccess, remu, request, cachedRemu, cachedRequest } from '../api'
import QuotaSummary from '../components/QuotaSummary.vue'
import { bytes, vmResourceTotals } from '../vmMetrics'

const cachedStatus = cachedRemu('cluster/status'), cachedNodes = cachedRemu('nodes'), cachedVMs = cachedRemu('vms')
const status=ref(cachedStatus??null), nodes=ref(cachedNodes??[]), vms=ref(cachedVMs??[]), error=ref(''), loading=ref(cachedStatus===undefined)
const nodesLoading=ref(cachedNodes===undefined), vmsLoading=ref(cachedVMs===undefined)
const refreshing = ref(false)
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
    <div class="metric"><span>등록 노드</span><strong>{{status.nodes}}</strong><small>{{status.ready_nodes}}개 준비됨</small></div>
    <div class="metric"><span>가상 머신</span><strong>{{status.vms}}</strong><small>{{status.active_vms}}개 실행 중</small></div>
    <div class="metric"><span>사용 가능 vCPU</span><strong>{{status.available?.cpus ?? '—'}}</strong><small>전체 준비 노드</small></div>
    <div class="metric"><span>사용 가능 메모리</span><strong>{{Math.round(status.available?.memory_mib/1024 || 0)}}<em>GiB</em></strong><small>배치 가능 용량</small></div>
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
    <section class="panel"><div class="panel-head"><div><div class="eyebrow">INFRASTRUCTURE</div><h2>노드</h2></div><RouterLink to="/nodes">전체 보기 →</RouterLink></div><div v-if="nodesLoading" class="empty">불러오는 중…</div><div v-else-if="!nodes.length" class="empty">등록된 노드가 없습니다.</div><RouterLink v-for="n in nodes" :key="n.name" class="list-row" :to="'/nodes/'+n.name"><span class="row-title">{{n.name}}<small>{{n.url}}</small></span><span :class="['badge',n.state==='ready'?'good':'warn']">{{n.state}}</span></RouterLink></section>
    <section class="panel"><div class="panel-head"><div><div class="eyebrow">WORKLOADS</div><h2>가상 머신</h2></div><RouterLink to="/vms">전체 보기 →</RouterLink></div><div v-if="vmsLoading" class="empty">불러오는 중…</div><div v-else-if="!vms.length" class="empty">가상 머신이 없습니다.</div><RouterLink v-for="v in vms.slice(0,8)" :key="v.id" class="list-row" :to="'/vms/'+v.id"><span class="row-title">{{v.name}}<small>{{v.node || v.id}}</small></span><span :class="['badge',v.state==='running'?'good':v.state==='failed'?'bad':'neutral']">{{v.state}}</span></RouterLink></section>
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
