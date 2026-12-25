<script setup>
import { computed, onMounted, ref, watch } from 'vue'
import { remu,groupAccess,ownershipHeaders } from '../api'
import CreationOwnership from './CreationOwnership.vue'

const props = defineProps({ rule: { type: Object, default: null }, initialVM: Object, initialName: String })
const emit = defineEmits(['close', 'saved'])
const dialog = ref(null)
const name = ref(props.rule?.name ?? props.initialName ?? '')
const protocol = ref(props.rule?.protocol ?? 'tcp')
const externalPort = ref(props.rule?.external_port ?? '')
const mode = ref(props.rule?.target.type ?? 'vm')
const lan = ref(props.rule?.target.lan ?? '')
const ip = ref(props.rule?.target.ip ?? '')
const guestPort = ref(props.rule?.target.port ?? '')
const groupName = ref(props.rule?.target.name ?? '')
const vmAddress = ref('')
const vmInput = ref('')
const vmInputChoice = ref('')
const networks = ref([]), vms = ref([]), groups = ref([])
const loading = ref(true), saving = ref(false)
const failed = ref([]), error = ref('')
const ownerGroup = ref(props.rule?.group_id || groupAccess.selected || props.initialVM?.group_id || ''), visibility = ref('private')
const headers=()=>ownershipHeaders(ownerGroup.value,visibility.value)
watch(ownerGroup,()=>{lan.value='';vmAddress.value='';vmInput.value='';groupName.value='';loadTargets()})


const currentLan = computed(() => {
  const target = props.rule?.target
  return target?.lan ?? groups.value.find(group => group.name === target?.name)?.lan ?? ''
})
const readyLans = computed(() => networks.value.filter(network => network.gateway_ready))

function canUseLan(value) {
  if (!value) return false
  if (props.rule && currentLan.value !== value) return false
  return readyLans.value.some(network => network.name === value)
    || Boolean(props.rule && failed.value.includes('LAN'))
}

const vmOptions = computed(() => vms.value
  .filter(vm => ['running', 'paused'].includes(vm.state) && !vm.unreachable)
  .flatMap(vm => (vm.lans?.length ? vm.lans : [vm.lan])
    .filter(lease => lease?.address && canUseLan(lease.name))
    .map(lease => ({
      id: `${vm.id}/${lease.name}/${lease.address}`,
      name: vm.name || vm.id,
      lan: lease.name,
      ip: lease.address,
    })),
  )
  .sort((a, b) => a.name.localeCompare(b.name)))
const groupOptions = computed(() => groups.value.filter(group => !group.deleting && canUseLan(group.lan)))
const lanOptions = computed(() => readyLans.value.filter(network => canUseLan(network.name)))
const selectedVM = computed(() => vmOptions.value.find(option => option.id === vmAddress.value))
const selectedGroup = computed(() => groupOptions.value.find(group => group.name === groupName.value))
const selectedLan = computed(() => props.rule ? currentLan.value : lan.value)

const portValid = port => Number.isInteger(port) && port >= 1 && port <= 65535
const ipv4Valid = value => {
  const parts = value.split('.')
  return parts.length === 4 && parts.every(part => /^(0|[1-9][0-9]{0,2})$/.test(part) && Number(part) <= 255)
}
const vmNames = computed(() => [...new Set(vmOptions.value.map(option => option.name))])
const vmInputMatches = computed(() => {
  const input = vmInput.value.toLowerCase()
  const address = ipv4Valid(input)
  return vmOptions.value.filter(option => address ? option.ip === input : option.name.toLowerCase() === input)
})
const inputNeedsLan = computed(() => ipv4Valid(vmInput.value) && vmInputMatches.value.length === 0)
const vmInputTarget = computed(() => {
  if (vmInputMatches.value.length === 1) return vmInputMatches.value[0]
  if (inputNeedsLan.value) return { lan: selectedLan.value, ip: vmInput.value }
  return vmInputMatches.value.find(option => option.id === vmInputChoice.value)
})

watch(protocol, value => { if (value === 'udp' && mode.value === 'service_group') mode.value = 'vm' })
watch(vmInput, () => { vmInputChoice.value = '' })

