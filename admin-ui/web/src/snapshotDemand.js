import { ref, watch } from 'vue'
import { groupAccess, remu, ownershipHeaders } from './api'

export function useSnapshotDemand(snapshot, group) {
  const demand = ref(null)
  watch([snapshot, group], async ([item, id], _, onCleanup) => {
    demand.value = null
    if (!groupAccess.enabled || !item || !id) return
    const controller = new AbortController()
    onCleanup(() => controller.abort())
    try {
      const result = await remu(`snapshots/${encodeURIComponent(item.id)}/template-demand`, {
        headers: ownershipHeaders(id), signal: controller.signal,
      })
      if (!controller.signal.aborted) demand.value = result
    } catch {
      // The quota summary displays an unknown estimate until the node responds.
    }
  }, { immediate: true })
  return demand
}
