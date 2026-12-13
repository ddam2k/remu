<script setup>
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { auth, remu } from '../api'

const route=useRoute(),router=useRouter()
const config={
  nodes:{title:'노드',subtitle:'클러스터 호스트의 연결과 자원을 관리합니다.',id:'name',create:true,edit:true,remove:true,template:{name:'node-c',url:'https://node-c.example:8081',token:'',underlay_ip:'10.1.0.11'},hint:'등록 시 노드 API 토큰을 입력하세요. 저장 후 토큰은 다시 표시되지 않습니다.'},
  networks:{title:'네트워크',subtitle:'클러스터 LAN과 NAT 게이트웨이를 관리합니다.',id:'name',create:true,edit:false,remove:false,template:{name:'app',kind:'overlay',cidr:'10.42.20.0/24',mtu:1290,nat:{enabled:false}},hint:'NAT를 사용할 때 nat.owner_node에 준비된 노드를 지정하세요. 생성된 LAN의 수정·삭제 API는 현재 없습니다.'},
  routers:{title:'가상 라우터',subtitle:'LAN 연결과 방화벽 정책을 관리합니다.',id:'name',create:true,edit:true,remove:true,template:{name:'app-router',owner_node:'node-a',interfaces:[{lan:'app-a'},{lan:'app-b'}],rules:[{from:'app-a',to:'app-b',protocol:'tcp',port:80,action:'allow'}]},hint:'NAT가 꺼진 LAN을 사용합니다. 수정 시 전체 설정을 교체합니다.'},
  'network-forwards':{title:'포트 포워딩',subtitle:'클러스터의 모든 노드에서 외부 요청을 수신합니다.',id:'name',create:true,edit:true,remove:true,template:{name:'web',protocol:'tcp',external_port:8080,target:{type:'lan_ip',lan:'app',ip:'10.42.20.2',port:80}},hint:'서비스 그룹 대상은 {"type":"service_group","name":"web"}입니다. UDP는 고정 LAN IP만 지원합니다. 수정 시 포트·프로토콜·대상 LAN은 유지해야 합니다.'},
  'service-groups':{title:'서비스 그룹',subtitle:'TCP 서비스의 VM 수와 자동 확장 정책을 관리합니다.',id:'name',create:true,edit:false,remove:true,template:{name:'web',lan:'app',source_node:'node-a',protocol:'tcp',guest_port:80,snapshot_id:'snap-0123456789abcdef0123456789abcdef',autoscale:{min:0,max:4,connections_per_second:20,cpu_target_percent:65,memory_target_percent:75,request_timeout_secs:120,scale_in_delay_secs:120}},hint:'snapshot_id 대신 boot 객체를 지정할 수 있습니다. 수정 API는 현재 없습니다.'}
}
const c=computed(()=>config[route.params.resource]);const resource=computed(()=>route.params.resource);const id=computed(()=>route.params.id)
const items=ref([]),detail=ref(null),nodes=ref(null),nodeVms=ref([]),error=ref(''),notice=ref(''),loading=ref(true),dialog=ref(''),draft=ref(''),busy=ref(false),search=ref('')
let timer
const filtered=computed(()=>items.value.filter(x=>JSON.stringify(x).toLowerCase().includes(search.value.toLowerCase())))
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
  try{const [list,vms]=await Promise.all([remu(resource.value),resource.value==='nodes'&&!id.value?remu('vms'):Promise.resolve([])]);items.value=list;nodeVms.value=vms;detail.value=id.value?await remu(resource.value+'/'+encodeURIComponent(id.value)):null;nodes.value=resource.value==='routers'&&id.value?await remu('routers/'+encodeURIComponent(id.value)+'/nodes'):null;error.value=''}
  catch(e){error.value=e.message}
  finally{loading.value=false}
}
function open(mode){dialog.value=mode;notice.value='';draft.value=mode==='create'?JSON.stringify(c.value.template,null,2):JSON.stringify(detail.value,null,2)}
async function save(){busy.value=true;error.value='';try{const body=JSON.parse(draft.value);if(dialog.value==='edit'&&resource.value==='nodes'){for(const key of Object.keys(body)){if(key!=='ingress_bind_ip')delete body[key]}}if(dialog.value==='edit'&&resource.value==='network-forwards'){for(const key of Object.keys(body)){if(!['name','protocol','external_port','target'].includes(key))delete body[key]}}if(dialog.value==='edit'&&resource.value==='routers'){for(const key of Object.keys(body)){if(!['name','owner_node','interfaces','rules'].includes(key))delete body[key]}}const path=resource.value+(dialog.value==='edit'?'/'+encodeURIComponent(id.value):'');await remu(path,{method:dialog.value==='edit'?'PUT':'POST',body});dialog.value='';draft.value='';notice.value='요청을 보냈습니다. 적용 상태를 확인하세요.';await load();if(!id.value&&body.name)router.push('/'+resource.value+'/'+body.name)}catch(e){error.value=e.message}finally{busy.value=false}}
async function remove(){if(!confirm(`${id.value} 항목을 삭제하시겠습니까?`))return;busy.value=true;try{await remu(resource.value+'/'+encodeURIComponent(id.value),{method:'DELETE'});router.push('/'+resource.value)}catch(e){error.value=e.message}finally{busy.value=false}}
watch(()=>route.fullPath,()=>{loading.value=true;load()})
onMounted(()=>{load();timer=setInterval(()=>{if(!dialog.value)load()},10000)})
onUnmounted(()=>clearInterval(timer))
</script>
<template>
  <div class="page-head"><div><div class="eyebrow">CLUSTER RESOURCE</div><h1>{{c.title}}<span v-if="id"> / {{id}}</span></h1><p>{{c.subtitle}}</p></div><div class="actions"><button class="button" @click="load">↻ 새로고침</button><button v-if="!id&&c.create&&auth.user.role!=='viewer'" class="primary" @click="open('create')">+ 새 {{c.title}}</button></div></div>
  <p v-if="error" class="error-banner">{{error}}</p><p v-if="notice" class="success-banner">{{notice}}</p>
  <div v-if="loading" class="empty">불러오는 중…</div>
  <template v-else-if="id">
    <div class="detail-actions"><RouterLink class="button" :to="'/'+resource">← 목록</RouterLink><div class="actions"><button v-if="c.edit&&auth.user.role!=='viewer'" class="button" @click="open('edit')">설정 수정</button><button v-if="c.remove&&auth.user.role!=='viewer'" class="danger" :disabled="busy" @click="remove">삭제</button></div></div>
    <section class="panel"><div class="panel-head"><h2>상세 정보</h2><span v-if="detail?.state" :class="['badge',detail.state==='ready'?'good':'neutral']">{{detail.state}}</span></div><div class="kv"><template v-for="(value,key) in detail" :key="key"><div v-if="typeof value!=='object'" class="kv-row"><span>{{key}}</span><strong>{{value??'—'}}</strong></div></template></div><pre class="json-view">{{JSON.stringify(detail,null,2)}}</pre></section>
    <section v-if="nodes" class="panel"><div class="panel-head"><h2>노드별 적용 상태</h2></div><pre class="json-view">{{JSON.stringify(nodes,null,2)}}</pre></section>
  </template>
  <section v-else class="panel"><div class="toolbar"><input v-model="search" placeholder="이름 또는 상태 검색"><span class="muted">{{filtered.length}}개 항목</span></div><div v-if="!filtered.length" class="empty">표시할 항목이 없습니다.</div>
    <div v-else-if="resource==='nodes'" class="table-scroll"><table class="node-list-table"><thead><tr><th>노드</th><th>상태</th><th>CPU</th><th>메모리</th><th>호스트 디스크</th><th>VM</th><th>비정상 VM</th></tr></thead><tbody><tr v-for="item in filtered" :key="item.name" @click="$router.push('/nodes/'+encodeURIComponent(item.name))"><td><strong>{{item.name}}</strong><small>{{item.url}}</small></td><td><span :class="['badge',item.state==='ready'?'good':item.state==='unreachable'?'bad':'warn']">{{item.state}}</span></td><td v-for="key in ['cpus','memory_mib','disk_bytes']" :key="key"><div v-if="item.state==='ready'" class="node-resource"><span>사용·예약 {{resourceValue(used(item,key),key)}}</span><strong>가용 {{resourceValue(item.available?.[key],key)}}</strong><small>전체 {{resourceValue(item.total?.[key],key)}}</small></div><span v-else class="muted">상태 확인 불가</span></td><td><strong>{{vmCounts.get(item.name)?.total||0}}</strong><small>실행 중 {{item.active_vms}}</small></td><td><span :class="['badge',(vmCounts.get(item.name)?.abnormal||0)>0?'bad':'good']">{{vmCounts.get(item.name)?.abnormal||0}}</span></td></tr></tbody></table><p class="node-list-note">사용·예약 = 전체 − VM 배치 가능량입니다. VM 수에는 중지된 VM 기록도 포함합니다. 비정상 VM은 실패 상태 또는 실행 중 노드 연결이 끊긴 VM입니다.</p></div>
    <RouterLink v-else v-for="item in filtered" :key="item[c.id]" class="list-row" :to="'/'+resource+'/'+item[c.id]"><span class="row-title">{{item[c.id]}}<small>{{item.url||item.cidr||item.protocol||item.lan||item.owner_node||''}}</small></span><span :class="['badge',item.state==='ready'||item.gateway_ready?'good':item.error?'bad':'neutral']">{{item.state|| (item.deleting?'deleting':item.error?'error':'상세 보기')}}</span></RouterLink></section>
  <div v-if="dialog" class="modal-backdrop" @click.self="dialog=''" @keydown.esc="dialog=''" tabindex="-1"><section class="modal"><div class="panel-head"><div><div class="eyebrow">{{dialog==='create'?'CREATE':'UPDATE'}}</div><h2>{{c.title}} {{dialog==='create'?'생성':'수정'}}</h2></div><button class="icon-button" @click="dialog=''">×</button></div><p class="muted">{{c.hint}}</p><p v-if="error" class="error-banner">{{error}}</p><label>설정 JSON<textarea v-model="draft" class="code-input" spellcheck="false" rows="16"></textarea></label><div class="actions end"><button class="button" @click="dialog=''">취소</button><button class="primary" :disabled="busy" @click="save">{{busy?'처리 중…':'요청 보내기'}}</button></div></section></div>
</template>
