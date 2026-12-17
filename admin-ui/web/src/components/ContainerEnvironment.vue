<script setup>
const rows = defineModel({ type: Array, required: true })

function add() {
  rows.value.push({ key: Symbol(), name: '', value: '' })
}
</script>

<template>
  <div v-for="(row, index) in rows" :key="row.key" class="env-row">
    <label>이름<input v-model="row.name" autocomplete="off" spellcheck="false" placeholder="APP_MODE"></label>
    <label>값<textarea v-model="row.value" rows="1" autocomplete="off" spellcheck="false"></textarea></label>
    <button type="button" class="danger" :aria-label="`${row.name || index + 1} 환경 변수 삭제`" @click="rows.splice(index, 1)">삭제</button>
  </div>
  <button class="button" type="button" @click="add">+ 환경 변수 추가</button>
</template>

<style scoped>
.env-row { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 2fr) auto; align-items: end; gap: 8px; margin-bottom: 10px; }
.env-row label { margin: 0; }
.env-row textarea { display: block; }
</style>
