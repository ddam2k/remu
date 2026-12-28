<script setup>
import { computed, ref } from 'vue'
import { auth, groupAccess, request, canResource } from '../api'
const props=defineProps({kind:String,item:Object,node:String})
const emit=defineEmits(['changed'])
const dialog=ref(null),visibility=ref('private'),publicUse=ref(false),description=ref(''),error=ref(''),busy=ref(false),shares=ref([]),targets=ref([]),group=ref(''),permission=ref('view')
const adoptGroup=ref(''),adoptOwner=ref(''),adoptMembers=ref([]),users=ref([]),adoptQuota=ref(1)
const targetSearch=ref('')
const useDescriptions={vm:'전원 제어 및 콘솔 사용, 연결된 스냅샷 템플릿 사용',raw:'VM 디스크 연결 및 복제·오버레이 생성',rbd:'VM 부트·데이터 디스크 연결',cephfs:'승인된 폴더의 VM 읽기·쓰기 마운트',iso:'VM 설치 미디어 연결',artifact:'VM 부팅 파일 사용',network:'VM·라우터·서비스의 LAN 연결',router:'승인된 라우팅 리소스 참조',forward:'포트 포워딩 리소스 조회 및 승인된 사용',ingress:'인그레스 리소스 조회 및 승인된 사용',certificate:'인그레스 TLS 인증서 연결',service_group:'포워딩·인그레스의 서비스 대상 참조'}
const defaultLan=computed(()=>props.kind==='network'&&props.item?.name==='default')
const publicUseEligible=computed(()=>props.kind==='raw'||defaultLan.value)

