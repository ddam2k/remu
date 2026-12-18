<script setup>
import { onMounted,ref } from 'vue'
import { request } from '../api'
const events=ref([]),error=ref('')
async function load(){try{events.value=await request('/audit');error.value=''}catch(e){error.value=e.message}}
onMounted(load)
</script>
<template><div class="page-head"><div><div class="eyebrow">SECURITY</div><h1>감사 기록</h1><p>최근 관리 작업 300건을 확인합니다.</p></div><button class="button" @click="load">↻ 새로고침</button></div><p v-if="error" class="error-banner">{{error}}</p><section class="panel"><div class="table-scroll"><table><thead><tr><th>시각</th><th>계정</th><th>작업</th><th>자원</th><th>결과</th><th>변경 내용</th></tr></thead><tbody><tr v-for="e in events" :key="e.id"><td>{{e.at}}</td><td>{{e.username||'—'}}</td><td>{{e.action}}</td><td class="mono">{{e.resource}}</td><td>{{e.result}}</td><td><details v-if="e.before||e.after||e.request_id"><summary>{{e.request_id?e.request_id.slice(0,12):'상세'}}</summary><small v-if="e.group_id">그룹 {{e.group_id}}</small><small v-if="e.target_group_id">대상 그룹 {{e.target_group_id}}</small><small v-if="e.service_id">서비스 {{e.service_id}}</small><div v-if="e.before"><strong>변경 전</strong><pre>{{JSON.stringify(e.before,null,2)}}</pre></div><div v-if="e.after"><strong>변경 후</strong><pre>{{JSON.stringify(e.after,null,2)}}</pre></div></details><span v-else>—</span></td></tr></tbody></table></div><div v-if="!events.length" class="empty">기록이 없습니다.</div></section></template>
