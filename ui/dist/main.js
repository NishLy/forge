// Shared state, polling, navigation and the Containers view.

import { bytes, enginePath, merge, plain, port, sample } from './lib.js'
import { MAX_SAMPLES } from './chart.js'
import { detail } from './detail.js'
import { hubView, imagesView } from './images.js'
import { $, ask, button, clearConsole, empty, fail, h, icon, invoke, pickFile, poll, redraw, run, showConsole, table } from './ui.js'
import { settingsView } from './settings.js'
import { volumesView } from './volumes.js'

let known = [], loaded = false
let added = JSON.parse(localStorage.getItem('added') ?? '[]')
const histories = new Map() // "project name pid" -> samples
let last = { at: 0, rows: new Map() }

const app = {
  busy: new Map(), // "file" or "file service/replica" -> what is happening to it
  projects: () => merge(known, added),
  project: file => app.projects().find(p => p.file === file),
  history(file, name) {
    const p = app.project(file)
    const r = p?.replicas.find(r => r.name === name)
    return histories.get(`${p?.project} ${name} ${r?.pid}`) ?? []
  },
  refresh: async () => { await refresh(); await refresh() }, // the first may join a ps that began before the change

  /** `what` the user asked for, as in 'start shop'. */
  async act(key, label, what, command, args) {
    if (app.busy.has(key)) return
    app.busy.set(key, label)
    draw()
    try {
      await run(what, command, args)
    } catch (e) {
      fail(`Cannot ${what}`, e)
    }
    await app.refresh()
    app.busy.delete(key)
    draw()
  },
  up(file) {
    remember(file)
    return app.act(file, 'starting…', `start ${name(file)}`, 'up', { file })
  },
  down(file) {
    remember(file)
    return app.act(file, 'stopping…', `stop ${name(file)}`, 'down', { file })
  },
  scale: (p, service, replicas) => app.act(`${p.file} ${service}`, 'changing…', `set ${service} to ${replicas} replica${replicas === 1 ? '' : 's'}`, 'scale', { file: p.file, service, replicas }),
  restart: (p, r) => app.act(`${p.file} ${r.name}`, 'restarting…', `restart ${r.name}`, 'restart', { file: p.file, replica: r.name }),

  async go(to, arg) {
    if (view?.leave && !(await view.leave())) return
    view?.close?.()
    view = views[to](arg)
    $('view').replaceChildren(view.el)
    for (const b of document.querySelectorAll('[data-view]')) {
      if (b.dataset.view === (to === 'detail' ? 'containers' : to)) b.setAttribute('aria-current', 'page')
      else b.removeAttribute('aria-current')
    }
    draw()
  },
}

const views = {
  containers: containersView,
  detail: ({ file, name }) => detail(app, file, name),
  images: () => imagesView(app),
  volumes: open => volumesView(app, open),
  hub: () => hubView(app),
  settings: settingsView,
}
let view = null
const draw = () => view?.draw?.()
const name = file => app.project(file)?.project ?? file

// forge forgets a stopped project; keep it listed so it can be started again.
function remember(file) {
  if (!added.includes(file) && !app.project(file)?.created) saveAdded([...added, file])
}

function saveAdded(files) {
  added = files
  localStorage.setItem('added', JSON.stringify(added))
}

let psError = ''
const refresh = poll(async () => {
  let error = ''
  try {
    const [ps, rows] = await Promise.all([invoke('ps'), invoke('stats')])
    known = JSON.parse(ps)
    record(JSON.parse(rows))
  } catch (e) {
    error = String(e)
    $('cpu').textContent = $('ram').textContent = '–'
  }
  if (error && error !== psError) fail('Cannot list containers', error) // once, not on every poll
  psError = error
  loaded = true
  draw()
}, 2000)

poll(async () => view?.tick?.(), 1000)

