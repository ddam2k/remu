<script setup>
import { useId } from 'vue'

defineProps({ label: String, small: Boolean, disabled: Boolean })
const id = useId()
</script>

<template>
  <button type="button" class="button" :class="{ small }" :aria-label="label"
    :disabled="disabled" :popovertarget="id">⋯</button>
  <div :id="id" class="more-actions" popover="auto" role="group" :aria-label="label"
    @click.capture="$event.currentTarget.hidePopover()">
    <slot />
  </div>
</template>

<style scoped>
.more-actions {
  width: max-content;
  max-width: calc(100vw - 24px);
  max-height: calc(100dvh - 24px);
  padding: 6px;
  border: 1px solid #dce3ed;
  border-radius: 10px;
  background: white;
  box-shadow: 0 8px 24px #152b4826;
}
.more-actions:popover-open {
  display: grid;
  gap: 2px;
}
@supports (position-area: bottom span-left) {
  .more-actions {
    position-area: bottom span-left;
    position-try-fallbacks: flip-block, flip-inline, flip-block flip-inline;
    margin: 6px 0;
  }
}
.more-actions :deep(.button),
.more-actions :deep(.danger) {
  justify-content: flex-start;
  min-height: 34px;
  padding: 7px 12px;
  border: 0;
  border-radius: 6px;
  font-size: 12px;
}
</style>
