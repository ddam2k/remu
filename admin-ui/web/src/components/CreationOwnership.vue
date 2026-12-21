<script setup>
import { ref, watch } from 'vue'
import { groupAccess, request } from '../api'
import QuotaSummary from './QuotaSummary.vue'
import PublicationPreview from './PublicationPreview.vue'

const props = defineProps({ requested:Object, name:String })
const group = defineModel('group', {type:String, required:true})
const visibility = defineModel('visibility', {type:String, required:true})
const quota = ref(null), error = ref('')
watch([group, () => Boolean(props.requested)], async ([id, hasDemand], _, onCleanup) => {
  quota.value = null
  error.value = ''
  if (!groupAccess.enabled || !id || !hasDemand) return
  const controller = new AbortController()
  onCleanup(() => controller.abort())
  try {
    const result = await request(`/groups/${encodeURIComponent(id)}/quota`, {signal:controller.signal})
    if (!controller.signal.aborted) quota.value = result
  } catch (cause) {
    if (!controller.signal.aborted) error.value = cause.message
  }
}, {immediate:true})
</script>
<template>
  <section v-if="groupAccess.enabled">
    <div class="field-grid">
      <label>소유 그룹<select v-model="group" required :disabled="!!groupAccess.selected"><option value="">그룹 선택</option><option v-for="item in groupAccess.groups" :key="item.id" :value="item.id">{{item.name}}</option></select></label>
      <label>공개 범위<select v-model="visibility"><option value="private">개인 전용</option><option value="group">그룹 공유</option><option value="public">공개</option></select></label>
    </div>
    <QuotaSummary v-if="props.requested" :quota="quota" :requested="props.requested"/>
    <PublicationPreview :name="props.name" :visibility="visibility"/>
    <p v-if="error" class="error-banner">{{ error }}</p>
  </section>
</template>
