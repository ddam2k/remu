<script setup>
import EditorDialog from './EditorDialog.vue'
import { computed, onMounted, ref } from 'vue'
import { groupAccess, remu, canResource } from '../api'
import { bytes } from '../vmMetrics'

const props = defineProps({ vm: {type:Object, required:true} })
const vmPath = computed(() => `vms/${encodeURIComponent(props.vm.id)}`)
const disks = ref([]), raw = ref([]), rbd = ref([]), agent = ref(null), session = ref(null), ingresses = ref([])
const kind = ref('raw'), name = ref(''), selected = ref(''), user = ref('developer'), port = ref(8080)
const editor = ref('')
function open(mode) {
  error.value = ''
  editor.value = mode
  kind.value = 'raw'
  name.value = ''
  selected.value = readyDisks.value[0]?.id || ''
  user.value = 'developer'
  port.value = 8080
}
const password = ref(''), error = ref(''), busy = ref(false), loading = ref(false)
const allowed = computed(() => props.vm.state === 'running' && !props.vm.unreachable && canResource(props.vm,'manage'))
const volumeOptions = computed(() => groupAccess.enabled && groupAccess.groups.some(group => group.id===props.vm.group_id)
  ? {headers:{'X-Remu-View-Group':props.vm.group_id}} : {})
const volumes = computed(() => (kind.value === 'raw' ? raw.value : rbd.value).filter(v => (!groupAccess.enabled || (v.group_use ?? v.permissions?.use_resource) === true) && !disks.value.some(d => d.volume.kind===kind.value && d.volume.name===v.name)))
const readyDisks = computed(() => disks.value.filter(d=>d.guest_ready && d.slot!=null))
const editorLink = computed(() => {
  const rule=ingresses.value.find(item=>item.certificate&&item.path==='/'&&item.target?.type==='vm'&&item.target.id===props.vm.id&&item.target.port===session.value?.port)
  if(!rule||!/^[a-zA-Z0-9.-]+$/.test(rule.domain))return ''
  return `https://${rule.domain}${rule.external_port===443?'':':'+rule.external_port}/`
})

async function load() {
  loading.value = true
  const calls = [remu(vmPath.value+'/hotplug'), remu('storage/rbd',volumeOptions.value), props.vm.node?remu('storage/raw/'+encodeURIComponent(props.vm.node),volumeOptions.value):Promise.resolve([])]
  if (props.vm.state==='running'&&!props.vm.unreachable) calls.push(remu(vmPath.value+'/agent'),remu(vmPath.value+'/development'),remu('ingresses'))
  const values=await Promise.allSettled(calls)
  if(values[0].status==='fulfilled')disks.value=values[0].value
  else error.value=values[0].reason.message
  if(values[1].status==='fulfilled')rbd.value=values[1].value
  if(values[2].status==='fulfilled')raw.value=values[2].value.filter(item => !item.kind || item.kind === 'disk')
  agent.value=values[3]?.status==='fulfilled'?values[3].value:null
  session.value=values[4]?.status==='fulfilled'?values[4].value:null
  if(values[5]?.status==='fulfilled')ingresses.value=values[5].value
  if(!readyDisks.value.some(d=>d.id===selected.value))selected.value=readyDisks.value[0]?.id||''
  loading.value=false
}

async function action(fn) {
  busy.value=true;error.value=''
  try { await fn(); editor.value=''; await load() } catch(e){error.value=e.message} finally{busy.value=false}
}
function attach(volume={kind:kind.value,name:name.value}) {
  return action(async()=>{const result=await remu(vmPath.value+'/hotplug',{method:'POST',body:volume});name.value='';if(!result.guest_ready)error.value=result.error||'게스트 장치 인식 대기'})
}
function detach(d) {
  return action(async()=>{await remu(vmPath.value+'/hotplug/'+encodeURIComponent(d.id),{method:'DELETE'})})
}
function start() {
  return action(async()=>{const result=await remu(vmPath.value+'/development',{method:'POST',body:{attachment_id:selected.value,user:user.value,port:port.value}});password.value=result.password||'';session.value=result})
}
function stop() {
  return action(async()=>{await remu(vmPath.value+'/development',{method:'DELETE'});password.value=''})
}
function reveal() {
  const disk=readyDisks.value.find(d=>d.slot===session.value?.slot)
  if(disk&&session.value?.user) return action(async()=>{
    const result=await remu(vmPath.value+'/development',{method:'POST',body:{attachment_id:disk.id,user:session.value.user,port:session.value.port}})
    password.value=result.password||''
  })
}
onMounted(load)
</script>

