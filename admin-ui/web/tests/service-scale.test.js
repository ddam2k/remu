import assert from 'node:assert/strict'
import test from 'node:test'
import { memberCounts, scaleChange } from '../src/serviceScale.js'

const group = {policy_generation:12, autoscale:{min:2, max:8}}

test('preview and write share one generation and never coerce empty input to zero', () => {
  const change = scaleChange(group, 4)
  assert.equal(change.summary, '자동 2~8대 → 고정 4대')
  assert.deepEqual(change.body, {replicas:4, expected_generation:12})
  const clone = {...group, source_vm_id:'original'}
  assert.match(scaleChange(clone, 0).impact, /새 요청으로 시작하지 않습니다/)
  for (const invalid of ['', 0.5, -1, 129, undefined]) assert.throws(() => scaleChange(clone, invalid))
  assert.throws(() => scaleChange(group, 0))
  assert.throws(() => scaleChange(group, null))
  assert.throws(() => scaleChange({...group, vm_ids:['vm-a']}, 3))
  assert.throws(() => scaleChange({...group, policy_generation:undefined}, 4))
})

test('a ready member draining connections counts only as draining', () => {
  const members = [{ready:true}, {ready:true,draining:true}, {ready:false}, {ready:false,draining:true}]
  assert.deepEqual(memberCounts({members}), {ready:1, draining:2, waiting:1})
})
