export const MAX_ENTRY = 16 * 1024 * 1024

// Group paths into folders even when the archive omits directory records.
export function directory(entries, folder, search) {
  const prefix = folder ? folder + '/' : ''
  const folders = new Map()
  const files = []
  const query = search.trim().toLowerCase()
  for (const entry of entries) {
    if (!entry.path.startsWith(prefix)) continue
    const relative = entry.path.slice(prefix.length)
    if (!relative || !relative.toLowerCase().includes(query)) continue
    const slash = relative.indexOf('/')
    if (entry.kind === 'directory' || (slash >= 0 && !query)) {
      const name = slash < 0 ? relative : relative.slice(0, slash)
      if (name) folders.set(name, { path: prefix + name, name, kind: 'directory' })
    } else {
      files.push({ ...entry, name: relative })
    }
  }
  const compare = (a, b) => a.name.localeCompare(b.name)
  return [...Array.from(folders.values()).sort(compare), ...files.sort(compare)]
}

export function archiveChanges(changes) {
  const parts = []
  for (const [id, blob] of changes) {
    if (blob.size > MAX_ENTRY) throw new Error('내부 파일은 16 MiB까지 편집할 수 있습니다.')
    const header = new DataView(new ArrayBuffer(8))
    header.setUint32(0, id)
    header.setUint32(4, blob.size)
    parts.push(header.buffer, blob)
  }
  const body = new Blob(parts)
  if (body.size > 32 * 1024 * 1024 || changes.size > 1024) throw new Error('저장할 변경 사항은 1,024개, 총 32 MiB까지 가능합니다.')
  return body
}
