<script setup>
import { ref } from 'vue'
import { remu } from '../api'
import { refreshContainerJobs } from '../containerJobs'
import { vmDeletion } from '../vmDeletion'

const emit = defineEmits(['deleted'])
const dialog = ref(null), vm = ref(null), busy = ref(false), error = ref('')
const { state, read, target: deletePath } = vmDeletion(remu)

function open(target) {
  vm.value = target
  state.root = false
  error.value = ''
  dialog.value.showModal()
  read(target)
}

async function remove() {
  busy.value = true
  error.value = ''
  try {
    await remu(deletePath(vm.value), { method: 'DELETE' })
    dialog.value.close()
    refreshContainerJobs()
    emit('deleted')
  } catch (e) {
    if (e.message === 'snapshot_set_changed') {
      error.value = '스냅샷 목록이 변경되었습니다. 다시 조회한 목록을 확인한 후 삭제 대상을 선택하세요.'
      read(vm.value)
    } else error.value = e.message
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
      <p><strong>{{ vm?.display_name || vm?.name || vm?.id }}</strong> · {{ vm?.node }}</p>
      <p>VM 기록과 자동 생성된 전용 파일 전송 폴더의 내용이 영구 삭제됩니다.</p>
      <template v-if="vm?.vm_type==='container'">
        <p>생성 작업에서 만든 루트 RAW, 포트 포워딩과 미사용 빈 볼륨을 자동 정리합니다.</p>
        <p class="muted">다른 VM이 참조하거나 데이터가 있는 공유 볼륨은 보존합니다. 정리 후 작업 알림에서 보존 사유를 확인하세요.</p>
      </template>
      <p v-else class="muted">루트 볼륨과 스냅샷은 기본으로 보존합니다.</p>
      <h3>추가로 영구 삭제할 항목</h3>
      <label v-if="vm?.vm_type!=='container'" class="inline-check">
        <input v-model="state.root" type="checkbox" :disabled="busy"> 관리형 루트 볼륨과 그 안의 데이터
      </label>
      <p v-if="state.loading" role="status">스냅샷 조회 중 · 보존</p>
      <div v-else-if="state.error" role="alert">
        <p>스냅샷 조회 실패 · 보존<br>{{ state.error }}</p>
        <button type="button" class="button small" :disabled="busy" @click="read(vm)">다시 조회</button>
      </div>
      <template v-else-if="state.plan?.snapshots.length">
        <label class="inline-check">
          <input v-model="state.snapshots" type="checkbox" :disabled="busy"> 연결된 스냅샷 {{ state.plan.snapshots.length }}개 모두 삭제
        </label>
        <ul class="snapshot-ids"><li v-for="id in state.plan.snapshots" :key="id">{{ id }}</li></ul>
      </template>
      <p v-else class="muted">연결된 스냅샷이 없습니다.</p>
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
h3 { font-size: 14px; }
.snapshot-ids { max-height: 9rem; overflow: auto; overflow-wrap: anywhere; padding-left: 1.25rem; font-size: 12px; }
</style>