async function loadTargets() {
  loading.value = true
  failed.value = []
  if(groupAccess.enabled&&!ownerGroup.value){networks.value=[];vms.value=[];groups.value=[];loading.value=false;return}
  const sources = [
    { path: 'networks', label: 'LAN', store: networks },
    { path: 'vms', label: '가상 머신', store: vms },
    { path: 'service-groups', label: '서비스 그룹', store: groups },
  ]
  const results = await Promise.allSettled(sources.map(source => remu(source.path,{headers:headers()})))
  results.forEach((result, index) => {
    const { label, store } = sources[index]
    if (result.status === 'fulfilled') store.value = groupAccess.enabled&&!props.rule?result.value.filter(item=>item.group_use===true):result.value
    else {
      store.value = []
      failed.value.push(label)
    }
  })
  if (!props.rule && !lan.value && lanOptions.value.length === 1) lan.value = lanOptions.value[0].name
  if (!props.rule && props.initialVM && !vmAddress.value) {
    const matches = vmOptions.value.filter(option=>option.id.startsWith(props.initialVM.id+'/'))
    if(matches.length===1)vmAddress.value=matches[0].id
    else if(matches.length>1)vmInput.value=props.initialVM.name||props.initialVM.id
    if(matches.length>1)mode.value='vm_input'
  }
  loading.value = false
}

onMounted(() => {
  dialog.value.showModal()
  loadTargets()
})

function close() {
  if (saving.value) return
  dialog.value.close()
  emit('close')
}

const errorMessages = {
  'network forward name already exists': '같은 이름의 규칙이 이미 있습니다.',
  'external port is already reserved': '같은 프로토콜에서 이미 사용 중인 외부 포트입니다.',
  'fixed target IP must be reserved in its LAN': '대상 IP가 선택한 LAN에 할당되어 있는지 확인하세요.',
  'forward LAN requires a ready NAT gateway': '대상 LAN의 NAT 게이트웨이가 준비되어야 합니다.',
  'service group target does not exist': '선택한 서비스 그룹이 없습니다. 대상 목록을 다시 불러오세요.',
  'UDP target already has a forward': '같은 UDP 대상 주소와 포트에 연결된 규칙이 이미 있습니다.',
  'network forward not found': '이 규칙이 삭제되었습니다.',
}

async function save() {
  if (loading.value || saving.value) return
  error.value = ''
  if (!/^[A-Za-z0-9_-]{1,48}$/.test(name.value)) {
    error.value = '규칙 이름은 영문, 숫자, 하이픈(-), 밑줄(_)로 1~48자까지 입력할 수 있습니다.'
    return
  }
  if (!portValid(externalPort.value)) {
    error.value = '외부 포트는 1~65535 사이의 정수로 입력하세요.'
    return
  }
  let target
  if (mode.value === 'service_group') {
    if (protocol.value !== 'tcp' || !selectedGroup.value) {
      error.value = '대상 서비스 그룹을 선택하세요. 서비스 그룹은 TCP에서 사용할 수 있습니다.'
      return
    }
    target = { type: 'service_group', name: selectedGroup.value.name }
  } else {
    let address
    if (mode.value === 'vm') address = selectedVM.value
    else if (mode.value === 'vm_input') {
      address = vmInputTarget.value
      if (!address) {
        error.value = vmInputMatches.value.length > 1
          ? '전달할 LAN 주소를 선택하세요.'
          : '입력한 이름과 일치하는 VM을 찾지 못했습니다.'
        return
      }
    } else address = { lan: selectedLan.value, ip: ip.value }
    if (!canUseLan(address?.lan)) {
      error.value = 'NAT 게이트웨이가 준비된 LAN의 대상을 선택하세요.'
      return
    }
    if (!ipv4Valid(address.ip) || !portValid(guestPort.value)) {
      error.value = '유효한 IPv4 주소와 1~65535 사이의 대상 포트를 입력하세요.'
      return
    }
    target = { type: 'lan_ip', lan: address.lan, ip: address.ip, port: guestPort.value }
  }

  saving.value = true
  try {
    const path = props.rule ? `network-forwards/${encodeURIComponent(props.rule.name)}` : 'network-forwards'
    const rule = await remu(path, {
      method: props.rule ? 'PUT' : 'POST', headers:headers(),
      body: { name: name.value, protocol: protocol.value, external_port: externalPort.value, target },
    })
    dialog.value?.close()
    emit('saved', rule)
  } catch (e) {
    error.value = errorMessages[e.message] ?? e.message
  } finally {
    saving.value = false
  }
}
</script>

