import { watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'

// Consume the requested form once. The page checks its own permissions and
// opens the same editor as its toolbar, leaving submission to the user.
export function useAssistantEditor() {
  const router = useRouter()
  const route = useRoute()
  const path = route.path
  let open
  async function consume() {
    if (!open || route.path !== path || typeof route.query.editor !== 'string') return
    const { editor, target, ...query } = route.query
    await router.replace({ path, query })
    if (route.path === path) open(editor, target)
  }

  // The agent can request an editor on the page that is already mounted.
  watch(() => route.query.editor, consume, { flush: 'post' })
  return handler => {
    open = handler
    return consume()
  }
}
