<script setup>
import { ref, shallowRef, watch } from 'vue'
import { useRouter } from 'vue-router'
import { auth, groupAccess } from '../api'
import { planRequest } from '../assistant'
import { adminMenus } from '../adminMenus'
import OperationCenter from '../components/OperationCenter.vue'

const examples = [
  '클러스터 상태 보여줘',
  '실행 중인 VM 목록',
  'web1 VM 상태 알려줘',
  '노드 host1의 RAW 디스크 목록',
  'web1 메모리를 4GB로 변경해줘',
  '노드 host1에 VM web1 CPU 2개 메모리 4GB 디스크 20GB 생성',
  '노드 host1에 VM web1 CPU 2개 메모리 4GB 부팅 디스크 base1로 생성해줘',
  '노드 host1에 RAW 디스크 data 20GB 생성',
  'RBD 디스크 data 40GB로 확장해줘',
  'web1 전체 스냅샷 생성',
  '서비스 그룹 api1 리플리카 3대로 변경',
  'LAN dev 10.42.20.0/24 생성',
  '실패한 작업 목록',
  '사용 가능한 GPU 장치 보여줘',
]
const queries = {
  dashboard:'클러스터 상태 보여줘', operations:'작업 센터 현황', vm:'VM 목록', service:'서비스 그룹 상태',
  storage:'스토리지 현황', snapshot:'스냅샷 목록', archive:'아카이브 목록', network:'LAN 목록',
  forward:'포트 포워딩 상태', ingress:'인그레스 규칙 조회', router:'라우터 목록', node:'노드 목록',
  gpu:'GPU 장치 목록', group:'그룹 목록', server:'서버 설정 조회', user:'사용자 목록',
  catalog:'공개 리소스 목록', audit:'감사 기록 조회', ssh:'SSH 키 목록', token:'API 토큰 목록',
}
const text = ref('')
const router = useRouter()
const plan = shallowRef(null)
const busy = ref(false)
const error = ref('')
const notice = ref('')
let revision = 0

function clear() {
  revision++
  plan.value = null
  error.value = ''
  notice.value = ''
}

watch([text, () => auth.csrf, () => groupAccess.enabled, () => groupAccess.selected], clear, { flush: 'sync' })

async function submit() {
  if (busy.value || !text.value.trim()) return
  clear()
  const current = revision
  busy.value = true
  try {
    const result = await planRequest(text.value.trim())
    if (current !== revision) return
    if (result.navigate) await router.push(result.link)
    else plan.value = result
  } catch (e) {
    if (current === revision) error.value = e.message
  } finally {
    busy.value = false
  }
}

async function execute() {
  if (busy.value || !plan.value?.execute) return
  const current = revision
  const action = plan.value
  plan.value = null
  busy.value = true
  try {
    await action.execute()
    if (current === revision) notice.value = action.title + ' 요청이 접수되었습니다.'
  } catch (e) {
    if (current === revision) error.value = e.message
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <div class="page-head">
    <div>
      <h1>자연어 관리</h1>
      <p>관리 메뉴를 열거나 자원을 조회하고, 생성·변경 내용을 확인한 뒤 실행하세요.</p>
    </div>
  </div>
  <section class="panel padded">
    <form class="command" @submit.prevent="submit">
      <label>관리 요청
        <input v-model="text" maxlength="300" autocomplete="off" placeholder="예시 · web1 VM 상태 알려줘" :disabled="busy" required>
      </label>
      <button class="primary" :disabled="busy || !text.trim()">{{ busy ? '처리 중…' : '요청 확인' }}</button>
    </form>
    <details>
      <summary>요청 예시</summary>
      <div class="examples">
        <button v-for="example in examples" :key="example" class="button small" :disabled="busy" @click="text = example">{{ example }}</button>
      </div>
    </details>
    <details>
      <summary>메뉴별 조회</summary>
      <div v-for="[section, menus] in adminMenus" :key="section" class="examples">
        <strong>{{ section }}</strong>
        <template v-for="[, label, , key] in menus" :key="key">
          <template v-if="key === 'storage'">
            <button class="button small" :disabled="busy" @click="text = queries.storage">스토리지 현황</button>
            <button class="button small" :disabled="busy" @click="text = '공유 폴더 목록'">공유 폴더</button>
            <button class="button small" :disabled="busy" @click="text = 'ISO 목록'">ISO</button>
            <button v-if="groupAccess.enabled" class="button small" :disabled="busy" @click="text = '부팅 아티팩트 목록'">부팅 아티팩트</button>
          </template>
          <button v-else-if="queries[key]" class="button small" :disabled="busy" @click="text = queries[key]">{{ label }}</button>
        </template>
      </div>
    </details>
  </section>
  <div aria-live="polite">
    <p v-if="error" class="error-banner">{{ error }}</p>
    <p v-if="notice" class="success-banner">{{ notice }}</p>
    <section v-if="plan" class="panel padded result">
      <div class="panel-head">
        <h2>{{ plan.title }}</h2>
        <span v-if="plan.execute" class="badge warn">실행 전 확인</span>
        <RouterLink v-if="plan.link" :to="plan.link">{{ plan.editor ? '입력 양식 열기' : '메뉴 열기' }}</RouterLink>
      </div>
      <OperationCenter v-if="plan.operationStatus" compact :status="plan.operationStatus" />
      <p v-else-if="!plan.rows.length && (!plan.link || plan.empty)" class="empty">조회된 자원이 없습니다.</p>
      <div v-else-if="plan.rows.length" class="kv">
        <div v-for="([label, value], index) in plan.rows" :key="index" class="kv-row">
          <span>{{ label }}</span><strong>{{ value }}</strong>
        </div>
      </div>
      <div v-if="plan.execute" class="actions">
        <button class="button" @click="clear">취소</button>
        <button class="primary" @click="execute">{{ plan.title }} 실행</button>
      </div>
    </section>
  </div>
</template>

<style scoped>
.command { display: flex; align-items: end; gap: 12px; }
.command label { flex: 1; min-width: 0; margin: 0; }
details, .result, .actions, .error-banner, .success-banner { margin-top: 16px; }
summary { cursor: pointer; }
.examples { display: flex; flex-wrap: wrap; gap: 8px; margin-top: 12px; }
.examples strong { align-self: center; min-width: 72px; font-size: 12px; }
.examples button { white-space: normal; height: auto; text-align: left; }
.kv-row { flex-wrap: wrap; overflow-wrap: anywhere; }
@media (max-width: 700px) {
  .command { flex-direction: column; align-items: stretch; }
}
</style>
