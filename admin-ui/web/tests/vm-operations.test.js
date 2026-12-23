import assert from 'node:assert/strict'
import test from 'node:test'
import { auth, groupAccess } from '../src/api.js'
import { abnormalVM, canVMAction, targetsVM, vmLeases } from '../src/vmOperations.js'

test('VM controls follow state, connectivity and permission', () => {
  auth.user = { role:'admin', principal:'admin' }
  groupAccess.enabled = false
  assert.equal(canVMAction({state:'stopped'},'start'), true)
  assert.equal(canVMAction({state:'running'},'start'), false)
  assert.equal(canVMAction({state:'running'},'reboot'), true)
  assert.equal(canVMAction({state:'paused'},'resume'), true)
  assert.equal(canVMAction({state:'stopping'},'stop'), false)
  assert.equal(canVMAction({state:'running',unreachable:true},'stop'), false)
  assert.equal(abnormalVM({state:'running',unreachable:true}), true)
  assert.equal(abnormalVM({state:'failed'}), true)
  assert.equal(abnormalVM({state:'running'}), false)
  groupAccess.enabled = true
  assert.equal(canVMAction({state:'running',permissions:{stop:true,control:false}},'stop'), true)
  assert.equal(canVMAction({state:'running',permissions:{stop:true,control:false}},'reboot'), false)
  auth.user = {role:'viewer'}
  groupAccess.enabled = false
  assert.equal(canVMAction({state:'stopped'},'start'), false)
})

test('related network rules match VM ID or exact LAN address', () => {
  const vm = {id:'vm-1',lan:{name:'legacy',address:'10.1.0.2'},lans:[{name:'prod',address:'10.2.0.2'},{name:'other',address:'10.3.0.2'}]}
  assert.equal(targetsVM({target:{type:'vm',id:'vm-1'}},vm), true)
  assert.equal(targetsVM({target:{type:'vm',id:'vm-10'}},vm), false)
  assert.equal(targetsVM({target:{type:'lan_ip',lan:'prod',ip:'10.2.0.2'}},vm), true)
  assert.equal(targetsVM({target:{type:'lan_ip',lan:'wrong',ip:'10.2.0.2'}},vm), false)
  assert.equal(targetsVM({target:{type:'service_group',name:'vm-1'}},vm), false)
  assert.deepEqual(vmLeases({lan:vm.lan}),[vm.lan])
})
