import { test } from 'node:test'
import assert from 'node:assert/strict'
import { nodeArchitecture, supportsArchitecture, volumeArchitectures } from '../src/architecture.js'

test('RAW volumes follow their host architecture and the advertised capabilities', () => {
  const x86 = { name: 'node-b', architecture: 'x86_64' }
  const arm = { name: 'node-c', architecture: 'aarch64' }
  const raw = { name: 'boot.raw' }
  assert.equal(supportsArchitecture(raw, 'raw', 'aarch64', arm), true)
  assert.equal(supportsArchitecture(raw, 'raw', 'aarch64', x86), false)
  assert.equal(supportsArchitecture(raw, 'raw', 'x86_64', arm), false)
  assert.deepEqual(volumeArchitectures({ ...raw, overlay_base: 'base' }, 'raw', arm), [])
  assert.deepEqual(volumeArchitectures({ supported_architectures: [] }, 'raw', arm), [])
  assert.deepEqual(volumeArchitectures({ supported_architectures: ['aarch64'] }, 'raw', x86), ['aarch64'])
  assert.equal(nodeArchitecture({ name: 'legacy-node' }), 'x86_64')
  assert.deepEqual(volumeArchitectures(raw, 'raw'), [])
})

test('shared storage uses current backend architecture support', () => {
  for (const kind of ['rbd', 'iso', 'cephfs']) {
    assert.equal(supportsArchitecture({}, kind, 'aarch64'), false)
    assert.equal(supportsArchitecture({}, kind, 'x86_64'), true)
  }
})
