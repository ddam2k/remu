export const isRawDisk = item => !item.kind || item.kind === 'disk'
export const bootFiles = (items, kind) => items.filter(item => item.path && (item.kind === kind || item.kind === 'boot'))

export function rawFormat(item) {
  if (isRawDisk(item)) return item.format || (item.overlay_base ? 'RAW overlay' : 'RAW')
  const type = item.kind === 'kernel' ? 'Kernel' : item.kind === 'initrd' ? 'initrd' : '부팅 파일'
  return !item.format || ['kernel', 'initrd', 'Boot'].includes(item.format) ? type : type + ' · ' + item.format
}

export async function rawUpload(file) {
  const prefix = new Uint8Array(await file.slice(0, 1024).arrayBuffer())
  const magic = (offset, value) => [...value].every((c, i) => prefix[offset + i] === c.charCodeAt(0))
  const kernel = magic(0x202, 'HdrS') || magic(0x38, 'ARMd') || magic(4, 'zimg')
  const archive = magic(0, '070701') || magic(0, '070702') || magic(0, '\x1f\x8b') ||
    magic(0, '\xfd7zXZ\0') || magic(0, '\x28\xb5\x2f\xfd') || magic(0, '\x02\x21\x4c\x18')
  const kind = kernel ? 'kernel' : archive || /^(initrd|initramfs)/i.test(file.name) ? 'initrd'
    : /^(vmlinuz|vmlinux|kernel|(?:bz|z)?Image)(?:$|[._-])/i.test(file.name) ? 'kernel' : 'disk'
  const name = file.name.replace(/\.raw$/i, '').replace(/[^a-z0-9_-]/gi, '_').slice(0, 48)
  return { file, name, kind, uploaded: false }
}

export async function uploadRawFiles(rows, node, headers, request, progress) {
  const remaining = rows.filter(row => !row.uploaded)
  const names = new Set(rows.map(row => row.name))
  if (names.size !== rows.length) throw new Error('파일마다 다른 이름을 입력하세요.')
  for (const { file, kind } of remaining) {
    if (!file.size) throw new Error(file.name + ' 파일이 비어 있습니다.')
    if (kind === 'disk' && (file.size % 512 || file.size > 128 * 1024 ** 3)) {
      throw new Error(file.name + ' 디스크는 512바이트 배수, 최대 128 GiB여야 합니다.')
    }
    if (kind !== 'disk' && file.size > 512 * 1024 ** 2) throw new Error('부팅 파일은 512 MiB까지 업로드할 수 있습니다.')
  }
  for (const row of remaining) {
    progress(row.name)
    const path = 'storage/raw/' + encodeURIComponent(node) + '/' + encodeURIComponent(row.name) + '/upload/' + row.kind
    await request(path, { method: 'POST', body: row.file, headers: { ...headers, 'Content-Type': 'application/octet-stream' } })
    row.uploaded = true
  }
}
