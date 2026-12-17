<script setup>
import { ref } from 'vue'
import { remu } from '../api'

const emit = defineEmits(['deleted'])
const dialog = ref(null), vm = ref(null), deleteRoot = ref(false), busy = ref(false), error = ref('')

function open(target) {
  vm.value = target
  deleteRoot.value = false
  error.value = ''
  dialog.value.showModal()
}

async function remove() {
  busy.value = true
  error.value = ''
  try {
    const options = deleteRoot.value ? '?delete_root_volume=true' : ''
    await remu(`vms/${encodeURIComponent(vm.value.id)}${options}`, { method: 'DELETE' })
    dialog.value.close()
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
      <label class="inline-check">
        <input v-model="deleteRoot" type="checkbox" :disabled="busy"> 루트 볼륨도 함께 삭제
      </label>
      <p class="muted">선택하면 이 VM의 관리형 루트 볼륨과 그 안의 데이터가 영구 삭제됩니다.</p>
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
