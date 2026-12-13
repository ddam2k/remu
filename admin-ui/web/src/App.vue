<script setup>
import { ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { auth, request } from './api'

const route = useRoute(), router = useRouter()
const username = ref(''), password = ref(''), error = ref(''), busy = ref(false)
const nav = [
  ['/', '대시보드', '◫'], ['/vms', '가상 머신', '▣'], ['/snapshots', '스냅샷', '◩'], ['/storage', '스토리지', '▥'], ['/nodes', '노드', '◇'],
  ['/networks', '네트워크', '◎'], ['/network-forwards', '포트 포워딩', '⇄'],
  ['/routers', '라우터', '⬡'], ['/service-groups', '서비스 그룹', '▤']
]
watch(() => route.fullPath, () => { error.value = '' })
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
      <nav><RouterLink v-for="item in nav" :key="item[0]" :to="item[0]" :class="{ active: route.path === item[0] || (item[0] !== '/' && route.path.startsWith(item[0] + '/')) }"><span class="nav-icon">{{ item[2] }}</span>{{ item[1] }}</RouterLink></nav>
      <div class="sidebar-bottom"><div class="nav-label">SETTINGS</div><nav v-if="auth.user.role === 'admin'"><RouterLink to="/settings/users">사용자 관리</RouterLink><RouterLink to="/settings/audit">감사 기록</RouterLink></nav><div class="profile"><div class="avatar">{{ auth.user.display_name[0] }}</div><div><strong>{{ auth.user.display_name }}</strong><small>{{ auth.user.role }}</small></div><button class="text-button" title="로그아웃" @click="logout">↗</button></div></div>
    </aside>
    <main class="main"><div class="topbar"><div class="breadcrumb">REMU <span>/</span> {{ route.path === '/' ? '대시보드' : route.path.split('/').filter(Boolean).join(' / ') }}</div><div class="top-right"><span class="live-dot"></span> 클러스터 관리 API</div></div><div class="content"><RouterView :key="route.path" /></div></main>
  </div>
</template>
