<script setup>
defineProps({ name: String, visibility: String })
</script>
<template>
  <div v-if="visibility==='public'" class="kv" role="status">
    <span>공개 목록에 표시될 정보</span>
    <strong>{{ name || '이름을 입력하세요' }}</strong>
    <span>설명 없음 (생성 후 공개 설명을 변경할 수 있습니다.)</span>
  </div>
</template>
