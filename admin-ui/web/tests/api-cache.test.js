import assert from 'node:assert/strict'
import test from 'node:test'
import { auth, groupAccess, cachedRemu, remu, request } from '../src/api.js'

test('list cache scopes data, shares reads and ignores obsolete responses', async t => {
  const originalFetch = globalThis.fetch
  const originalNow = Date.now
  t.after(() => { globalThis.fetch = originalFetch; Date.now = originalNow })
  const calls = []
  let now = originalNow()
  Date.now = () => now
  globalThis.fetch = (path, options) => new Promise(resolve => {
    calls.push({ path, options, reply: data => resolve(new Response(JSON.stringify(data), {
      headers: {'content-type': 'application/json'},
    })) })
  })
  auth.user = {principal:'user-a',role:'admin'}
  auth.csrf = 'session-a'
  groupAccess.enabled = true
  groupAccess.groups = [{id:'a',role:'admin'},{id:'b',role:'admin'}]
  groupAccess.selected = 'a'

  const first = remu('vms'), second = remu('vms')
  assert.equal(calls.length, 1)
  calls[0].reply([{id:'vm-a'}])
  const rows = await first
  assert.deepEqual(await second, rows)
  rows[0].id = 'changed'
  assert.deepEqual(cachedRemu('vms'), [{id:'vm-a'}])
  groupAccess.selected = 'b'
  assert.equal(cachedRemu('vms'), undefined)
  groupAccess.selected = 'a'

  const sampled = remu('snapshots', {inventory:true})
  assert.equal(calls.at(-1).options.headers['X-Remu-Inventory-Cache'], 'true')
  const sampledCall = calls.at(-1)
  const fresh = remu('snapshots')
  assert.equal(calls.at(-1).options.headers['X-Remu-Inventory-Cache'], undefined)
  calls.at(-1).reply([{id:'new'}])
  await fresh
  sampledCall.reply([{id:'old'}])
  await sampled
  assert.deepEqual(cachedRemu('snapshots'), [{id:'new'}])

  const beforeWrite = remu('nodes')
  const beforeWriteCall = calls.at(-1)
  const write = request('/resources/test', {method:'DELETE',headers:{'Idempotency-Key':'test-key'}})
  calls.at(-1).reply({})
  await write
  beforeWriteCall.reply([{name:'old-node'}])
  await beforeWrite
  assert.equal(cachedRemu('nodes'), undefined)
  assert.equal(cachedRemu('snapshots'), undefined)
  const afterWrite = remu('snapshots', {inventory:true})
  assert.equal(calls.at(-1).options.headers['X-Remu-Inventory-Cache'], undefined)
  calls.at(-1).reply([{id:'fresh-after-write'}])
  await afterWrite
  auth.csrf = 'different-session'
  assert.equal(cachedRemu('snapshots'), undefined)
  auth.csrf = 'session-a'
  now += 31000
  assert.equal(cachedRemu('snapshots'), undefined)
})
