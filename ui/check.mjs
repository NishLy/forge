// node ui/check.mjs: checks the pure helpers in dist/lib.js, and that every icon used exists.
import assert from 'node:assert/strict'
import { readdirSync, readFileSync } from 'node:fs'
import { ICONS } from './dist/icons.js'
import { bytes, ceiling, enginePath, merge, mount, plain, port, sample, words } from './dist/lib.js'

assert.equal(plain('\x1b[1;32mapi |\x1b[0m ok\r\n'), 'api | ok\n')
assert.equal(plain('\x1b]0;title\x07a\x1b]8;;http://x\x1b\\b\x1b(Bc\x1b[?25ld'), 'abcd')
assert.equal(plain('[1m] <b>é</b>'), '[1m] <b>é</b>')

assert.deepEqual(['C:\\a b\\forge.toml', 'D:/p/forge.toml', '/a\\b/forge.toml'].map(enginePath), ['/mnt/c/a b/forge.toml', '/mnt/d/p/forge.toml', '/a\\b/forge.toml'])

const demo = { project: 'demo', file: '/a/forge.toml', running: true, replicas: [] }
const list = merge([demo], ['/a/forge.toml', '/b/shop/forge.toml'])
assert.equal(list.length, 2)
assert.equal(list[0], demo)
assert.deepEqual([list[1].project, list[1].running, list[1].addedOnly], ['shop', false, true])

assert.deepEqual([0, 1023, 1536, 200 * 1024 ** 2, 5 * 1024 ** 3].map(bytes), ['0 B', '1023 B', '1.5 KiB', '200 MiB', '5.0 GiB'])
assert.deepEqual(port('127.0.0.1:18090->127.0.0.1:4242->8080'), { host: '127.0.0.1:18090', label: '18090:8080' })
assert.deepEqual(mount('/d/forge/volumes/shop/data:/data:ro'), { from: '/d/forge/volumes/shop/data', to: '/data', ro: true, volume: 'shop/data' })
assert.deepEqual(mount('/srv/x:/x'), { from: '/srv/x', to: '/x', ro: false, volume: null })

const a = { cpu_usec: 1e6, memory: 5, rx: 100, tx: 0 }
assert.deepEqual(sample(a, { cpu_usec: 2e6, memory: 7, rx: 300, tx: 0 }, 2000), { cpu: 50, memory: 7, rx: 100, tx: 0 })
assert.equal(sample(a, { ...a, cpu_usec: 0 }, 2000).cpu, 0) // a process that exited takes its time with it

assert.deepEqual(words(`sh -c 'echo "a b"' "" a\\ b "x'\\"y"`), ['sh', '-c', 'echo "a b"', '', 'a b', `x'"y`])
assert.throws(() => words('echo "a'))
assert.deepEqual([0, 3, 70, 130].map(n => ceiling(n)), [1, 5, 100, 200])
for (const n of [1, 1500, 700000, 1023 * 1024]) assert.ok(ceiling(n, 1024) >= n && ceiling(n, 1024) <= n * 2.6, n)
const dist = new URL('dist/', import.meta.url)
for (const f of readdirSync(dist).filter(f => /\.(js|html)$/.test(f))) {
  for (const [, name] of readFileSync(new URL(f, dist), 'utf8').matchAll(/(?:\b(?:button|icon)\('|data-icon=")(\w+)/g)) assert.ok(ICONS[name], `${f}: no icon ${name}`)
}
console.log('ok')
