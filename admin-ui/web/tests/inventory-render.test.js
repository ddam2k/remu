import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { createServer } from 'vite'
import { createSSRApp, onServerPrefetch } from 'vue'
import { renderToString } from 'vue/server-renderer'
import { createMemoryHistory, createRouter } from 'vue-router'
import assert from 'node:assert/strict'

test('render inventory failure, empty success, partial metrics and locked stale actions', async t => {
  const vite = await createServer({
    root:fileURLToPath(new URL('..', import.meta.url)),
    server:{middlewareMode:true, hmr:false, watch:null},
    optimizeDeps:{noDiscovery:true},
  })
  t.after(() => vite.close())
  const { auth } = await vite.ssrLoadModule('/src/api.js')
  auth.user = {principal:'tester', role:'admin'}
  let reply = 503
  t.mock.method(globalThis, 'fetch', async path => {
    if (path.endsWith('vms')) return reply === 503 ? Response.json({error:'503'}, {status:503}) : Response.json(reply)
    return Response.json(path.endsWith('/status') ? {vms:3} : [])
  })
  const router = createRouter({
    history:createMemoryHistory(), routes:[{path:'/:pathMatch(.*)*', component:{render:()=>null}}],
  })
  await router.push('/vms')
  async function render(name) {
    const {default:page} = await vite.ssrLoadModule('/src/' + name + '.vue')
    // Run the page's normal initial read before rendering, without installing polling timers.
    const app = createSSRApp({...page, setup(props, ctx) {
      const bindings = page.setup(props, ctx)
      onServerPrefetch(bindings.load)
      return bindings
    }})
    app.use(router)
    return (await renderToString(app)).replace(/<[^>]*>/g,' ').replace(/\s+/g,' ')
  }
  const dashboard = await render('pages/Dashboard')
  assert.match(dashboard, /VM 현황 조회 실패/)
  assert.match(dashboard, /가상 머신 3/)
  assert.doesNotMatch(dashboard, /등록된 VM이 없습니다|실제 CPU 사용량 0/)
  const failed = await render('pages/VMs')
  assert.match(failed, /불러오지 못했습니다/)
  assert.doesNotMatch(failed, /조건에 맞는 VM|등록된 VM이 없습니다/)
  assert.match(await render('components/OperationCenter'), /일부 작업 상태 확인 불가/)
  reply = []
  assert.match(await render('pages/VMs'), /등록된 VM이 없습니다/)
  reply = [{id:'vm-A',name:'vm-A',state:'running',memory_used_bytes:11}, {id:'vm-B',name:'vm-B',state:'running'}]
  assert.match(await render('pages/Dashboard'), /1\/2대 집계/)
  reply = 503
  const stale = await render('pages/VMs')
  assert.match(stale, /마지막 조회/)
  assert.match(stale, /상태 확인 필요/)
  assert.doesNotMatch(stale, /콘솔|재부팅/)
})
