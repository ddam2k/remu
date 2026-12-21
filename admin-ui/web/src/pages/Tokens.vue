<script setup>
import { onMounted, ref } from 'vue'
import { request, cachedRequest } from '../api'
const tokens=ref(cachedRequest('/auth/tokens')??[]),name=ref(''),days=ref(30),secret=ref(''),error=ref('')
async function load(){try{tokens.value=await request('/auth/tokens')}catch(e){error.value=e.message}}
async function create(){try{const token=await request('/auth/tokens',{method:'POST',body:{name:name.value,days:days.value}});secret.value=token.token;name.value='';await load()}catch(e){error.value=e.message}}
async function revoke(id){try{await request('/auth/tokens/'+id,{method:'DELETE'});await load()}catch(e){error.value=e.message}}
onMounted(load)
</script><template><div class="page-head"><div><h1>API 토큰</h1><p>Remu CLI 및 사용자 API 인증용 개인 토큰을 관리합니다.</p></div></div><p v-if="error" class="error-banner">{{error}}</p><section class="panel padded"><form class="field-grid" @submit.prevent="create"><label>토큰 이름<input v-model="name" required maxlength="100"></label><label>만료 (일)<input v-model.number="days" type="number" min="1" max="365" required></label><button class="primary">토큰 발급</button></form><p v-if="secret" class="success-banner">새 토큰은 한 번만 표시됩니다. <code>{{secret}}</code> <button class="button small" @click="secret=''">닫기</button></p></section><section class="panel"><table><thead><tr><th>이름</th><th>만료</th><th>작업</th></tr></thead><tbody><tr v-for="t in tokens" :key="t.id"><td>{{t.name}}</td><td>{{new Date(t.expires_at*1000).toLocaleString()}}</td><td><button class="danger small" @click="revoke(t.id)">회수</button></td></tr></tbody></table></section></template>
