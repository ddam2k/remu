import test from 'node:test'
import assert from 'node:assert/strict'
import { fileSize, volumeBrowser, volumeBusy } from '../src/volumeFiles.js'

const base = 'storage/raw/node-1/data'
const volumes = [{number:1, format:'FAT'}, {number:2, format:'ext2/3/4'}]

test('volume selection, encoded names and deletion of the selected file only', async () => {
  const calls = []
  const item = {name:'한글 + #&.txt', regular:true, version:'3-1-12'}
  const browser = volumeBrowser(base, async (path, options = {}) => {
    calls.push([path, options.method])
    if (path.endsWith('/volumes')) return volumes
    if (options.method === 'DELETE') return
    return path.includes('path=docs') ? [item] : [{name:'docs', directory:true}]
  })
  await browser.refresh()
  assert.equal(browser.state.number, 2)
  await browser.remove(browser.state.entries[0])
  assert.equal(calls.length, 2)
  await browser.open('docs')
  const target = browser.state.entries[0]
  const file = base + '/file?volume=2&path=docs%2F%ED%95%9C%EA%B8%80+%2B+%23%26.txt'
  assert.equal(browser.filePath(target.name), file)
  await browser.remove(target)
  assert.deepEqual(calls.slice(-2), [[file + '&version=3-1-12', 'DELETE'], [base + '/files?volume=2&path=docs', undefined]])
  await browser.open('', 1)
  await browser.remove(target)
  assert.equal(calls.at(-1)[0], base + '/files?volume=1&path=')
})

test('whole disk uploads send binary files in order and reload after a partial failure', async () => {
  const uploads = []
  const request = async (path, options = {}) => {
    if (path.endsWith('/volumes')) return [{number:0, format:'XFS'}]
    if (options.method === 'PUT') {
      assert.equal(options.headers['Content-Type'], 'application/octet-stream')
      uploads.push([path, options.body.name])
      if (uploads.length === 2) throw new Error('file or folder already exists')
    }
    return uploads.length ? [{name:'first.txt'}] : []
  }
  const browser = volumeBrowser('storage/rbd/shared', request)
  await browser.refresh()
  const upload = browser.send([{name:'first.txt'}, {name:'second.txt'}, {name:'third.txt'}])
  assert.equal(browser.state.uploading, true)
  await browser.open('elsewhere', 1)
  await upload
  assert.deepEqual(uploads, [
    ['storage/rbd/shared/file?volume=0&path=first.txt', 'first.txt'],
    ['storage/rbd/shared/file?volume=0&path=second.txt', 'second.txt'],
  ])
  assert.equal(browser.state.path, '')
  assert.match(browser.state.notice, /1개/)
  assert.match(browser.state.error, /같은 이름/)
  assert.deepEqual(browser.state.entries, [{name:'first.txt'}])
  assert.equal(browser.state.uploading, false)
})

test('unsupported volumes and failed lookups disable mutations and clear old entries', async () => {
  let supported = false
  const browser = volumeBrowser(base, async path => {
    if (path.endsWith('/volumes')) return [{number:0, format:supported ? 'NTFS' : null}]
    if (path.endsWith('bad')) throw new Error('RAW image is in use')
    return [{name:'docs', directory:true}]
  })
  await browser.refresh()
  assert.equal(browser.state.number, null)
  supported = true
  await browser.refresh()
  assert.equal(browser.state.entries.length, 1)
  await browser.open('bad')
  assert.equal(browser.state.entries, null)
  assert.match(browser.state.error, /VM을 중지/)
  assert.equal(volumeBusy([{state:'paused'}]), true)
  assert.equal(volumeBusy([{state:'stopped', unreachable:true}]), true)
  assert.equal(volumeBusy([{state:'stopped'}]), false)
  assert.equal(volumeBusy(), false)
  assert.equal(fileSize(0), '0 B')
  assert.equal(fileSize(1024), '1.0 KiB')
})
