import test from 'node:test'
import assert from 'node:assert/strict'
import { vmDeletion } from '../src/vmDeletion.js'

const vm = { id: 'one' }
const plan = (ids, id = vm.id) => ({ vm_id:id, snapshots:ids, snapshot_version:'a'.repeat(64) })

test('no options by default for zero or two snapshots, destructive opt-in pins the version', async () => {
  for (const ids of [[], ['a', 'b']]) {
    const { read, target, state } = vmDeletion(async () => plan(ids))
    await read(vm)
    assert.deepEqual(state.plan.snapshots, ids)
    assert.equal(target(vm), 'vms/one')
    state.snapshots = true
    if (!ids.length) assert.throws(() => target(vm))
    else {
      assert.equal(target(vm), 'vms/one?delete_snapshots=true&snapshot_version=' + plan(ids).snapshot_version)
      assert.throws(() => target({ id:'another' }))
    }
  }
})

test('retry clears opt-in immediately, failed lookup still allows VM-only deletion', async () => {
  let fail = false
  const { read, target, state } = vmDeletion(async () => {
    if (fail) throw new Error('503')
    return plan(['a'])
  })
  await read(vm)
  state.snapshots = true
  fail = true
  const retry = read(vm)
  assert.equal(state.loading, true)
  assert.equal(state.snapshots, false)
  assert.equal(target(vm), 'vms/one')
  await retry
  assert.equal(state.error, '503')
  assert.equal(state.plan, null)
  state.root = true
  assert.equal(target(vm), 'vms/one?delete_root_volume=true')
  assert.equal(target({ ...vm, vm_type:'container' }), 'vms/one')
})

test('a late plan cannot replace the next VM or re-enable stale selection', async () => {
  const old = Promise.withResolvers()
  const { read, state } = vmDeletion(path => path.includes('one') ? old.promise : plan(['b'], 'two'))
  const pending = read(vm)
  await read({ id:'two' })
  old.resolve(plan(['a']))
  await pending
  assert.equal(state.plan.vm_id, 'two')
})
