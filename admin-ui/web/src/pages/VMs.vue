<script setup>
import { computed,onMounted,onUnmounted,ref } from 'vue'
import { auth,remu,cachedRemu,groupAccess,canCreate,canResource,matchesOwnership,resourceLabel } from '../api'
import { bytes,percent,guestMemory,rawDisk } from '../vmMetrics'
import VMDeleteDialog from '../components/VMDeleteDialog.vue'
import VMArchiveDialog from '../components/VMArchiveDialog.vue'
import ContainerVMCreate from '../components/ContainerVMCreate.vue'
const cached=cachedRemu('vms')
const vms=ref(cached??[]),error=ref(''),loading=ref(cached===undefined),search=ref(''),state=ref(''),node=ref(''),deleteDialog=ref(null),archiveDialog=ref(null),containerDialog=ref(null)
let timer, loadRound=0
async function load(){const round=++loadRound;try{const items=await remu('vms');if(round===loadRound){vms.value=items;error.value=''}}catch(e){if(round===loadRound){if([403,404].includes(e.status))vms.value=[];error.value=e.message}}finally{if(round===loadRound)loading.value=false}}
onMounted(()=>{load();timer=setInterval(load,10000)})
onUnmounted(()=>clearInterval(timer))
const nodes=computed(()=>[...new Set(vms.value.map(v=>v.node).filter(Boolean))].sort())
const filtered=computed(()=>vms.value.filter(v=>matchesOwnership(v)&&(!state.value||v.state===state.value)&&(!node.value||v.node===node.value)&&`${v.display_name||v.name} ${v.id} ${v.node}`.toLowerCase().includes(search.value.toLowerCase())))
</script>
<template>
  <div class="page-head"><div><div class="eyebrow">WORKLOADS</div><h1>가상 머신</h1><p>실행 상태와 사용 자원을 확인하고 VM을 관리합니다.</p></div><div class="actions"><button class="button" @click="load">↻ 새로고침</button><button v-if="canCreate()" class="button" @click="containerDialog.open()">+ 컨테이너 이미지에서 생성</button><RouterLink v-if="canCreate()" class="primary" to="/vms/new">+ VM 생성</RouterLink></div></div>
  <p v-if="error" class="error-banner">{{error}}</p>
  <section class="panel"><div class="toolbar multi"><input v-model="search" placeholder="VM 이름 또는 ID 검색"><select v-model="state"><option value="">모든 상태</option><option v-for="x in ['starting','running','pausing','paused','resuming','stopping','stopped','failed']" :key="x">{{x}}</option></select><select v-model="node"><option value="">모든 노드</option><option v-for="x in nodes" :key="x">{{x}}</option></select><span class="muted">{{filtered.length}}개 VM</span></div>
    <div v-if="loading" class="empty">불러오는 중…</div><div v-else-if="!filtered.length" class="empty">조건에 맞는 VM이 없습니다.</div>
    <div v-else class="table-scroll"><table><thead><tr><th>이름</th><th>타입</th><th>상태</th><th>노드</th><th>vCPU</th><th>CPU 사용률</th><th>게스트 메모리 사용 / 전체</th><th>호스트 상주 RAM</th><th>RAW 디스크 할당 / 용량</th><th>네트워크 RX / TX</th><th v-if="groupAccess.enabled||auth.user.role!=='viewer'">작업</th></tr></thead><tbody><tr v-for="v in filtered" :key="v.id" @click="$router.push('/vms/'+v.id)"><td><strong>{{v.display_name||v.name}}</strong><small v-if="groupAccess.enabled">{{resourceLabel(v)}}</small><small>{{v.id}}</small></td><td><span class="badge neutral">{{v.vm_type==='container'?'컨테이너':'VM'}}</span></td><td><span :class="['badge',v.state==='running'?'good':v.state==='failed'?'bad':'neutral']">{{v.state}}</span><span v-if="v.unreachable" class="badge bad">연결 끊김</span></td><td>{{v.node||'—'}}</td><td>{{v.cpus??'—'}}</td><td>{{v.state==='running'&&!v.unreachable?percent(v.cpu_percent):'—'}}</td><td>{{v.state==='running'&&!v.unreachable?guestMemory(v):'—'}}</td><td>{{v.state==='running'&&!v.unreachable?bytes(v.host_memory_resident_bytes):'—'}}</td><td>{{!v.unreachable?rawDisk(v):'—'}}</td><td>{{Math.round((v.network_stats?.rx_bytes||0)/1024)}} / {{Math.round((v.network_stats?.tx_bytes||0)/1024)}} KiB</td><td v-if="groupAccess.enabled||auth.user.role!=='viewer'"><button v-if="v.vm_type!=='container'&&canResource(v,'delete')" class="button small" :disabled="v.unreachable||v.state!=='stopped'" @click.stop="archiveDialog.open(v)">아카이브</button> <button v-if="canResource(v,'delete')" class="danger small" :disabled="v.unreachable||!['stopped','failed'].includes(v.state)" @click.stop="deleteDialog.open(v)">삭제</button></td></tr></tbody></table></div>
    <p class="muted vm-metrics-note">CPU는 할당된 vCPU 전체 대비 사용률입니다. 게스트 메모리는 VirtIO 통계를 켠 VM에서만 표시됩니다. 호스트 상주 RAM에는 게스트의 파일 캐시도 포함됩니다. RAW 디스크 할당량은 호스트 파일의 실제 블록 사용량이며 게스트 파일시스템 사용량과 다릅니다. RBD는 할당량을 표시하지 않습니다.</p>
  </section>
  <ContainerVMCreate ref="containerDialog" @submitted="load" />
  <VMArchiveDialog ref="archiveDialog" />
  <VMDeleteDialog ref="deleteDialog" @deleted="load" />
</template>
