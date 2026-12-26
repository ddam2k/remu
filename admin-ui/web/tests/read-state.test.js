import test from 'node:test'
import assert from 'node:assert/strict'
import { auth, groupAccess, cachedRemu, remu } from '../src/api.js'
import { listMessage, readState } from '../src/readState.js'
import { vmResourceTotals } from '../src/vmMetrics.js'

function mock(t, handler) {
  auth.user = { principal:t.name, role:'admin' }
  groupAccess.selected = 'a'
  t.mock.method(globalThis, 'fetch', async path => {
    const value = await handler(path)
    return typeof value === 'number' ? Response.json({ error:'failed' }, {status:value}) : Response.json(value)
  })
}

test('VM failure leaves other sources intact, retries only clear their own warning', async t => {
  let reply = 503
  mock(t, path => path.endsWith('status') ? {vms:3} : path.endsWith('vms') ? reply : 503)
  const summary = readState('summary', 'cluster/status', {list:false})
  const nodes = readState('nodes', 'nodes'), vms = readState('VM', 'vms')
  await Promise.all([summary.refresh(), nodes.refresh(), vms.refresh()])
  assert.equal(summary.data.vms, 3)
  assert.equal(vms.known, false)
  assert.match(listMessage(vms, 0), /불러오지 못했습니다/)
  reply = []
  await vms.refresh()
  assert.equal(vms.error, '')
  assert.equal(nodes.error, 'failed')
  assert.match(listMessage(vms, 0), /등록된 VM/)
  reply = [{state:'running',memory_used_bytes:20},{state:'running'}]
  await vms.refresh()
  assert.match(listMessage(vms, 0), /검색 조건/)
  assert.equal(listMessage(vms, 2), '')
  assert.deepEqual(vmResourceTotals(vms.data).guestMemory, {value:20, measured:1, count:2})
})

test('cache preserves fetch time, failure locks controls until success, revoked access clears data', async t => {
  let reply = [{id:'known'}]
  mock(t, () => reply)
  await remu('vms')
  const when = cachedRemu('vms', {withTimestamp:true}).at
  const source = readState('VM', 'vms')
  assert.equal(source.confirmed, false)
  reply = 503
  await source.refresh()
  assert.equal(source.at, when)
  assert.equal(source.confirmed, false)
  assert.equal(source.data[0].id, 'known')
  reply = [{id:'new'}]
  await source.refresh()
  assert.equal(source.confirmed, true)
  assert.equal(source.data[0].id, 'new')
  reply = 403
  await source.refresh()
  assert.equal(source.known, false)
  assert.deepEqual(source.data, [])
})

test('group change drops late reads even when a new read is already running', async t => {
  const old = Promise.withResolvers()
  mock(t, () => groupAccess.selected === 'a' ? old.promise : [{id:'new'}])
  const source = readState('jobs', 'container-jobs')
  const pending = source.refresh()
  groupAccess.selected = 'b'
  source.reset()
  await source.refresh()
  old.resolve([{id:'old'}])
  await pending
  assert.deepEqual(source.data, [{id:'new'}])
})