<template>
  <dialog ref="dialog" class="modal forward-dialog" aria-labelledby="forward-form-title" @cancel.prevent="close" @click.self="close">
    <form @submit.prevent="save">
      <div class="panel-head">
        <h2 id="forward-form-title">{{ rule ? '전달 대상 수정' : '포트 포워딩 추가' }}</h2>
        <button type="button" class="icon-button" aria-label="닫기" :disabled="saving" @click="close">×</button>
      </div>

      <CreationOwnership v-if="!rule" v-model:group="ownerGroup" v-model:visibility="visibility" :name="name"/>
      <fieldset :disabled="saving">
        <legend>수신 설정</legend>
        <div class="field-grid">
          <label class="wide">규칙 이름
            <input v-model.trim="name" :readonly="Boolean(rule)" :autofocus="!rule" required maxlength="48" placeholder="예: rocky-ssh">
          </label>
          <label>프로토콜
            <select v-model="protocol" aria-label="프로토콜" :disabled="Boolean(rule)">
              <option value="tcp">TCP</option>
              <option value="udp">UDP</option>
            </select>
          </label>
          <label>외부 포트
            <input v-model.number="externalPort" type="number" min="1" max="65535" step="1" :readonly="Boolean(rule)" required placeholder="예: 2222">
          </label>
        </div>
        <p v-if="rule" class="muted field-note">수정은 기존 수신 포트와 같은 LAN 안에서 적용됩니다.</p>
        <p v-else class="muted field-note">모든 노드에서 선택한 프로토콜과 외부 포트로 연결을 받습니다.</p>
      </fieldset>

      <fieldset :disabled="saving">
        <legend>전달 대상</legend>
        <div class="field-grid">
          <label class="wide">대상 유형
            <select v-model="mode" aria-label="대상 유형" :autofocus="Boolean(rule)">
              <option value="vm">가상 머신 선택</option>
              <option value="vm_input">가상 머신 직접 입력</option>
              <option value="lan_ip">LAN IP 직접 입력</option>
              <option value="service_group" :disabled="protocol === 'udp'">서비스 그룹 선택 (TCP)</option>
            </select>
          </label>
          <label v-if="mode === 'vm'" class="wide">가상 머신
            <select v-model="vmAddress" aria-label="가상 머신" required :disabled="loading">
              <option value="" disabled>VM과 LAN 주소 선택</option>
              <option v-for="option in vmOptions" :key="option.id" :value="option.id">{{ option.name }} · {{ option.lan }} · {{ option.ip }}</option>
            </select>
          </label>
          <template v-else-if="mode === 'vm_input'">
            <label class="wide">VM 이름 또는 IPv4 주소
              <input v-model.trim="vmInput" list="forward-vm-names" required maxlength="128" placeholder="예: rocky-01 또는 10.42.0.10">
              <datalist id="forward-vm-names">
                <option v-for="vmName in vmNames" :key="vmName" :value="vmName"></option>
              </datalist>
            </label>
            <label v-if="vmInputMatches.length > 1" class="wide">사용할 LAN 주소
              <select v-model="vmInputChoice" aria-label="사용할 LAN 주소" required>
                <option value="" disabled>전달에 사용할 주소 선택</option>
                <option v-for="option in vmInputMatches" :key="option.id" :value="option.id">{{ option.name }} · {{ option.lan }} · {{ option.ip }}</option>
              </select>
            </label>
            <p v-else-if="vmInputMatches.length === 1" class="muted field-note wide" role="status">
              전달 주소 {{ vmInputTarget.lan }} · {{ vmInputTarget.ip }}
            </p>
          </template>
          <label v-else-if="mode === 'service_group'" class="wide">서비스 그룹
            <select v-model="groupName" aria-label="서비스 그룹" required :disabled="loading">
              <option value="" disabled>서비스 그룹 선택</option>
              <option v-for="group in groupOptions" :key="group.name" :value="group.name">{{ group.name }} · {{ group.lan }} · TCP {{ group.guest_port }}</option>
            </select>
          </label>
          <label v-if="mode === 'lan_ip' || (mode === 'vm_input' && inputNeedsLan)">대상 LAN
            <input v-if="rule" :value="currentLan" readonly>
            <select v-else v-model="lan" aria-label="대상 LAN" required :disabled="loading">
              <option value="" disabled>LAN 선택</option>
              <option v-for="network in lanOptions" :key="network.name" :value="network.name">{{ network.name }} · {{ network.cidr }}</option>
            </select>
          </label>
          <label v-if="mode === 'lan_ip'">대상 IPv4 주소
            <input v-model.trim="ip" required maxlength="15" placeholder="예: 10.42.0.10">
          </label>
          <label v-if="mode !== 'service_group'">대상 포트
            <input v-model.number="guestPort" type="number" min="1" max="65535" step="1" required placeholder="예: 22">
          </label>
        </div>
        <p v-if="mode === 'lan_ip' || (mode === 'vm_input' && inputNeedsLan)" class="muted field-note">LAN에 이미 할당된 IPv4 주소를 입력하세요.</p>
        <p v-else-if="mode === 'vm_input'" class="muted field-note">VM 이름이나 IPv4 주소를 입력하세요. 일치하는 주소가 여러 개면 사용할 주소를 선택합니다.</p>
        <p v-else-if="mode === 'service_group'" class="muted field-note">서비스 그룹에 설정된 포트로 전달합니다.</p>
        <p v-else class="muted field-note">실행 중이거나 일시 정지된 VM의 LAN 주소를 선택할 수 있습니다.</p>
        <p v-if="loading" class="muted field-note" role="status">대상 목록을 불러오는 중…</p>
        <div v-else-if="failed.length" class="actions target-feedback">
          <span class="muted">{{ failed.join(', ') }} 목록을 불러오지 못했습니다.</span>
          <button type="button" class="button small" @click="loadTargets">다시 불러오기</button>
        </div>
        <p v-else-if="rule && !canUseLan(currentLan)" class="muted field-note">현재 LAN의 NAT 게이트웨이가 준비되어야 저장할 수 있습니다.</p>
        <p v-else-if="!rule && !readyLans.length" class="muted field-note">NAT 게이트웨이가 준비된 LAN이 없습니다.</p>
        <p v-else-if="mode === 'vm' && !vmOptions.length" class="muted field-note">선택할 수 있는 VM이 없습니다. LAN IP를 직접 입력할 수 있습니다.</p>
        <p v-else-if="mode === 'service_group' && !groupOptions.length" class="muted field-note">선택할 수 있는 서비스 그룹이 없습니다.</p>
      </fieldset>

      <p v-if="error" class="error-banner forward-form-error" role="alert">{{ error }}</p>
      <div class="actions end">
        <button type="button" class="button" :disabled="saving" @click="close">취소</button>
        <button class="primary" :disabled="saving || loading">{{ saving ? '저장 중…' : rule ? '대상 저장' : '규칙 생성' }}</button>
      </div>
    </form>
  </dialog>
</template>

<style scoped>
.forward-dialog { border: 0; padding: 0; width: min(580px, calc(100% - 32px)); }
.forward-dialog::backdrop { background: #1022378f; }
.forward-dialog form { padding: 24px; }
fieldset { border: 0; margin: 0 0 18px; min-width: 0; padding: 0; }
legend { margin-bottom: 9px; padding: 0; font-size: 13px; font-weight: 800; color: #30445d; }
label { margin-top: 0; }
input[readonly], select:disabled { background: #f5f7fb; color: #53667c; }
.field-note, .target-feedback { margin: 0 0 8px; }
.forward-form-error { margin: 0; }
</style>
