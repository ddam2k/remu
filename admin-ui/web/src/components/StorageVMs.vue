<script setup>
import { useRoute } from 'vue-router'
defineProps({ items: { type: Array, default: () => [] } })
const route=useRoute()

const devices = { root: '루트', data: '데이터', share: '공유 폴더', cdrom: 'CD-ROM' }
const states = {
  starting: '시작 중', running: '실행 중', pausing: '일시 정지 중', paused: '일시 정지',
  resuming: '재개 중', stopping: '중지 중', stopped: '중지', failed: '실패',
}
</script>

<template>
  <ul v-if="items.length" class="storage-vms">
    <li v-for="item in items" :key="`${item.vm_id}/${item.device}`">
      <RouterLink :to="{path:'/vms/'+encodeURIComponent(item.vm_id),query:{tab:'hardware',back:route.fullPath}}">{{ item.vm_name || item.vm_id }}</RouterLink>
      <small>{{ devices[item.device] }} · {{ item.node }} · {{ item.unreachable ? '연결 끊김' : (states[item.state] || item.state) }}</small>
    </li>
  </ul>
  <span v-else class="muted">—</span>
</template>

<style scoped>
.storage-vms { display: grid; gap: 7px; min-width: 115px; margin: 0; padding: 0; list-style: none; }
.storage-vms a { color: #305caa; font-weight: 700; overflow-wrap: anywhere; }
.storage-vms a:hover { text-decoration: underline; }
</style>
