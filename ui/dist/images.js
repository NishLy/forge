// Local images, Docker Hub search, pulling and running.

import { bytes, plain, words } from './lib.js'
import { ask, button, empty, fail, h, invoke, redraw, run, table } from './ui.js'

const pulls = new Map() // image -> forge's last progress line
let images = null
let found = { term: '', rows: null, busy: false }
let current = null // the view on screen, if it is one of ours

async function load() {
  try {
    images = JSON.parse(await invoke('images'))
  } catch (e) {
    images ??= []
    fail('Cannot list images', e)
  }
  current?.draw()
}

async function pull(image) {
  if (!image || pulls.has(image)) return
  pulls.set(image, 'Starting…')
  current?.draw()
  try {
    await run(`pull ${image}`, 'pull', { image }, line => { if (pulls.has(image)) { pulls.set(image, line); current?.draw() } })
  } catch (e) {
    fail(`Cannot pull ${image}`, e)
  }
  pulls.delete(image)
  load()
}

const progress = () => [...pulls].map(([image, line]) => h('p', { role: 'status' }, h('strong', {}, `Pulling ${image} `), h('span', { class: 'muted' }, line)))

export function imagesView(app) {
  const list = h('div', { class: 'stack' })
  const input = h('input', { 'aria-label': 'Image to pull', placeholder: 'nginx:1.27 or ghcr.io/org/app:tag', required: true })
  const form = h('form', { class: 'bar', onsubmit: e => { e.preventDefault(); pull(input.value.trim()); input.value = '' } }, input, button('download', 'Pull', { class: 'primary' }))
  const deleting = new Set()

  async function remove(i) {
    if (!(await ask(`Delete ${i.name}?`, 'The image is removed from this computer. You can pull it again.', 'Delete'))) return
    deleting.add(i.id)
    draw()
    try {
      await run(`delete image ${i.name}`, 'rmi', { image: i.id })
    } catch (e) {
      fail(`Cannot delete ${i.name}`, e)
    }
    deleting.delete(i.id)
    load()
  }

  function draw() {
    redraw(list, [images, [...pulls], [...deleting]], () => [
      ...progress(),
      !images ? empty('Loading…') : !images.length ? empty('No images yet. Pull one above, or search Docker Hub.', 'layers')
        : table(['Name', 'Status', 'Size', 'Created', ''], images.map(i => h('tr', {},
          h('td', { class: 'wrap' }, i.name), h('td', {}, i.in_use ? 'In use' : 'Unused'), h('td', {}, bytes(i.size)),
          h('td', {}, i.created ? new Date(i.created).toLocaleDateString() : ''),
          h('td', { class: 'actions' },
            button('play', 'Run…', { 'data-key': `run ${i.id}`, 'aria-label': `Run ${i.name}`, onclick: () => runDialog(app, i.name) }),
            button('trash', 'Delete', { 'data-key': `delete ${i.id}`, 'aria-label': `Delete ${i.name}`, disabled: i.in_use || deleting.has(i.id), title: i.in_use ? 'Stop its containers first' : null, onclick: () => remove(i) }))))),
    ])
  }
  const view = { el: h('div', { class: 'page' }, h('h2', {}, 'Images'), form, list), draw, close: () => { current = null } }
  current = view
  load()
  return view
}

