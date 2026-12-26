import test from 'node:test'
import assert from 'node:assert/strict'
import { fileURLToPath } from 'node:url'
import { createServer } from 'vite'
import { createSSRApp, effectScope, nextTick, reactive, ssrContextKey } from 'vue'

test('refreshing VM metrics keeps the process report and its polling timer', async t => {
  const vite = await createServer({
    root: fileURLToPath(new URL('..', import.meta.url)),
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  })
  t.after(() => vite.close())
  const { default: page } = await vite.ssrLoadModule('/src/components/VMProcesses.vue')
  const app = createSSRApp({}).provide(ssrContextKey, {})
  const scope = effectScope()
  t.after(() => scope.stop())
  globalThis.document = { hidden: false }
  t.after(() => { delete globalThis.document })
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const calls = []
  let status = 200
  t.mock.method(globalThis, 'fetch', async (path, { signal }) => {
    calls.push({ path, signal })
    return status === 200
      ? Response.json({ total: 1, processes: [{ pid: 1, name: 'init' }] })
      : Response.json({ error: 'failed' }, { status })
  })

  const props = reactive({ vm: { id: 'vm1', state: 'running' } })
  const { report, error } = app.runWithContext(() => scope.run(() => page.setup(props, { expose() {} })))
  const settle = () => new Promise(resolve => setImmediate(resolve))
  await settle()
  assert.equal(report.value.total, 1)

  t.mock.timers.tick(2000)
  props.vm = { ...props.vm, cpu_percent: 20 }
  await nextTick()
  assert.equal(calls.length, 1)
  assert.equal(calls[0].signal.aborted, false)
  assert.equal(report.value.total, 1)

  status = 503
  t.mock.timers.tick(1000)
  await settle()
  assert.equal(calls.length, 2)
  assert.equal(error.value, 'failed')
  assert.equal(report.value.total, 1)

  status = 200
  t.mock.timers.tick(3000)
  await settle()
  assert.equal(error.value, '')
  props.vm = { id: 'vm2', state: 'running' }
  await settle()
  assert.equal(calls[0].signal.aborted, true)
  assert.equal(calls.at(-1).path, '/api/remu/vms/vm2/processes')
  status = 403
  t.mock.timers.tick(3000)
  await settle()
  assert.equal(report.value, null)

  props.vm = { ...props.vm, state: 'stopped' }
  await nextTick()
  assert.equal(calls.at(-1).signal.aborted, true)
  assert.equal(error.value, '')
  t.mock.timers.tick(3000)
  assert.equal(calls.length, 5)
})
