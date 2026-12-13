<script setup>
import { onMounted, onUnmounted, ref } from 'vue'
import { remu } from '../api'

const status=ref(null), nodes=ref([]), vms=ref([]), error=ref(''), loading=ref(true)
let timer
async function load(){
  try { const [s,n,v]=await Promise.all([remu('cluster/status'),remu('nodes'),remu('vms')]);status.value=s;nodes.value=n;vms.value=v;error.value='' }
  catch(e){error.value=e.message}
  finally{loading.value=false}
}
onMounted(()=>{load();timer=setInterval(load,10000)})
onUnmounted(()=>clearInterval(timer))
function gib(bytes){return bytes==null?'—':(bytes/1073741824).toFixed(1)+' GiB'}
</script>
<template>
  <div class="page-head"><div><div class="eyebrow">OVERVIEW</div><h1>클러스터 현황</h1><p>노드와 가상 머신 상태를 한곳에서 확인합니다.</p></div><button class="button" @click="load">↻ 새로고침</button></div>
  <p v-if="error" class="error-banner">{{error}}</p>
  <div v-if="loading" class="empty">불러오는 중…</div>
  <template v-else-if="status">
    <div class="metrics">
      <div class="metric"><span>등록 노드</span><strong>{{status.nodes}}</strong><small>{{status.ready_nodes}}개 준비됨</small></div>
      <div class="metric"><span>가상 머신</span><strong>{{status.vms}}</strong><small>{{status.active_vms}}개 실행 중</small></div>
      <div class="metric"><span>사용 가능 vCPU</span><strong>{{status.available?.cpus ?? '—'}}</strong><small>전체 준비 노드</small></div>
      <div class="metric"><span>사용 가능 메모리</span><strong>{{Math.round(status.available?.memory_mib/1024 || 0)}}<em>GiB</em></strong><small>배치 가능 용량</small></div>
    </div>
    <div class="grid-two">
      <section class="panel"><div class="panel-head"><div><div class="eyebrow">INFRASTRUCTURE</div><h2>노드</h2></div><RouterLink to="/nodes">전체 보기 →</RouterLink></div><div v-if="!nodes.length" class="empty">등록된 노드가 없습니다.</div><RouterLink v-for="n in nodes" :key="n.name" class="list-row" :to="'/nodes/'+n.name"><span class="row-title">{{n.name}}<small>{{n.url}}</small></span><span :class="['badge',n.state==='ready'?'good':'warn']">{{n.state}}</span></RouterLink></section>
      <section class="panel"><div class="panel-head"><div><div class="eyebrow">WORKLOADS</div><h2>가상 머신</h2></div><RouterLink to="/vms">전체 보기 →</RouterLink></div><div v-if="!vms.length" class="empty">가상 머신이 없습니다.</div><RouterLink v-for="v in vms.slice(0,8)" :key="v.id" class="list-row" :to="'/vms/'+v.id"><span class="row-title">{{v.name}}<small>{{v.node || v.id}}</small></span><span :class="['badge',v.state==='running'?'good':v.state==='failed'?'bad':'neutral']">{{v.state}}</span></RouterLink></section>
    </div>
    <section class="panel"><div class="panel-head"><div><div class="eyebrow">CAPACITY</div><h2>저장 공간</h2></div></div><div class="capacity"><div><span>배치 가능 디스크</span><strong>{{gib(status.available?.disk_bytes)}}</strong></div><div v-if="status.ceph"><span>Ceph 사용 가능</span><strong>{{gib(status.ceph.available_bytes)}}</strong></div></div></section>
  </template>
</template>
