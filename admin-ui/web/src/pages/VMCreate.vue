<script setup>
import { computed,onMounted,ref,watch } from 'vue'
import { useRouter } from 'vue-router'
import { useRoute } from 'vue-router'
import { remu } from '../api'
const router=useRouter(),route=useRoute(),nodes=ref([]),networks=ref([]),rbdImages=ref([]),shares=ref([]),isoImages=ref([]),error=ref(''),busy=ref(false),advanced=ref(false),raw=ref('')
let requestKey=crypto.randomUUID().replaceAll('-',''),submittedPayload=''
const source=ref('disk'),targetNode=ref(''),sourceNode=ref(''),name=ref(''),disk=ref(''),newDiskPath=ref(''),template=ref(''),lan=ref('default'),cpus=ref(1),memory=ref(2048),firmware=ref('uefi'),cdrom=ref(''),seed=ref(''),kernel=ref(''),initrd=ref(''),append=ref(''),serialIsoBoot=ref(false),shared=ref(false),shareExport=ref('remu-share'),dataDisks=ref(''),noNetwork=ref(false),fastBoot=ref(false),freePages=ref(false),memoryStats=ref(false),debugFirmware=ref(false),diskController=ref('virtio-blk'),nic=ref('virtio-net'),order=ref('disk'),createDisk=ref(0)
const diskSuffix=crypto.randomUUID().slice(0,8)
const creatingDisk=computed(()=>Number(createDisk.value)>0)
const suggestedDiskPath=computed(()=>{
  const label=name.value.trim().replace(/[^A-Za-z0-9_-]/g,'-').replace(/^-+|-+$/g,'').slice(0,32)||'vm'
  return `/var/lib/remu/volumes/${label}-${diskSuffix}.raw`
})
const bootDisk=computed(()=>creatingDisk.value?(newDiskPath.value.trim()||suggestedDiskPath.value):disk.value.trim())
const selectedIso=computed(()=>isoImages.value.find(image=>image.path===cdrom.value))
const serialBootPaths=computed(()=>{
  if(!selectedIso.value)return null
  const base=selectedIso.value.path.slice(0,selectedIso.value.path.lastIndexOf('/'))
  const directory=`${base}/.boot/${selectedIso.value.name}`
  return {kernel:`${directory}/vmlinuz`,initrd:`${directory}/initrd`}
})
watch(selectedIso,image=>{if(!image)serialIsoBoot.value=false})
onMounted(async()=>{try{
  [nodes.value,networks.value]=await Promise.all([remu('nodes'),remu('networks')])
  const storage=await Promise.allSettled([remu('storage/rbd'),remu('storage/cephfs'),remu('storage/iso')])
  if(storage[0].status==='fulfilled')rbdImages.value=storage[0].value
  if(storage[1].status==='fulfilled')shares.value=storage[1].value
  if(storage[2].status==='fulfilled')isoImages.value=storage[2].value
  if(route.query.snapshot){source.value='snapshot';template.value=String(route.query.snapshot);sourceNode.value=String(route.query.node||'')}
  if(route.query.rawPath){disk.value=String(route.query.rawPath);targetNode.value=String(route.query.rawNode||'')}
  if(route.query.isoPath){cdrom.value=String(route.query.isoPath);order.value='cdrom'}
  if(route.query.bootRbd)disk.value=String(route.query.bootRbd)
  if(route.query.dataRbd)dataDisks.value=String(route.query.dataRbd)
  if(route.query.share){shared.value=true;shareExport.value=String(route.query.share)}
  else if(route.query.storage==='cephfs')shared.value=true
}catch(e){error.value=e.message}})
const payload=computed(()=>{
  const request={name:name.value,network:noNetwork.value?'':'lan',lan:noNetwork.value?'':lan.value}
  if(sourceNode.value&&(source.value==='snapshot'||!creatingDisk.value))request.source_node=sourceNode.value
  if(source.value==='snapshot'){request.snapshot_template_id=template.value;return request}
  const serial=serialIsoBoot.value&&serialBootPaths.value
  const args=append.value.trim()
  const serialArgs=args.replace(/(?:^|\s)console=ttyS0(?:,\S+)?(?=\s|$)/g,' ').trim()
  request.boot={disk:bootDisk.value,data_disks:dataDisks.value.split('\n').map(s=>s.trim()).filter(Boolean),shared_folder:shared.value?shareExport.value:'',disk_controller:diskController.value,create_disk_gib:Number(createDisk.value),cdrom:cdrom.value,seed:seed.value,order:serial?'disk':order.value,firmware:serial?'bios':firmware.value,bios:'',kernel:serial?serial.kernel:kernel.value,initrd:serial?serial.initrd:initrd.value,append:serial?(serialArgs.endsWith('---')?serialArgs:`${serialArgs} ---`.trim()):args,fast_boot:serial?false:fastBoot.value,memory_mib:Number(memory.value),cpus:Number(cpus.value),nic:nic.value,no_network:noNetwork.value,free_page_reporting:freePages.value,memory_stats:memoryStats.value,debug_firmware:debugFirmware.value}
  return request
})
watch(advanced,on=>{if(on)raw.value=JSON.stringify(payload.value,null,2)})
async function submit(){busy.value=true;error.value='';try{
  const body=advanced.value?JSON.parse(raw.value):payload.value
  if(!body.name?.trim())throw new Error('VM 이름을 입력하세요.')
  if(body.snapshot_template_id&&!body.source_node)throw new Error('스냅샷 템플릿에는 원본 노드가 필요합니다.')
  if(serialIsoBoot.value&&body.boot){
    if(!selectedIso.value||body.boot?.cdrom!==selectedIso.value.path)throw new Error('시리얼 부팅에는 관리형 Ubuntu ISO를 선택하세요.')
    const prepared=await remu(`storage/iso/${encodeURIComponent(selectedIso.value.name)}/boot`,{method:'POST',body:{}})
    if(!advanced.value){body.boot.kernel=prepared.kernel;body.boot.initrd=prepared.initrd}
  }
  if((body.boot?.initrd||body.boot?.append)&&!body.boot?.kernel)throw new Error('ISO 부팅에 커널 인수를 전달하려면 “ISO 시리얼 부팅”을 선택하세요. 일반 ISO 부팅의 인수는 ISO 안의 GRUB에서 정합니다.')
  if(body.boot?.create_disk_gib){
    if(!Number.isInteger(body.boot.create_disk_gib)||body.boot.create_disk_gib<1||body.boot.create_disk_gib>128)throw new Error('새 RAW 디스크 용량은 1–128 GiB로 입력하세요.')
    if(!body.boot.disk?.startsWith('/'))throw new Error('새 RAW 디스크 경로는 절대 경로로 입력하세요.')
    if(body.boot.data_disks?.length)throw new Error('RAW 부트 디스크에는 RBD 데이터 디스크를 연결할 수 없습니다.')
    if(body.boot.fast_boot)throw new Error('새 RAW 디스크는 빠른 부팅을 사용할 수 없습니다.')
  }
  const fingerprint=JSON.stringify(body)+'|'+targetNode.value
  if(submittedPayload&&submittedPayload!==fingerprint)requestKey=crypto.randomUUID().replaceAll('-','')
  submittedPayload=fingerprint
  const headers={'Idempotency-Key':requestKey}
  if(targetNode.value)headers['X-Remu-Target-Node']=targetNode.value
  const result=await remu('vms',{method:'POST',body,headers});router.push('/vms/'+result.id)
}catch(e){error.value=e.message}finally{busy.value=false}}
</script>
<template>
  <div class="page-head"><div><div class="eyebrow">NEW WORKLOAD</div><h1>VM 생성</h1><p>부팅 원본과 자원을 정하고 클러스터에 배치합니다.</p></div><RouterLink class="button" to="/vms">← 목록</RouterLink></div>
  <p v-if="error" class="error-banner">{{error}}</p>
  <form class="form-layout" @submit.prevent="submit">
    <div class="form-main">
      <section class="panel padded"><div class="eyebrow">01 / SOURCE</div><h2>부팅 원본</h2><div class="field-grid"><label>VM 이름<input v-model="name" required placeholder="web-01"></label><label>원본 종류<select v-model="source"><option value="disk">디스크 / 미디어</option><option value="snapshot">스냅샷 디스크 템플릿</option></select></label></div>
        <div v-if="source==='disk'" class="field-grid">
          <label v-if="!creatingDisk">부트 디스크 경로 또는 RBD URI<input v-model="disk" placeholder="/srv/remu/alpine.img 또는 rbd:pool/image"></label>
          <label v-if="!creatingDisk">관리형 RBD 부트 이미지<select v-model="disk"><option value="">직접 입력 / 선택 안 함</option><option v-for="image in rbdImages" :key="image.uri" :value="image.uri">{{image.name}} · {{(image.size_bytes/1073741824).toFixed(1)}} GiB</option></select></label>
          <label>새 RAW 디스크 용량 (GiB)<input v-model.number="createDisk" type="number" min="0" max="128"></label>
          <label v-if="creatingDisk" class="wide">새 RAW 디스크 경로<input v-model.trim="newDiskPath" :placeholder="suggestedDiskPath"><small>비워두면 {{suggestedDiskPath}}에 생성합니다.</small></label>
          <label>CD-ROM ISO 경로<input v-model="cdrom" placeholder="/var/lib/remu/iso/installer.iso"></label><label>공유 ISO<select v-model="cdrom"><option value="">없음 / 직접 입력</option><option v-for="image in isoImages" :key="image.name" :value="image.path">{{image.name}} · {{(image.size_bytes/1048576).toFixed(1)}} MiB</option></select></label>
          <label v-if="selectedIso" class="wide"><input v-model="serialIsoBoot" type="checkbox"> Ubuntu Server ISO를 시리얼 콘솔로 부팅</label>
          <p v-if="serialIsoBoot" class="muted wide">ISO의 커널과 initrd를 공유 저장소에 준비해 BIOS 호환 방식으로 직접 부팅합니다. remu가 console=ttyS0,115200n8을 자동으로 추가합니다. 설치 후 디스크로 재부팅할 VM도 BIOS로 생성하세요.</p>
          <label>Seed 이미지<input v-model="seed" placeholder="/srv/remu/seed.iso"></label><label class="wide">RBD 데이터 디스크 URI (줄마다 하나, 최대 7개)<textarea v-model="dataDisks" rows="2" placeholder="rbd:remu-vm/data-1"></textarea></label><p class="muted wide">UEFI 설치가 필요하면 일반 ISO 부팅과 CD-ROM 순서를 선택하세요. 시리얼 콘솔의 GRUB 메뉴에서 e를 누르고 linux 줄에 console=ttyS0,115200n8을 추가한 뒤 Ctrl+X로 부팅합니다.</p></div>
        <div v-else class="field-grid"><label>스냅샷 ID<input v-model="template" placeholder="snap-..."></label><label>원본 노드<select v-model="sourceNode" required><option value="">선택</option><option v-for="n in nodes" :key="n.name">{{n.name}}</option></select></label></div>
      </section>
      <section v-if="source==='disk'" class="panel padded"><div class="eyebrow">02 / COMPUTE</div><h2>컴퓨팅과 부팅</h2><div class="field-grid"><label>vCPU<input v-model.number="cpus" type="number" min="1" max="16"></label><label>메모리 (MiB)<input v-model.number="memory" type="number" min="256" max="65536"></label><label v-if="!serialIsoBoot">펌웨어<select v-model="firmware"><option value="uefi">UEFI</option><option value="bios">BIOS</option></select></label><label v-else>설치 방식<input value="BIOS 호환 (커널 직접 부팅)" disabled></label><label>디스크 컨트롤러<select v-model="diskController"><option value="virtio-blk">VirtIO 블록</option><option value="ide">IDE</option></select></label><label v-if="!serialIsoBoot">부팅 순서<select v-model="order"><option value="disk">디스크</option><option value="cdrom">CD-ROM</option></select></label><label v-else>부팅 방식<input value="ISO 커널 직접 부팅 (시리얼)" disabled></label><label>NIC<select v-model="nic"><option value="virtio-net">VirtIO 네트워크</option><option value="rtl8139">RTL8139</option></select></label><label v-if="!serialIsoBoot">직접 부팅 커널<input v-model="kernel" placeholder="선택 사항"></label><label v-if="!serialIsoBoot">initrd<input v-model="initrd" placeholder="선택 사항"></label><label class="wide">커널 인수<input v-model="append" :placeholder="serialIsoBoot?'선택 사항 (시리얼 옵션은 자동 적용)':'커널 직접 부팅에서만 사용'"></label></div><div class="checks"><label v-if="!serialIsoBoot"><input v-model="fastBoot" type="checkbox"> 빠른 부팅</label><label><input v-model="freePages" type="checkbox"> 빈 페이지 회수</label><label><input v-model="memoryStats" type="checkbox"> 메모리 통계</label><label><input v-model="debugFirmware" type="checkbox"> 펌웨어 디버그</label><label><input v-model="shared" type="checkbox"> CephFS 공유 폴더</label></div><label v-if="shared" class="storage-share-label">CephFS 공유 폴더<select v-model="shareExport"><option value="remu-share">기존 공용 루트 (remu-share)</option><option v-for="item in shares" :key="item.export" :value="item.export">{{item.name}}</option></select></label></section>
      <section class="panel padded"><div class="eyebrow">03 / NETWORK & PLACEMENT</div><h2>네트워크와 배치</h2><div class="field-grid"><label>LAN<select v-model="lan" :disabled="noNetwork"><option v-for="n in networks" :key="n.name" :value="n.name">{{n.name}} ({{n.cidr}})</option></select></label><label>배치 노드<select v-model="targetNode"><option value="">자동 배치</option><option v-for="n in nodes" :key="n.name" :value="n.name">{{n.name}}</option></select></label><label v-if="source==='disk'&&!creatingDisk">부팅 파일 원본 노드<select v-model="sourceNode"><option value="">배치 노드의 파일 사용</option><option v-for="n in nodes" :key="n.name" :value="n.name">{{n.name}}</option></select></label></div><div class="checks"><label><input v-model="noNetwork" type="checkbox"> 네트워크 없음</label></div><p class="muted">외부 포트는 VM 생성 후 포트 포워딩 메뉴에서 설정합니다.</p></section>
      <section class="panel padded"><div class="panel-head"><div><div class="eyebrow">04 / REVIEW</div><h2>요청 확인</h2></div><label class="inline-check"><input v-model="advanced" type="checkbox"> JSON 직접 편집</label></div><p class="muted">생성 요청은 멱등 키와 함께 전송됩니다. 파일 복사가 오래 걸릴 수 있습니다.</p><textarea v-if="advanced" v-model="raw" class="code-input" rows="18" spellcheck="false"></textarea><pre v-else class="json-view">{{JSON.stringify(payload,null,2)}}</pre></section>
    </div><aside class="form-side"><div class="panel padded sticky"><div class="eyebrow">READY TO CREATE</div><h2>{{name||'새 가상 머신'}}</h2><p class="muted">{{targetNode||'자동 배치'}} · {{source==='snapshot'?'스냅샷 템플릿':bootDisk||'부트 원본 입력 필요'}}</p><button class="primary full" :disabled="busy">{{busy?'생성 중…':'VM 생성'}}</button></div></aside>
  </form>
</template>
