import assert from 'node:assert/strict'
import test from 'node:test'
import { restoreSnapshot } from '../src/restoreSnapshot.js'

function fixture(state = 'running') {
  const vm = { id:'vm1', name:'db', node:'node-a', state }
  const item = { id:'snap1', created_at_unix_ms:123456 }
  const plan = { vm_id:vm.id, id:item.id, node:vm.node, state, needs_stop:state !== 'stopped', disk_bytes:1024 }
  const calls = [], messages = []
  let checks = 0
  const options = {
    vm, item, signal:new AbortController().signal, progress() {},
    confirm(message) { messages.push(message); return true },
    async request(path, { method = 'GET' }) {
      if (method === 'POST') calls.push(path)
      if (path.endsWith('/restore-check')) return options.check(++checks)
      if (path.endsWith('/restore') && options.fail) throw new Error('예약 실패')
      return { ...vm, state:calls.length ? 'stopped' : state }
    },
    check: () => plan,
  }
  return { options, plan, calls, messages, run: () => restoreSnapshot(options) }
}

test('failed restore check or state change during confirmation never stops a VM', async () => {
  const first = fixture()
  first.options.check = () => { throw new Error('disk mismatch') }
  await assert.rejects(first.run(), /사전 검사.*disk mismatch.*실행 중/)
  assert.deepEqual(first.messages, [])
  assert.deepEqual(first.calls, [])
  const second = fixture('paused')
  second.options.check = i => i === 1 ? second.plan : { ...second.plan, state:'running' }
  await assert.rejects(second.run(), /상태 또는 대상/)
  assert.deepEqual(second.calls, [])
})

test('confirmation identifies the VM and snapshot, cancellation makes no changes', async () => {
  const f = fixture()
  f.options.confirm = text => { assert.match(text, /db.*node-a[\s\S]+snap1[\s\S]+중지/); return false }
  assert.equal(await f.run(), false)
  assert.deepEqual(f.calls, [])
})

test('stopped VM restores directly, failed restore reports stopped state without restart', async () => {
  const stopped = fixture('stopped')
  assert.equal(await stopped.run(), true)
  assert.deepEqual(stopped.calls, ['vms/vm1/snapshots/snap1/restore'])
  const active = fixture()
  active.options.fail = true
  await assert.rejects(active.run(), /복원 요청 실패.*예약 실패.*중지됨/)
  assert.deepEqual(active.calls, ['vms/vm1/stop', 'vms/vm1/snapshots/snap1/restore'])
})
