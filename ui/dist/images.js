// Local images, Docker Hub search, pulling, building and running.

import { bytes, plain, words } from './lib.js'
import { ask, button, empty, fail, h, invoke, pickFile, redraw, run, table } from './ui.js'

const pulls = new Map() // image -> forge's last progress line
const builds = new Map() // image -> the build's last line
let lastBuild = { dir: '', image: '', stage: '', args: '' } // what the build form starts with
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

async function build({ dir, image, stage, args, fresh }) {
  builds.set(image, 'Starting…')
  current?.draw()
  try {
    await run(`build ${image}`, 'build', { dir, image, stage, args, fresh }, line => { if (builds.has(image)) { builds.set(image, line); current?.draw() } })
  } catch (e) {
    fail(`Cannot build ${image}`, e)
  }
  builds.delete(image)
  load()
}

const status = (what, jobs) => [...jobs].map(([image, line]) => h('p', { class: 'job', role: 'status' }, h('strong', {}, `${what} ${image} `), h('span', { class: 'muted' }, line)))
const progress = () => [...status('Building', builds), ...status('Pulling', pulls)]

const field = (control, label, hint) => h('p', {}, h('label', { for: control.id }, label), control, h('small', { class: 'muted' }, hint))
const lines = text => text.split('\n').map(l => l.trim()).filter(Boolean)

