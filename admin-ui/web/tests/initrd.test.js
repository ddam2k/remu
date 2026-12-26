import assert from 'node:assert/strict'
import test from 'node:test'
import { archiveChanges, directory } from '../src/initrd.js'

test('implicit folders and search preserve archive identifiers for repeated paths', () => {
  const entries = [
    { id: 0, path: 'etc/init.conf', kind: 'file' },
    { id: 1, path: 'etc/init.conf', kind: 'file' },
    { id: 2, path: 'usr/bin/busybox', kind: 'file' },
  ]
  assert.deepEqual(directory(entries, '', '').map(e => e.name), ['etc', 'usr'])
  assert.deepEqual(directory(entries, 'etc', '').map(e => e.id), [0, 1])
  assert.equal(directory(entries, '', 'busybox')[0].id, 2)
})

test('multiple files, including an empty file, retain their entry IDs and byte lengths', async () => {
  const patch = archiveChanges(new Map([[2, new Blob(['한'])], [0, new Blob()]]))
  assert.deepEqual([...new Uint8Array(await patch.arrayBuffer())], [
    0, 0, 0, 2, 0, 0, 0, 3, 0xed, 0x95, 0x9c,
    0, 0, 0, 0, 0, 0, 0, 0,
  ])
})
