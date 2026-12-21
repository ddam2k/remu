<script setup>
import { computed, onMounted, ref } from 'vue'
import { request, groupAccess, cachedRequest } from '../api'
const resources=ref(cachedRequest('/catalog/resources')??[]), search=ref(''), error=ref('')
const filtered=computed(()=>resources.value.filter(item=>`${item.name} ${item.description} ${item.kind}`.toLowerCase().includes(search.value.toLowerCase())))
onMounted(async()=>{try{resources.value=await request('/catalog/resources')}catch(e){error.value=e.message}})
</script><template><div class="page-head"><div><h1>공개 리소스</h1><p>그룹에서 공개한 리소스 정보를 확인합니다.</p></div></div><p v-if="error" class="error-banner">{{error}}</p><section class="panel"><div class="toolbar"><input v-model="search" placeholder="이름, 설명, 종류 검색"></div><table><thead><tr><th>이름</th><th>종류</th><th>공개 권한</th><th>설명</th></tr></thead><tbody><tr v-for="(item,index) in filtered" :key="index"><td><RouterLink v-if="item.detail_url" :to="item.detail_url" @click="groupAccess.selected='';groupAccess.ownership='all'">{{item.name}}</RouterLink><span v-else>{{item.name}}</span></td><td>{{item.kind}}</td><td>{{item.public_use?'조회 + 사용':'조회'}}</td><td>{{item.description}}</td></tr></tbody></table><p v-if="!filtered.length" class="empty">공개된 리소스가 없습니다.</p></section></template>
