import { reactive } from 'vue'
import { cachedRemu, cachedRequest, readScope, remu, request } from './api.js'

// "at" records when this client received the response, not a metric sample time.
export function readState(label, path, { list = true } = {}) {
  const direct = path.startsWith('/')
  const cached = (direct ? cachedRequest : cachedRemu)(path, { withTimestamp:true })
  const empty = () => list ? [] : null
  let pending
  const state = reactive({
    label, data: cached?.data ?? empty(), at: cached?.at ?? null, loading: false, error: '', confirmed: false,
    get known() { return this.at != null },
    get initial() { return !this.known && !this.error },
    reset() {
      pending = null
      Object.assign(state, { data:empty(), at:null, error:'', loading:false, confirmed:false })
    },
    refresh() {
      if (pending) return pending
      state.loading = true
      const scope = readScope()
      const current = () => pending === read && scope === readScope()
      const read = (direct ? request : remu)(path).then(data => {
        if (!current()) return
        if (list ? !Array.isArray(data) : !data || typeof data !== 'object' || Array.isArray(data)) {
          throw new Error('응답 형식이 올바르지 않습니다.')
        }
        Object.assign(state, { data, at:Date.now(), error:'', confirmed:true })
        return state.data
      }).catch(error => {
        if (!current()) return
        if ([401,403,404].includes(error.status)) {
          state.data = empty()
          state.at = null
        }
        state.confirmed = false
        state.error = error.message || '응답이 없습니다.'
      }).finally(() => {
        if (pending === read) {
          if (scope !== readScope()) state.reset()
          pending = null
          state.loading = false
        }
      })
      pending = read
      return read
    },
  })
  return state
}

export function listMessage(source, count) {
  if (source.initial) return '불러오는 중…'
  if (!source.known) return 'VM 현황을 불러오지 못했습니다.'
  if (!source.data.length) return source.error ? '마지막 조회 당시 등록된 VM이 없었습니다.' : '등록된 VM이 없습니다.'
  return count ? '' : '검색 조건에 맞는 VM이 없습니다.'
}
