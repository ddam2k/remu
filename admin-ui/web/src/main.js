import { createApp } from 'vue'
import { createRouter, createWebHistory } from 'vue-router'
import App from './App.vue'
import Dashboard from './pages/Dashboard.vue'
import Resources from './pages/Resources.vue'
import PortForwards from './pages/PortForwards.vue'
import VMs from './pages/VMs.vue'
import VMCreate from './pages/VMCreate.vue'
import Users from './pages/Users.vue'
import SSHKeys from './pages/SSHKeys.vue'
import Audit from './pages/Audit.vue'
import Storage from './pages/Storage.vue'
import Snapshots from './pages/Snapshots.vue'
import { auth, checkSession } from './api'
import './style.css'

const router = createRouter({
  history: createWebHistory(),
  routes: [
    { path: '/login', name: 'login', component: { template: '<div></div>' } },
    { path: '/', component: Dashboard },
    { path: '/operations', component: () => import('./pages/Operations.vue') },
    { path: '/assistant', component: () => import('./pages/Assistant.vue') },
    { path: '/vms', component: VMs },
    { path: '/vms/new', component: VMCreate },
    { path: '/vms/:id', component: () => import('./pages/VMDetail.vue') },
    { path: '/storage', component: Storage },
    { path: '/snapshots', component: Snapshots },
    { path: '/archives', component: () => import('./pages/Archives.vue') },
    { path: '/network-forwards/:id?', component: PortForwards },
    { path: '/ingresses', component: () => import('./pages/Ingress.vue') },
    { path: '/:resource(nodes|networks|routers|service-groups)', component: Resources },
    { path: '/:resource(nodes|networks|routers|service-groups)/:id', component: Resources },
    { path: '/settings/ssh-keys', component: SSHKeys },
    { path: '/settings/users', component: Users, meta: { adminOnly: true } },
    { path: '/settings/server', component: () => import('./pages/ServerSettings.vue'), meta: { adminOnly: true } },
    { path: '/settings/groups', component: () => import('./pages/Groups.vue') },
    { path: '/settings/tokens', component: () => import('./pages/Tokens.vue') },
    { path: '/catalog', component: () => import('./pages/Catalog.vue') },
    { path: '/settings/audit', component: Audit },
  ]
})
router.beforeEach(async to => {
  if (!auth.ready) await checkSession()
  if (!auth.user && to.path !== '/login') return '/login'
  if (auth.user && to.path === '/login') return '/'
  if (to.meta.adminOnly && auth.user?.role !== 'admin') return '/'
})
createApp(App).use(router).mount('#app')
