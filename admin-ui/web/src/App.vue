<script setup>
import { computed, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { auth, request } from './api'
import AccountMenu from './components/AccountMenu.vue'
import { cancelIsoUpload, dismissIsoUpload, isoUpload, isoUploadBusy } from './isoUpload'
import { dismissQCOW2Import, qcow2Import, qcow2ImportBusy } from './qcow2Import'

const route = useRoute(), router = useRouter()
const username = ref(''), password = ref(''), error = ref(''), busy = ref(false)
const accountNotice = ref('')
const contentScroll = ref(null)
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
const nav = [
  ['/', '대시보드', '◫'], ['/vms', '가상 머신', '▣'], ['/snapshots', '스냅샷', '◩'], ['/storage', '스토리지', '▥'], ['/nodes', '노드', '◇'],
  ['/networks', '네트워크', '◎'], ['/network-forwards', '포트 포워딩', '⇄'],
  ['/ingresses', '인그레스', '⇥'],
  ['/routers', '라우터', '⬡'], ['/service-groups', '서비스 그룹', '▤']
]
watch(() => route.fullPath, () => { error.value = ''; accountNotice.value = '' })
watch(() => route.path, () => contentScroll.value?.scrollTo(0, 0))
async function login() {
  busy.value = true; error.value = ''
  try { const result = await request('/auth/login', { method: 'POST', body: { username: username.value, password: password.value } }); auth.user = result.user; auth.csrf = result.csrf; password.value = ''; router.push('/') }
  catch (e) { error.value = e.message }
  finally { busy.value = false }
}
async function logout() { try { await request('/auth/logout', { method: 'POST' }) } finally { auth.user = null; auth.csrf = ''; router.push('/login') } }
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
    <aside class="sidebar">
      <RouterLink class="brand" to="/"><span class="brand-mark">r</span><span>remu<small>ADMIN CONSOLE</small></span></RouterLink>
      <div class="nav-label">WORKSPACE</div>
      <nav>
        <RouterLink v-for="item in nav" :key="item[0]" :to="item[0]" :class="{ active: route.path === item[0] || (item[0] !== '/' && route.path.startsWith(item[0] + '/')) }"><span class="nav-icon">{{ item[2] }}</span>{{ item[1] }}</RouterLink>
        <RouterLink class="mobile-ssh-keys" to="/settings/ssh-keys">SSH 키</RouterLink>
      </nav>
      <div class="sidebar-bottom">
        <div class="nav-label">SETTINGS</div>
        <nav>
          <RouterLink to="/settings/ssh-keys">SSH 키</RouterLink>
          <template v-if="auth.user.role === 'admin'">
            <RouterLink to="/settings/users">사용자 관리</RouterLink>
            <RouterLink to="/settings/audit">감사 기록</RouterLink>
          </template>
        </nav>
      </div>
    </aside>
    <main class="main">
      <div class="topbar">
        <div class="breadcrumb">REMU <span>/</span> {{ route.path === '/' ? '대시보드' : route.path.split('/').filter(Boolean).join(' / ') }}</div>
        <div class="top-right">
          <span class="cluster-indicator"><span class="live-dot"></span> 클러스터 관리 API</span>
          <AccountMenu @logout="logout" @password-changed="accountNotice = '비밀번호를 변경했습니다.'" />
        </div>
      </div>
      <div ref="contentScroll" class="content-scroll">
        <div class="content">
          <p v-if="accountNotice" class="success-banner" role="status">{{ accountNotice }}</p>
          <div v-if="isoUpload || qcow2Import" class="storage-transfers">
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
          <RouterView :key="route.path" />
        </div>
      </div>
    </main>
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
.cluster-indicator { display: flex; align-items: center; gap: 8px; }
.sidebar nav .mobile-ssh-keys {
  display: none;
}
@media (max-width: 1000px) {
  .sidebar { flex-basis: 200px; }
}
@media (max-width: 700px) {
  .shell { flex-direction: column; }
  .sidebar { flex-basis: auto; padding: 15px; }
  .topbar { padding: 0 18px; }
  .content { padding: 25px 16px; }
  .cluster-indicator { display: none; }
  .sidebar nav .mobile-ssh-keys {
    display: flex;
  }
}
</style>
