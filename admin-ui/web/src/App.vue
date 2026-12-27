<script setup>
import { computed, nextTick, onMounted, onUnmounted, ref, shallowRef, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { auth, request, groupAccess, loadGroups, finishGroupChoice, readScope } from './api'
import { adminMenus } from './adminMenus.js'
import AccountMenu from './components/AccountMenu.vue'
import AssistantAgent from './components/AssistantAgent.vue'
import PublicationPreview from './components/PublicationPreview.vue'
import { cancelIsoUpload, dismissIsoUpload, isoUpload, isoUploadBusy } from './isoUpload'
import { displayedContainerJobs, refreshContainerJobs, resetContainerJobs, dismissContainerJob, containerJobTerminal, containerJobText } from './containerJobs'
import { dismissQCOW2Import, qcow2Import, qcow2ImportBusy } from './qcow2Import'

const route = useRoute(), router = useRouter()
const username = ref(''), password = ref(''), error = ref(''), busy = ref(false)
const accountNotice = ref('')
const contentScroll = ref(null)
const narrowScreen = window.matchMedia('(max-width: 700px)')
const compactLayout = ref(narrowScreen.matches)
const sidebar = ref(null)
const menuOpen = ref(false)
const assistant = ref(null)
const groupChoice = ref(null)
watch([assistant, () => route.redirectedFrom?.path], ([agent, from]) => {
  if (from === '/assistant') agent?.open()
}, {flush:'post'})
watch(() => groupAccess.pending, pending => {
  if (pending) groupChoice.value?.showModal()
  else groupChoice.value?.close()
}, {flush:'post'})
const uploadMessage = computed(() => {
  const upload = isoUpload.value
  if (!upload) return ''
  return {
    uploading: upload.retrying ? '업로드 다시 시도 중' : '업로드 중',
    cancelling: '업로드 취소 중', registering: 'ISO 등록 중',
    complete: 'ISO 등록 완료', cancelled: '업로드 취소됨', failed: '업로드 실패',
    'cancel-failed': '임시 파일 정리 실패',
  }[upload.phase]
})
const qcow2Message = computed(() => ({
  uploading: 'QCOW2 업로드 중',
  converting: 'RAW 변환 중',
  complete: 'RAW 이미지 가져오기 완료',
  failed: 'QCOW2 가져오기 실패',
})[qcow2Import.value?.phase])
const navGroups = adminMenus
const activeNav = computed(() => {
  const items=navGroups.value.flatMap(group=>group[1])
  if((route.path==='/nodes'||route.path.startsWith('/nodes/'))&&route.query.gpu==='1')return items.find(item=>item[0]==='/nodes?gpu=1')
  return items.find(item=>route.path===item[0]||(item[0]!=='/'&&route.path.startsWith(item[0]+'/')))
})
const isNavActive = item => activeNav.value?.[0]===item[0]
const breadcrumbDetail = computed(() => route.path==='/vms/new'?'VM 생성':route.params.id?'상세':null)
const creatingVM = computed(() => route.path === '/vms/new')
// Keep the originating page mounted while the creation wizard is open.
const pageRoute = shallowRef(router.resolve('/vms'))
watch(router.currentRoute, current => {
  if (current.path !== '/vms/new') pageRoute.value = current
}, { immediate: true })
const scopeRevision = ref(0)
const routeKey = computed(() => pageRoute.value.path + '|' + scopeRevision.value)
const scrollPositions = new Map()
watch(() => route.fullPath, () => {
  error.value = ''
  accountNotice.value = ''
  closeMenu()
})
watch(routeKey, async (next, previous) => {
  if(previous && contentScroll.value) scrollPositions.set(previous,contentScroll.value.scrollTop)
  await nextTick()
  contentScroll.value?.scrollTo(0,scrollPositions.get(next)||0)
})
watch(readScope, () => {
  scopeRevision.value++
  closeMenu()
  scrollPositions.clear()
  resetContainerJobs()
  refreshContainerJobs()
})

function openMenu() {
  sidebar.value.showModal()
  menuOpen.value = true
}

function closeMenu() {
  if (!menuOpen.value) return
  sidebar.value?.close()
  menuOpen.value = false
}

function closeOnBackdrop(event) {
  if (menuOpen.value && event.clientX >= event.currentTarget.getBoundingClientRect().right) closeMenu()
}

function updateLayout(event) {
  closeMenu()
  compactLayout.value = event.matches
}

let groupRefresh, jobRefresh
onMounted(() => {
  narrowScreen.addEventListener('change', updateLayout)
  jobRefresh=setInterval(refreshContainerJobs,3000)
  refreshContainerJobs()
  groupRefresh=setInterval(()=>{if(auth.user)loadGroups()},10000)
})
onUnmounted(() => {narrowScreen.removeEventListener('change', updateLayout);clearInterval(groupRefresh);clearInterval(jobRefresh)})

async function login() {
  busy.value = true; error.value = ''
  try { const result = await request('/auth/login', { method: 'POST', body: { username: username.value, password: password.value } }); auth.user = result.user; auth.csrf = result.csrf; groupAccess.selected = ''; groupAccess.ownership='all'; await loadGroups(); password.value = ''; router.push('/') }
  catch (e) { error.value = e.message }
  finally { busy.value = false }
}
async function logout() { try { await request('/auth/logout', { method: 'POST' }) } finally { auth.user = null; auth.csrf = ''; groupAccess.groups=[];groupAccess.selected='';groupAccess.ownership='all';groupAccess.enabled=false;router.push('/login') } }
</script>

<template>
  <div v-if="!auth.ready" class="loading">연결 중…</div>
  <div v-else-if="!auth.user" class="login-shell">
    <div class="login-brand"><span class="brand-mark">r</span><span>remu<span class="muted">/admin</span></span></div>
    <form class="login-card" @submit.prevent="login">
      <div class="eyebrow">CLUSTER CONTROL</div><h1>다시 오신 것을<br>환영합니다.</h1>
      <p class="muted">클러스터 관리 콘솔에 로그인하세요.</p>
      <label>계정<input v-model="username" autocomplete="username" required autofocus></label>
      <label>비밀번호<input v-model="password" type="password" autocomplete="current-password" required></label>
      <p v-if="error" class="error">{{ error }}</p><button class="primary full" :disabled="busy">{{ busy ? '확인 중…' : '로그인' }}</button>
    </form>
    <div class="login-foot">remu virtual machine manager</div>
  </div>
  <div v-else class="shell">
    <component :is="compactLayout ? 'dialog' : 'aside'" id="workspace-menu" ref="sidebar" class="sidebar"
      aria-label="탐색 메뉴" @cancel.prevent="closeMenu" @click.self="closeOnBackdrop">
      <div class="sidebar-header">
        <RouterLink class="brand" to="/" @click="closeMenu"><span class="brand-mark">r</span><span>remu<small>ADMIN CONSOLE</small></span></RouterLink>
        <button v-if="compactLayout" type="button" class="drawer-close" aria-label="메뉴 닫기" autofocus @click="closeMenu">×</button>
      </div>
      <template v-for="[label,items] in navGroups" :key="label">
        <div class="nav-label">{{label}}</div>
        <nav :aria-label="label">
          <RouterLink v-for="item in items" :key="item[0]" :to="item[0]" :class="{active:isNavActive(item)}" @click="closeMenu"><span class="nav-icon" aria-hidden="true">{{item[2]}}</span>{{item[1]}}</RouterLink>
        </nav>
      </template>
    </component>
    <main class="main">
      <div class="topbar">
        <button v-if="compactLayout" type="button" class="button menu-toggle" aria-haspopup="dialog"
          aria-controls="workspace-menu" :aria-expanded="menuOpen" @click="openMenu">
          <span class="menu-icon" aria-hidden="true"></span>메뉴
        </button>
        <div class="breadcrumb"><RouterLink to="/">REMu</RouterLink><span>/</span><RouterLink v-if="activeNav" :to="activeNav[0]">{{activeNav[1]}}</RouterLink><template v-if="breadcrumbDetail"><span>/</span>{{breadcrumbDetail}}</template></div>
        <div class="top-right">
          <label v-if="groupAccess.enabled" class="group-selector" aria-label="그룹 선택"><select v-model="groupAccess.selected" aria-label="그룹 선택" :disabled="route.path==='/vms/new'" :title="route.path==='/vms/new'?'생성 화면에서 소유 그룹을 선택하세요.':undefined"><option value="">전체 그룹</option><option v-for="group in groupAccess.groups" :key="group.id" :value="group.id">{{group.name}}</option></select></label>
          <label v-if="groupAccess.enabled && /^\/(vms|storage|snapshots|networks|routers|network-forwards|ingresses|service-groups)$/.test(route.path)" class="group-selector"><select v-model="groupAccess.ownership" aria-label="리소스 소유 범위"><option value="all">모든 리소스</option><option value="mine">내 리소스</option><option value="group">그룹 리소스</option></select></label>
          <RouterLink class="cluster-indicator" to="/operations">작업 센터</RouterLink>
          <AssistantAgent ref="assistant" />
          <AccountMenu @logout="logout" @password-changed="accountNotice = '비밀번호를 변경했습니다.'" />
        </div>
      </div>
      <div ref="contentScroll" class="content-scroll">
        <div class="content">
          <p v-if="accountNotice" class="success-banner" role="status">{{ accountNotice }}</p>
          <div v-if="isoUpload || qcow2Import || displayedContainerJobs.length" class="storage-transfers">
            <section v-for="job in displayedContainerJobs" :key="job.id" class="panel storage-transfer" aria-label="컨테이너 작업 상태">
              <div class="storage-transfer-status"><strong>{{job.name}} · {{containerJobText(job)}}</strong><small>{{job.node}}</small><small v-if="job.error" :class="containerJobTerminal(job)?'error-banner':'muted'">{{job.error}}</small><small v-for="item in job.retained" :key="item">보존: {{item}}</small></div>
              <div v-if="!containerJobTerminal(job)" class="storage-transfer-progress"><progress></progress></div>
              <div class="actions storage-transfer-actions">
                <RouterLink v-if="job.kind==='deployment'" class="button small" :to="'/service-groups/'+encodeURIComponent(job.name)">서비스 그룹</RouterLink>
                <RouterLink v-if="job.state==='complete'&&job.vm_id" class="button small" :to="'/vms/'+job.vm_id">VM 보기</RouterLink>
                <RouterLink v-if="job.kind==='raw'&&job.state==='complete'" class="button small" :to="{path:'/storage',query:{node:job.node,kind:'raw',resource:job.raw_name}}">RAW 스토리지</RouterLink>
                <button v-if="containerJobTerminal(job)" class="button small" @click="dismissContainerJob(job)">닫기</button>
              </div>
            </section>
            <section v-if="isoUpload" class="panel storage-transfer" aria-label="ISO 업로드 상태">
              <div class="storage-transfer-status">
                <strong>{{ isoUpload.name }}</strong>
                <span role="status" :class="isoUpload.error ? 'error' : 'muted'">{{ uploadMessage }}<template v-if="isoUpload.error"> · {{ isoUpload.error }}</template></span>
              </div>
              <div v-if="isoUploadBusy" class="storage-transfer-progress">
                <progress :value="isoUpload.progress" max="100" aria-label="ISO 업로드 진행률"></progress>
                <span>{{ isoUpload.progress }}%</span>
              </div>
              <div class="actions storage-transfer-actions">
                <button v-if="isoUpload.phase === 'uploading'" type="button" class="danger small" @click="cancelIsoUpload">업로드 취소</button>
                <button v-else-if="isoUpload.phase === 'failed' || isoUpload.phase === 'cancel-failed'" type="button" class="danger small" @click="cancelIsoUpload">임시 파일 정리</button>
                <button v-if="!isoUploadBusy" type="button" class="button small" @click="dismissIsoUpload">닫기</button>
              </div>
            </section>
            <section v-if="qcow2Import" class="panel storage-transfer" aria-label="QCOW2 가져오기 상태">
              <div class="storage-transfer-status">
                <strong>{{ qcow2Import.name }} · {{ qcow2Import.node }}</strong>
                <span role="status" :class="qcow2Import.error ? 'error' : 'muted'">
                  {{ qcow2Message }}<template v-if="qcow2Import.error"> · {{ qcow2Import.error }}</template>
                </span>
              </div>
              <div v-if="qcow2ImportBusy" class="storage-transfer-progress">
                <template v-if="qcow2Import.phase === 'uploading'">
                  <progress :value="qcow2Import.progress" max="100" aria-label="QCOW2 업로드 진행률"></progress>
                  <span>{{ qcow2Import.progress }}%</span>
                </template>
                <progress v-else aria-label="RAW 변환 중"></progress>
              </div>
              <div v-if="route.path !== '/storage' || !qcow2ImportBusy" class="actions storage-transfer-actions">
                <RouterLink v-if="route.path !== '/storage'" class="button small" to="/storage">RAW 스토리지</RouterLink>
                <button v-if="!qcow2ImportBusy" type="button" class="button small" @click="dismissQCOW2Import">닫기</button>
              </div>
            </section>
          </div>
          <RouterView :route="pageRoute" :key="routeKey" />
          <RouterView v-if="creatingVM" key="vm-create" @open-assistant="assistant.open()" />
        </div>
      </div>
    </main>
    <dialog ref="groupChoice" class="modal" @cancel.prevent="finishGroupChoice(false)"><form v-if="groupAccess.pending" @submit.prevent="finishGroupChoice(true)">
      <h2>리소스 소유권</h2>
      <label>그룹 선택<select v-model="groupAccess.pending.group" required :disabled="!!groupAccess.selected"><option value="" disabled>그룹을 선택하세요</option><option v-for="group in groupAccess.groups" :key="group.id" :value="group.id">{{group.name}}</option></select></label>
      <label>공개 범위<select v-model="groupAccess.pending.visibility"><option value="private">개인 전용</option><option value="group">그룹 공유</option><option value="public">공개</option></select></label>
      <PublicationPreview :name="groupAccess.pending.name" :visibility="groupAccess.pending.visibility"/>
      <div class="actions end"><button class="button" type="button" @click="finishGroupChoice(false)">취소</button><button class="primary" :disabled="!groupAccess.pending.group">생성</button></div>
    </form></dialog>
  </div>
</template>

<style scoped>
.shell {
  display: flex;
  height: 100vh;
  height: 100dvh;
}
.sidebar {
  display: flex;
  flex: 0 0 248px;
  flex-direction: column;
  overflow-y: auto;
  background: #101f32;
  color: #d4deeb;
  padding: 28px 16px;
}
.sidebar-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
}
dialog.sidebar {
  position: fixed;
  inset: 0 auto 0 0;
  width: min(280px, calc(100% - 48px));
  height: 100%;
  height: 100dvh;
  max-width: none;
  max-height: none;
  margin: 0;
  border: 0;
  overscroll-behavior: contain;
  transform: translateX(-100%);
  transition: transform 220ms ease, display 220ms allow-discrete, overlay 220ms allow-discrete;
}
dialog.sidebar:not([open]) { display: none; }
dialog.sidebar[open] { transform: translateX(0); }
dialog.sidebar::backdrop {
  background: #1022378f;
  opacity: 0;
  transition: opacity 220ms ease, display 220ms allow-discrete, overlay 220ms allow-discrete;
}
dialog.sidebar[open]::backdrop { opacity: 1; }
@starting-style {
  dialog.sidebar[open] { transform: translateX(-100%); }
  dialog.sidebar[open]::backdrop { opacity: 0; }
}
@media (prefers-reduced-motion: reduce) {
  dialog.sidebar, dialog.sidebar::backdrop { transition: none; }
}
.drawer-close {
  flex-shrink: 0;
  width: 38px;
  height: 38px;
  border: 1px solid #2a3d53;
  border-radius: 8px;
  background: transparent;
  color: inherit;
  font-size: 24px;
  line-height: 1;
}
.drawer-close:hover { background: #1f3550; }
dialog.sidebar > .nav-label { margin-top: 28px; }
.main {
  display: flex;
  flex: 1;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
}
.topbar {
  position: relative;
  z-index: 4;
  height: 64px;
  display: flex;
  flex-shrink: 0;
  align-items: center;
  justify-content: space-between;
  background: #fff;
  border-bottom: 1px solid #e5eaf0;
  padding: 0 36px;
  color: #66778e;
  font-size: 11px;
  letter-spacing: 1.1px;
  font-weight: 800;
}
.content-scroll {
  flex: 1;
  overflow: auto;
}
.content {
  max-width: 1500px;
  padding: 38px 42px 80px;
  margin: auto;
}
.breadcrumb { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.top-right { flex-shrink: 0; gap: 16px; }
.group-selector { margin: 0; min-width: 0; }
.group-selector select { margin: 0; max-width: min(180px, 15vw); }
.cluster-indicator { display: flex; align-items: center; gap: 8px; }
.menu-toggle { flex-shrink: 0; min-height: 40px; padding-inline: 10px; }
.menu-icon {
  width: 14px;
  height: 2px;
  border-radius: 1px;
  background: currentColor;
  box-shadow: 0 -4px currentColor, 0 4px currentColor;
}
@media (max-width: 1000px) {
  .sidebar { flex-basis: 200px; }
  .topbar { padding-inline: 18px; gap: 8px; }
  .top-right { gap: 8px; }
  .group-selector select { max-width: 135px; }
}
@media (max-width: 850px) {
  .top-right :deep(.account-name) { display: none; }
  .top-right :deep(.account-toggle) { padding-inline: 0; }
}
@media (max-width: 700px) {
  .topbar { height: auto; padding: 8px 16px; }
  .top-right { gap: 6px; max-width: 100%; margin-left: auto; flex-wrap: nowrap; }
  .group-selector select { padding-inline: 6px; }
  .breadcrumb { flex: 1; }
  .content { padding: 25px 16px; }
  .cluster-indicator { display: none; }
}
@media (max-width: 480px) {
  .top-right:has(.group-selector) { width: 100%; }
  .group-selector { flex: 1; }
  .top-right .group-selector select { max-width: 100%; }
}
</style>
