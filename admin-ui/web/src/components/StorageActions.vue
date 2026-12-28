<script setup>
import { canResource } from '../api'
import MoreActions from './MoreActions.vue'
import ResourceShare from './ResourceShare.vue'

defineProps({ item: Object, kind: String, node: String, busy: Boolean })
defineEmits(['changed', 'remove'])
</script>

<template>
  <div class="actions storage-actions">
    <slot />
    <ResourceShare v-slot="{ label, open }" :kind="kind" :item="item" :node="node" @changed="$emit('changed')">
      <MoreActions v-if="label || $slots.more || canResource(item, 'delete')"
        small :label="(item.display_name || item.name) + ' 추가 작업'">
        <button v-if="label" class="button" type="button" @click="open">{{ label }}</button>
        <slot name="more" />
        <button v-if="canResource(item, 'delete')" class="danger" type="button" :disabled="busy"
          @click="$emit('remove')">삭제</button>
      </MoreActions>
    </ResourceShare>
  </div>
</template>

<style scoped>
.storage-actions { flex-wrap: nowrap; white-space: nowrap; }
</style>
