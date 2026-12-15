// The file explorer, for replicas and volumes.

import { bytes } from './lib.js'
import { ask, button, empty, fail, h, icon, invoke, pickFile, pickSave, run, table } from './ui.js'

const join = (dir, name) => (dir === '/' ? '' : dir) + '/' + name

/** place: { replica: { file, name } } or { volume: 'project/name' }. Returns { el, leave() }; leave asks about unsaved text. */
export function fileBrowser(place) {
  let dir = '/'
  const el = h('div', { class: 'files' })
  let dirty = () => false

  async function open(path) {
    let list
    try {
      list = JSON.parse(await invoke('files', { place, path }))
    } catch (e) {
      if (!el.childElementCount) el.replaceChildren(empty('The files cannot be shown.'))
      return fail('Cannot open the directory', e)
    }
    dir = path
    dirty = () => false
    const parts = dir.split('/').filter(Boolean)
    el.replaceChildren(
      h('div', { class: 'bar' },
        h('nav', { class: 'crumbs', 'aria-label': 'Path' },
          h('button', { class: 'link', onclick: () => open('/') }, '/'),
          parts.map((p, i) => [h('button', { class: 'link', onclick: () => open('/' + parts.slice(0, i + 1).join('/')) }, p), i < parts.length - 1 ? '/' : ''])),
        button('restart', 'Refresh', { onclick: () => open(dir) }),
        button('upload', 'Import file…', { onclick: importFile })),
      list.truncated ? h('p', { class: 'muted' }, `Only the first ${list.entries.length} entries are shown.`) : '',
      list.entries.length || dir !== '/' ? table(['Name', 'Size', 'Modified', 'Mode', ''], [
        dir === '/' ? null : h('tr', {}, h('td', { colspan: 5 }, button('back', '.. (up)', { class: 'link', onclick: () => open('/' + parts.slice(0, -1).join('/')) }))),
        ...list.entries.map(row),
      ].filter(Boolean)) : empty('This directory is empty.', 'folder'))
  }

  function row(e) {
    const path = join(dir, e.name)
    const opens = e.dir || e.kind === 'file' || e.kind === 'link'
    return h('tr', {},
      h('td', {}, opens ? h('button', { class: 'link', onclick: () => (e.dir ? open(path) : edit(path)) }, icon(e.dir ? 'folder' : 'file'), e.name + (e.dir ? '/' : '')) : e.name,
        e.link === null ? '' : h('span', { class: 'muted' }, ` → ${e.link}`)),
      h('td', {}, e.kind === 'file' ? bytes(e.size) : ''),
      h('td', {}, new Date(e.modified * 1000).toLocaleString()),
      h('td', {}, e.mode),
      h('td', { class: 'actions' },
        e.kind === 'file' && button('download', 'Export…', { 'aria-label': `Export ${e.name}`, onclick: () => exportFile(path, e.name) }),
        button('trash', 'Delete', { 'aria-label': `Delete ${e.name}`, onclick: () => remove(path, e) })))
  }

  async function edit(path) {
    let text
    try {
      text = await invoke('file_read', { place, path })
    } catch (e) {
      return fail(path, e)
    }
    const box = h('textarea', { 'aria-label': path, spellcheck: 'false' })
    box.value = text
    text = box.value // the browser normalizes line ends
    dirty = () => box.value !== text
    const save = button('save', 'Save', { class: 'primary', onclick: async () => {
      save.disabled = true
      const sent = box.value
      try {
        await run(`save ${path}`, 'file_write', { place, path, text: sent })
        text = sent
      } catch (e) {
        fail(`Cannot save ${path}`, e)
      }
      save.disabled = !dirty()
      box.focus() // a disabled button drops the focus
    } })
    save.disabled = true
    box.oninput = () => { save.disabled = !dirty() }
    el.replaceChildren(
      h('div', { class: 'bar' }, h('strong', { class: 'grow' }, path), button('close', 'Close', { onclick: async () => { if (await leave()) open(dir) } }), save), box)
    box.focus()
    box.setSelectionRange(0, 0)
  }

  async function leave() {
    return !dirty() || ask('Discard changes?', 'The text you changed has not been saved.', 'Discard', 'close')
  }

  async function exportFile(path, name) {
    try {
      const to = await pickSave({ title: `Export ${name}`, defaultPath: name })
      if (to) await run(`export ${path} to ${to}`, 'file_export', { place, path, to })
    } catch (e) {
      fail(`Cannot export ${path}`, e)
    }
  }

  async function importFile() {
    try {
      const from = await pickFile({ title: `Import a file into ${dir}` })
      if (!from) return
      const name = from.split('/').at(-1)
      const there = JSON.parse(await invoke('files', { place, path: dir })).entries.some(e => e.name === name)
      if (there && !(await ask(`Replace ${name}?`, `${dir} already has a file with this name.`, 'Replace', 'upload'))) return
      await run(`import ${from} to ${join(dir, name)}`, 'file_import', { place, path: join(dir, name), from })
      open(dir)
    } catch (e) {
      fail('Cannot import the file', e)
    }
  }

  async function remove(path, e) {
    if (!(await ask(`Delete ${e.name}?`, `${path}${e.kind === 'dir' ? ' and everything in it' : ''} will be deleted. This cannot be undone.`, 'Delete'))) return
    try {
      await run(`delete ${path}`, 'file_delete', { place, path })
    } catch (err) {
      fail(`Cannot delete ${path}`, err)
    }
    open(dir)
  }

  open('/')
  return { el, leave }
}
