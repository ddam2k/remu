<script setup>
import { computed, nextTick, ref, watch } from 'vue'
import { isNavigationFailure, NavigationFailureType, useRoute, useRouter } from 'vue-router'
import { groupAccess, groupName, readScope } from '../api'
import { planRequest } from '../assistant'
import OperationCenter from './OperationCenter.vue'

const route = useRoute()
const router = useRouter()
const dialog = ref(null)
const input = ref(null)
const log = ref(null)
const visible = ref(false)
const text = ref('')
const turns = ref([])
const latest = computed(() => turns.value.at(-1))
const busy = computed(() => Boolean(latest.value?.pending))

async function scrollToLatest() {
  await nextTick()
  if (visible.value && log.value) log.value.scrollTop = log.value.scrollHeight
}

function open() {
  dialog.value.showModal()
  visible.value = true
  scrollToLatest()
}

function cancel() {
  const turn = latest.value
  if (turn?.pending !== 'reading' && !turn?.plan?.execute) return
  turn.pending = ''
  if (turn.plan) turn.plan.execute = null
  turn.message = '요청을 취소했습니다.'
  if (visible.value) input.value.focus()
}

function close() {
  cancel()
  visible.value = false
  dialog.value?.close()
}

function reset() {
  turns.value = []
  text.value = ''
  if (visible.value) input.value.focus()
}

defineExpose({ open })
watch(() => route.fullPath, close, { flush: 'sync' })
watch(readScope, () => {
  close()
  reset()
}, { flush: 'sync' })

async function submit() {
  if (busy.value || !text.value.trim()) return
  cancel()
  turns.value.push({
    request: text.value.trim(),
    pending: 'reading',
    plan: null,
    message: '',
    error: '',
  })
  const turn = latest.value
  text.value = ''
  scrollToLatest()
  try {
    const result = await planRequest(turn.request)
    if (turn !== latest.value || turn.pending !== 'reading') return
    turn.pending = ''
    if (result.navigate) {
      const failure = await router.push(result.link)
      if (isNavigationFailure(failure, NavigationFailureType.duplicated)) {
        turn.message = '현재 ' + result.title + ' 화면에 있습니다.'
        close()
      } else {
        turn.message = failure ? '화면 이동을 취소했습니다.' : result.title + ' 화면을 열었습니다.'
      }
    } else if (result.message) {
      turn.message = result.message
    } else {
      turn.plan = result
    }
  } catch (e) {
    if (turn === latest.value && !turn.message) turn.error = e.message
  } finally {
    turn.pending = ''
    scrollToLatest()
  }
}

async function execute(turn) {
  if (turn !== latest.value || busy.value || !turn.plan?.execute) return
  const { execute, title } = turn.plan
  turn.plan.execute = null
  turn.pending = 'executing'
  try {
    await execute()
    turn.message = title + ' 요청이 접수되었습니다.'
  } catch (e) {
    turn.error = e.message
  } finally {
    turn.pending = ''
    scrollToLatest()
    if (visible.value) input.value.focus()
  }
}
</script>

