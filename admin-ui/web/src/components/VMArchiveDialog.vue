<script setup>
import { ref } from 'vue'
import { useRouter } from 'vue-router'
import { remu } from '../api'

const router = useRouter()
const dialog = ref(null), vm = ref(null), memo = ref(''), busy = ref(false), error = ref('')
function open(target) {
  vm.value = target
  memo.value = ''
  error.value = ''
  dialog.value.showModal()
}
async function archive() {
  busy.value = true
  error.value = ''
  try {
    await remu(`vms/${encodeURIComponent(vm.value.id)}/archive`, { method: 'POST', body: { memo: memo.value } })
    dialog.value.close()
    await router.push('/archives')
  } catch (e) { error.value = e.message }
  finally { busy.value = false }
}
defineExpose({ open })
</script>

<template>
  <dialog ref="dialog" class="modal" aria-labelledby="archive-title" @cancel="busy && $event.preventDefault()">
    <form @submit.prevent="archive">
      <h2 id="archive-title">VM 아카이브</h2>
      <p><strong>{{ vm?.display_name || vm?.name }}</strong>의 디스크, 설정 및 스냅샷을 Ceph에 백업합니다. 검증이 완료되면 기존 VM과 전용 스토리지를 삭제합니다.</p>
      <label>메모<textarea v-model="memo" rows="4" maxlength="4096" placeholder="백업 사유 또는 복원 시 참고 사항" :disabled="busy"></textarea></label>
      <p v-if="error" class="error-banner" role="alert">{{ error }}</p>
      <div class="actions end"><button class="button" type="button" :disabled="busy" @click="dialog.close()">취소</button><button class="primary" :disabled="busy">{{ busy ? '요청 중…' : '백업 및 아카이브' }}</button></div>
    </form>
  </dialog>
</template>
