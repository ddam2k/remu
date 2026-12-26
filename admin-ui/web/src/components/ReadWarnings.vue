<script setup>
import { computed } from 'vue'
const props = defineProps({ sources: { type:Array, required:true } })
const failed = computed(() => props.sources.filter(source => source.error))
</script>

<template>
  <div v-if="failed.length" class="error-banner" role="alert">
    <div v-for="source in failed" :key="source.label" class="read-warning">
      <span>{{ source.label }} {{ source.known ? '갱신 실패' : '조회 실패' }} · {{ source.error }}
        <small v-if="source.known"> · 마지막 조회 {{ new Date(source.at).toLocaleString('ko-KR') }}</small>
      </span>
      <button type="button" class="button small" :disabled="source.loading"
        :aria-label="source.label + ' 다시 조회'" @click="source.refresh()">{{ source.loading ? '조회 중…' : '다시 조회' }}</button>
    </div>
  </div>
</template>

<style scoped>
.read-warning { display: flex; flex-wrap: wrap; justify-content: space-between; align-items: center; gap: 8px; }
.read-warning + .read-warning { margin-top: 8px; }
</style>
