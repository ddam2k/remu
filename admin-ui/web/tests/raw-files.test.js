import assert from 'node:assert/strict'
import test from 'node:test'
import { bootFiles, isRawDisk, rawFormat, rawUpload, uploadRawFiles } from '../src/rawFiles.js'

test('RAW uploads detect boot formats and retry only unfinished files', async () => {
  const kernel = new Uint8Array(1024)
  kernel.set([72, 100, 114, 83], 0x202)
  const files = [
    Object.assign(new Blob([new Uint8Array(512)]), { name: 'root.raw' }),
    Object.assign(new Blob([kernel]), { name: 'linux' }),
    Object.assign(new Blob([new Uint8Array([0x1f, 0x8b])]), { name: 'ram.img' })
  ]
  const rows = await Promise.all(files.map(rawUpload))
  assert.deepEqual(rows.map(row => row.kind), ['disk', 'kernel', 'initrd'])
  const paths = []
  const upload = () => uploadRawFiles(rows, 'node-a', {}, async (path, options) => {
    paths.push(path)
    assert.equal(options.body, files[rows.findIndex(row => path.endsWith('/' + row.kind))])
    if (paths.length === 2) throw new Error('connection dropped')
  }, () => {})
  await assert.rejects(upload(), /connection dropped/)
  await upload()
  assert.deepEqual(paths, [
    'storage/raw/node-a/root/upload/disk',
    'storage/raw/node-a/linux/upload/kernel',
    'storage/raw/node-a/linux/upload/kernel',
    'storage/raw/node-a/ram_img/upload/initrd'
  ])
})

test('VM selectors keep RAW disks and boot files separate', () => {
  const disk = { name: 'old-disk', path: 'root.raw' }
  const kernel = { kind: 'kernel', format: 'bzImage', path: 'linux' }
  const initrd = { kind: 'initrd', format: 'gzip', path: 'ram.img' }
  const items = [disk, kernel, initrd]
  assert.deepEqual(items.filter(isRawDisk), [disk])
  assert.deepEqual(bootFiles(items, 'kernel'), [kernel])
  assert.deepEqual(bootFiles(items, 'initrd'), [initrd])
  assert.deepEqual(items.map(rawFormat), ['RAW', 'Kernel · bzImage', 'initrd · gzip'])
})
