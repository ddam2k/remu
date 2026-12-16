export function ipv4Number(value) {
  const octets = value.split('.')
  if (octets.length !== 4 || !octets.every(part => /^(0|[1-9][0-9]{0,2})$/.test(part) && Number(part) <= 255)) {
    return null
  }
  return octets.reduce((address, octet) => address * 256 + Number(octet), 0)
}

export function ipv4Text(address) {
  return [24, 16, 8, 0].map(shift => (address >>> shift) & 255).join('.')
}

export function parseSubnet(value) {
  const [ip, prefix, ...extra] = value.split('/')
  const start = ipv4Number(ip)
  if (start === null || extra.length || !/^\d{1,2}$/.test(prefix ?? '') || Number(prefix) > 32) return null
  const size = 2 ** (32 - Number(prefix))
  if (start % size !== 0) return null
  return { start, end: start + size - 1, prefix: Number(prefix) }
}
