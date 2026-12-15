// node ui/check.mjs: checks the pure helpers of dist/main.js.
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const source = readFileSync(new URL('dist/main.js', import.meta.url), 'utf8').split('// --- window ---')[0]
const { plain, merge } = new Function(`${source}; return { plain, merge }`)()

assert.equal(plain('\x1b[1;32mapi |\x1b[0m ok\r\n'), 'api | ok\n')
assert.equal(plain('\x1b]0;title\x07a\x1b]8;;http://x\x1b\\b\x1b(Bc\x1b[?25ld'), 'abcd')
assert.equal(plain('[1m] <b>é</b>'), '[1m] <b>é</b>')

const demo = { project: 'demo', file: '/a/forge.toml', running: true, replicas: [] }
const list = merge([demo], ['/a/forge.toml', '/b/shop/forge.toml'])
assert.equal(list.length, 2)
assert.equal(list[0], demo)
assert.deepEqual([list[1].project, list[1].running, list[1].addedOnly], ['shop', false, true])
console.log('ok')
