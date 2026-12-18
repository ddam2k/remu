<script setup>
import { computed, onMounted, ref, watch } from 'vue'
import { remu,groupAccess,ownershipHeaders } from '../api'
import CreationOwnership from './CreationOwnership.vue'
import NetworkFields from './NetworkFields.vue'
import RouterFields from './RouterFields.vue'
import ServiceGroupFields from './ServiceGroupFields.vue'

const props = defineProps({
  resource: { type: String, required: true },
  title: { type: String, required: true },
  initial: { type: Object, default: null },
})
const emit = defineEmits(['close', 'saved'])
const dialog = ref(null), fields = ref(null)
const name = ref(props.initial?.name ?? '')
const catalogs = ref({})
const loading = ref(true), saving = ref(false), failed = ref([])
const error = ref('')

const forms = {
  networks: NetworkFields,
  routers: RouterFields,
  'service-groups': ServiceGroupFields,
}
const fieldComponent = computed(() => forms[props.resource])
const editing = computed(() => Boolean(props.initial))
const ownerGroup = ref(props.initial?.group_id || groupAccess.selected), visibility = ref('private')
const requested = computed(()=> {
  if (props.resource!=='service-groups') return {cpus:0,memory_mib:0,disk_bytes:0,vms:0}
  try {
    const config=fields.value?.payload()
    const minimum=config?.autoscale?.min
    const boot=config?.boot
    return {cpus:boot&&minimum!=null?boot.cpus*minimum:null,memory_mib:boot&&minimum!=null?boot.memory_mib*minimum:null,disk_bytes:null,vms:minimum}
  } catch { return {cpus:null,memory_mib:null,disk_bytes:null,vms:null} }
})
const headers=()=>ownershipHeaders(ownerGroup.value,visibility.value)
watch(ownerGroup,loadCatalogs)

const errorMessages = {
  'network name already exists': '같은 이름의 네트워크가 이미 있습니다.',
  'router already exists': '같은 이름의 라우터가 이미 있습니다.',
  'service group name already exists': '같은 이름의 서비스 그룹이 이미 있습니다.',
  'NAT owner node is not registered with an underlay IP': '게이트웨이로 사용할 수 있는 노드를 다시 선택하세요.',
  'router owner node is not registered with an underlay IP': '라우터를 실행할 노드를 다시 선택하세요.',
  'router LAN does not exist': '연결한 LAN을 찾을 수 없습니다. 목록을 다시 불러오세요.',
  'service group LAN does not exist': '선택한 서비스 LAN을 찾을 수 없습니다. 목록을 다시 불러오세요.',
  'source node is not registered': '선택한 원본 노드가 등록되어 있지 않습니다.',
}

async function loadCatalogs() {
  loading.value = true
  failed.value = []
  catalogs.value = {}
  if(groupAccess.enabled&&!ownerGroup.value){loading.value=false;return}
  const sources = [['nodes', '노드'], ['networks', 'LAN']]
  if (props.resource === 'service-groups') sources.push(['snapshots', '스냅샷'])
  const results = await Promise.allSettled(sources.map(([path]) => remu(path,{headers:headers()})))
  for (const [index, result] of results.entries()) {
    const [path, label] = sources[index]
    if (result.status === 'fulfilled') catalogs.value[path] = groupAccess.enabled && !editing.value ? result.value.filter(item=>path==='nodes'?item.placement_allowed!==false:item.group_use===true) : result.value
    else failed.value.push(label)
  }
  loading.value = false
}

function close() {
  if (saving.value) return
  dialog.value.close()
  emit('close')
}

function revealInvalidField(event) {
  const details = event.target.closest('details')
  if (details) details.open = true
}

async function save() {
  if (loading.value || saving.value || (groupAccess.enabled&&!ownerGroup.value)) return
  saving.value = true
  error.value = ''
  try {
    const body = { name: name.value, ...fields.value.payload() }
    const path = editing.value ? `${props.resource}/${encodeURIComponent(props.initial.name)}` : props.resource
    const result = await remu(path, { method: editing.value ? 'PUT' : 'POST', headers:headers(), body })
    dialog.value?.close()
    emit('saved', result?.name || props.initial?.name || body.name)
  } catch (e) {
    error.value = errorMessages[e.message] ?? e.message
  } finally {
    saving.value = false
  }
}

onMounted(() => {
  dialog.value.showModal()
  loadCatalogs()
})
</script>

<template>
  <dialog ref="dialog" class="modal registration-dialog" aria-labelledby="resource-form-title" @cancel.prevent="close" @click.self="close">
    <form @submit.prevent="save" @invalid.capture="revealInvalidField">
      <div class="panel-head">
        <h2 id="resource-form-title">{{ title }} {{ editing ? '수정' : '등록' }}</h2>
        <button type="button" class="icon-button" aria-label="닫기" :disabled="saving" @click="close">×</button>
      </div>
      <CreationOwnership v-if="!editing" v-model:group="ownerGroup" v-model:visibility="visibility" :requested="requested"/>
      <label>이름
        <input v-model.trim="name" :readonly="editing" :autofocus="!editing" :disabled="saving" required
          maxlength="48" pattern="[A-Za-z0-9_\-]{1,48}" placeholder="영문, 숫자, 하이픈(-), 밑줄(_)">
      </label>
      <p v-if="loading" class="muted" role="status">선택 목록을 불러오는 중…</p>
      <div v-else-if="failed.length" class="actions">
        <span class="muted">{{ failed.join(', ') }} 목록을 불러오지 못했습니다.</span>
        <button type="button" class="button small" @click="loadCatalogs">다시 불러오기</button>
      </div>
      <fieldset class="registration-fields" :disabled="saving || loading || (groupAccess.enabled&&!ownerGroup)">
        <component :is="fieldComponent" :key="ownerGroup" ref="fields" :catalogs="catalogs" :owner-group="ownerGroup" v-bind="initial ? { initial } : {}" />
      </fieldset>
      <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
      <div class="actions end">
        <button type="button" class="button" :disabled="saving" @click="close">취소</button>
        <button class="primary" :disabled="saving || loading || (groupAccess.enabled&&!ownerGroup)">{{ saving ? '저장 중…' : editing ? '수정 저장' : '등록' }}</button>
      </div>
    </form>
  </dialog>
</template>

<style scoped>
.registration-dialog { border: 0; padding: 0; width: min(680px, calc(100% - 32px)); }
.registration-dialog::backdrop { background: #1022378f; }
.registration-dialog form { padding: 24px; }
.registration-fields { border: 0; margin: 0; padding: 0; min-width: 0; }
.registration-dialog :deep(label) { margin-top: 0; }
.registration-dialog :deep(details) { margin: 0 0 14px; }
.registration-dialog :deep(summary) { cursor: pointer; color: #40536b; font-size: 12px; font-weight: 700; margin-bottom: 9px; }
.registration-dialog :deep(.form-note) { margin: 0 0 13px; }
</style>
