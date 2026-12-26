import test from 'node:test'
import assert from 'node:assert/strict'
import { MAX_TEXT, PAGE, binaryDocument, parseRow, readPage, rowText, textDocument } from '../src/volumeEditor.js'

test('UTF-8 editing retains BOM, line endings and the final newline', async () => {
  for (const body of ['', '#!/bin/sh\n', '\uFEFFkernel\r\ninitrd\r\n', 'aaa\r\nbbb\nccc\r', '한글']) {
    const blob = new Blob([body])
    const doc = await textDocument(blob)
    assert.deepEqual(await doc.encode(doc.text).arrayBuffer(), await blob.arrayBuffer())
  }
  const doc = await textDocument(new Blob(['\uFEFFinitrd\r\nkernel']))
  assert.equal(doc.text, 'initrd\nkernel')
  const result = doc.encode(doc.text + '\n테스트')
  assert.deepEqual(await result.arrayBuffer(), await new Blob(['\uFEFFinitrd\r\nkernel\r\n테스트']).arrayBuffer())
})

test('binary data, invalid UTF-8 and larger files never pass through a text decoder on save', async () => {
  for (const bytes of [[0x1f, 0x8b], [0xc3], [0, 1, 2], [0x7f, 0x45], new Uint8Array(MAX_TEXT + 1).fill(65)]) {
    assert.equal(await textDocument(new Blob([new Uint8Array(bytes)])), null)
  }
})

test('binary edits on separate pages preserve unchanged bytes and original size', async () => {
  const bytes = Uint8Array.from({length: PAGE * 2 + 3}, (_, i) => i & 255)
  const blob = new Blob([bytes])
  const changes = new Map()
  const last = await readPage(blob, PAGE * 2, changes)
  assert.equal(last.length, 1)
  assert.equal(last[0].value, '00 01 02')
  changes.set(last[0].start, '00 fe 02')
  const first = await readPage(blob, 0, changes)
  changes.set(0, first[0].value.replace(/^00/, 'FF'))
  assert.equal((await readPage(blob, 0, changes))[0].value, changes.get(0))
  const result = binaryDocument(blob, changes)
  assert.equal(result.size, blob.size)
  assert.deepEqual(new Uint8Array(await blob.arrayBuffer()), bytes)
  bytes[0] = 0xff
  bytes[PAGE * 2 + 1] = 0xfe
  assert.deepEqual(new Uint8Array(await result.arrayBuffer()), bytes)
  assert.equal(rowText(parseRow('cc 01', 2)), 'CC 01')
  for (const value of ['aa', 'aa bb cc dd', '0Z 11 22', '']) {
    changes.set(PAGE * 2, value)
    assert.throws(() => binaryDocument(blob, changes), /16진수/)
  }
})
