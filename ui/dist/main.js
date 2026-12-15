// Pure helpers; ui/check.mjs runs everything above the marker below.

/** Log text without ANSI escape codes (colours, cursor moves, window titles). */
function plain(text) {
  return text
    .replace(/\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)?|[ -/]*[0-~])/g, '')
    .replace(/\r\n?/g, '\n')
}

/** What the sidebar shows: the projects forge knows, then the added files it does not. */
function merge(known, added) {
  const files = new Set(known.map(p => p.file))
  return [
    ...known,
    ...added.filter(f => !files.has(f)).map(file => ({
      project: file.split('/').at(-2) || file, file, running: false, replicas: [], addedOnly: true,
    })),
  ]
}

// --- window ---

const { invoke } = window.__TAURI__.core
const $ = id => document.getElementById(id)

let known = []
let added = JSON.parse(localStorage.getItem('added') ?? '[]')
let selected = null
let loaded = false
let drawn = ''
const starting = new Set()
const stopping = new Set()
const errors = new Map()

/** Runs fn every ms while the window is visible; calls made during a run share it. */
function poll(fn, ms) {
  let job = null
  const tick = async () => {
    if (!document.hidden) await (job ??= fn().finally(() => (job = null)))
  }
  setInterval(tick, ms)
  document.addEventListener('visibilitychange', tick)
  return tick
}

const refresh = poll(async () => {
  try {
    known = JSON.parse(await invoke('ps'))
    show('app-error', '')
  } catch (e) {
    show('app-error', `Cannot list projects. ${plain(String(e))}`)
  }
  loaded = true
  draw()
}, 2000)

const refreshLog = poll(async () => {
  const file = selected
  if (!file) return
  let text
  try {
    text = plain(await invoke('logs', { file })) || 'The log is empty.'
  } catch (e) {
    text = plain(String(e))
  }
  if (file === selected) setLog(text)
}, 1000)

function setLog(text) {
  const log = $('log')
  if (log.textContent === text) return
  const atEnd = log.scrollHeight - log.scrollTop - log.clientHeight < 8
  log.textContent = text
  if (atEnd) log.scrollTop = log.scrollHeight
}

function show(id, text) {
  if ($(id).textContent !== text) $(id).textContent = text
  $(id).hidden = !text
}

function saveAdded(files) {
  added = files
  localStorage.setItem('added', JSON.stringify(added))
}

function el(tag, text, props = {}) {
  return Object.assign(document.createElement(tag), { textContent: text }, props)
}

function status({ file, running }) {
  if (stopping.has(file)) return 'stopping…'
  if (starting.has(file)) return 'starting…'
  return running ? 'running' : 'stopped'
}

function draw() {
  const list = merge(known, added)
  if (!list.some(p => p.file === selected)) select(list[0]?.file ?? null)

  // Redraw only on a change, so polling does not disturb focus or a text selection.
  const now = JSON.stringify([list, selected, loaded, [...starting], [...stopping], [...errors]])
  if (now === drawn) return
  drawn = now

  const focused = document.activeElement?.dataset.key
  $('projects').replaceChildren(...list.map(p => {
    const li = el('li', '', { className: p.file === selected ? 'picked' : '' })
    const pick = el('button', p.project, { className: 'pick', title: p.file, onclick: () => { select(p.file); draw() } })
    pick.dataset.key = `pick ${p.file}`
    pick.ariaCurrent = p.file === selected ? 'true' : null
    pick.append(el('span', status(p), { className: p.running ? 'healthy' : 'muted' }))
    li.append(pick)
    if (p.addedOnly && !starting.has(p.file)) {
      const remove = el('button', '×', { title: 'Remove from list', ariaLabel: `Remove ${p.project} from list` })
      remove.onclick = () => { saveAdded(added.filter(f => f !== p.file)); errors.delete(p.file); draw(); $('add').focus() }
      li.append(remove)
    }
    return li
  }))
  if (focused) [...document.querySelectorAll('[data-key]')].find(b => b.dataset.key === focused)?.focus()

  const p = list.find(p => p.file === selected)
  $('project').hidden = !p
  $('empty').hidden = !!p
  $('empty').textContent = loaded ? 'No projects yet. Add a forge.toml to begin.' : 'Loading…'
  if (!p) return

  $('name').textContent = p.project
  $('file').textContent = p.file
  show('error', errors.get(p.file) ?? '')
  const busy = starting.has(p.file) || stopping.has(p.file)
  $('start').textContent = starting.has(p.file) ? 'Starting…' : 'Start'
  $('stop').textContent = stopping.has(p.file) ? 'Stopping…' : 'Stop'
  $('start').disabled = busy || p.running
  // Replicas can outlive a killed controller; Stop still has to reach them.
  $('stop').disabled = stopping.has(p.file) || !(p.running || p.replicas.length)

  show('no-replicas', p.replicas.length ? '' : p.running || starting.has(p.file)
    ? 'No replicas yet. Images may still be downloading.' : 'Not running.')
  $('replicas').hidden = !p.replicas.length
  $('rows').replaceChildren(...p.replicas.map(r => {
    const tr = el('tr', '')
    tr.append(el('td', r.service), el('td', r.name),
      el('td', r.old ? `${r.state} (old version)` : r.state, { className: r.state }),
      el('td', r.pid), el('td', r.ports.join('\n')))
    return tr
  }))
}

function select(file) {
  if (file === selected) return
  selected = file
  $('log').textContent = ''
  refreshLog()
}

async function act(command, pending, file) {
  // forge may forget a stopped project; keep it listed so it can be started again.
  if (!added.includes(file)) saveAdded([...added, file])
  errors.delete(file)
  pending.add(file)
  draw()
  try {
    await invoke(command, { file })
  } catch (e) {
    errors.set(file, plain(String(e)))
  }
  await refresh() // may join a ps that began before the command ended
  await refresh()
  pending.delete(file)
  draw()
}

$('start').onclick = () => act('up', starting, selected)
$('stop').onclick = () => act('down', stopping, selected)
$('add').onclick = async () => {
  try {
    const file = await window.__TAURI__.dialog.open({
      title: 'Add a forge.toml', filters: [{ name: 'forge project', extensions: ['toml'] }],
    })
    if (!file) return
    if (!added.includes(file)) saveAdded([...added, file])
    select(file)
    draw()
  } catch (e) {
    show('app-error', `Cannot open the file picker. ${e}`)
  }
}

refresh()
