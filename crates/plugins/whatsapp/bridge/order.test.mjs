import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'
import { test } from 'node:test'
import { runInNewContext } from 'node:vm'

test('a command follows the earlier buffered message from the same sender', async () => {
  // Exercise enqueue with an in-memory handoff and a deterministic timer.
  const source = await readFile(new URL('./bridge.mjs', import.meta.url), 'utf8')
  const begin = source.indexOf('async function enqueue(')
  const end = source.indexOf('\nconst providerState', begin)
  assert.ok(begin >= 0 && end > begin)
  const events = []
  const timers = []
  const enqueue = runInNewContext(source.slice(begin, end) + '\nenqueue', {
    burstMs: 500,
    burst: new Map(),
    setTimeout: callback => { timers.push(callback); return { unref() {} } },
    handoff: async items => { events.push(...items.map(item => item.text)) }
  })
  const message = text => ({ chat: 'example', actor: 'person', text })
  await enqueue(message('first message'))
  await enqueue(message('/stop'))
  timers.forEach(callback => callback())
  assert.deepEqual(events, ['first message', '/stop'])
})
