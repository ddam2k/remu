<script setup>
import EditorDialog from './EditorDialog.vue'
import { computed, ref, watch } from 'vue'
import { remu } from '../api'
import { environmentRows, environmentValues } from '../containerEnv'
import ContainerEnvironment from './ContainerEnvironment.vue'

const props = defineProps({ id: String, stopped: Boolean, unreachable: Boolean, busy: Boolean })
const emit = defineEmits(['busy'])
const path = computed(() => `vms/${encodeURIComponent(props.id)}/container-env`)
const rows = ref(null), error = ref(''), saved = ref(false)

const draft = ref(null)
function open() {
  error.value = ''
  saved.value = false
  draft.value = rows.value.map(row => ({ ...row }))
}

watch(() => [props.id, props.stopped, props.unreachable], async ([, stopped, unreachable], _, onCleanup) => {
  draft.value = null
  rows.value = null
  error.value = ''
  saved.value = false
  if (!stopped || unreachable) return
  let cancelled = false
  onCleanup(() => { cancelled = true })
  try {
    const env = await remu(path.value)
    if (!cancelled && env) rows.value = environmentRows(env)
  } catch (e) {
    if (!cancelled && e.status !== 404) error.value = e.message
  }
}, { immediate: true })

async function save() {
  error.value = ''
  saved.value = false
  let env
  try {
    env = environmentValues(draft.value)
  } catch (e) {
    error.value = e.message
    return
  }
  emit('busy', true)
  try {
    rows.value = environmentRows(await remu(path.value, { method: 'PUT', body: env }))
    draft.value = null
    saved.value = true
  } catch (e) {
    error.value = e.message
  } finally {
    emit('busy', false)
  }
}
</script>

<template>
  <section v-if="rows || error" class="panel padded">
    <div class="panel-head">
      <h2>Docker 환경 변수</h2>
      <button v-if="rows" class="button" :disabled="!stopped || unreachable || busy" @click="open">수정</button>
    </div>
    <p v-if="error && !draft" class="error-banner env-feedback" role="alert">{{ error }}</p>
    <p v-if="saved" class="success-banner env-feedback" role="status">환경 변수를 저장했습니다. 다음 시작에 적용됩니다.</p>
    <template v-if="rows">
      <p>{{ rows.length }}개 환경 변수</p>
    </template>
  </section>
  <EditorDialog v-if="draft" title="Docker 환경 변수" :busy="busy" :error="error"
    :submit-disabled="!stopped || unreachable" @close="draft = null; error = ''" @submit="save">
    <ContainerEnvironment v-model="draft" />
  </EditorDialog>
</template>

<style scoped>
.env-feedback { margin-top: 14px; }
</style>
