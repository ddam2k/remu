<script setup>
import { computed,nextTick,onBeforeUnmount,onMounted,onUnmounted,ref,watch } from 'vue'
import { useRoute,useRouter } from 'vue-router'
import { Terminal } from '@xterm/xterm'
import { FitAddon } from '@xterm/addon-fit'
import '@xterm/xterm/css/xterm.css'
import { auth,remu } from '../api'
import { bytes,percent,guestMemory,rawDisk } from '../vmMetrics'
const id=useRoute().params.id
const router=useRouter()
const vm=ref(null),error=ref(''),notice=ref(''),loading=ref(true),busy=ref(false),tab=ref('overview'),screenCanvas=ref(null),screenHost=ref(null),screenReady=ref(false),screenWaiting=ref(true),screenFullscreen=ref(false),snapshotId=ref(''),snapshot=ref(null),snapshots=ref([]),isoImages=ref([]),isoName=ref('')
const consolePanel=ref(null),consoleHost=ref(null),consoleFullscreen=ref(false),consoleStatus=ref('connecting'),consoleError=ref('')
const consoleWritable=computed(()=>consoleStatus.value==='connected'&&vm.value?.state==='running'&&Boolean(auth.user)&&auth.user.role!=='viewer')
const displayVram=ref(16),displayResolution=ref('1920x1080')
const computeCpus=ref(1),computeMemory=ref(2048),computeMemoryStats=ref(false)
const bootSettings=ref(null),bootError=ref(''),bootNotice=ref(''),bootAction=ref(null)
const stopped=computed(()=>['stopped','failed'].includes(vm.value?.state))
const bootPath='vms/'+encodeURIComponent(id)+'/boot'
const consoleSizePath='vms/'+encodeURIComponent(id)+'/console/size'
const resolutionOptions=[['1024x768',16],['1280x720',16],['1600x900',16],['1920x1080',16],['1920x1200',16],['2560x1440',32],['2560x1600',32],['3840x2160',64]]
const availableResolutions=computed(()=>resolutionOptions.filter(([,minimum])=>minimum<=Number(displayVram.value)))
watch(displayVram,()=>{if(!availableResolutions.value.some(([size])=>size===displayResolution.value))displayResolution.value='1920x1080'})
let displayReady=false,computeReady=false
let timer,screenReconnect,screenWs,screenGeneration=0,screenRender=Promise.resolve(),terminal,firstLoad=true,mouseButtons=0
let consoleResize
let consoleWs,consoleReconnect,consoleStream='',consoleOffset=0n
let consoleSizeTimer,consoleSizeSending=false,consoleSizeSupported=true
const consoleEncoder=new TextEncoder(),consoleDecoder=new TextDecoder()
let wheelRemainder=0
const pressedKeys=new Set()
let snapshotTicks=0
async function load(){try{vm.value=await remu('vms/'+encodeURIComponent(id));if(firstLoad&&vm.value.graphics&&['running','paused'].includes(vm.value.state))tab.value='screen';if(vm.value.graphics&&!displayReady){displayVram.value=vm.value.vram_mib??16;displayResolution.value=`${vm.value.max_width??1920}x${vm.value.max_height??1200}`;displayReady=true}if(!computeReady){computeCpus.value=vm.value.cpus??1;computeMemory.value=vm.value.memory_mib??2048;computeMemoryStats.value=vm.value.memory_stats_enabled??false;computeReady=true}firstLoad=false;error.value=''}catch(e){error.value=e.message}finally{loading.value=false}}
function refreshScreen(){stopScreen();screenReady.value=false;screenWaiting.value=true;connectScreen()}
async function renderScreenPacket(data,generation){
  const bytes=new Uint8Array(data),view=new DataView(data)
  if(bytes.length<9||String.fromCharCode(...bytes.subarray(0,4))!=='RSD1')throw new Error('지원하지 않는 화면 스트림입니다.')
  const kind=bytes[4],width=view.getUint16(5),height=view.getUint16(7)
  if(!width||!height||width>3840||height>2160)throw new Error('잘못된 화면 크기입니다.')
  const canvas=screenCanvas.value
  if(!canvas||generation!==screenGeneration)return
  const ctx=canvas.getContext('2d',{alpha:false})
  if(kind===0){
    const bitmap=await createImageBitmap(new Blob([bytes.subarray(9)],{type:'image/png'}))
    if(generation===screenGeneration&&screenCanvas.value===canvas){
      canvas.width=width;canvas.height=height;ctx.drawImage(bitmap,0,0)
      screenReady.value=true;screenWaiting.value=false
    }
    bitmap.close()
  }else if(kind===1){
    if(!screenReady.value||canvas.width!==width||canvas.height!==height||bytes.length<11)throw new Error('화면 기준 프레임이 없습니다.')
    let at=11
    const count=view.getUint16(9)
    for(let i=0;i<count;i++){
      if(at+12>bytes.length)throw new Error('잘못된 화면 패치입니다.')
      const x=view.getUint16(at),y=view.getUint16(at+2),w=view.getUint16(at+4),h=view.getUint16(at+6),length=view.getUint32(at+8)
      at+=12
      if(!w||!h||x+w>width||y+h>height||at+length>bytes.length)throw new Error('잘못된 화면 패치입니다.')
      const bitmap=await createImageBitmap(new Blob([bytes.subarray(at,at+length)],{type:'image/png'}))
      if(generation===screenGeneration&&screenCanvas.value===canvas)ctx.drawImage(bitmap,x,y)
      bitmap.close()
      at+=length
    }
    if(at!==bytes.length)throw new Error('잘못된 화면 패치입니다.')
  }else throw new Error('지원하지 않는 화면 스트림입니다.')
}
function stopScreen(){
  screenGeneration++
  clearTimeout(screenReconnect)
  screenReconnect=null
  const socket=screenWs;screenWs=null
  wheelRemainder=0
  socket?.close()
}
function connectScreen(){
  if(tab.value!=='screen'||!vm.value?.graphics||document.hidden||screenWs)return
  const generation=++screenGeneration
  const scheme=location.protocol==='https:'?'wss:':'ws:'
  const socket=new WebSocket(scheme+'//'+location.host+'/api/remu/vms/'+encodeURIComponent(id)+'/screen/ws')
  socket.binaryType='arraybuffer'
  screenWs=socket
  socket.onmessage=event=>{
    screenRender=screenRender.then(()=>renderScreenPacket(event.data,generation)).catch(e=>{error.value=e.message;socket.close()})
  }
  socket.onerror=()=>socket.close()
  socket.onclose=event=>{
    if(screenWs!==socket)return
    screenWs=null
    releaseGraphicKeys()
    mouseButtons=0
    wheelRemainder=0
    if(event.reason&&event.reason.includes('input'))error.value=event.reason
    screenReconnect=setTimeout(connectScreen,1000)
  }
}
function screenVisibility(){
  if(document.hidden){
    stopScreen()
    releaseGraphicKeys()
    if(document.pointerLockElement===screenHost.value)document.exitPointerLock()
  }
  else connectScreen()
}
function fullscreenChanged(){
  const active=document.fullscreenElement
  screenFullscreen.value=Boolean(active&&active===screenHost.value)
  consoleFullscreen.value=Boolean(active&&active===consolePanel.value)
}
async function exitScreenFullscreen(){
  if(!screenHost.value||document.fullscreenElement!==screenHost.value)return
  try{await document.exitFullscreen()}catch(e){error.value='전체 화면을 종료할 수 없습니다.'}
}
async function toggleScreenFullscreen(){
  const host=screenHost.value
  if(!host)return
  if(document.fullscreenElement===host){await exitScreenFullscreen();return}
  try{await host.requestFullscreen();host.focus()}catch(e){error.value='전체 화면을 열 수 없습니다.'}
}
function sendGraphic(payload){
  if(vm.value?.state!=='running'||auth.user?.role==='viewer')return Promise.resolve()
  if(screenWs?.readyState===WebSocket.OPEN){
    try{screenWs.send(JSON.stringify(payload));return Promise.resolve()}catch{}
  }
  return Promise.resolve()
}
function graphicKey(event,down){
  if(!event.code||auth.user?.role==='viewer'||vm.value?.state!=='running')return
  event.preventDefault()
  if(down){if(pressedKeys.has(event.code))return;pressedKeys.add(event.code)}
  else{if(!pressedKeys.delete(event.code))return}
  sendGraphic({type:'key',code:event.code,down})
}
function releaseGraphicKeys(){for(const code of pressedKeys)sendGraphic({type:'key',code,down:false});pressedKeys.clear()}
function graphicClick(){
  if(auth.user?.role==='viewer'||vm.value?.state!=='running')return
  screenHost.value?.focus()
  if(document.pointerLockElement!==screenHost.value)Promise.resolve(screenHost.value?.requestPointerLock?.()).catch(e=>{error.value=e.message})
}
function graphicMove(event){
  if(document.pointerLockElement!==screenHost.value)return
  const buttons=event.buttons&7
  if(buttons!==mouseButtons){
    mouseButtons=buttons
    sendGraphic({type:'mouse',dx:0,dy:0,buttons})
  }
  let dx=event.movementX,dy=event.movementY
  while(dx||dy){
    const x=Math.max(-1024,Math.min(1024,dx)),y=Math.max(-1024,Math.min(1024,dy))
    sendGraphic({type:'mouse',dx:x,dy:y,buttons:mouseButtons})
    dx-=x;dy-=y
  }
}
function graphicButton(event){
  if(document.pointerLockElement!==screenHost.value)return
  mouseButtons=event.buttons&7
  sendGraphic({type:'mouse',dx:0,dy:0,buttons:mouseButtons})
}
function graphicWheel(event){
  if(document.pointerLockElement!==screenHost.value||vm.value?.state!=='running'||auth.user?.role==='viewer')return
  event.preventDefault()
  if(!Number.isFinite(event.deltaY)||screenWs?.readyState!==WebSocket.OPEN)return
  const unitsPerStep=event.deltaMode===1?3:event.deltaMode===2?1:100
  wheelRemainder+=event.deltaY/unitsPerStep
  const steps=Math.trunc(wheelRemainder)
  wheelRemainder-=steps
  if(steps)sendGraphic({type:'wheel',steps:Math.max(-128,Math.min(127,steps))})
}
function graphicLockChanged(){
  if(document.pointerLockElement!==screenHost.value){mouseButtons=0;wheelRemainder=0;sendGraphic({type:'mouse',dx:0,dy:0,buttons:0});releaseGraphicKeys()}
}
function ctrlAltDel(){
  for(const code of ['ControlLeft','AltLeft','Delete'])sendGraphic({type:'key',code,down:true})
  for(const code of ['Delete','AltLeft','ControlLeft'])sendGraphic({type:'key',code,down:false})
}
function stopConsole(){
  clearTimeout(consoleReconnect)
  clearTimeout(consoleSizeTimer)
  const socket=consoleWs
  consoleWs=null
  socket?.close()
}
function connectConsole(){
  if(tab.value!=='console'||!terminal||consoleWs)return
  clearTimeout(consoleReconnect)
  const url=new URL('/api/remu/vms/'+encodeURIComponent(id)+'/console/ws',location.href)
  url.protocol=url.protocol==='https:'?'wss:':'ws:'
  if(consoleStream){
    url.searchParams.set('stream',consoleStream)
    url.searchParams.set('offset',consoleOffset.toString())
  }
  const socket=new WebSocket(url)
  socket.binaryType='arraybuffer'
  consoleWs=socket
  socket.onopen=()=>{
    if(consoleWs!==socket)return
    consoleStatus.value='connected'
    consoleError.value=''
  }
  socket.onmessage=event=>{
    if(consoleWs!==socket||!terminal)return
    if(!(event.data instanceof ArrayBuffer)||event.data.byteLength<40){
      consoleError.value='시리얼 콘솔 응답 형식이 올바르지 않습니다.'
      socket.close()
      return
    }
    const bytes=new Uint8Array(event.data)
    const stream=consoleDecoder.decode(bytes.subarray(0,32))
    const offset=new DataView(event.data).getBigUint64(32)
    if(consoleStream&&(stream!==consoleStream||offset!==consoleOffset))terminal.reset()
    const output=bytes.subarray(40)
    if(output.length)terminal.write(output)
    const streamChanged=stream!==consoleStream
    consoleStream=stream
    consoleOffset=offset+BigInt(output.length)
    if(streamChanged)scheduleConsoleSize()
  }
  socket.onerror=()=>socket.close()
  socket.onclose=event=>{
    if(consoleWs!==socket)return
    consoleWs=null
    if(event.code===1000&&event.reason==='VM stopped'){
      consoleStatus.value='stopped'
      return
    }
    if(event.code===1008){
      consoleStatus.value='disconnected'
      consoleError.value='시리얼 콘솔 연결이 종료됐습니다. 다시 연결해 주세요.'
      return
    }
    consoleStatus.value='connecting'
    consoleReconnect=setTimeout(connectConsole,1000)
  }
}
function sendRaw(data){
  if(!data||!consoleWritable.value||consoleWs?.readyState!==WebSocket.OPEN)return
  const bytes=consoleEncoder.encode(data)
  if(consoleWs.bufferedAmount+bytes.length>256*1024){
    consoleError.value='입력 대기열이 가득 찼습니다. 입력을 나눠 다시 보내 주세요.'
    return
  }
  try{
    for(let start=0;start<bytes.length;start+=4096)consoleWs.send(bytes.subarray(start,start+4096))
  }catch{
    consoleError.value='연결이 끊겨 입력 전송을 완료하지 못했습니다.'
    return
  }
  consoleError.value=''
}
async function toggleConsoleFullscreen(){
  const panel=consolePanel.value
  if(!panel)return
  try{
    if(document.fullscreenElement===panel)await document.exitFullscreen()
    else await panel.requestFullscreen()
    terminal?.focus()
  }catch{
    consoleError.value='전체 화면을 전환할 수 없습니다.'
  }
}
function scheduleConsoleSize(){
  clearTimeout(consoleSizeTimer)
  if(consoleWritable.value&&terminal&&consoleStream&&consoleSizeSupported){
    consoleSizeTimer=setTimeout(reportConsoleSize,200)
  }
}
async function reportConsoleSize(){
  if(!consoleWritable.value||!terminal||!consoleStream||consoleSizeSending||!consoleSizeSupported)return
  const socket=consoleWs
  const stream=consoleStream
  const {cols,rows}=terminal
  consoleSizeSending=true
  try{
    await remu(consoleSizePath,{method:'PUT',body:{stream,cols,rows}})
  }catch(e){
    if(e.status===404||e.status===405)consoleSizeSupported=false
  }finally{
    consoleSizeSending=false
    if(terminal&&(socket!==consoleWs||stream!==consoleStream||cols!==terminal.cols||rows!==terminal.rows))scheduleConsoleSize()
  }
}
function mountConsole(){
  const host=consoleHost.value
  if(!host||terminal)return
  terminal=new Terminal({disableStdin:!consoleWritable.value,cursorBlink:true,fontFamily:'ui-monospace,SFMono-Regular,monospace',fontSize:13,scrollback:10000,theme:{background:'#101d2c',foreground:'#b7d9c3'}})
  const fitAddon=new FitAddon()
  terminal.loadAddon(fitAddon)
  terminal.open(host)
  fitAddon.fit()
  consoleResize=new ResizeObserver(()=>fitAddon.fit())
  consoleResize.observe(host)
  terminal.onData(sendRaw)
  terminal.onResize(scheduleConsoleSize)
  terminal.focus()
}
function unmountConsole(){
  stopConsole()
  consoleResize?.disconnect()
  consoleResize=null
  terminal?.dispose()
  terminal=null
}
function reloadConsole(){
  stopConsole()
  consoleSizeSupported=true
  consoleStream=''
  consoleOffset=0n
  consoleStatus.value='connecting'
  consoleError.value=''
  terminal?.reset()
  connectConsole()
}
watch(consoleWritable,value=>{
  if(terminal)terminal.options.disableStdin=!value
  scheduleConsoleSize()
})
watch(vm,()=>{
  if(tab.value==='console'&&!stopped.value&&consoleStatus.value==='stopped'){
    consoleStatus.value='connecting'
    connectConsole()
  }
})
watch(tab,async value=>{
  if(value==='console'){await nextTick();mountConsole();reloadConsole()}
  else unmountConsole()
  if(value==='screen'){await nextTick();connectScreen()}
  else{exitScreenFullscreen();stopScreen();releaseGraphicKeys();if(document.pointerLockElement===screenHost.value)document.exitPointerLock()}
})
async function action(name){if(name==='stop'&&!confirm('VM을 중지하시겠습니까?'))return;busy.value=true;try{await remu('vms/'+encodeURIComponent(id)+'/'+name,{method:'POST',body:{}});notice.value='요청을 보냈습니다. 상태가 바뀔 때까지 기다려 주세요.';await load()}catch(e){error.value=e.message}finally{busy.value=false}}
watch(stopped,async value=>{
  bootSettings.value=null
  bootError.value=''
  bootNotice.value=''
  if(!value)return
  try {
    const settings=await remu(bootPath)
    if(stopped.value)bootSettings.value=settings
  } catch(e) {
    if(stopped.value)bootError.value=e.message
  }
})
async function updateBoot(action) {
  busy.value=true
  bootAction.value=action
  bootError.value=''
  bootNotice.value=''
  try {
    const settings=await remu(bootPath,{method:'PUT',body:{action}})
    if(!stopped.value)return
    bootSettings.value=settings
    if(settings.error)bootError.value='추출에 실패해 펌웨어 부팅을 선택했습니다. '+settings.error
    else if(action==='extract')bootNotice.value='직접 부팅 프로필을 만들고 적용했습니다. 다음 시작부터 사용합니다.'
    else bootNotice.value='부팅 방식을 저장했습니다. 다음 시작에 적용됩니다.'
  } catch(e) {
    bootError.value=e.message
  } finally {
    busy.value=false
    bootAction.value=null
  }
}
async function saveDisplay(){busy.value=true;error.value='';try{const [max_width,max_height]=displayResolution.value.split('x').map(Number);vm.value=await remu(`vms/${encodeURIComponent(id)}/display`,{method:'PUT',body:{vram_mib:Number(displayVram.value),max_width,max_height}});notice.value='그래픽 설정을 저장했습니다. 다음 시작에 적용됩니다.';await load()}catch(e){error.value=e.message}finally{busy.value=false}}
async function saveCompute(){
  const cpus=Number(computeCpus.value),memory_mib=Number(computeMemory.value)
  if(!Number.isInteger(cpus)||cpus<1||cpus>16||!Number.isInteger(memory_mib)||memory_mib<256||memory_mib>65536){error.value='vCPU는 1–16, 메모리는 256–65536 MiB로 입력하세요.';return}
  busy.value=true;error.value=''
  try{vm.value=await remu(`vms/${encodeURIComponent(id)}/compute`,{method:'PUT',body:{cpus,memory_mib,memory_stats:computeMemoryStats.value}});notice.value='CPU·메모리 설정을 저장했습니다. 다음 시작에 적용됩니다.';await load()}
  catch(e){error.value=e.message}finally{busy.value=false}
}
async function removeVm(){
  if(!confirm(`${vm.value.name||id} VM을 삭제할까요? 연결된 RAW·RBD 디스크와 ISO 파일은 보존됩니다.`))return
  busy.value=true;error.value=''
  try{await remu('vms/'+encodeURIComponent(id),{method:'DELETE'});await router.push('/vms')}
  catch(e){error.value=e.message}finally{busy.value=false}
}
async function makeSnapshot(type){busy.value=true;try{snapshot.value=await remu('vms/'+encodeURIComponent(id)+'/snapshots',{method:'POST',body:{type}});snapshotId.value=snapshot.value.id;notice.value='스냅샷 작업이 시작되었습니다.';await loadSnapshots()}catch(e){error.value=e.message}finally{busy.value=false}}
async function checkSnapshot(){if(!snapshotId.value)return;try{snapshot.value=await remu('vms/'+encodeURIComponent(id)+'/snapshots/'+encodeURIComponent(snapshotId.value));error.value=''}catch(e){error.value=e.message}}
async function loadSnapshots(){try{snapshots.value=(await remu('snapshots')).filter(item=>item.vm_id===(vm.value?.id||id));error.value=''}catch(e){error.value=e.message}}
async function removeSnapshot(item){if(!confirm(item.id+' 스냅샷을 삭제할까요?'))return;busy.value=true;try{await remu('snapshots/'+encodeURIComponent(item.id),{method:'DELETE'});if(snapshotId.value===item.id){snapshotId.value='';snapshot.value=null}notice.value='스냅샷을 삭제했습니다.';await loadSnapshots()}catch(e){error.value=e.message}finally{busy.value=false}}
async function loadIso(){try{isoImages.value=await remu('storage/iso')}catch(e){error.value=e.message}}
async function changeIso(mount){busy.value=true;error.value='';notice.value='';try{
  vm.value=await remu(`vms/${encodeURIComponent(id)}/cdrom`,mount?{method:'PUT',body:{name:isoName.value}}:{method:'DELETE'})
  notice.value=['stopped','failed'].includes(vm.value.state)?'ISO 설정을 저장했습니다. 다음 시작에 적용됩니다.':mount?'ISO를 연결했습니다.':'ISO를 분리했습니다.'
  await load()
}catch(e){error.value=e.message}finally{busy.value=false}}
function snapshotDate(value){return value?new Date(value).toLocaleString('ko-KR'):'기록 없음'}
onMounted(async()=>{document.addEventListener('pointerlockchange',graphicLockChanged);document.addEventListener('fullscreenchange',fullscreenChanged);document.addEventListener('visibilitychange',screenVisibility);await load();await loadIso();timer=setInterval(()=>{load();if(snapshotId.value&&snapshot.value?.state==='saving')checkSnapshot();if(tab.value==='snapshots'&&++snapshotTicks%5===0)loadSnapshots()},2000);connectScreen()})
onBeforeUnmount(()=>{exitScreenFullscreen()})
onUnmounted(()=>{clearInterval(timer);stopScreen();releaseGraphicKeys();if(document.pointerLockElement===screenHost.value)document.exitPointerLock();document.removeEventListener('pointerlockchange',graphicLockChanged);document.removeEventListener('fullscreenchange',fullscreenChanged);document.removeEventListener('visibilitychange',screenVisibility);unmountConsole()})
</script>
<template>
  <div class="page-head"><div><div class="eyebrow">VIRTUAL MACHINE</div><h1>{{vm?.name||id}}</h1><p class="mono">{{id}}</p></div><RouterLink class="button" to="/vms">← VM 목록</RouterLink></div>
  <p v-if="error" class="error-banner">{{error}}</p><p v-if="notice" class="success-banner">{{notice}}</p><div v-if="loading" class="empty">불러오는 중…</div>
  <template v-else-if="vm"><div class="vm-summary"><span :class="['badge',vm.state==='running'?'good':vm.state==='failed'?'bad':'neutral']">{{vm.state}}</span><span>{{vm.node||'노드 미확인'}}</span><span>{{vm.cpus??'—'}} vCPU</span><span>{{vm.memory_mib??'—'}} MiB RAM</span><span v-if="vm.graphics">{{vm.vram_mib??16}} MiB VRAM · 최대 {{vm.max_width??1920}}×{{vm.max_height??1200}}</span><span v-if="vm.unreachable" class="badge bad">노드 연결 끊김</span></div>
    <div v-if="auth.user.role!=='viewer'" class="actions vm-actions"><button class="button" :disabled="busy||vm.state!=='running'" @click="action('pause')">Ⅱ 일시 정지</button><button class="button" :disabled="busy||vm.unreachable||!['paused','stopped','failed'].includes(vm.state)" @click="action(vm.state==='paused'?'resume':'start')">{{vm.state==='paused'?'▶ 재개':'▶ 시작'}}</button><button class="danger" :disabled="busy||['stopped','failed','stopping'].includes(vm.state)" @click="action('stop')">■ 중지</button><button class="danger" :disabled="busy||vm.unreachable||!['stopped','failed'].includes(vm.state)" @click="removeVm">VM 삭제</button></div>
    <div class="tabs"><button v-for="t in [['overview','개요'],...(vm.graphics?[['screen','화면·입력']]:[]),['console','시리얼 콘솔'],['snapshots','스냅샷']]" :key="t[0]" :class="{active:tab===t[0]}" @click="tab=t[0];if(t[0]==='snapshots')loadSnapshots()">{{t[1]}}</button></div>
    <div v-if="tab==='overview'" class="grid-two"><section class="panel padded"><div class="eyebrow">COMPUTE</div><h2>자원 상태</h2><div class="kv"><div v-for="[key,value] in [['상태',vm.state],['vCPU',vm.cpus],['CPU 사용률',vm.state==='running'&&!vm.unreachable?percent(vm.cpu_percent):'—'],['할당 메모리',vm.memory_mib==null?'—':vm.memory_mib+' MiB'],['게스트 메모리 사용 / 전체',vm.state==='running'&&!vm.unreachable?guestMemory(vm):'—'],['게스트 메모리 사용률',vm.state==='running'&&!vm.unreachable?percent(vm.memory_percent):'—'],['호스트 상주 RAM',vm.state==='running'&&!vm.unreachable?bytes(vm.host_memory_resident_bytes):'—'],['RAW 디스크 할당 / 용량',vm.unreachable?'—':rawDisk(vm)],['디스크 가상 용량',bytes(vm.disk_bytes)] ]" :key="key" class="kv-row"><span>{{key}}</span><strong>{{value}}</strong></div></div><p class="muted">CPU는 할당된 vCPU 전체 대비 사용률입니다. 게스트 메모리는 VirtIO 통계를 켠 경우에만 표시됩니다. 호스트 상주 RAM에는 파일 캐시가 포함됩니다. RAW 디스크 할당량은 호스트 파일 블록 사용량이며 게스트 파일시스템 사용량과 다릅니다. RBD 할당량은 표시하지 않습니다.</p></section><section class="panel padded"><div class="eyebrow">NETWORK</div><h2>네트워크</h2><div class="kv"><div v-for="l in (vm.lans?.length?vm.lans:vm.lan?[vm.lan]:[])" :key="l.name" class="kv-row"><span>{{l.name||l.lan||'LAN'}}</span><strong>{{l.address||'—'}}</strong></div><div class="kv-row"><span>RX</span><strong>{{vm.network_stats?.rx_bytes??0}} bytes</strong></div><div class="kv-row"><span>TX</span><strong>{{vm.network_stats?.tx_bytes??0}} bytes</strong></div></div><p v-if="vm.error" class="error-banner">{{vm.error}}</p></section><section class="panel padded"><div class="eyebrow">OPTICAL DRIVE</div><h2>CD-ROM 미디어</h2><p class="mono">{{vm.cdrom||'비어 있음'}}</p><div v-if="auth.user.role!=='viewer'" class="actions"><select v-model="isoName" :disabled="busy || vm.unreachable || !['running','paused','stopped','failed'].includes(vm.state)"><option value="">ISO 선택</option><option v-for="image in isoImages" :key="image.name" :value="image.name">{{image.name}} · {{(image.size_bytes/1048576).toFixed(1)}} MiB</option></select><button class="primary" :disabled="busy || vm.unreachable || !isoName || !['running','paused','stopped','failed'].includes(vm.state)" @click="changeIso(true)">연결</button><button class="button" :disabled="busy || vm.unreachable || !vm.cdrom || !['running','paused','stopped','failed'].includes(vm.state)" @click="changeIso(false)">분리</button></div><p class="muted">중지된 VM에서 변경하면 다음 시작에 적용됩니다.</p></section>
      <section class="panel padded">
        <div class="eyebrow">COMPUTE SETTINGS</div><h2>CPU·메모리 설정</h2>
        <div class="field-grid">
          <label>vCPU<input v-model.number="computeCpus" type="number" min="1" max="16" step="1" :disabled="busy || auth.user.role==='viewer' || vm.unreachable || !['stopped','failed'].includes(vm.state)"></label>
          <label>메모리 (MiB)<input v-model.number="computeMemory" type="number" min="256" max="65536" step="1" :disabled="busy || auth.user.role==='viewer' || vm.unreachable || !['stopped','failed'].includes(vm.state)"></label>
        </div>
        <label class="inline-check"><input v-model="computeMemoryStats" type="checkbox" :disabled="busy || auth.user.role==='viewer' || vm.unreachable || !['stopped','failed'].includes(vm.state)"> 게스트 메모리 사용량 계측</label>
        <div v-if="auth.user.role!=='viewer'" class="actions"><button class="primary" :disabled="busy || vm.unreachable || !['stopped','failed'].includes(vm.state)" @click="saveCompute">설정 저장</button></div>
        <p class="muted">중지된 VM에서 변경할 수 있습니다. 다음 시작에 적용되며 노드 자원이 부족하면 시작이 거부됩니다.</p>
      </section>
      <section v-if="stopped" class="panel padded">
        <h2>부팅 방식</h2>
        <template v-if="bootSettings">
          <p v-if="bootSettings.firmware">
            다음 시작 · <strong>{{bootSettings.direct?'직접 부팅':`펌웨어 부팅 (${bootSettings.firmware.toUpperCase()})`}}</strong>
          </p>
          <div v-if="bootSettings.editable && auth.user.role!=='viewer'" class="actions">
            <button class="primary" :disabled="busy || vm.unreachable" @click="updateBoot('extract')">
              {{bootAction==='extract'?'프로필 만드는 중…':bootSettings.profile_available?'프로필 다시 만들고 적용':'직접 부팅 준비'}}
            </button>
            <button class="button" :disabled="busy || !bootSettings.profile_available || bootSettings.direct" @click="updateBoot('direct')">직접 부팅 선택</button>
            <button class="button" :disabled="busy || !bootSettings.direct" @click="updateBoot('firmware')">
              {{bootSettings.firmware.toUpperCase()}} 부팅 선택
            </button>
          </div>
          <p v-if="bootSettings.editable && auth.user.role!=='viewer'" class="muted">GRUB 설정이나 EFI 파티션의 UKI에서 프로필을 만들어 다음 시작에 적용합니다.</p>
          <p v-if="!bootSettings.editable" class="muted">부팅 정보 추출은 RAW 디스크로 부팅하는 일반 VM에서 사용할 수 있습니다.</p>
        </template>
        <p v-else-if="!bootError" class="muted">부팅 설정을 불러오는 중…</p>
        <p v-if="bootNotice" class="success-banner" role="status">{{bootNotice}}</p>
        <p v-if="bootError" class="error-banner" role="alert">{{bootError}}</p>
      </section>
      <section v-if="vm.graphics" class="panel padded"><div class="eyebrow">DISPLAY</div><h2>그래픽 설정</h2><div class="field-grid"><label>VRAM (MiB)<select v-model.number="displayVram" :disabled="busy || !['stopped','failed'].includes(vm.state)"><option :value="16">16</option><option :value="32">32</option><option :value="64">64</option></select></label><label>최대 해상도<select v-model="displayResolution" :disabled="busy || !['stopped','failed'].includes(vm.state)"><option v-for="[size] in availableResolutions" :key="size" :value="size">{{size.replace('x',' × ')}}</option></select></label></div><div v-if="auth.user.role!=='viewer'" class="actions"><button class="primary" :disabled="busy || vm.unreachable || !['stopped','failed'].includes(vm.state)" @click="saveDisplay">설정 저장</button></div><p class="muted">변경한 값은 다음 시작에 적용됩니다. 실제 해상도는 게스트 OS가 선택합니다.</p></section></div>
    <section v-else-if="tab==='screen'" class="panel padded"><div class="panel-head"><div><div class="eyebrow">GRAPHICAL CONSOLE</div><h2>VM 화면</h2></div><div class="actions"><button class="button" @click="refreshScreen">화면 새로고침</button><button class="button" @click="toggleScreenFullscreen">{{screenFullscreen?'전체 화면 종료':'전체 화면'}}</button><button v-if="auth.user.role!=='viewer'" class="button" :disabled="vm.state!=='running'" @click="ctrlAltDel">Ctrl+Alt+Del</button></div></div><div ref="screenHost" class="vm-screen" :class="{'vm-screen-locked':auth.user.role!=='viewer'&&vm.state==='running'}" tabindex="0" @click="graphicClick" @keydown.stop="graphicKey($event,true)" @keyup.stop="graphicKey($event,false)" @blur="releaseGraphicKeys" @mousemove="graphicMove" @wheel="graphicWheel" @mousedown="graphicButton" @mouseup="graphicButton" @contextmenu.prevent><button v-if="screenFullscreen" type="button" class="button vm-screen-exit" @click.stop="exitScreenFullscreen" @mousedown.stop @mouseup.stop @keydown.stop @keyup.stop>전체 화면 종료</button><canvas ref="screenCanvas" v-show="screenReady" aria-label="VM 그래픽 화면"></canvas><div v-if="!screenReady" class="vm-screen-placeholder">{{screenWaiting?'VM 화면이 준비되는 중…':'화면을 읽을 수 없습니다.'}}</div></div><p class="muted">변경된 화면 영역과 키보드·마우스 입력을 WebSocket으로 전송합니다. 화면을 클릭하면 입력이 VM에 연결되고 Esc로 마우스를 놓을 수 있습니다.</p></section>
    <section v-else-if="tab==='console'" ref="consolePanel" class="panel padded serial-console-panel">
      <div class="panel-head">
        <div><div class="eyebrow">SERIAL / TTY S0</div><h2>시리얼 콘솔</h2></div>
        <div class="actions">
          <button class="button" type="button" @click="reloadConsole">로그 다시 읽기</button>
          <button class="button" type="button" @click="toggleConsoleFullscreen">{{consoleFullscreen?'전체 화면 종료':'전체 화면'}}</button>
        </div>
      </div>
      <p v-if="consoleStatus!=='connected'" class="muted" role="status">{{consoleStatus==='stopped'?'VM이 중지됐습니다.':consoleStatus==='disconnected'?'콘솔 연결이 끊겼습니다.':'콘솔 연결 중…'}}</p>
      <p v-if="consoleError" class="error-banner" role="alert">{{consoleError}}</p>
      <div class="serial-console"><div ref="consoleHost" class="xterm-host"></div></div>
      <p v-if="auth.user.role!=='viewer'" class="muted">터미널을 클릭하면 방향키·Enter 등 키 입력을 VM으로 보낼 수 있습니다.</p>
    </section>
    <section v-else class="panel padded">
      <div class="panel-head"><div><div class="eyebrow">SNAPSHOTS</div><h2>스냅샷</h2></div><div class="actions"><RouterLink class="button" :to="{path:'/snapshots',query:{vm:vm.id}}">전체 관리</RouterLink><button v-if="auth.user.role!=='viewer'" class="button" :disabled="busy||!vm.can_snapshot" @click="makeSnapshot('full')">전체 생성</button><button v-if="auth.user.role!=='viewer'" class="button" :disabled="busy||!vm.can_snapshot||!vm.snapshot_base" @click="makeSnapshot('incremental')">증분 생성</button></div></div>
      <p class="muted">증분 스냅샷은 부모 스냅샷이 필요합니다. 부모 또는 사용 중인 스냅샷은 삭제할 수 없습니다.</p>
      <div class="console-input"><input v-model="snapshotId" placeholder="snap-... 작업 ID"><button class="button" @click="checkSnapshot">상태 조회</button></div>
      <pre v-if="snapshot" class="json-view">{{JSON.stringify(snapshot,null,2)}}</pre>
      <div v-if="!snapshots.length" class="empty">이 VM의 스냅샷이 없습니다.</div>
      <div v-else class="table-scroll"><table><thead><tr><th>ID</th><th>종류</th><th>상태</th><th>부모</th><th>생성 시각</th><th>저장량</th><th>작업</th></tr></thead><tbody><tr v-for="item in snapshots" :key="item.id"><td class="mono">{{item.id}}</td><td>{{item.type==='incremental'?'증분':'전체'}}</td><td><span :class="['badge',item.state==='complete'?'good':item.state==='failed'?'bad':'warn']">{{item.state}}</span></td><td class="mono">{{item.parent||'—'}}</td><td>{{snapshotDate(item.created_at_unix_ms)}}</td><td>{{((item.stored_bytes||0)/1073741824).toFixed(2)}} GiB</td><td><div class="actions"><RouterLink v-if="auth.user.role!=='viewer'&&item.state==='complete'" class="button small" :to="{path:'/vms/new',query:{snapshot:item.id,node:item.node}}">템플릿으로 VM 생성</RouterLink><button v-if="auth.user.role!=='viewer'&&item.state!=='saving'" class="danger small" :disabled="busy" @click="removeSnapshot(item)">삭제</button></div></td></tr></tbody></table></div>
    </section>
  </template>
</template>
