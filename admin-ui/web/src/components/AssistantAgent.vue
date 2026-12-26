<script setup>
import { nextTick, ref, shallowRef, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { groupAccess, groupName, readScope } from '../api'
import { planRequest } from '../assistant'
import { adminMenus } from '../adminMenus'
import OperationCenter from './OperationCenter.vue'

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
const route = useRoute()
const router = useRouter()
const dialog = ref(null)
const input = ref(null)
const body = ref(null)
const examplesOpen = ref(false)
const menusOpen = ref(false)
const text = ref('')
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

function open() {
  dialog.value.showModal()
  input.value.select()
}

function close() {
  dialog.value?.close()
  clear()
  examplesOpen.value = false
  menusOpen.value = false
}

defineExpose({ open })
watch(text, clear, { flush: 'sync' })
watch([readScope, () => route.fullPath], () => {
  close()
  text.value = ''
}, { flush: 'sync' })

function choose(example) {
  text.value = example
  examplesOpen.value = false
  menusOpen.value = false
  input.value.focus()
}

async function submit() {
  if (busy.value || !text.value.trim()) return
  clear()
  examplesOpen.value = false
  menusOpen.value = false
  body.value.scrollTop = 0
  const current = revision
  busy.value = true
  try {
    const result = await planRequest(text.value.trim())
    if (current !== revision) return
    if (result.help) examplesOpen.value = true
    else if (result.navigate) {
      await router.push(result.link)
      if (current === revision) close()
    } else plan.value = result
  } catch (e) {
    if (current === revision) error.value = e.message
  } finally {
    busy.value = false
    await nextTick()
    if (dialog.value?.open) input.value.focus()
  }
}

async function execute() {
  if (busy.value || !plan.value?.execute) return
  const current = revision
  const action = plan.value
  plan.value = null
  body.value.scrollTop = 0
  busy.value = true
  try {
    await action.execute()
    if (current === revision) notice.value = action.title + ' 요청이 접수되었습니다.'
  } catch (e) {
    if (current === revision) error.value = e.message
  } finally {
    busy.value = false
    await nextTick()
    if (dialog.value?.open) input.value.focus()
  }
}
</script>

<template>
  <button type="button" class="launcher" aria-label="자연어 관리 에이전트" title="자연어 관리 에이전트"
    aria-haspopup="dialog" aria-controls="assistant-agent" @click="open">
    <span class="bot" aria-hidden="true"></span>
  </button>
  <dialog id="assistant-agent" ref="dialog" aria-labelledby="assistant-title" @cancel.prevent="close" @click.self="close">
    <header>
      <span class="bot" aria-hidden="true"></span>
      <h2 id="assistant-title">자연어 관리 에이전트</h2>
      <span v-if="groupAccess.enabled" class="badge">{{ groupAccess.selected ? groupName(groupAccess.selected) : '전체 그룹' }}</span>
      <button type="button" class="icon-button" aria-label="에이전트 닫기" @click="close">×</button>
    </header>
    <form class="command" @submit.prevent="submit">
      <input ref="input" v-model="text" aria-label="관리 요청" maxlength="300" autocomplete="off"
        placeholder="예시 · web1 VM 상태 알려줘" :disabled="busy" required autofocus>
      <button type="submit" class="primary" :disabled="busy || !text.trim()">{{ busy ? '처리 중…' : '요청 확인' }}</button>
    </form>
    <div ref="body" class="body">
      <div aria-live="polite">
        <p v-if="error" class="error-banner">{{ error }}</p>
        <p v-if="notice" class="success-banner">{{ notice }}</p>
        <section v-if="plan" class="result">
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
          <div v-if="plan.execute" class="actions end">
            <button type="button" class="button" @click="clear">취소</button>
            <button type="button" class="primary" @click="execute">{{ plan.title }} 실행</button>
          </div>
        </section>
      </div>
      <details :open="examplesOpen" @toggle="examplesOpen = $event.target.open">
        <summary>요청 예시</summary>
        <div class="examples">
          <button v-for="example in examples" :key="example" class="button small" :disabled="busy" @click="choose(example)">{{ example }}</button>
        </div>
      </details>
      <details :open="menusOpen" @toggle="menusOpen = $event.target.open">
        <summary>메뉴별 조회</summary>
        <div v-for="[section, menus] in adminMenus" :key="section" class="examples">
          <strong>{{ section }}</strong>
          <template v-for="[, label, , key] in menus" :key="key">
            <template v-if="key === 'storage'">
              <button class="button small" :disabled="busy" @click="choose(queries.storage)">스토리지 현황</button>
              <button class="button small" :disabled="busy" @click="choose('공유 폴더 목록')">공유 폴더</button>
              <button class="button small" :disabled="busy" @click="choose('ISO 목록')">ISO</button>
            </template>
            <button v-else-if="queries[key]" class="button small" :disabled="busy" @click="choose(queries[key])">{{ label }}</button>
          </template>
        </div>
      </details>
    </div>
  </dialog>
</template>

<style scoped>
.launcher {
  display: grid;
  place-items: center;
  width: 40px;
  height: 40px;
  flex-shrink: 0;
  color: #315fca;
  background: #edf3ff;
  border: 1px solid #d8e4ff;
  border-radius: 12px;
}
.launcher:hover { background: #dce8ff; }
.bot {
  position: relative;
  width: 22px;
  height: 17px;
  margin-top: 4px;
  flex-shrink: 0;
  border: 2px solid currentColor;
  border-radius: 7px;
}
.bot::before, .bot::after { content: ''; position: absolute; background: currentColor; }
.bot::before { width: 2px; height: 5px; left: 8px; top: -6px; }
.bot::after { width: 4px; height: 4px; left: 3px; top: 4px; border-radius: 50%; box-shadow: 8px 0; }
dialog {
  position: fixed;
  inset: 76px 24px auto auto;
  margin: 0;
  width: min(540px, calc(100% - 48px));
  max-height: calc(100dvh - 96px);
  overflow: hidden;
  padding: 0;
  border: 1px solid #dce4ed;
  border-radius: 16px;
  background: white;
  color: #1a2638;
  font-weight: 400;
  box-shadow: 0 18px 60px #10223738;
}
dialog[open] { display: flex; flex-direction: column; }
dialog::backdrop { background: #10223745; }
header { display: flex; align-items: center; gap: 10px; padding: 12px 18px; background: #f4f7ff; }
header .bot { color: #315fca; }
h2 { font-size: 16px; margin: 0; letter-spacing: -.4px; }
header .badge { min-width: 0; max-width: 30%; overflow: hidden; display: block; text-overflow: ellipsis; }
.icon-button { margin-left: auto; color: #546880; width: 34px; height: 34px; flex-shrink: 0; border-radius: 8px; }
.icon-button:hover { background: #e5edfb; }
.command { display: flex; gap: 8px; padding: 18px 18px 10px; }
.command input { flex: 1; min-width: 0; }
.command button { flex-shrink: 0; }
.body { overflow-y: auto; overscroll-behavior: contain; padding: 0 18px 10px; }
details { border-top: 1px solid #edf0f5; padding: 12px 0; }
summary { cursor: pointer; font-size: 13px; font-weight: 700; color: #40536b; }
.examples { display: flex; flex-wrap: wrap; gap: 8px; margin-top: 12px; }
.examples strong { flex-basis: 100%; font-size: 12px; }
.examples button { white-space: normal; text-align: left; }
.result { padding: 10px 0 16px; }
.result > .panel-head { padding: 0 0 12px; flex-wrap: wrap; }
.result > .panel-head a { margin-left: auto; }
.kv { padding: 0; }
.kv-row { flex-wrap: wrap; overflow-wrap: anywhere; font-size: 13px; }
.kv-row span { color: #546880; }
.kv-row strong { margin-left: auto; }
.result :deep(.metric) { padding: 12px; }
.result :deep(.metrics) { gap: 8px; margin-bottom: 12px; }
.result :deep(.panel-head) { flex-wrap: wrap; padding: 12px; }
.result :deep(.toolbar) { flex-wrap: wrap; padding: 12px; }
.result :deep(.operation-table) { min-width: 540px; }
@media (max-width: 700px) {
  dialog { inset: 12px 12px auto; width: auto; max-height: calc(100dvh - 24px); }
  header { gap: 8px; padding: 10px 14px; }
  .command { padding: 14px 14px 10px; }
  .body { padding-inline: 14px; }
  .command input { font-size: 16px; }
  .command button { padding-inline: 10px; }
  .kv-row { display: grid; gap: 4px; }
  .kv-row strong { margin-left: 0; text-align: left; }
}
@media (max-width: 360px) {
  header { gap: 6px; padding-inline: 10px; }
  header h2 { font-size: 14px; white-space: nowrap; }
}
@media (max-height: 420px) {
  dialog { top: 8px; max-height: calc(100dvh - 16px); }
}
</style>
