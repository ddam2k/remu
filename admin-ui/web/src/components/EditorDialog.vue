<script setup>
import { onBeforeUnmount, onMounted, ref, useId, watch } from 'vue'

const props = defineProps({
  title: String,
  busy: Boolean,
  error: String,
  submitLabel: { type: String, default: '저장' },
  submitDisabled: Boolean,
  readOnly: Boolean,
})
const emit = defineEmits(['close', 'submit'])
const dialog = ref(null)
const titleId = useId()
const feedback = ref(null)

function close() {
  if (!props.busy) emit('close')
}

onMounted(() => dialog.value.showModal())
onBeforeUnmount(() => dialog.value.close())
watch(() => props.error, () => feedback.value?.scrollIntoView({ block: 'nearest' }), { flush: 'post' })
</script>

<template>
  <dialog ref="dialog" class="modal editor-dialog" :aria-labelledby="titleId"
    @cancel.prevent="close" @click.self="close">
    <form @submit.prevent="!busy && !readOnly && !submitDisabled && emit('submit')">
      <div class="panel-head">
        <h2 :id="titleId">{{ title }}</h2>
        <button type="button" class="icon-button" aria-label="닫기" :disabled="busy" @click="close">×</button>
      </div>
      <fieldset :disabled="busy || readOnly">
        <slot />
      </fieldset>
      <p v-if="error" ref="feedback" class="error-banner" role="alert">{{ error }}</p>
      <div class="actions end">
        <slot name="actions" />
        <button type="button" class="button" :disabled="busy" @click="close">{{ readOnly ? '닫기' : '취소' }}</button>
        <button v-if="!readOnly" class="primary" :disabled="busy || submitDisabled">{{ busy ? '처리 중…' : submitLabel }}</button>
      </div>
    </form>
  </dialog>
</template>

<style scoped>
.editor-dialog { width: min(520px, calc(100% - 32px)); padding: 0; max-height: 90dvh; }
.editor-dialog.wide-editor { width: min(920px, calc(100% - 32px)); }
form { padding: clamp(16px, 4vw, 24px); }
fieldset { border: 0; min-width: 0; padding: 0; margin: 0; }
h2 { font-size: 18px; margin: 0; overflow-wrap: anywhere; }
.error-banner { margin: 16px 0 0; }
</style>