export function hubView(app) {
  const list = h('div', { class: 'stack' })
  const input = h('input', { type: 'search', 'aria-label': 'Search Docker Hub', placeholder: 'Search Docker Hub', required: true })
  input.value = found.term
  const form = h('form', { class: 'bar', onsubmit: search }, input, button('search', 'Search', { class: 'primary' }))

  async function search(e) {
    e.preventDefault()
    const mine = found = { term: input.value.trim(), rows: null, busy: true }
    draw()
    try {
      mine.rows = JSON.parse(await run(`search Docker Hub for ${mine.term}`, 'search', { term: mine.term }))
    } catch (err) {
      fail('Cannot search Docker Hub', err)
    }
    mine.busy = false
    current?.draw()
  }

  function draw() {
    const have = new Set((images ?? []).map(i => i.name.replace(/:latest$/, '')))
    redraw(list, [found, [...pulls], [...have]], () => [
      ...progress(),
      found.busy ? empty('Searching…') : !found.rows ? empty('Find an image to pull and run.', 'cloud')
        : !found.rows.length ? empty(`Nothing on Docker Hub matches “${found.term}”.`, 'search')
          : table(['Image', 'Pulls', 'Stars', ''], found.rows.map(r => h('tr', {},
            h('td', { class: 'wrap' }, h('strong', {}, r.name), r.official ? h('span', { class: 'tag' }, 'Official') : '', h('br'), h('span', { class: 'muted' }, r.description ?? '')),
            h('td', {}, Intl.NumberFormat('en', { notation: 'compact' }).format(r.pulls ?? 0)), h('td', {}, (r.stars ?? 0).toLocaleString()),
            h('td', { class: 'actions' }, have.has(r.name)
              ? button('play', 'Run…', { 'data-key': `run ${r.name}`, 'aria-label': `Run ${r.name}`, onclick: () => runDialog(app, r.name) })
              : button('download', 'Pull', { 'data-key': `pull ${r.name}`, 'aria-label': `Pull ${r.name}`, disabled: pulls.has(r.name), onclick: () => pull(r.name) }))))),
    ])
  }
  const view = { el: h('div', { class: 'page' }, h('h2', {}, 'Docker Hub'), form, list), draw, close: () => { current = null } }
  current = view
  if (!images) load()
  return view
}

function runDialog(app, image) {
  const lines = id => box.querySelector(`#run-${id}`).value.split('\n').map(l => l.trim()).filter(Boolean)
  const field = (id, label, hint, control) => h('p', {}, h('label', { for: `run-${id}` }, label), control, h('small', { class: 'muted' }, hint))
  const area = (id, placeholder) => h('textarea', { id: `run-${id}`, rows: 2, placeholder, spellcheck: 'false' })
  const error = h('p', { class: 'notice', role: 'alert', hidden: true })
  const go = button('play', 'Run', { class: 'primary' })
  const name = h('input', { id: 'run-name', required: true, pattern: '[A-Za-z0-9][A-Za-z0-9\\-]*', title: 'Letters, digits and -' })
  name.value = image.split('/').at(-1).split(/[:@]/)[0].replace(/[^A-Za-z0-9-]/g, '-').replace(/^-+/, '')
  const box = h('dialog', { class: 'run', 'aria-labelledby': 'run-title', onclose: () => box.remove() },
    h('form', { onsubmit: async e => {
      e.preventDefault()
      error.hidden = true
      go.disabled = true
      try {
        const file = await run(`create ${name.value} from ${image}`, 'create', {
          name: name.value, image, ports: lines('ports'), volumes: lines('volumes'), env: lines('env'), cmd: words(box.querySelector('#run-cmd').value),
        })
        box.close()
        app.go('containers')
        await app.refresh()
        app.up(file)
      } catch (err) {
        error.textContent = plain(err instanceof Error ? err.message : String(err))
        fail(`Cannot run ${image}`, err)
        error.hidden = false
        go.disabled = false
      }
    } },
    h('h2', { id: 'run-title' }, `Run ${image}`),
    field('name', 'Name', 'Letters, digits and -.', name),
    field('ports', 'Ports', 'One per line: host port:container port. Add 127.0.0.1: in front to keep it on this computer.', area('ports', '127.0.0.1:8080:80')),
    field('volumes', 'Volumes', 'One per line: volume name or host path, then the path in the container.', area('volumes', 'data:/data')),
    field('env', 'Environment', 'One per line.', area('env', 'KEY=value')),
    field('cmd', 'Command', "Leave empty for the image's own.", h('input', { id: 'run-cmd', spellcheck: 'false' })),
    error,
    h('div', { class: 'bar end' }, button('close', 'Cancel', { type: 'button', onclick: () => box.close() }), go)))
  document.body.append(box)
  box.showModal()
}