<template>
  <button type="button" class="launcher" aria-label="에이전트" title="에이전트"
    aria-haspopup="dialog" aria-controls="assistant-agent" @click="open">
    <span class="bot" aria-hidden="true"></span>
  </button>
  <dialog id="assistant-agent" ref="dialog" aria-labelledby="assistant-title" @cancel.prevent="close" @click.self="close">
    <header>
      <span class="bot" aria-hidden="true"></span>
      <h2 id="assistant-title">에이전트</h2>
      <span v-if="groupAccess.enabled" class="badge">{{ groupAccess.selected ? groupName(groupAccess.selected) : '전체 그룹' }}</span>
      <button v-if="turns.length" type="button" class="button small" :disabled="busy" @click="reset">새 대화</button>
      <button type="button" class="icon-button" aria-label="에이전트 닫기" @click="close">×</button>
    </header>
    <div ref="log" class="chat" role="log" aria-label="대화 내용">
      <div class="reply">
        <span class="avatar" aria-hidden="true"><span class="bot"></span></span>
        <p class="bubble">어떤 작업을 도와드릴까요?</p>
      </div>
      <template v-for="(turn, index) in turns" :key="index">
        <p class="bubble user-message">{{ turn.request }}</p>
        <div class="reply">
          <span class="avatar" aria-hidden="true"><span class="bot"></span></span>
          <div class="bubble" :class="{ 'result-bubble': turn.plan }">
            <section v-if="turn.plan" class="result">
              <div class="panel-head">
                <h3>{{ turn.plan.title }}</h3>
                <span v-if="turn.plan.execute" class="badge warn">실행 전 확인</span>
                <RouterLink v-if="turn.plan.link" :to="turn.plan.link">{{ turn.plan.editor ? '입력 양식 열기' : '메뉴 열기' }}</RouterLink>
              </div>
              <div v-if="turn.plan.operationStatus" class="operations">
                <OperationCenter v-if="visible && turn === latest" compact :status="turn.plan.operationStatus" />
              </div>
              <p v-else-if="!turn.plan.rows.length && (!turn.plan.link || turn.plan.empty)" class="empty">조회된 자원이 없습니다.</p>
              <div v-else-if="turn.plan.rows.length" class="kv">
                <div v-for="([label, value], row) in turn.plan.rows" :key="row" class="kv-row">
                  <span>{{ label }}</span><strong>{{ value }}</strong>
                </div>
              </div>
              <div v-if="turn.plan.execute" class="actions end">
                <button type="button" class="button" @click="cancel">취소</button>
                <button type="button" class="primary" @click="execute(turn)">{{ turn.plan.title }} 실행</button>
              </div>
            </section>
            <p v-if="turn.pending" class="pending">{{ turn.pending === 'reading' ? '요청을 확인하고 있어요…' : '실행 중…' }}</p>
            <p v-if="turn.error" class="error">{{ turn.error }}</p>
            <p v-if="turn.message" class="message">{{ turn.message }}</p>
          </div>
        </div>
      </template>
    </div>
    <form class="command" @submit.prevent="submit">
      <input ref="input" v-model="text" aria-label="메시지" maxlength="300" autocomplete="off"
        placeholder="메시지를 입력하세요" :readonly="busy" required autofocus>
      <button type="submit" class="primary" :disabled="busy || !text.trim()">전송</button>
    </form>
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
  width: min(480px, calc(100% - 48px));
  height: min(630px, calc(100dvh - 96px));
  max-height: none;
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
header { display: flex; align-items: center; gap: 10px; padding: 12px 18px; border-bottom: 1px solid #e5eaf0; }
header .bot, .avatar { color: #315fca; }
h2 { font-size: 16px; margin: 0; letter-spacing: -.4px; }
header .badge { min-width: 0; max-width: 30%; overflow: hidden; display: block; text-overflow: ellipsis; font-size: 11px; }
header .button { flex-shrink: 0; }
.icon-button { color: #546880; width: 34px; height: 34px; flex-shrink: 0; border-radius: 8px; }
header button:first-of-type { margin-left: auto; }
.icon-button:hover { background: #e5edfb; }
.chat {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  gap: 16px;
  overflow-y: auto;
  overscroll-behavior: contain;
  padding: 20px 18px;
  background: #f5f7fb;
}
.reply { display: flex; align-items: flex-start; gap: 9px; }
.avatar {
  display: grid;
  place-items: center;
  width: 34px;
  height: 34px;
  flex-shrink: 0;
  background: #e4edff;
  border-radius: 11px;
}
.avatar .bot { transform: scale(.8); }
.bubble {
  min-width: 0;
  margin: 0;
  padding: 12px 15px;
  border: 1px solid #e5eaf0;
  border-radius: 5px 16px 16px;
  background: white;
  color: #27384e;
  font-size: 14px;
  line-height: 1.55;
  overflow-wrap: anywhere;
}
.bubble p { margin: 0; }
.result-bubble { flex: 1; }
.user-message {
  max-width: 85%;
  align-self: flex-end;
  background: #3869d8;
  color: white;
  border: none;
  border-radius: 16px 5px 16px 16px;
}
.pending { color: #66778e; }
.result + p { padding-top: 10px; }
.result > .panel-head { padding: 0; border: 0; flex-wrap: wrap; gap: 8px; }
.result h3 { margin: 0; font-size: 14px; }
.result > .panel-head a { margin-left: auto; }
.result .empty { padding: 12px 0 0; }
.kv, .operations { margin-top: 8px; max-height: 35dvh; overflow-y: auto; }
.kv { padding: 0; }
.kv-row { flex-wrap: wrap; font-size: 13px; padding: 8px 0; }
.kv-row:last-child { border-bottom: 0; }
.kv-row span { color: #546880; min-width: 0; }
.kv-row strong { margin-left: auto; }
.actions.end { margin-top: 8px; }
.result :deep(.metric) { padding: 12px; }
.result :deep(.metrics) { gap: 8px; margin: 12px 0; }
.result :deep(.panel .panel-head) { flex-wrap: wrap; padding: 12px; }
.result :deep(.toolbar) { flex-wrap: wrap; padding: 12px; }
.result :deep(.operation-table) { min-width: 540px; }
.command { display: flex; gap: 8px; padding: 14px 18px; border-top: 1px solid #e5eaf0; }
.command input { flex: 1; min-width: 0; font-size: 14px; border-radius: 12px; }
.command button { flex-shrink: 0; border-radius: 12px; font-size: 13px; }
@media (max-width: 700px) {
  dialog { inset: 12px 12px auto; width: auto; height: calc(100dvh - 24px); }
  header { gap: 8px; padding: 10px 14px; }
  .command, .chat { padding-inline: 14px; }
  .command input { font-size: 16px; }
  .kv-row { display: grid; gap: 4px; }
  .kv-row strong { margin-left: 0; text-align: left; }
}
@media (max-width: 360px) {
  header { gap: 6px; padding-inline: 10px; }
  header h2 { font-size: 14px; white-space: nowrap; }
  .chat { padding-inline: 10px; }
  .bubble { padding: 10px 12px; }
}
@media (max-height: 420px) {
  dialog { top: 8px; height: calc(100dvh - 16px); }
  header, .command { padding-block: 6px; }
}
</style>
