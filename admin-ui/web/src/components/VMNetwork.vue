<script setup>
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { auth, canCreate, canResource, remu, request } from '../api'
import { targetsVM, vmLeases } from '../vmOperations'
import PortForwardForm from './PortForwardForm.vue'
import IngressForm from './IngressForm.vue'
const props = defineProps({vm:{type:Object,required:true}})
const forwards=ref([]), ingresses=ref([]), certificates=ref([]), errors=ref([]), loading=ref(false)
const editor=ref(null)
const domains = ref(undefined)
const protocols={http:'HTTP',https:'HTTPS',websocket:'WebSocket',websocket_tls:'WebSocket (TLS)',grpc:'gRPC (h2c)',grpcs:'gRPC (TLS)'}
const relatedForwards=computed(()=>forwards.value.filter(rule=>targetsVM(rule,props.vm)))
const relatedIngress=computed(()=>ingresses.value.filter(rule=>targetsVM(rule,props.vm)))
const leases=computed(()=>vmLeases(props.vm))
const canAdd=computed(()=>canCreate()&&canResource(props.vm,'use_resource'))
let timer
async function load(){
  if(loading.value)return
  loading.value=true
  const sources=[['network-forwards',forwards,'포트 포워딩'],['ingresses',ingresses,'인그레스'],['ingress-certificates',certificates,'인증서']]
  const requests = sources.map(([path])=>remu(path))
  if (auth.user?.role === 'admin') {
    sources.push(['domain-routes', domains, '도메인 설정'])
    requests.push(request('/domain-routes'))
  }
  const results=await Promise.allSettled(requests)
  errors.value=[]
  results.forEach((result,index)=>{
    if(result.status==='fulfilled')sources[index][1].value=result.value
    else errors.value.push(sources[index][2]+': '+result.reason.message)
  })
  loading.value=false
}
function saved(){editor.value=null;load()}
onMounted(()=>{load();timer=setInterval(()=>{if(!editor.value)load()},10000)})
onUnmounted(()=>clearInterval(timer))
</script>
<template>
  <section class="panel padded">
    <div class="panel-head"><h2>접속 주소</h2><RouterLink class="button small" to="/networks">LAN 관리</RouterLink></div>
    <div v-if="!leases.length" class="empty">할당된 LAN 주소가 없습니다.</div>
    <div v-for="lease in leases" :key="lease.name+'/'+lease.address" class="kv-row"><RouterLink class="resource-link" :to="'/networks/'+encodeURIComponent(lease.name)">{{lease.name}}</RouterLink><strong class="mono">{{lease.address}}</strong></div>
  </section>
  <p v-if="errors.length" class="error-banner" role="alert">{{errors.join(' · ')}}</p>
  <section class="panel">
    <div class="panel-head"><h2>포트 포워딩</h2><div class="actions"><RouterLink to="/network-forwards">전체 관리</RouterLink><button v-if="canAdd" class="primary small" :disabled="!leases.length||vm.unreachable" @click="editor={kind:'forward',item:null}">+ 규칙 추가</button></div></div>
    <div v-if="!relatedForwards.length" class="empty">{{loading?'불러오는 중…':'연결된 포트 포워딩 규칙이 없습니다.'}}</div>
    <div v-for="rule in relatedForwards" :key="rule.name" class="list-row">
      <RouterLink class="resource-link" :to="'/network-forwards/'+encodeURIComponent(rule.name)"><strong>{{rule.display_name||rule.name}}</strong><small class="muted">{{rule.protocol.toUpperCase()}} {{rule.external_port}} → {{rule.target.ip}}:{{rule.target.port}}</small></RouterLink>
      <span :class="['badge',rule.nodes?.some(n=>n.error)?'bad':rule.nodes?.length&&rule.nodes.every(n=>n.ready)?'good':'warn']">{{rule.nodes?.filter(n=>n.ready).length||0}} / {{rule.nodes?.length||0}} 적용</span>
      <button v-if="canResource(rule,'manage')" class="button small" @click="editor={kind:'forward',item:rule}">수정</button>
    </div>
  </section>
  <section class="panel">
    <div class="panel-head"><h2>인그레스</h2><div class="actions"><RouterLink to="/ingresses">전체 관리</RouterLink><button v-if="canAdd" class="primary small" :disabled="!leases.length||vm.unreachable" @click="editor={kind:'ingress',item:null}">+ 규칙 추가</button></div></div>
    <div v-if="!relatedIngress.length" class="empty">{{loading?'불러오는 중…':'연결된 인그레스 규칙이 없습니다.'}}</div>
    <div v-for="rule in relatedIngress" :key="rule.name" class="list-row">
      <RouterLink class="resource-link" :to="{path:'/ingresses',query:{resource:rule.name}}"><strong>{{rule.display_name||rule.name}}</strong><small class="muted">{{rule.domain}}:{{rule.external_port}}{{rule.path}} → {{rule.target.port}}</small></RouterLink>
      <span :class="['badge',rule.error?'bad':rule.bound&&rule.ready_backends?'good':'warn']">{{rule.error?'오류':rule.bound&&rule.ready_backends?'수신 중':'대기 중'}}</span>
      <button v-if="canResource(rule,'manage')" class="button small" @click="editor={kind:'ingress',item:rule}">수정</button>
    </div>
  </section>
  <PortForwardForm v-if="editor?.kind==='forward'" :rule="editor.item" :initialVM="vm" @close="editor=null" @saved="saved"/>
  <IngressForm v-if="editor?.kind==='ingress'" kind="rules" :item="editor.item" :certificates="certificates" :domains="domains" :protocols="protocols" :initialVM="vm" @close="editor=null" @saved="saved"/>
</template>