<template>
  <div class="grid-two">
    <section class="panel padded">
      <div class="panel-head"><div><h2>연결 디스크</h2><p class="muted">실행 중 연결한 관리형 데이터 디스크입니다.</p></div><button class="button small" :disabled="busy||loading" @click="load">새로고침</button></div>
      <p v-if="error && !editor" class="error-banner" role="alert">{{error}}</p>
      <p><span :class="['badge',agent?'good':'warn']">{{agent?'Guest Agent 연결됨':'Guest Agent 연결 대기'}}</span></p>
      <button class="button" :disabled="busy || !allowed || !agent" @click="open('attach')">디스크 연결</button>
      <p v-if="!disks.length" class="muted">동적으로 연결된 디스크가 없습니다.</p>
      <div v-for="d in disks" :key="d.id" class="list-row">
        <div class="row-title">{{d.volume.name}} <small>{{d.volume.kind.toUpperCase()}} · 슬롯 {{d.slot??'대기'}} · {{d.guest_ready?'게스트 준비됨':'예약 유지'}}</small><small v-if="d.error" class="error">{{d.error}}</small></div>
        <div class="actions">
          <button v-if="!d.guest_ready" class="button small" :disabled="busy||!allowed" @click="attach(d.volume)">재시도</button>
          <button class="danger small" :disabled="busy||!allowed||session?.slot===d.slot" @click="detach(d)">분리</button>
        </div>
      </div>
    </section>
    <section class="panel padded">
      <h2>code-server 개발 환경</h2>
      <p class="muted">code-server와 workspace가 준비된 ext4 개발 디스크를 연결하세요. 게스트의 비특권 계정으로 실행됩니다.</p>
      <p><span :class="['badge',session?.ready?'good':'neutral']">{{session?.ready?'접속 준비됨':session?.running?'시작 중':'중지됨'}}</span></p>
      <button v-if="!session?.running && session?.slot==null" class="button"
        :disabled="busy || !allowed || !agent" @click="open('start')">개발 서버 시작</button>
      <template v-else>
        <p>게스트 포트 {{session?.port??port}}. 인그레스의 HTTPS 규칙을 이 VM 및 포트에 연결해 접속합니다.</p>
        <label v-if="password">접속 암호<input :value="password" readonly type="text" autocomplete="off"></label>
        <div class="actions"><a v-if="editorLink&&session?.ready" class="primary" :href="editorLink" target="_blank" rel="noopener noreferrer">VS Code 열기</a><RouterLink class="button" to="/ingresses">인그레스 관리</RouterLink><button v-if="!password&&session?.running" class="button" :disabled="busy||!allowed" @click="reveal">접속 암호 확인</button><button class="danger" :disabled="busy||!allowed" @click="stop">개발 서버 종료·마운트 해제</button></div>
      </template>
    </section>
  </div>
  <EditorDialog v-if="editor === 'attach'" title="디스크 연결" submit-label="연결" :error="error" :busy="busy"
    :submit-disabled="!allowed || !agent || !name" @close="editor = ''; error = ''" @submit="attach()">
        <label>종류<select v-model="kind" @change="name=''"><option value="raw">RAW (현재 노드)</option><option value="rbd">RBD</option></select></label>
        <label>볼륨<select v-model="name" required><option value="">디스크 선택</option><option v-for="v in volumes" :key="v.name" :value="v.name">{{v.display_name||v.name}} · {{bytes(v.size_bytes)}}</option></select></label>
  </EditorDialog>
  <EditorDialog v-if="editor === 'start'" title="개발 서버 시작" submit-label="시작" :error="error" :busy="busy"
    :submit-disabled="!allowed || !agent || !selected" @close="editor = ''; error = ''" @submit="start">
    <div class="field-grid">
        <label class="wide">개발 디스크<select v-model="selected" required><option value="">디스크 선택</option><option v-for="disk in readyDisks" :key="disk.id" :value="disk.id">{{disk.volume.name}}</option></select></label>
        <label>게스트 사용자<input v-model.trim="user" required autocomplete="off"></label>
        <label>게스트 포트<input v-model.number="port" required type="number" min="1024" max="65535"></label>
    </div>
  </EditorDialog>
</template>