function record(rows) {
  const at = Date.now(), now = new Map()
  for (const row of rows) {
    const pid = known.find(p => p.project === row.project)?.replicas.find(r => r.name === row.name)?.pid
    const key = `${row.project} ${row.name} ${pid}`
    now.set(key, row)
    // A rate needs two readings.
    if (last.rows.has(key)) histories.set(key, [...(histories.get(key) ?? []), { at, ...sample(last.rows.get(key), row, at - last.at) }].slice(-MAX_SAMPLES))
  }
  for (const key of histories.keys()) if (!now.has(key)) histories.delete(key)
  last = { at, rows: now }
  $('cpu').textContent = `${[...histories.values()].reduce((sum, s) => sum + s.at(-1).cpu, 0).toFixed(1)}%`
  $('ram').textContent = bytes(rows.reduce((sum, r) => sum + r.memory, 0))
}

function containersView() {
  const list = h('div', { class: 'stack' })

  async function add() {
    try {
      const picked = await pickFile({ title: 'Add a forge.toml', filters: [{ name: 'forge project', extensions: ['toml'] }] })
      const file = picked && enginePath(picked)
      if (file && !app.project(file)) saveAdded([...added, file])
      draw()
    } catch (e) {
      fail('Cannot open the file picker', e)
    }
  }

  async function remove(p) {
    if (!(await ask(`Delete ${p.project}?`, `${p.running ? 'It is stopped first. ' : ''}Its container settings are deleted. Its image and volumes stay.`, 'Delete'))) return
    app.act(p.file, 'deleting…', `delete ${p.project}`, 'remove', { project: p.project })
  }

  function project(p) {
    const busy = app.busy.get(p.file)
    const key = (what, id = '') => ({ 'data-key': `${what} ${p.file} ${id}` })
    const head = h('tr', { class: 'project' },
      h('td', { colspan: 2 }, button('box', p.project, { class: 'link', ...key('open'), title: p.file, onclick: () => app.go('detail', { file: p.file }) })),
      h('td', { colspan: 5 }, h('span', { class: `status ${p.running && !busy ? 'healthy' : 'muted'}` }, busy ?? (p.running ? 'running' : p.replicas.length ? 'controller stopped' : 'stopped'))),
      h('td', { class: 'actions' },
        p.running || (p.replicas.length && !busy)
          // Replicas can outlive a killed controller; Stop still has to reach them.
          ? button('stop', 'Stop', { ...key('toggle'), 'aria-label': `Stop ${p.project}`, disabled: !!busy && busy !== 'starting…', onclick: () => app.down(p.file) })
          : button('play', 'Start', { ...key('toggle'), class: 'primary', 'aria-label': `Start ${p.project}`, disabled: !!busy, onclick: () => app.up(p.file) }),
        p.created ? button('trash', 'Delete', { ...key('delete'), 'aria-label': `Delete ${p.project}`, disabled: !!busy, onclick: () => remove(p) })
          : p.addedOnly && button('close', 'Remove', { ...key('delete'), 'aria-label': `Remove ${p.project} from list`, title: 'Only removes it from this list', disabled: !!busy, onclick: () => { saveAdded(added.filter(f => f !== p.file)); draw() } })))
    const names = [...new Set([...Object.keys(p.services), ...p.replicas.map(r => r.service)])]
    return [head, ...names.flatMap(s => service(p, s, key))]
  }

  function service(p, s, key) {
    const want = p.services[s] ?? 0
    const busy = app.busy.get(`${p.file} ${s}`)
    const rows = p.replicas.filter(r => r.service === s)
    const bad = p.running && want ? p.failing?.[s] : null
    const trouble = bad ? [h('tr', {}, h('td', { colspan: 8, class: 'wrap' }, h('p', { class: 'notice' },
      `${s} keeps stopping, ${bad.count} time${bad.count === 1 ? '' : 's'} in a row. Last time: ${bad.reason}.${bad.output ? `\n${plain(bad.output)}` : ''}\nforge keeps trying, at most 30 seconds apart. To try now, stop the service and start it.`)))] : []
    const locked = !p.running || !!busy || app.busy.has(p.file)
    const set = (what, label, name, text, n) => button(name, text, { ...key(what, s), 'aria-label': label, title: text ? null : label, disabled: locked || n < 0, onclick: () => app.scale(p, s, n) })
    const count = h('td', { class: 'count' }, set('less', `One replica less of ${s}`, 'minus', '', want - 1), h('span', { 'aria-label': `${want} replicas wanted` }, want), set('more', `One replica more of ${s}`, 'plus', '', want + 1))
    const toggle = want ? set('service', `Stop ${s}`, 'stop', 'Stop', 0) : set('service', `Start ${s}`, 'play', 'Start', 1)
    if (!rows.length) {
      return [h('tr', {}, h('td', { class: 'name' }, s), h('td'), h('td', {}, h('span', { class: `status ${bad && !busy ? 'unhealthy' : 'muted'}` }, busy ?? (bad ? (bad.loop ? 'crash loop' : 'restarting') : want ? 'waiting to start' : 'stopped'))), h('td'), h('td'), h('td'), count, h('td', { class: 'actions' }, toggle)), ...trouble]
    }
    return [...rows.map((r, i) => {
      const now = app.history(p.file, r.name).at(-1)
      const doing = app.busy.get(`${p.file} ${r.name}`)
      return h('tr', {},
        h('td', { class: 'name' }, h('button', { class: 'link', ...key('replica', r.name), onclick: () => app.go('detail', { file: p.file, name: r.name }) }, r.name)),
        h('td', { class: 'wrap muted' }, r.image ?? ''),
        h('td', {}, h('span', { class: `status ${doing ? 'muted' : r.state}` }, doing ?? r.state + (r.old ? ' (old version)' : ''))),
        h('td', { class: 'number' }, now ? `${now.cpu.toFixed(1)}%` : ''), h('td', { class: 'number' }, now ? bytes(now.memory) : ''),
        h('td', { class: 'ports' }, r.ports.map(port).map(o => button('external', o.label, { class: 'link', ...key(`port ${o.host}`, r.name), title: `Open http://${o.host}`, onclick: () => run(`open http://${o.host}`, 'open_port', { addr: o.host }).catch(e => fail('Cannot open the browser', e)) }))),
        i ? h('td') : count,
        h('td', { class: 'actions' }, button('restart', 'Restart', { ...key('restart', r.name), 'aria-label': `Restart ${r.name}`, disabled: !p.running || !!doing || r.state === 'dead' || r.state === 'stopping', onclick: () => app.restart(p, r) }), i ? '' : toggle))
    }), ...trouble]
  }

  return {
    el: h('div', { class: 'page' }, h('div', { class: 'bar' }, h('h2', { class: 'grow' }, 'Containers'), button('plus', 'Add project…', { onclick: add })), list),
    draw() {
      const projects = app.projects()
      const usage = projects.flatMap(p => p.replicas.map(r => app.history(p.file, r.name).at(-1)))
      redraw(list, [projects, usage, loaded, [...app.busy]], () => !loaded ? empty('Loading…')
        : projects.length ? table(['Name', 'Image', 'Status', 'CPU', 'Memory', 'Ports', 'Replicas', ''], projects.flatMap(project))
          : empty('No containers yet. Run an image from Images or Docker Hub, or add a forge.toml.', 'box'))
    },
  }
}

for (const b of document.querySelectorAll('[data-icon]')) b.prepend(icon(b.dataset.icon))
for (const b of document.querySelectorAll('[data-view]')) b.onclick = () => app.go(b.dataset.view)
$('console-toggle').onclick = () => showConsole($('console').hidden)
$('console-close').onclick = () => { showConsole(false); $('console-toggle').focus() }
$('console-clear').onclick = clearConsole
// Browser notices, such as a ResizeObserver's, come without an error object.
addEventListener('error', e => { if (e.error) fail('Unexpected error', e.error) })
addEventListener('unhandledrejection', e => fail('Unexpected error', e.reason))
app.go('containers')
refresh()
