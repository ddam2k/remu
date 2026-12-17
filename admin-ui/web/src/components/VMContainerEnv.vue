<script setup>
import { computed, ref, watch } from 'vue'
import { remu } from '../api'
import { environmentRows, environmentValues } from '../containerEnv'
import ContainerEnvironment from './ContainerEnvironment.vue'

const props = defineProps({ id: String, stopped: Boolean, unreachable: Boolean, busy: Boolean })
const emit = defineEmits(['busy'])
const path = computed(() => `vms/${encodeURIComponent(props.id)}/container-env`)
const rows = ref(null), error = ref(''), saved = ref(false)

watch(() => [props.id, props.stopped, props.unreachable], async ([, stopped, unreachable], _, onCleanup) => {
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
    env = environmentValues(rows.value)
  } catch (e) {
    error.value = e.message
    return
  }
  emit('busy', true)
  try {
    rows.value = environmentRows(await remu(path.value, { method: 'PUT', body: env }))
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
    <h2>Docker 환경 변수</h2>
    <p v-if="error" class="error-banner env-feedback" role="alert">{{ error }}</p>
    <p v-if="saved" class="success-banner env-feedback" role="status">환경 변수를 저장했습니다. 다음 시작에 적용됩니다.</p>
    <form v-if="rows" @submit.prevent="save">
      <fieldset :disabled="!stopped || unreachable || busy">
        <ContainerEnvironment v-model="rows" />
        <div class="actions env-feedback"><button class="primary" type="submit">환경 변수 저장</button></div>
      </fieldset>
    </form>
  </section>
</template>

<style scoped>
fieldset { border: 0; min-width: 0; padding: 0; margin: 14px 0 0; }
.env-feedback { margin-top: 14px; }
</style>
