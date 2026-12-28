<script setup>
import EditorDialog from '../components/EditorDialog.vue'
import { inject, computed,nextTick,onBeforeUnmount,onMounted,onUnmounted,ref,watch } from 'vue'
import { onBeforeRouteLeave, onBeforeRouteUpdate, routerViewLocationKey, useRouter } from 'vue-router'
import { Terminal } from '@xterm/xterm'
import { FitAddon } from '@xterm/addon-fit'
import '@xterm/xterm/css/xterm.css'
import { auth,remu,cachedRemu,groupAccess,canResource,canCreate } from '../api'
import VMSettings from '../components/VMSettings.vue'
import VMNetwork from '../components/VMNetwork.vue'
import OperationCenter from '../components/OperationCenter.vue'
import { canVMAction, vmStateLabel, vmActionLabels } from '../vmOperations'
import { restoreSnapshot as runRestore } from '../restoreSnapshot'
import VMContainerEnv from '../components/VMContainerEnv.vue'
import VMAutostart from '../components/VMAutostart.vue'
import VMFileTransfer from '../components/VMFileTransfer.vue'
import VMHotplug from '../components/VMHotplug.vue'
import VMProcesses from '../components/VMProcesses.vue'
import VMSystemLog from '../components/VMSystemLog.vue'
import VMDeleteDialog from '../components/VMDeleteDialog.vue'
import VMArchiveDialog from '../components/VMArchiveDialog.vue'
import VMUsage from '../components/VMUsage.vue'
import ResourceShare from '../components/ResourceShare.vue'
import { useAssistantEditor } from '../assistantEditor'
import { bytes,percent,guestMemory,rawDisk } from '../vmMetrics'
const route=inject(routerViewLocationKey),id=route.value.params.id
const router=useRouter()
const assistantEditor = useAssistantEditor()
const back=computed(()=>typeof route.value.query.back==='string'&&/^\/(?:vms|storage|snapshots|archives|operations|nodes|service-groups)(?:\?|$)/.test(route.value.query.back)?route.value.query.back:'/vms')
const cachedVM=cachedRemu('vms/'+encodeURIComponent(id))
const defaultTab=typeof route.value.query.tab==='string'?route.value.query.tab:'overview'
const vm=ref(cachedVM??null),error=ref(''),notice=ref(''),loading=ref(cachedVM===undefined),busy=ref(false),tab=ref(defaultTab),screenCanvas=ref(null),screenHost=ref(null),screenReady=ref(false),screenWaiting=ref(true),screenFullscreen=ref(false),snapshotId=ref(''),snapshot=ref(null),snapshots=ref((cachedRemu('snapshots')??[]).filter(item=>item.vm_id===id)),isoImages=ref(cachedRemu('storage/iso')??[]),isoName=ref('')
const consolePanel=ref(null),consoleHost=ref(null),consoleFullscreen=ref(false),consoleStatus=ref('connecting'),consoleError=ref('')
const actionError=ref(''),pendingAction=ref(null)
const canUse=computed(()=>!groupAccess.enabled||canResource(vm.value,'use_resource'))
const canManage=computed(()=>!groupAccess.enabled||canResource(vm.value,'manage'))
const detailTabs=computed(()=>[
  ['overview','개요'], ...(canManage.value && (groupAccess.enabled || auth.user?.role !== 'viewer') ? [['processes','프로세스']] : []), ...(canUse.value?[['console','콘솔']]:[]),
  ...(canManage.value?[['hardware','하드웨어']]:[]),['network','네트워크'],['snapshots','백업'],
  ...((!groupAccess.enabled&&auth.user?.role!=='viewer'||groupAccess.enabled&&canResource(vm.value,'use_resource'))?[['files','파일 관리']]:[]),
  ...(canManage.value?[['settings','설정']]:[]),
  ...(canManage.value && (groupAccess.enabled || auth.user?.role !== 'viewer') ? [['systemLogs','시스템 로그']] : []),
  ['history','작업 이력']
])
const consoleTab=computed(()=>['screen','console','serialLog'].includes(tab.value))
function selectTab(value){tab.value=value==='console'&&vm.value?.graphics?'screen':value}
function validateTab(){
  if(!vm.value)return
  if(tab.value==='screen'&&!vm.value.graphics)tab.value='console'
  if(tab.value==='serialLog'&&!vm.value.serial_log)tab.value='console'
  const key=consoleTab.value?'console':tab.value
  if(!detailTabs.value.some(([value])=>value===key))tab.value='overview'
}
watch(()=>route.value.query.tab,value=>{if(value&&value!==tab.value){tab.value=String(value);validateTab()}})
watch(tab,value=>{if(router.currentRoute.value.path === route.value.path && route.value.query.tab!==value)router.replace({query:{...route.value.query,tab:value}});if(value==='snapshots')loadSnapshots()})
const deleteDialog=ref(null),archiveDialog=ref(null)
function openAssistantArchive(mode) {
  if (mode==='archive' && vm.value && !vm.value.unreachable && vm.value.vm_type!=='container' && vm.value.state==='stopped' && canResource(vm.value,'delete')) archiveDialog.value?.open(vm.value)
}
const serialLogOpen=computed(()=>tab.value==='serialLog')
const consoleOpen=computed(()=>tab.value==='console'||serialLogOpen.value)
const consoleWritable=computed(()=>tab.value==='console'&&consoleStatus.value==='connected'&&vm.value?.state==='running'&&Boolean(auth.user)&&canResource(vm.value,'use_resource'))
const bootSettings=ref(null),bootError=ref(''),bootNotice=ref('')
const editor = ref(''), bootAction = ref(''), snapshotType = ref('full')
const canMount = computed(() => !vm.value?.unreachable && ['running','paused','stopped','failed'].includes(vm.value?.state))
function openEditor(mode) {
  actionError.value = ''
  editor.value = mode
  if (mode === 'iso') isoName.value = ''
  if (mode === 'snapshot') snapshotType.value = 'full'
  if (mode === 'boot') {
    bootError.value = ''
    bootAction.value = bootSettings.value.direct ? 'firmware' : bootSettings.value.profile_available ? 'direct' : 'extract'
  }
}
function closeEditor() {
  if (editor.value === 'boot') bootError.value = ''
  editor.value = ''
  actionError.value = ''
}
const restoreTarget=ref(''),restoreError=ref('')
const stopped=computed(()=>['stopped','failed'].includes(vm.value?.state))
const bootPath='vms/'+encodeURIComponent(id)+'/boot'
const consoleSizePath='vms/'+encodeURIComponent(id)+'/console/size'
let timer,screenReconnect,screenWs,screenGeneration=0,screenRender=Promise.resolve(),terminal,firstLoad=cachedVM===undefined,mouseButtons=0
let consoleResize
let consoleWs,consoleReconnect,consoleStream='',consoleOffset=0n
let consoleSizeTimer,consoleSizeSending=false,consoleSizeSupported=true
const consoleEncoder=new TextEncoder(),consoleDecoder=new TextDecoder()
let wheelRemainder=0
const pressedKeys=new Set()
let snapshotTicks=0
async function load(){
  try{
    vm.value=await remu('vms/'+encodeURIComponent(id))
    validateTab()
    if(firstLoad&&tab.value==='snapshots')loadSnapshots()
    firstLoad=false
    if(pendingAction.value&&vm.value.state!==pendingAction.value.state){
      pendingAction.value=null;notice.value='VM 상태 갱신 · '+vmStateLabel(vm.value)
    }else if(pendingAction.value&&Date.now()-pendingAction.value.at>30000){
      pendingAction.value=null;notice.value='요청 접수 후 현재 VM 상태 · '+vmStateLabel(vm.value)
    }
    error.value=''
    if(restoreTarget.value){
      if(vm.value.state==='running'&&vm.value.snapshot_base===restoreTarget.value){
        notice.value='스냅샷 복원이 완료되었습니다.'
        restoreTarget.value=''
      }else if(stopped.value){
        notice.value=''
        restoreError.value='복원 후 시작 실패 · 현재 상태 '+vmStateLabel(vm.value)+' · '+(vm.value.error||'VM과 백업 상태를 확인하세요.')
        restoreTarget.value=''
      }
    }
  }catch(e){if([403,404].includes(e.status))vm.value=null;error.value=e.message}finally{loading.value=false}
}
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
  if(!screenHost.value||tab.value!=='screen'||!vm.value?.graphics||document.hidden||screenWs)return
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
  if(vm.value?.state!=='running'||!canResource(vm.value,'use_resource'))return Promise.resolve()
  if(screenWs?.readyState===WebSocket.OPEN){
    try{screenWs.send(JSON.stringify(payload));return Promise.resolve()}catch{}
  }
  return Promise.resolve()
}
function graphicKey(event,down){
  if(!event.code||!canResource(vm.value,'use_resource')||vm.value?.state!=='running')return
  event.preventDefault()
  if(down){if(pressedKeys.has(event.code))return;pressedKeys.add(event.code)}
  else{if(!pressedKeys.delete(event.code))return}
  sendGraphic({type:'key',code:event.code,down})
}
function releaseGraphicKeys(){for(const code of pressedKeys)sendGraphic({type:'key',code,down:false});pressedKeys.clear()}
function graphicClick(){
  if(!canResource(vm.value,'use_resource')||vm.value?.state!=='running')return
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
  if(document.pointerLockElement!==screenHost.value||vm.value?.state!=='running'||!canResource(vm.value,'use_resource'))return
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
  if(!consoleOpen.value||!terminal||consoleWs)return
  clearTimeout(consoleReconnect)
  const url=new URL('/api/remu/vms/'+encodeURIComponent(id)+'/console/ws',location.href)
  url.protocol=url.protocol==='https:'?'wss:':'ws:'
  if(serialLogOpen.value)url.searchParams.set('port','1')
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
      consoleError.value='시리얼 응답 형식이 올바르지 않습니다.'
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
      consoleError.value='시리얼 연결이 종료됐습니다. 다시 연결해 주세요.'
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
  terminal=new Terminal({disableStdin:!consoleWritable.value,cursorBlink:!serialLogOpen.value,fontFamily:'ui-monospace,SFMono-Regular,monospace',fontSize:13,scrollback:10000,theme:{background:'#101d2c',foreground:'#b7d9c3'}})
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
  if(serialLogOpen.value&&!vm.value?.serial_log){tab.value='console';return}
  if(consoleOpen.value&&!stopped.value&&consoleStatus.value==='stopped'){
    consoleStatus.value='connecting'
    connectConsole()
  }
})
watch(tab,async value=>{
  unmountConsole()
  if(consoleOpen.value){
    await nextTick()
    if(tab.value!==value)return
    mountConsole()
    reloadConsole()
  }
  if(value==='screen'){await nextTick();connectScreen()}
  else{exitScreenFullscreen();stopScreen();releaseGraphicKeys();if(document.pointerLockElement===screenHost.value)document.exitPointerLock()}
})
async function action(name){
  if(busy.value||pendingAction.value||!canVMAction(vm.value,name))return
  if(['stop','reboot'].includes(name)&&!confirm((vm.value.display_name||vm.value.name)+' '+vmActionLabels[name]+' 요청을 보낼까요?'))return
  busy.value=true;actionError.value='';notice.value=''
  try{
    const state=vm.value.state
    await remu('vms/'+encodeURIComponent(id)+'/'+name,{method:'POST',body:{}})
    pendingAction.value={state,at:Date.now()}
    notice.value=vmActionLabels[name]+' 요청 접수. 상태가 바뀔 때까지 기다려 주세요.'
    await load()
  }catch(e){actionError.value=e.message}finally{busy.value=false}
}
async function loadBootSettings(){
  if (editor.value === 'boot') closeEditor()
  bootSettings.value=null
  bootError.value=''
  bootNotice.value=''
  if(!stopped.value||tab.value!=='hardware')return
  try {
    const settings=await remu(bootPath)
    if(stopped.value)bootSettings.value=settings
  } catch(e) {
    if(stopped.value)bootError.value=e.message
  }
}
watch([stopped,tab],loadBootSettings)
async function updateBoot(action) {
  busy.value=true
  bootError.value=''
  bootNotice.value=''
  try {
    const settings=await remu(bootPath,{method:'PUT',body:{action}})
    if(!stopped.value)return
    editor.value = ''
    bootSettings.value=settings
    if(settings.error)bootError.value='추출에 실패해 펌웨어 부팅을 선택했습니다. '+settings.error
    else if(action==='extract')bootNotice.value='직접 부팅 프로필을 만들고 적용했습니다. 다음 시작부터 사용합니다.'
    else bootNotice.value='부팅 방식을 저장했습니다. 다음 시작에 적용됩니다.'
  } catch(e) {
    bootError.value=e.message
  } finally {
    busy.value=false
  }
}
async function settingsSaved(){
  notice.value='설정을 저장했습니다. 다음 시작에 적용됩니다.'
  await Promise.all([load(),loadBootSettings()])
}
async function makeSnapshot(type) {
  busy.value = true
  actionError.value = ''
  try {
    snapshot.value = await remu('vms/' + encodeURIComponent(id) + '/snapshots', { method:'POST', body:{type} })
    editor.value = ''
    snapshotId.value = snapshot.value.id
    notice.value = '스냅샷 작업이 시작되었습니다.'
    await loadSnapshots(true)
  } catch (e) { actionError.value = e.message }
  finally { busy.value = false }
}
async function checkSnapshot(){if(!snapshotId.value)return;try{snapshot.value=await remu('vms/'+encodeURIComponent(id)+'/snapshots/'+encodeURIComponent(snapshotId.value));error.value=''}catch(e){error.value=e.message}}
async function loadSnapshots(fresh=false){try{snapshots.value=(await remu('snapshots',{inventory:!fresh})).filter(item=>item.vm_id===(vm.value?.id||id));error.value=''}catch(e){error.value=e.message}}
const restoreController = new AbortController()
let restoring = false
function leaveDuringRestore() {
  return !restoring || window.confirm('복원 절차를 중단하고 이동할까요? 이미 중지를 요청한 VM은 중지 상태로 남을 수 있습니다.')
}
onBeforeRouteLeave(leaveDuringRestore)
onBeforeRouteUpdate((to, from) => to.path === from.path || leaveDuringRestore())
onBeforeUnmount(() => restoreController.abort())
async function restoreSnapshot(item){
  if (busy.value || restoreTarget.value) return
  restoring = true
  busy.value=true;error.value='';notice.value='';restoreError.value=''
  try{
    const accepted = await runRestore({
      vm: vm.value, item, request: remu, confirm: message => window.confirm(message),
      progress: message => { notice.value = message }, signal: restoreController.signal,
    })
    if (!accepted) { notice.value=''; return }
    restoreTarget.value=item.id
    notice.value='스냅샷 복원이 시작되었습니다. VM 상태가 실행 중으로 바뀔 때까지 기다려 주세요.'
    await load()
  }catch(e){notice.value='';restoreError.value=e.message}finally{busy.value=false;restoring=false}
}
async function removeSnapshot(item){if(!confirm(item.id+' 스냅샷을 삭제할까요?'))return;busy.value=true;actionError.value='';try{await remu('snapshots/'+encodeURIComponent(item.id),{method:'DELETE'});if(snapshotId.value===item.id){snapshotId.value='';snapshot.value=null}notice.value='스냅샷을 삭제했습니다.';await loadSnapshots(true)}catch(e){actionError.value=e.message}finally{busy.value=false}}
async function loadIso(){try{isoImages.value=await remu('storage/iso',{inventory:true})}catch(e){error.value=e.message}}
async function changeIso(mount){busy.value=true;actionError.value='';notice.value='';try{
  vm.value=await remu(`vms/${encodeURIComponent(id)}/cdrom`,mount?{method:'PUT',body:{name:isoName.value}}:{method:'DELETE'})
  editor.value = ''
  notice.value=['stopped','failed'].includes(vm.value.state)?'ISO 설정을 저장했습니다. 다음 시작에 적용됩니다.':mount?'ISO를 연결했습니다.':'ISO를 분리했습니다.'
  await load()
}catch(e){actionError.value=e.message}finally{busy.value=false}}
function snapshotDate(value){return value?new Date(value).toLocaleString('ko-KR'):'기록 없음'}
onMounted(()=>{
  document.addEventListener('pointerlockchange',graphicLockChanged)
  document.addEventListener('fullscreenchange',fullscreenChanged)
  document.addEventListener('visibilitychange',screenVisibility)
  load().then(async()=>{
    await nextTick()
    connectScreen()
    if(consoleOpen.value&&!terminal){mountConsole();reloadConsole()}
    if(tab.value==="snapshots")loadSnapshots()
    loadBootSettings()
    if (!error.value) await assistantEditor(openAssistantArchive)
  })
  loadIso()
  timer=setInterval(()=>{load();if(snapshotId.value&&snapshot.value?.state==='saving')checkSnapshot();if(tab.value==='snapshots'&&++snapshotTicks%5===0)loadSnapshots()},2000)
})
onBeforeUnmount(()=>{exitScreenFullscreen()})
onUnmounted(()=>{clearInterval(timer);stopScreen();releaseGraphicKeys();if(document.pointerLockElement===screenHost.value)document.exitPointerLock();document.removeEventListener('pointerlockchange',graphicLockChanged);document.removeEventListener('fullscreenchange',fullscreenChanged);document.removeEventListener('visibilitychange',screenVisibility);unmountConsole()})
</script>
<template>
  <div class="page-head"><div><div class="eyebrow">{{vm?.vm_type==='container'?'CONTAINER VM':'VIRTUAL MACHINE'}}</div><h1>{{vm?.display_name||vm?.name||id}}</h1><p class="mono">{{id}}</p></div><div class="actions"><ResourceShare v-if="vm" kind="vm" :item="vm" @changed="load" /><RouterLink v-if="vm&&canCreate()&&canResource(vm,'use_resource')" class="button" :to="{path:'/vms/new',query:{reuse:id}}">설정 재사용</RouterLink><RouterLink class="button" :to="back">{{back.startsWith('/vms')?'← VM 목록':'← 이전 화면'}}</RouterLink></div></div>
  <p v-if="error || (actionError && !editor)" class="error-banner" role="alert">{{actionError||error}}</p><p v-if="restoreError" class="error-banner" role="alert">{{restoreError}}</p><p v-if="notice" class="success-banner">{{notice}}</p><div v-if="loading" class="empty">불러오는 중…</div>
  <template v-else-if="vm"><div class="vm-summary"><span :class="['badge',vm.state==='running'?'good':vm.state==='failed'?'bad':'neutral']">{{vmStateLabel(vm)}}</span><RouterLink v-if="vm.node" class="resource-link" :to="'/nodes/'+encodeURIComponent(vm.node)">{{vm.node}}</RouterLink><span v-else>노드 미확인</span><span>{{vm.cpus??'—'}} vCPU</span><span>{{vm.memory_mib??'—'}} MiB RAM</span><span v-if="vm.gpu_devices?.length">GPU {{vm.gpu_devices.join(', ')}}</span><span v-if="vm.dxg_proxy">GPU 프록시<span v-if="vm.dxg_vram_max_mib || vm.dxg_vram_fixed_mib"> · 최대 {{vm.dxg_vram_max_mib || vm.dxg_vram_fixed_mib}} MiB</span><span v-if="vm.dxg_vram_fixed_mib"> · 예약 {{vm.dxg_vram_fixed_mib}} MiB</span></span><span v-if="vm.graphics">{{vm.vram_mib??16}} MiB VRAM · 최대 {{vm.max_width??1920}}×{{vm.max_height??1200}}</span><span v-if="vm.unreachable" class="badge bad">노드 연결 끊김</span></div>
    <div class="actions vm-actions">
      <button v-for="name in ['start','resume','pause','reboot','stop'].filter(name=>canVMAction(vm,name))" :key="name" :class="name==='stop'?'danger':name==='start'||name==='resume'?'primary':'button'" :disabled="busy||!!pendingAction" @click="action(name)">{{vmActionLabels[name]}}</button>
      <span v-if="pendingAction" class="badge warn">요청 처리 중</span>
      <button v-if="vm.vm_type!=='container'&&canResource(vm,'delete')" class="button" :disabled="busy||vm.unreachable||!!pendingAction||vm.state!=='stopped'" @click="archiveDialog.open(vm)">아카이브</button>
      <button v-if="canResource(vm,'delete')" class="danger" :disabled="busy||vm.unreachable||!!pendingAction||!['stopped','failed'].includes(vm.state)" @click="deleteDialog.open(vm)">VM 삭제</button>
    </div>
    <div class="tabs" aria-label="VM 관리"><button v-for="[key,label] in detailTabs" :key="key" :class="{active:key==='console'?consoleTab:tab===key}" :aria-pressed="key==='console'?consoleTab:tab===key" :disabled="busy" @click="selectTab(key)">{{label}}</button></div>
    <p v-if="tab==='overview' && vm.image_version" class="mono" style="overflow-wrap:anywhere">{{vm.image_version.resolved_image.reference}}</p>
    <div v-if="consoleTab" class="actions console-tabs">
      <button v-if="vm.graphics" class="button" :aria-pressed="tab==='screen'" @click="tab='screen'">화면·입력</button>
      <button class="button" :aria-pressed="tab==='console'" @click="tab='console'">시리얼 콘솔</button>
      <button v-if="vm.serial_log" class="button" :aria-pressed="tab==='serialLog'" @click="tab='serialLog'">시리얼 로그</button>
    </div>
    <div v-if="tab==='overview'" class="grid-two"><section class="panel padded"><div class="eyebrow">COMPUTE</div><h2>자원 상태</h2><div class="kv"><div v-for="[key,value] in [['상태',vm.state],['vCPU',vm.cpus],['CPU 사용률',vm.state==='running'&&!vm.unreachable?percent(vm.cpu_percent):'—'],['할당 메모리',vm.memory_mib==null?'—':vm.memory_mib+' MiB'],['게스트 메모리 사용 / 전체',vm.state==='running'&&!vm.unreachable?guestMemory(vm):'—'],['게스트 메모리 사용률',vm.state==='running'&&!vm.unreachable?percent(vm.memory_percent):'—'],['호스트 상주 RAM',vm.state==='running'&&!vm.unreachable?bytes(vm.host_memory_resident_bytes):'—'],['RAW 디스크 할당 / 용량',vm.unreachable?'—':rawDisk(vm)],['디스크 가상 용량',bytes(vm.disk_bytes)] ]" :key="key" class="kv-row"><span>{{key}}</span><strong>{{value}}</strong></div></div><p class="muted">CPU는 할당된 vCPU 전체 대비 사용률입니다. 게스트 메모리는 계측을 켜고 VirtIO 드라이버나 Guest Agent가 통계를 보낼 때 표시됩니다. 호스트 상주 RAM에는 파일 캐시가 포함됩니다. RAW 디스크 할당량은 호스트 파일 블록 사용량이며 게스트 파일시스템 사용량과 다릅니다. RBD 할당량은 표시하지 않습니다.</p></section><section class="panel padded"><div class="eyebrow">NETWORK</div><h2>네트워크</h2><div class="kv"><div v-for="l in (vm.lans?.length?vm.lans:vm.lan?[vm.lan]:[])" :key="l.name" class="kv-row"><span>{{l.name||l.lan||'LAN'}}</span><strong>{{l.address||'—'}}</strong></div><div class="kv-row"><span>RX</span><strong>{{vm.network_stats?.rx_bytes??0}} bytes</strong></div><div class="kv-row"><span>TX</span><strong>{{vm.network_stats?.tx_bytes??0}} bytes</strong></div></div><p v-if="vm.error" class="error-banner">{{vm.error}}</p></section></div>
    <VMProcesses v-else-if="tab==='processes'" :vm="vm" :busy="busy" @busy="busy=$event" @refresh="load" />
    <VMSystemLog v-else-if="tab==='systemLogs'" :vm="vm" />
    <VMFileTransfer v-else-if="tab==='files'" :vm="vm" />
    <div v-else-if="tab==='network'">
      <VMNetwork :vm="vm"/>
      <VMSettings v-if="canManage" section="network" :id="id" :node="vm.node" :stopped="stopped" :unreachable="vm.unreachable" :busy="busy" @busy="busy=$event" @saved="settingsSaved"/>
    </div>
    <OperationCenter v-else-if="tab==='history'" :vm-id="id" compact />
    <div v-else-if="tab==='settings'" class="grid-two">
      <VMAutostart v-if="canResource(vm,'manage')" :id="id" :stopped="stopped" :unreachable="vm.unreachable" :busy="busy" @busy="busy=$event" />
      <VMContainerEnv v-if="canResource(vm,'use_resource')" :id="id" :stopped="stopped" :unreachable="vm.unreachable" :busy="busy" @busy="busy=$event" />
      <section class="panel padded"><h2>권한 및 소유권</h2><ResourceShare kind="vm" :item="vm" @changed="load"/><p v-if="!groupAccess.enabled" class="muted">{{auth.user.role}}</p></section>
    </div>
    <div v-else-if="tab==='hardware'" class="grid-two">
      <VMSettings section="hardware" :id="id" :node="vm.node" :stopped="stopped" :unreachable="vm.unreachable" :busy="busy" @busy="busy=$event" @saved="settingsSaved" />
      <div v-if="canResource(vm,'manage')" class="wide"><VMHotplug :vm="vm" /></div>
      <section class="panel padded"><h2>연결된 스토리지</h2><div class="actions"><RouterLink class="button" :to="{path:'/storage',query:{kind:'raw',node:vm.node,vm:id}}">RAW 디스크</RouterLink><RouterLink class="button" :to="{path:'/storage',query:{kind:'rbd',vm:id}}">RBD</RouterLink><RouterLink class="button" :to="{path:'/storage',query:{kind:'cephfs',vm:id}}">CephFS</RouterLink></div></section>
      <section class="panel padded">
        <div class="eyebrow">OPTICAL DRIVE</div><h2>CD-ROM 미디어</h2>
        <p class="mono">{{vm.cdrom || '비어 있음'}}</p>
        <button v-if="canResource(vm,'use_resource')" class="button" :disabled="busy || !canMount" @click="openEditor('iso')">ISO 설정</button>
        <p class="muted">중지된 VM에서 변경하면 다음 시작에 적용됩니다.</p>
      </section>
      <section v-if="stopped" class="panel padded">
        <h2>부팅 방식</h2>
        <template v-if="bootSettings">
          <p v-if="bootSettings.firmware">
            다음 시작 · <strong>{{bootSettings.direct?'직접 부팅':`펌웨어 부팅 (${bootSettings.firmware.toUpperCase()})`}}</strong>
          </p>
          <button v-if="bootSettings.editable && canResource(vm,'use_resource')" class="button"
            :disabled="busy || vm.unreachable" @click="openEditor('boot')">부팅 방식 변경</button>
          <p v-if="bootSettings.editable && canResource(vm,'use_resource')" class="muted">GRUB 설정이나 EFI 파티션의 UKI에서 프로필을 만들어 다음 시작에 적용합니다.</p>
          <p v-if="!bootSettings.editable" class="muted">부팅 정보 추출은 RAW 디스크로 부팅하는 일반 VM에서 사용할 수 있습니다.</p>
        </template>
        <p v-else-if="!bootError" class="muted">부팅 설정을 불러오는 중…</p>
        <p v-if="bootNotice" class="success-banner" role="status">{{bootNotice}}</p>
        <p v-if="bootError && !editor" class="error-banner" role="alert">{{bootError}}</p>
      </section>
    </div>
    <section v-else-if="tab==='screen'" class="panel padded"><div class="panel-head"><div><div class="eyebrow">GRAPHICAL CONSOLE</div><h2>VM 화면</h2></div><div class="actions"><VMUsage :vm="vm" /><button class="button" @click="refreshScreen">화면 새로고침</button><button class="button" @click="toggleScreenFullscreen">{{screenFullscreen?'전체 화면 종료':'전체 화면'}}</button><button v-if="canResource(vm,'use_resource')" class="button" :disabled="vm.state!=='running'" @click="ctrlAltDel">Ctrl+Alt+Del</button></div></div><div ref="screenHost" class="vm-screen" :class="{'vm-screen-locked':canResource(vm,'use_resource')&&vm.state==='running'}" tabindex="0" @click="graphicClick" @keydown.stop="graphicKey($event,true)" @keyup.stop="graphicKey($event,false)" @blur="releaseGraphicKeys" @mousemove="graphicMove" @wheel="graphicWheel" @mousedown="graphicButton" @mouseup="graphicButton" @contextmenu.prevent><VMUsage v-if="screenFullscreen" class="vm-screen-usage" :vm="vm" /><button v-if="screenFullscreen" type="button" class="button vm-screen-exit" @click.stop="exitScreenFullscreen" @mousedown.stop @mouseup.stop @keydown.stop @keyup.stop>전체 화면 종료</button><canvas ref="screenCanvas" v-show="screenReady" aria-label="VM 그래픽 화면"></canvas><div v-if="!screenReady" class="vm-screen-placeholder">{{screenWaiting?'VM 화면이 준비되는 중…':'화면을 읽을 수 없습니다.'}}</div></div><p class="muted">변경된 화면 영역과 키보드·마우스 입력을 WebSocket으로 전송합니다. 화면을 클릭하면 입력이 VM에 연결되고 Esc로 마우스를 놓을 수 있습니다.</p></section>
    <section v-else-if="consoleOpen" ref="consolePanel" class="panel padded serial-console-panel">
      <div class="panel-head">
        <div><div class="eyebrow">{{serialLogOpen?'ttyS1':'ttyS0'}}</div><h2>{{serialLogOpen?'시리얼 로그':'시리얼 콘솔'}}</h2></div>
        <div class="actions">
          <VMUsage v-if="!serialLogOpen" :vm="vm" />
          <button class="button" type="button" @click="reloadConsole">로그 다시 읽기</button>
          <button class="button" type="button" @click="toggleConsoleFullscreen">{{consoleFullscreen?'전체 화면 종료':'전체 화면'}}</button>
        </div>
      </div>
      <p v-if="consoleStatus!=='connected'" class="muted" role="status">{{consoleStatus==='stopped'?'VM이 중지됐습니다.':consoleStatus==='disconnected'?'시리얼 연결이 끊겼습니다.':'시리얼 연결 중…'}}</p>
      <p v-if="consoleError" class="error-banner" role="alert">{{consoleError}}</p>
      <div class="serial-console"><div ref="consoleHost" class="xterm-host"></div></div>
      <p v-if="serialLogOpen" class="muted">읽기 전용 로그입니다.</p>
      <p v-else-if="canResource(vm,'use_resource')" class="muted">터미널을 클릭하면 방향키·Enter 등 키 입력을 VM으로 보낼 수 있습니다.</p>
    </section>
    <section v-else-if="tab==='snapshots'" class="panel padded">
      <div class="panel-head"><div><div class="eyebrow">SNAPSHOTS</div><h2>스냅샷</h2></div><div class="actions"><RouterLink class="button" :to="{path:'/snapshots',query:{vm:vm.id}}">전체 관리</RouterLink><RouterLink v-if="groupAccess.enabled||auth.user.role!=='viewer'" class="button" :to="{path:'/archives',query:{vm:id}}">아카이브 이력</RouterLink><button v-if="canResource(vm,'manage')" class="button" :disabled="busy||!vm.can_snapshot" @click="openEditor('snapshot')">스냅샷 생성</button></div></div>
      <p class="muted">증분 스냅샷은 부모 스냅샷이 필요합니다. 부모 또는 사용 중인 스냅샷은 삭제할 수 없습니다.</p>
      <div class="console-input"><input v-model="snapshotId" placeholder="snap-... 작업 ID"><button class="button" @click="checkSnapshot">상태 조회</button></div>
      <details v-if="snapshot" class="panel-details"><summary>스냅샷 작업 상세 상태 · {{snapshot.state}}</summary><pre class="json-view">{{JSON.stringify(snapshot,null,2)}}</pre></details>
      <div v-if="!snapshots.length" class="empty">이 VM의 스냅샷이 없습니다.</div>
      <div v-else class="table-scroll"><table><thead><tr><th>ID</th><th>종류</th><th>상태</th><th>부모</th><th>생성 시각</th><th>저장량</th><th>작업</th></tr></thead><tbody><tr v-for="item in snapshots" :key="item.id"><td class="mono">{{item.id}}<small v-if="item.system_managed">서비스 그룹 자동 스냅샷</small></td><td>{{item.type==='incremental'?'증분':'전체'}}</td><td><span :class="['badge',item.state==='complete'?'good':item.state==='failed'?'bad':'warn']">{{item.state}}</span></td><td class="mono">{{item.parent||'—'}}</td><td>{{snapshotDate(item.created_at_unix_ms)}}</td><td>{{((item.stored_bytes||0)/1073741824).toFixed(2)}} GiB</td><td><div class="actions"><button v-if="!item.system_managed&&canResource(vm,'manage')&&canResource(vm,'control')&&item.state==='complete'" class="button small" :disabled="busy||vm.unreachable||(!stopped&&(!['running','paused'].includes(vm.state)||!canResource(vm,'stop')))" @click="restoreSnapshot(item)">이 VM으로 복원</button><RouterLink v-if="!item.system_managed&&canResource(vm,'use_resource')&&item.state==='complete'" class="button small" :to="{path:'/vms/new',query:{snapshot:item.id,node:item.node}}">{{ item.cuda_memory_clone_available ? "CUDA 상태로 VM 복제" : "템플릿으로 VM 생성" }}</RouterLink><button v-if="!item.system_managed&&canResource(vm,'delete')&&item.state!=='saving'" class="danger small" :disabled="busy" @click="removeSnapshot(item)">삭제</button></div></td></tr></tbody></table></div>
    </section>
  </template>
  <EditorDialog v-if="editor === 'snapshot'" title="스냅샷 생성" submit-label="생성" :busy="busy"
    :error="actionError" :submit-disabled="!vm?.can_snapshot || (snapshotType === 'incremental' && !vm.snapshot_base)"
    @close="closeEditor" @submit="makeSnapshot(snapshotType)">
    <label>스냅샷 종류<select v-model="snapshotType">
      <option value="full">전체</option>
      <option value="incremental" :disabled="!vm?.snapshot_base">증분</option>
    </select></label>
    <p v-if="!vm?.snapshot_base" class="muted">증분 스냅샷은 부모 스냅샷이 필요합니다.</p>
  </EditorDialog>
  <EditorDialog v-if="editor === 'iso'" title="CD-ROM 미디어 설정" submit-label="연결" :busy="busy"
    :error="actionError" :submit-disabled="!canMount || !isoName" @close="closeEditor" @submit="changeIso(true)">
    <p class="muted">현재 미디어 {{ vm?.cdrom || '비어 있음' }}</p>
    <label>ISO 선택<select v-model="isoName">
      <option value="">ISO 선택</option>
      <option v-for="image in isoImages" :key="image.name" :value="image.name">{{image.name}} · {{(image.size_bytes/1048576).toFixed(1)}} MiB</option>
    </select></label>
    <template #actions>
      <button type="button" class="button" :disabled="busy || !canMount || !vm?.cdrom" @click="changeIso(false)">분리</button>
    </template>
  </EditorDialog>
  <EditorDialog v-if="editor === 'boot' && bootSettings" title="부팅 방식 변경" :busy="busy" :error="bootError"
    :submit-disabled="!stopped || vm?.unreachable" submit-label="적용" @close="closeEditor" @submit="updateBoot(bootAction)">
    <label>다음 시작<select v-model="bootAction">
      <option value="extract">{{bootSettings.profile_available ? '프로필 다시 만들고 적용' : '직접 부팅 준비'}}</option>
      <option value="direct" :disabled="!bootSettings.profile_available || bootSettings.direct">직접 부팅 선택</option>
      <option value="firmware" :disabled="!bootSettings.direct">{{bootSettings.firmware?.toUpperCase()}} 부팅 선택</option>
    </select></label>
    <p class="muted">GRUB 설정이나 EFI 파티션의 UKI에서 프로필을 만들어 다음 시작에 적용합니다.</p>
  </EditorDialog>
  <VMArchiveDialog ref="archiveDialog" />
  <VMDeleteDialog ref="deleteDialog" @deleted="router.push(back)" />
</template>
