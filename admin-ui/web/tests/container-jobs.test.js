import assert from 'node:assert/strict'
import test from 'node:test'
import { auth } from '../src/api.js'
import {
  containerJobs, dismissContainerJob, displayedContainerJobs, resetContainerJobs,
} from '../src/containerJobs.js'

test('dismissals survive reload and apply only to the same account and job state', t => {
  const storage = new Map()
  const original = Object.getOwnPropertyDescriptor(globalThis, 'localStorage')
  Object.defineProperty(globalThis, 'localStorage', {
    configurable: true,
    value: { getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value) },
  })
  t.after(() => {
    auth.user = null
    resetContainerJobs()
    if (original) Object.defineProperty(globalThis, 'localStorage', original)
    else delete globalThis.localStorage
  })

  const deleted = { id: 'job-a', state: 'deleted' }
  const failed = { id: 'job-b', state: 'failed' }
  const complete = { id: 'job-c', state: 'complete' }
  const running = { id: 'job-d', state: 'running' }
  function reload(principal) {
    auth.user = { principal }
    resetContainerJobs()
    containerJobs.value = [running, deleted, failed, complete]
  }

  reload('user-a')
  dismissContainerJob(deleted)
  dismissContainerJob(failed)
  reload('user-a')
  assert.deepEqual(displayedContainerJobs.value, [running, complete])
  reload('user-b')
  assert.deepEqual(displayedContainerJobs.value, [running, deleted, failed, complete])
  reload('user-a')
  dismissContainerJob(complete)
  containerJobs.value = [{ ...complete, state: 'deleted' }]
  assert.deepEqual(displayedContainerJobs.value, [{ id: complete.id, state: 'deleted' }])
})
