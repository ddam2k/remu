export const MAX_EDIT = 512 * 1024 * 1024
export const MAX_TEXT = 2 * 1024 * 1024
export const PAGE = 256
export const ROW = 16

// Decode strictly. A UTF-8 replacement character must never stand in for
// arbitrary bytes when the resulting text is written back.
export async function textDocument(blob) {
  if (blob.size > MAX_TEXT) return null
  const bytes = await blob.arrayBuffer()
  let raw
  try { raw = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(bytes) }
  catch { return null }
  if (/[\x00-\x08\x0b\x0e-\x1f\x7f-\x9f]/.test(raw)) return null
  const bom = raw.startsWith('\uFEFF') ? '\uFEFF' : ''
  const ends = raw.match(/\r\n?|\n/g) || []
  const eol = ends[0] || '\n'
  const mixed = ends.some(end => end !== eol)
  const text = raw.slice(bom.length).replace(/\r\n?/g, '\n')
  return {
    text,
    encoding: (bom ? 'UTF-8 BOM' : 'UTF-8') + ' · ' + (mixed ? '혼합 줄바꿈' : { '\n': 'LF', '\r': 'CR', '\r\n': 'CRLF' }[eol]),
    encode(value) {
      let i = 0
      const content = mixed ? value.replace(/\n/g, () => ends[i++] ?? eol) : value.replace(/\n/g, eol)
      return new Blob([bom, content])
    },
  }
}

export const hex = n => n.toString(16).toUpperCase()
export const rowText = bytes => Array.from(bytes, b => hex(b).padStart(2, '0')).join(' ')

export function parseRow(value, length) {
  const compact = value.replace(/\s/g, '')
  if (compact.length !== length * 2 || /[^a-f0-9]/i.test(compact)) return null
  return Uint8Array.from(compact.match(/../g), pair => parseInt(pair, 16))
}

export async function readPage(blob, offset, changes) {
  const bytes = new Uint8Array(await blob.slice(offset, offset + PAGE).arrayBuffer())
  const rows = []
  for (let i = 0; i < bytes.length; i += ROW) {
    const part = bytes.subarray(i, i + ROW)
    const start = offset + i
    const original = rowText(part)
    rows.push({ start, original, length: part.length, value: changes.get(start) ?? original })
  }
  return rows
}

// Keep only the edited rows in memory, even for a large initrd or kernel.
export function binaryDocument(blob, changes) {
  const parts = []
  let cursor = 0
  for (const [start, value] of [...changes].sort(([a], [b]) => a - b)) {
    const bytes = parseRow(value, Math.min(ROW, blob.size - start))
    if (!bytes || start < cursor || start % ROW) throw new Error('16진수 값과 바이트 수를 확인하세요.')
    parts.push(blob.slice(cursor, start), bytes)
    cursor = start + bytes.length
  }
  return new Blob([...parts, blob.slice(cursor)])
}
