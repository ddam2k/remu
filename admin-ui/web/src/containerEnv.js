export function environmentRows(env) {
  return Object.entries(env).map(([name, value]) => ({ key: Symbol(), name, value }))
}

export function environmentValues(rows) {
  const values = new Map()
  for (const { name, value } of rows) {
    if (!name && !value) continue
    if (!name || name.includes('=') || name.includes('\0')) throw new Error('환경 변수 이름을 확인해 주세요.')
    if (values.has(name)) throw new Error(`환경 변수 이름이 중복됩니다. ${name}`)
    values.set(name, value)
  }
  return Object.fromEntries(values)
}