export function imagesView(app) {
  const list = h('div', { class: 'stack' })
  const input = h('input', { 'aria-label': 'Image to pull', placeholder: 'nginx:1.27 or ghcr.io/org/app:tag', required: true })
  const form = h('form', { class: 'bar', onsubmit: e => { e.preventDefault(); pull(input.value.trim()); input.value = '' } }, input, button('download', 'Pull', { class: 'primary' }))
  const deleting = new Set()

  async function remove(i) {
    if (!(await ask(`Delete ${i.name}?`, 'The image is removed from this computer. You can pull or build it again.', 'Delete'))) return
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
    redraw(list, [images, [...builds], [...pulls], [...deleting]], () => [
      ...progress(),
      !images ? empty('Loading…') : !images.length ? empty('No images yet. Pull one above, build one from a Dockerfile, or search Docker Hub.', 'layers')
        : table(['Name', 'Status', 'Size', 'Created', ''], images.map(i => h('tr', {},
          h('td', { class: 'wrap' }, i.name), h('td', {}, i.in_use ? 'In use' : 'Unused'), h('td', {}, bytes(i.size)),
          h('td', {}, i.created ? new Date(i.created).toLocaleDateString() : ''),
          h('td', { class: 'actions' },
            button('play', 'Run…', { 'data-key': `run ${i.id}`, 'aria-label': `Run ${i.name}`, onclick: () => runDialog(app, i.name) }),
            button('trash', 'Delete', { 'data-key': `delete ${i.id}`, 'aria-label': `Delete ${i.name}`, disabled: i.in_use || deleting.has(i.id), title: i.in_use ? 'Stop its containers first' : null, onclick: () => remove(i) }))))),
    ])
  }
  const view = { el: h('div', { class: 'page' }, h('div', { class: 'bar' }, h('h2', { class: 'grow' }, 'Images'), button('build', 'Build…', { onclick: buildDialog })), form, list), draw, close: () => { current = null } }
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
    redraw(list, [found, [...builds], [...pulls], [...have]], () => [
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

function buildDialog() {
  const dir = h('input', { id: 'build-dir', required: true, pattern: '/.*|[A-Za-z]:[\\\\\\/].*', title: 'A full path', placeholder: '/home/me/app', spellcheck: 'false' })
  const image = h('input', { id: 'build-image', required: true, pattern: '[A-Za-z0-9]([A-Za-z0-9._\\-\\/:]*[A-Za-z0-9])?', title: 'Such as myapp or ghcr.io/me/app:v1', placeholder: 'myapp', spellcheck: 'false' })
  const stage = h('input', { id: 'build-stage', spellcheck: 'false', placeholder: 'builder' })
  const args = h('textarea', { id: 'build-args', rows: 2, placeholder: 'VERSION=1.2', spellcheck: 'false' })
  const fresh = h('input', { id: 'build-fresh', type: 'checkbox' })
  dir.value = lastBuild.dir
  image.value = lastBuild.image
  stage.value = lastBuild.stage
  args.value = lastBuild.args
  // The folder's name is the image's, until the user gives another.
  const suggest = () => (dir.value.replace(/[\\/]+$/, '').split(/[\\/]/).at(-1) ?? '').toLowerCase().replace(/[^a-z0-9._-]/g, '-').replace(/^[^a-z0-9]+|[^a-z0-9]+$/g, '')
  let suggested = suggest()
  const named = () => {
    if (!image.value || image.value === suggested) image.value = suggest()
    suggested = suggest()
  }
  dir.oninput = named
  async function choose() {
    try {
      const picked = await pickFile({ title: 'Folder with a Dockerfile', directory: true, defaultPath: dir.value || undefined })
      if (picked) { dir.value = picked; named() }
    } catch (e) {
      fail('Cannot open the folder picker', e)
    }
  }
  const error = h('p', { class: 'notice', role: 'alert', hidden: true })
  const box = h('dialog', { 'aria-labelledby': 'build-title', onclose: () => box.remove() },
    h('form', { onsubmit: e => {
      e.preventDefault()
      const name = image.value.trim()
      error.hidden = !builds.has(name)
      error.textContent = `${name} is being built already.`
      if (!error.hidden) return
      lastBuild = { dir: dir.value, image: name, stage: stage.value.trim(), args: args.value }
      box.close()
      build({ ...lastBuild, args: lines(args.value), fresh: fresh.checked })
    } },
    h('h2', { id: 'build-title' }, 'Build an image'),
    h('p', {}, h('label', { for: 'build-dir' }, 'Folder'), h('span', { class: 'bar' }, dir, button('folder', 'Choose…', { type: 'button', onclick: choose })), h('small', { class: 'muted' }, 'It holds the Dockerfile and the files it copies.')),
    field(image, 'Image name', 'An image with this name is replaced.'),
    field(stage, 'Stage', 'The stage to build, by its AS name. Leave empty for the last one.'),
    field(args, 'Build arguments', "One per line, for the Dockerfile's ARG."),
    h('p', {}, h('label', { class: 'check' }, fresh, 'Build without the cache'), h('small', { class: 'muted' }, 'Runs every step again, for example to get newer packages.')),
    error,
    h('div', { class: 'bar end' }, button('close', 'Cancel', { type: 'button', onclick: () => box.close() }), button('build', 'Build', { class: 'primary' }))))
  document.body.append(box)
  box.showModal()
}

function runDialog(app, image) {
  const area = (id, placeholder) => h('textarea', { id: `run-${id}`, rows: 2, placeholder, spellcheck: 'false' })
  const ports = area('ports', '127.0.0.1:8080:80'), volumes = area('volumes', 'data:/data'), env = area('env', 'KEY=value')
  const cmd = h('input', { id: 'run-cmd', spellcheck: 'false' })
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
          name: name.value, image, ports: lines(ports.value), volumes: lines(volumes.value), env: lines(env.value), cmd: words(cmd.value),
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
    field(name, 'Name', 'Letters, digits and -.'),
    field(ports, 'Ports', 'One per line: host port:container port. Add 127.0.0.1: in front to keep it on this computer.'),
    field(volumes, 'Volumes', 'One per line: volume name or host path, then the path in the container.'),
    field(env, 'Environment', 'One per line.'),
    field(cmd, 'Command', "Leave empty for the image's own."),
    error,
    h('div', { class: 'bar end' }, button('close', 'Cancel', { type: 'button', onclick: () => box.close() }), go)))
  document.body.append(box)
  box.showModal()
}