const filteredTargets=computed(()=>targets.value.filter(target=>`${target.name} ${target.id}`.toLowerCase().includes(targetSearch.value.trim().toLowerCase())))
const resourceKey=computed(()=>props.kind==='raw'?`${props.node}:${props.item.name}`:(props.item.id||props.item.name))
const path=computed(()=>`/resources/${props.kind}/${encodeURIComponent(resourceKey.value)}`)
const manageable=computed(()=>groupAccess.enabled&&props.item?.group_id&&(canResource(props.item,'share')||canResource(props.item,'manage')))
const adoptable=computed(()=>groupAccess.enabled&&auth.user?.role==='admin'&&props.item&&!props.item.group_id)
const shareLabel = computed(() => adoptable.value ? '소유 그룹 지정' : manageable.value ? '공유 설정' : '')
async function load(){if(visibility.value==='private'){shares.value=[];targets.value=[];return};[shares.value,targets.value]=await Promise.all([request(path.value+'/shares'),request(path.value+'/shares/targets')])}
async function run(task){error.value='';busy.value=true;try{await task();emit('changed')}catch(e){error.value=e.message}finally{busy.value=false}}
async function open(){targetSearch.value='';visibility.value=props.item.visibility||'private';publicUse.value=props.item.public_use===true;description.value=props.item.description||'';dialog.value.showModal();if(adoptable.value){await run(async()=>{users.value=await request('/users')})}else{await run(load)}}
async function save(){await run(async()=>{
  const body={visibility:visibility.value,description:description.value}
  if(publicUseEligible.value&&(publicUse.value||props.item.public_use!==undefined))body.public_use=visibility.value==='public'&&publicUse.value
  await request(path.value+'/visibility',{method:'PATCH',body});await load()
})}
async function add(){await run(async()=>{await request(path.value+'/shares/'+encodeURIComponent(group.value),{method:'PUT',body:{permission:permission.value}});group.value='';await load()})}
async function update(item){await run(async()=>{await request(path.value+'/shares/'+encodeURIComponent(item.group_id),{method:'PUT',body:{permission:item.permission}});await load()})}
async function remove(item){await run(async()=>{await request(path.value+'/shares/'+encodeURIComponent(item.group_id),{method:'DELETE'});await load()})}
async function loadMembers(){adoptOwner.value='';adoptMembers.value=adoptGroup.value?await request(`/groups/${adoptGroup.value}/members`):[]}
async function adopt(){await run(async()=>{await request(path.value+'/adopt',{method:'POST',body:{group_id:adoptGroup.value,owner_id:defaultLan.value?'':adoptOwner.value,...(props.kind==='cephfs'?{quota_bytes:Math.round(adoptQuota.value*2**30)}:{})}});dialog.value.close()})}
const userName=id=>users.value.find(user=>user.principal===id)?.display_name||id
</script>
<template>
  <slot :label="shareLabel" :open="open">
    <button v-if="shareLabel" type="button" class="button small" @click.stop="open">{{ shareLabel }}</button>
  </slot>
  <dialog ref="dialog" class="modal"><h2>{{item?.display_name||item?.name}} {{adoptable?'소유 그룹 지정':'공유 설정'}}</h2><p v-if="error" class="error-banner">{{error}}</p><form v-if="adoptable" @submit.prevent="adopt"><label>그룹<select v-model="adoptGroup" required @change="loadMembers"><option value="">그룹 선택</option><option v-for="g in groupAccess.groups" :key="g.id" :value="g.id">{{g.name}}</option></select></label><p v-if="defaultLan" class="muted">기본 LAN은 시스템 관리자가 관리하며 그룹별 또는 전체 사용자 사용권을 부여할 수 있습니다.</p><p v-if="kind==='snapshot'" class="muted">원본 VM 식별자가 확인된 스냅샷의 소유권을 VM과 함께 등록합니다.</p><label v-if="!defaultLan">소유자<select v-model="adoptOwner" required><option value="">멤버 선택</option><option v-for="m in adoptMembers" :key="m.user_id" :value="m.user_id">{{userName(m.user_id)}}</option></select></label><label v-if="kind==='cephfs'">공유 폴더 쿼터 (GiB)<input v-model.number="adoptQuota" type="number" min="1" required></label><button class="primary" :disabled="busy||!adoptGroup||(!defaultLan&&!adoptOwner)">소유권 등록</button></form><template v-else><form v-if="canResource(item,'manage')" @submit.prevent="save"><label>공개 범위<select v-model="visibility"><option value="private">개인 전용</option><option value="group">그룹 공유</option><option value="public">공개</option></select></label><label v-if="visibility==='public' && publicUseEligible">전체 사용자 권한<select v-model="publicUse"><option :value="false">조회 (공개 목록)</option><option :value="true">조회 + 사용</option></select></label><p v-if="visibility==='public' && publicUseEligible && publicUse" class="muted">모든 사용자가 그룹별 공유 설정 없이 {{defaultLan?'기본 LAN을 연결':'RAW 이미지의 연결·복제·오버레이 생성'}}에 사용할 수 있습니다.</p><label v-if="visibility==='public'">공개 설명<input v-model="description" maxlength="4096"></label><div v-if="visibility==='public'" class="kv"><strong>{{item.display_name||item.name}}</strong><span>{{description}}</span></div><div class="actions end"><button class="primary" :disabled="busy">공개 범위 저장</button></div></form><template v-if="visibility!=='private'"><h3>그룹별 권한</h3><p class="muted">조회 권한은 이름·상태·용량 등 기본 정보에 적용됩니다. 사용 권한은 {{useDescriptions[kind]||'허용된 리소스 참조'}}까지 포함합니다.</p><div v-for="item in shares" :key="item.group_id" class="actions"><strong>{{item.name}}</strong><select v-model="item.permission" aria-label="공유 권한"><option value="view">조회</option><option value="use">조회 + 사용</option></select><button type="button" class="button small" :disabled="busy" @click="update(item)">저장</button><button type="button" class="danger small" :disabled="busy" @click="remove(item)">회수</button></div><form class="field-grid" @submit.prevent="add"><label>그룹 검색<input v-model="targetSearch" placeholder="그룹 이름 또는 ID"></label><label>그룹<select v-model="group" required><option value="">그룹 선택</option><option v-for="g in filteredTargets" :key="g.id" :value="g.id">{{g.name}}</option></select></label><label>허용 권한<select v-model="permission"><option value="view">조회</option><option value="use">조회 + 사용</option></select></label><button class="primary" :disabled="busy||!group">그룹 공유</button></form></template></template><div class="actions end"><button class="button" :disabled="busy" @click="dialog.close()">닫기</button></div></dialog>
</template>
