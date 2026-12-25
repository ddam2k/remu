import assert from 'node:assert/strict'
import test from 'node:test'
import { auth, groupAccess } from '../src/api.js'
import { planRequest } from '../src/assistant.js'

function mockAPI(t, command, resources) {
  const calls = []
  auth.user = { role: 'operator', principal: 'operator' }
  auth.csrf = 'token'
  groupAccess.enabled = false
  groupAccess.selected = ''
  const original = globalThis.fetch
  t.after(() => { globalThis.fetch = original })
  globalThis.fetch = async (path, options) => {
    calls.push({ path, ...options })
    const data = path === '/api/assistant' ? command : resources[path]
    if (options.method && path !== '/api/assistant') return new Response(null, {status: 204})
    assert.ok(data, path)
    return Response.json(data)
  }
  return calls
}

test('compute preview preserves the omitted field and checks changes before applying', async t => {
  const vm = {id:'vm1', name:'db', cpus:2, memory_mib:2048, state:'stopped', node:'host1'}
  const current = {...vm}
  const calls = mockAPI(t, {action:'vm.update', name:'db', cpus:4}, {
    '/api/remu/vms': [vm], '/api/remu/vms/vm1': current,
  })
  const plan = await planRequest('db CPU 4개로 변경')
  assert.equal(calls.length, 2)
  current.memory_mib = 4096
  await assert.rejects(plan.execute(), /변경되었습니다/)
  assert.equal(calls.length, 3)
  current.memory_mib = 2048
  await plan.execute()
  const write = calls.at(-1)
  assert.equal(write.path, '/api/remu/vms/vm1/compute')
  assert.equal(write.method, 'PUT')
  assert.deepEqual(JSON.parse(write.body), {cpus:4, memory_mib:2048})
})

test('duplicate VM names and missing permissions prevent preparation', async t => {
  const vm = {id:'vm1', name:'db', state:'stopped'}
  const vms = [vm, {...vm, id:'vm2'}]
  const calls = mockAPI(t, {action:'vm.start', name:'db'}, {'/api/remu/vms': vms})
  await assert.rejects(planRequest('db 켜줘'), /중복/)
  vms.pop()
  auth.user.role = 'viewer'
  await assert.rejects(planRequest('db 켜줘'), /권한/)
  assert.equal(calls.length, 4)
})

test('VM creation uses the selected group and node only after confirmation', async t => {
  const calls = mockAPI(t, {action:'vm.create', name:'web1', node:'host1', size_gib:20, cpus:2, memory_mib:4096},
    {'/api/remu/nodes': [{name:'host1', state:'ready', architecture:'x86_64'}]})
  groupAccess.enabled = true
  groupAccess.groups = [{id:'team1', name:'개발'}]
  await assert.rejects(planRequest('VM 생성'), /소유 그룹/)
  groupAccess.selected = 'team1'
  const plan = await planRequest('VM 생성')
  assert.equal(calls.length, 3)
  await plan.execute()
  const write = calls.at(-1)
  assert.equal(write.path, '/api/remu/vms')
  assert.equal(write.method, 'POST')
  assert.equal(write.headers['X-Remu-Group'], 'team1')
  assert.equal(write.headers['X-Remu-Visibility'], 'private')
  assert.equal(write.headers['X-Remu-Target-Node'], 'host1')
  assert.equal(write.headers['X-CSRF-Token'], 'token')
  const body = JSON.parse(write.body)
  assert.equal(body.boot.create_disk_gib, 20)
  assert.equal(body.boot.memory_mib, 4096)
  assert.equal(body.boot.cpus, 2)
})

test('disk resize uses the actual RAW name and refuses shrinking', async t => {
  const disk = {name:'disk1', display_name:'cache', size_bytes:20 * 2**30}
  const command = {action:'disk.resize', node:'host1', kind:'raw', name:'cache', size_gib:10}
  const calls = mockAPI(t, command, {'/api/remu/storage/raw/host1': [disk]})
  await assert.rejects(planRequest('cache 확장'), /큰 최종 용량/)
  command.size_gib = 30
  const plan = await planRequest('cache 확장')
  assert.equal(calls.length, 4)
  await plan.execute()
  assert.equal(calls.at(-1).path, '/api/remu/storage/raw/host1/disk1')
  assert.deepEqual(JSON.parse(calls.at(-1).body), {size_gib:30})
})

test('existing RAW boot disks must be compatible and accessible', async t => {
  const disk = {name:'base1', path:'/var/lib/remu/volumes/base1.raw', supported_architectures:['aarch64']}
  const calls = mockAPI(t, {action:'vm.create', name:'web1', node:'host1', boot_disk:'base1', cpus:2, memory_mib:4096}, {
    '/api/remu/nodes': [{name:'host1', state:'ready', architecture:'x86_64'}],
    '/api/remu/storage/raw/host1': [disk],
  })
  await assert.rejects(planRequest('기존 디스크로 VM 생성'), /부팅 디스크/)
  disk.supported_architectures = ['x86_64']
  const plan = await planRequest('기존 디스크로 VM 생성')
  assert.equal(calls.length, 6)
  await plan.execute()
  const boot = JSON.parse(calls.at(-1).body).boot
  assert.equal(boot.disk, disk.path)
  assert.equal(boot.create_disk_gib, 0)
})
