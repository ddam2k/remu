<script setup>
import { computed } from 'vue'

const props = defineProps({ quota: Object, requested: Object })
const fields = [
  ['cpus', 'vCPU', 1],
  ['memory_mib', '메모리 (GiB)', 1024],
  ['disk_bytes', '디스크 (GiB)', 2 ** 30],
  ['vms', 'VM 대수', 1],
]
const items = computed(() => fields.filter(([key]) => props.quota?.[key] &&
  (!props.requested || props.requested[key] == null || props.requested[key] > 0)))

function format(value, scale) {
  const amount = value / scale
  return amount > 0 && amount < 0.001 ? '<0.001' : Number(amount.toFixed(3)).toLocaleString('ko-KR')
}

function exceeds(key) {
  const available = props.quota[key].available
  return available != null && props.requested?.[key] > available
}
</script>

<template>
  <div v-if="items.length" class="quota-summary">
    <span v-if="requested" class="muted">그룹 쿼터 (요청 / 잔여)</span>
    <ul>
      <li v-for="[key, label, scale] in items" :key="key" :class="{ error: exceeds(key) }">
        <span>{{ label }}</span>
        <strong><template v-if="requested">{{ requested[key] == null ? '미확정' : format(requested[key], scale) }} / </template>{{ quota[key].available == null ? '무제한' : format(quota[key].available, scale) }}</strong>
        <span v-if="exceeds(key)">초과</span>
      </li>
    </ul>
  </div>
</template>

<style scoped>
.quota-summary { font-size: 12px; color: #40536b; }
.quota-summary ul { display: flex; flex-wrap: wrap; gap: 6px 18px; list-style: none; padding: 0; margin: 4px 0; }
.quota-summary li { display: flex; flex-wrap: wrap; align-items: baseline; gap: 5px; }
.quota-summary strong { font-variant-numeric: tabular-nums; }
</style>
