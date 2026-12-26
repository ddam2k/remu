import assert from 'node:assert/strict'
import test from 'node:test'
import { auth, groupAccess } from '../src/api.js'
import { planRequest } from '../src/assistant.js'
import { adminMenus } from '../src/adminMenus.js'
import { menuPlan } from '../src/assistantMenus.js'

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
  const kernel = {name:'boot1', display_name:'cache', kind:'kernel', format:'bzImage'}
  const calls = mockAPI(t, command, {'/api/remu/storage/raw/host1': [kernel, disk]})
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

test('every visible admin menu has a natural-language route and hidden menus stay unavailable', async t => {
  const calls = mockAPI(t, {}, {})
  auth.user.role = 'admin'
  groupAccess.enabled = true
  const menus = adminMenus.value.flatMap(([, items]) => items)
  assert.equal(menus.length, 20)
  assert.ok(menus.every(([path,,,menu]) => path !== '/assistant' && menu !== 'assistant'))
  for (const [path,,,menu] of menus) {
    const plan = await menuPlan({action:'menu.open', menu})
    assert.equal(plan.link.path, path.split('?')[0])
    assert.equal(plan.navigate, true)
  }
  auth.user.role = 'viewer'
  groupAccess.enabled = false
  for (const menu of ['server','user','group','catalog','archive','artifact']) {
    await assert.rejects(menuPlan({action:'menu.read',menu}), /사용할 수 없는/)
  }
  assert.equal(calls.length,0)
})

test('assistant help returns a chat reply without navigating or preparing a change', async t => {
  const calls = mockAPI(t, {action:'menu.open', menu:'assistant'}, {})
  const reply = await planRequest('명령 예시')
  assert.match(reply.message, /한 번에 하나씩/)
  assert.equal(reply.link, undefined)
  assert.equal(reply.execute, undefined)
  assert.equal(calls.length, 1)
})

test('account listings expose metadata only and editors never submit automatically', async t => {
  const calls = mockAPI(t, {}, {
    '/api/auth/tokens': [{name:'cli',expires_at:1234567890,token:'hidden'}],
    '/api/ssh-keys': [{name:'dev',key_type:'ed25519',fingerprint:'fp',public_key:'hidden'}],
    '/api/users': [{id:12,username:'alex',role:'viewer',active:true}],
  })
  auth.user.role = 'admin'
  for (const menu of ['ssh','token']) {
    const plan = await menuPlan({action:'menu.read',menu})
    assert.doesNotMatch(JSON.stringify(plan),/hidden/)
  }
  const edit = await menuPlan({action:'menu.editor',menu:'user',editor:'edit',name:'alex'})
  assert.equal(edit.link.query.target,'12')
  const create = await menuPlan({action:'menu.editor',menu:'router',editor:'create',name:'gw1'})
  assert.deepEqual(create.link,{path:'/routers',query:{editor:'create',target:'gw1'}})
  assert.ok(calls.every(call => !call.method))
})

test('group-scoped audit and user-facing quotas use the selected group', async t => {
  const quota = {limit:4,allocated:2,available:2}
  mockAPI(t, {}, {
    '/api/audit': [{at:'1',action:'create',group_id:'a'},{at:'2',action:'update',group_id:'b'}],
    '/api/groups': {groups:[{id:'a',name:'dev'}]},
    '/api/groups/a/quota': {cpus:quota,memory_mib:quota,disk_bytes:quota,vms:quota},
  })
  groupAccess.enabled = true
  groupAccess.selected = 'a'
  const audit = await menuPlan({action:'menu.read',menu:'audit'})
  assert.equal(audit.rows.length,1)
  const group = await menuPlan({action:'menu.read',menu:'group',state:'quota'})
  assert.deepEqual(group.rows[0],['그룹','dev'])
})

test('snapshot, LAN and scale requests require explicit execution', async t => {
  const group = {name:'api1',autoscale:{min:2,max:8},policy_generation:7}
  const calls = mockAPI(t, {}, {
    '/api/remu/vms': [{name:'web1',id:'vm1',can_snapshot:true}],
    '/api/remu/networks': [{name:'default',mtu:1450}],
    '/api/remu/service-groups': [group],
    '/api/remu/service-groups/api1': group,
  })
  const plans = await Promise.all([
    menuPlan({action:'snapshot.create',menu:'snapshot',name:'web1',kind:'full'}),
    menuPlan({action:'network.create',menu:'network',name:'dev',cidr:'10.42.20.0/24'}),
    menuPlan({action:'service.scale',menu:'service',name:'api1',replicas:3}),
  ])
  assert.ok(calls.every(call => !call.method))
  for (const plan of plans) await plan.execute()
  const writes = calls.filter(call => call.method)
  assert.deepEqual(writes.map(call => call.path),['/api/remu/vms/vm1/snapshots','/api/remu/networks','/api/remu/service-groups/api1/scale'])
  assert.deepEqual(plans[2].rows[1], ['목표','자동 2~8대 → 고정 3대'])
  assert.match(plans[2].rows[2][1], /보존/)
  assert.deepEqual(JSON.parse(writes[2].body),{replicas:3,expected_generation:7})
})

test('automatic resume confirms the stored range and refuses a concurrent policy edit', async t => {
  const group = {name:'api1',autoscale:{min:4,max:4},saved_autoscale:{min:2,max:8},policy_generation:9}
  const calls = mockAPI(t, {}, {
    '/api/remu/service-groups': [group],
    '/api/remu/service-groups/api1': group,
  })
  const cmd = {action:'service.resume', menu:'service', name:'api1'}
  const stale = await menuPlan(cmd)
  assert.equal(stale.rows[1][1], '고정 4대 → 자동 2~8대')
  group.policy_generation++
  await assert.rejects(stale.execute(), /설정이 변경/)
  assert.ok(calls.every(call => !call.method))
  await (await menuPlan(cmd)).execute()
  assert.deepEqual(JSON.parse(calls.at(-1).body), {mode:'auto',expected_generation:10})
})
