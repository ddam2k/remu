<script setup>
import { ref } from 'vue'
import { remu } from '../api'
import { refreshContainerJobs } from '../containerJobs'

const emit = defineEmits(['deleted'])
const dialog = ref(null), vm = ref(null), deleteRoot = ref(false), deleteSnapshots = ref(false), snapshotCount = ref(null), busy = ref(false), error = ref('')

function open(target) {
  vm.value = target
  deleteRoot.value = false
  deleteSnapshots.value = false
  snapshotCount.value = target.snapshot_count ?? null
  error.value = ''
  dialog.value.showModal()
  if (snapshotCount.value===null) remu('snapshots').then(items => { if (vm.value?.id===target.id) snapshotCount.value=items.filter(item=>item.vm_id===target.id).length }).catch(()=>{})
}

async function remove() {
  busy.value = true
  error.value = ''
  try {
    const query = new URLSearchParams()
    if (deleteRoot.value) query.set('delete_root_volume','true')
    if (deleteSnapshots.value) query.set('delete_snapshots','true')
    const options = query.size ? '?' + query.toString() : ''
    await remu(`vms/${encodeURIComponent(vm.value.id)}${options}`, { method: 'DELETE' })
    dialog.value.close()
    refreshContainerJobs()
    emit('deleted')
  } catch (e) {
    error.value = e.message
  } finally {
    busy.value = false
  }
}

defineExpose({ open })
</script>

<template>
  <dialog ref="dialog" class="modal vm-delete-dialog" aria-labelledby="vm-delete-title" @cancel="busy && $event.preventDefault()">
    <form @submit.prevent="remove">
      <h2 id="vm-delete-title">VM 삭제</h2>
      <p><strong>{{ vm?.name || vm?.id }}</strong> VM을 삭제할까요?</p>
      <p class="muted">자동 생성된 VM 전용 파일 전송 폴더가 있으면 그 안의 파일도 영구 삭제됩니다.</p>
      <label v-if="vm?.vm_type!=='container'" class="inline-check">
        <input v-model="deleteRoot" type="checkbox" :disabled="busy"> 루트 볼륨도 함께 삭제
      </label>
      <p v-if="vm?.vm_type==='container'" class="muted">VM과 함께 자동 생성된 루트 RAW, 포트 포워딩, 미사용 빈 볼륨을 영구 삭제합니다. 다른 VM에서 참조하거나 데이터가 저장된 공유 볼륨은 보존합니다.</p><p v-else class="muted">선택하면 이 VM의 관리형 루트 볼륨과 그 안의 데이터가 영구 삭제됩니다.</p>
      <label v-if="snapshotCount!==0" class="inline-check"><input v-model="deleteSnapshots" type="checkbox" :disabled="busy"> 연결된 스냅샷도 삭제 <span v-if="snapshotCount!==null">({{snapshotCount}}개)</span></label>
      <p v-if="deleteSnapshots" class="muted">연결된 스냅샷도 영구 삭제됩니다.</p>
      <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
      <div class="actions end">
        <button class="button" type="button" :disabled="busy" autofocus @click="dialog.close()">취소</button>
        <button class="danger" type="submit" :disabled="busy">{{ busy ? '삭제 중…' : '삭제' }}</button>
      </div>
    </form>
  </dialog>
</template>

<style scoped>
.vm-delete-dialog { width: min(440px, calc(100% - 32px)); }
h2 { margin: 0; font-size: 18px; }
</style>
