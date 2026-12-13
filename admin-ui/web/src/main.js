import { createApp } from 'vue'
import { createRouter, createWebHistory } from 'vue-router'
import App from './App.vue'
import Dashboard from './pages/Dashboard.vue'
import Resources from './pages/Resources.vue'
import VMs from './pages/VMs.vue'
import VMDetail from './pages/VMDetail.vue'
import VMCreate from './pages/VMCreate.vue'
import Users from './pages/Users.vue'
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
    { path: '/vms', component: VMs },
    { path: '/vms/new', component: VMCreate },
    { path: '/vms/:id', component: VMDetail },
    { path: '/storage', component: Storage },
    { path: '/snapshots', component: Snapshots },
    { path: '/:resource(nodes|networks|routers|network-forwards|service-groups)', component: Resources },
    { path: '/:resource(nodes|networks|routers|network-forwards|service-groups)/:id', component: Resources },
    { path: '/settings/users', component: Users },
    { path: '/settings/audit', component: Audit },
  ]
})
router.beforeEach(async to => {
  if (!auth.ready) await checkSession()
  if (!auth.user && to.path !== '/login') return '/login'
  if (auth.user && to.path === '/login') return '/'
  if (to.path.startsWith('/settings/') && auth.user?.role !== 'admin') return '/'
})
createApp(App).use(router).mount('#app')
