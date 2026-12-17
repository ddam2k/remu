<script setup>
import { computed } from 'vue'
import { percent } from '../vmMetrics'

const props = defineProps({ vm: { type: Object, required: true } })
const hasMetrics = computed(() => props.vm.state === 'running' && !props.vm.unreachable)
</script>

<template>
  <div class="vm-usage" aria-label="VM 자원 사용률">
    <span title="할당된 vCPU 전체 대비 실제 사용률">CPU <strong>{{ hasMetrics ? percent(vm.cpu_percent) : '—' }}</strong></span>
    <span title="VirtIO 통계로 측정한 게스트 메모리 사용률">메모리 <strong>{{ hasMetrics ? percent(vm.memory_percent) : '—' }}</strong></span>
  </div>
</template>

<style scoped>
.vm-usage { display: flex; flex-wrap: wrap; gap: 6px; color: #43546a; font-size: 12px; }
.vm-usage span { display: inline-flex; gap: 6px; padding: 5px 9px; border-radius: 6px; background: #eef2f8; }
.vm-usage strong { font-variant-numeric: tabular-nums; }
</style>
