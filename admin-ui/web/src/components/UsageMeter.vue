<script setup>
import { computed } from 'vue'
const props = defineProps({ value: Number, label: String })
const known = computed(() => Number.isFinite(props.value))
</script>
<template>
  <div v-if="known" class="usage-meter">
    <span>{{label || value.toFixed(1)+'%'}}</span>
    <progress :value="Math.max(0, Math.min(100, value))" max="100" :aria-label="label || value.toFixed(1)+'%'"></progress>
  </div>
  <span v-else class="muted">{{label || '—'}}</span>
</template>
