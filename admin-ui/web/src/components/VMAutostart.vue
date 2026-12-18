<script setup>
import { computed, ref, watch } from 'vue'
import { remu } from '../api'
import AutostartFields from './AutostartFields.vue'

const props = defineProps({ id: String, stopped: Boolean, unreachable: Boolean, busy: Boolean })
const emit = defineEmits(['busy'])
const path = computed(() => `vms/${encodeURIComponent(props.id)}/autostart`)
const startup = ref(null), error = ref(''), saved = ref(false), loading = ref(false)

watch(() => [props.id, props.stopped, props.unreachable], async ([, , unreachable], _, onCleanup) => {
  startup.value = null
  error.value = ''
  saved.value = false
  loading.value = !unreachable
  if (unreachable) return
  const request = new AbortController()
  onCleanup(() => request.abort())
  try {
    const config = await remu(path.value, { signal: request.signal })
    if (!request.signal.aborted) startup.value = config
  } catch (e) {
    if (!request.signal.aborted) error.value = e.message
  } finally {
    if (!request.signal.aborted) loading.value = false
  }
}, { immediate: true })

async function save() {
  error.value = ''
  saved.value = false
  emit('busy', true)
  try {
    startup.value = await remu(path.value, { method: 'PUT', body: startup.value })
    saved.value = true
  } catch (e) {
    error.value = e.message
  } finally {
    emit('busy', false)
  }
}
</script>

<template>
  <section class="panel padded">
    <h2>자동 실행</h2>
    <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
    <p v-if="saved" class="success-banner" role="status">설정을 저장했습니다. 다음 부팅에 적용됩니다.</p>
    <p v-if="loading" class="muted">자동 실행 설정을 불러오는 중…</p>
    <p v-else-if="!startup && !error" class="muted">{{ unreachable ? 'VM 노드에 연결할 수 없습니다.' : 'VM을 중지하면 디스크의 기본 실행 설정을 확인하고 변경할 수 있습니다.' }}</p>
    <form v-if="startup" @submit.prevent="save">
      <fieldset :disabled="!stopped || unreachable || busy">
        <AutostartFields v-model="startup" />
        <div class="actions"><button class="primary" type="submit">자동 실행 저장</button></div>
      </fieldset>
      <p v-if="!stopped" class="muted">VM을 중지한 후 설정을 변경하세요.</p>
    </form>
  </section>
</template>

<style scoped>
fieldset { border: 0; min-width: 0; padding: 0; margin: 14px 0 0; }
.actions { margin-top: 16px; }
</style>
