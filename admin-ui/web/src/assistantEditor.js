import { useRoute, useRouter } from 'vue-router'

// Consume the requested form once. The page checks its own permissions and
// opens the same editor as its toolbar, leaving submission to the user.
export function useAssistantEditor() {
  const router = useRouter()
  const route = useRoute()
  const path = route.path
  return async open => {
    if (route.path !== path || typeof route.query.editor !== 'string') return
    const { editor, target, ...query } = route.query
    await router.replace({ path, query })
    if (route.path === path) open(editor, target)
  }
}
