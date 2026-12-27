<script setup>
import { computed, onUnmounted, ref, watch } from 'vue'
import { canResource, remu, ownershipHeaders } from '../api'

const props = defineProps({ group: {type:Object, required:true} })
const emit = defineEmits(['refresh'])
const versions = ref([]), revisions = ref([]), operation = ref(null)
const selected = ref(''), error = ref(''), pending = ref(false)
const path = computed(() => 'service-groups/' + encodeURIComponent(props.group.name))
const manage = computed(() => canResource(props.group, 'manage'))
const phase = computed(() => ({
  preparing:'배포 준비', waiting_ready:'기존 VM 준비 대기', waiting_capacity:'자원 대기',
  starting:'새 VM 준비 중', draining:'기존 연결 종료 대기', paused:'일시 정지',
})[operation.value?.phase])
const active = computed(() => revisions.value.find(item => item.active))
const previous = computed(() => revisions.value.find(item => item.previous))
const target = computed(() => revisions.value.find(item => item.target))
const rollback = computed(() => operation.value ? active.value : previous.value)
let timer, sequence = 0
async function refresh() {
  const current = ++sequence
  const id = props.group.rollout_id
  try {
    const [history, images, job] = await Promise.all([
      remu(path.value + '/revisions'),
      manage.value ? remu('container-images', {headers:ownershipHeaders(props.group.group_id)}) : [],
      id ? remu(path.value + '/rollouts/' + id) : null,
    ])
    if (current !== sequence) return
    revisions.value = history
    versions.value = images.filter(item => item.resolved_image.architecture === 'amd64' &&
      item.group_id === (props.group.group_id || null))
    operation.value = job
    if (job && job.phase === 'complete') emit('refresh')
    else if (job) timer = setTimeout(() => emit('refresh'), 2500)
  } catch (e) { if (current === sequence) error.value = e.message }
}
watch(() => props.group, () => {clearTimeout(timer); refresh()}, {immediate:true})
onUnmounted(() => {sequence++; clearTimeout(timer)})

async function submit(action) {
  const body = {expected_generation:props.group.policy_generation}
  if (action === 'rollouts') body.image_version_id = selected.value
  if (action === 'rollback') {
    if (!confirm('리비전 ' + rollback.value.revision + '으로 복구할까요?')) return
    body.revision = rollback.value.revision
    if (operation.value) body.rollout_id = operation.value.rollout_id
  }
  pending.value = true; error.value = ''
  try {
    const key = crypto.randomUUID().replaceAll('-', '')
    await remu(path.value + '/' + action, {method:'POST',body,headers:{...ownershipHeaders(props.group.group_id),'Idempotency-Key':key}})
    selected.value = ''
    emit('refresh')
  } catch (e) {error.value = e.message}
  finally {pending.value = false}
}
</script>

<template>
  <section class="panel padded">
    <h2>서비스 배포</h2>
    <p v-if="active">활성 리비전 {{active.revision}} · {{active.resolved_image.requested}}</p>
    <p v-if="target">대상 리비전 {{target.revision}} · {{target.resolved_image.requested}} · {{target.ready}} / {{operation?.target_count ?? '—'}}대 준비</p>
    <p v-if="operation">{{phase}} · {{operation.rollout_id}}</p>
    <p v-if="operation?.error || error" class="error-banner">{{operation?.error || error}}</p>
    <div v-if="manage" class="actions">
      <template v-if="!group.rollout_id">
        <select v-model="selected" aria-label="배포할 이미지 버전">
          <option value="">이미지 버전 선택</option>
          <option v-for="v in versions" :key="v.image_version_id" :value="v.image_version_id">
            {{v.resolved_image.requested}} · {{v.resolved_image.manifest_digest.slice(7,19)}}
          </option>
        </select>
        <button class="primary" :disabled="!selected || pending" @click="submit('rollouts')">순차 배포</button>
      </template>
      <button v-if="operation?.phase==='paused'" class="button" :disabled="pending"
        @click="submit('rollouts/'+operation.rollout_id+'/retry')">재시도</button>
      <button v-if="rollback?.available && (!group.rollout_id || operation?.phase==='paused')"
        class="button" :disabled="pending" @click="submit('rollback')">리비전 {{rollback.revision}}으로 복구</button>
    </div>
    <div v-if="group.members?.length" class="muted">
      <p v-for="m in group.members" :key="m.vm_id">{{m.vm_id}} · 리비전 {{m.revision}} · {{m.draining?'연결 종료 대기':m.ready?'준비 완료':m.replacement_reason?'교체 중':m.unready_seconds!=null?'응답 대기 '+m.unready_seconds+'초':'대기'}}</p>
    </div>
  </section>
</template>
