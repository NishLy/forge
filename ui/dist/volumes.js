// Named volumes: list, browse, delete.

import { bytes } from './lib.js'
import { fileBrowser } from './files.js'
import { ask, button, empty, fail, h, invoke, redraw, run, table } from './ui.js'

/** With `open` (PROJECT/NAME), shows that volume's files. */
export function volumesView(app, open) {
  if (open) {
    const files = fileBrowser({ volume: open })
    return {
      el: h('div', { class: 'detail' }, h('header', {}, button('back', 'Volumes', { onclick: () => app.go('volumes') }), h('div', { class: 'grow' }, h('h2', {}, open))), h('div', { class: 'body' }, files.el)),
      leave: files.leave,
    }
  }
  const list = h('div', { class: 'stack' })
  let volumes = null
  const deleting = new Set()

  async function load() {
    try {
      volumes = JSON.parse(await invoke('volumes'))
    } catch (e) {
      volumes ??= []
      fail('Cannot list volumes', e)
    }
    draw()
  }

  async function remove(id) {
    if (!(await ask(`Delete volume ${id}?`, 'All data in this volume will be deleted. This cannot be undone.', 'Delete volume'))) return
    deleting.add(id)
    draw()
    try {
      await run(`delete volume ${id}`, 'volume_rm', { volume: id })
    } catch (e) {
      fail(`Cannot delete ${id}`, e)
    }
    deleting.delete(id)
    load()
  }

  function draw() {
    redraw(list, [volumes, [...deleting]], () => !volumes ? empty('Loading…') : !volumes.length ? empty('No volumes yet. Projects create them when they start.', 'disk')
      : table(['Name', 'Project', 'Size', 'Used by', ''], volumes.map(v => {
        const id = `${v.project}/${v.name}`
        return h('tr', {},
          h('td', {}, v.name), h('td', {}, v.project), h('td', {}, bytes(v.size)), h('td', { class: 'wrap' }, v.used_by.join(', ') || 'Nothing running'),
          h('td', { class: 'actions' },
            button('folder', 'Browse', { 'data-key': `open ${id}`, 'aria-label': `Browse ${id}`, onclick: () => app.go('volumes', id) }),
            button('trash', 'Delete', { 'data-key': `delete ${id}`, 'aria-label': `Delete ${id}`, disabled: v.used_by.length > 0 || deleting.has(id), title: v.used_by.length ? 'Stop its project first' : null, onclick: () => remove(id) })))
      })))
  }
  load()
  return { el: h('div', { class: 'page' }, h('div', { class: 'bar' }, h('h2', { class: 'grow' }, 'Volumes'), button('restart', 'Refresh', { onclick: load })), list), draw }
}
