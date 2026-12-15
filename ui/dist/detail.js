// One container (Logs, Exec, Files, Stats, Volumes), or a whole project's log.

import { bytes, mount, plain } from './lib.js'
import { chart } from './chart.js'
import { fileBrowser } from './files.js'
import { textSize } from './settings.js'
import { button, empty, fail, h, invoke, Channel, redraw, table } from './ui.js'

const TABS = { Logs: 'logs', Exec: 'terminal', Files: 'folder', Stats: 'chart', Volumes: 'disk' } // and their icons

/** app: the shared state from main.js. Returns a view: { el, draw, tick, leave, close }. */
export function detail(app, file, name) {
  const head = h('header', {})
  const tabs = h('nav', { class: 'tabs', 'aria-label': 'Container' })
  const body = h('div', { class: 'body' })
  let tab = 'Logs', panel = null, terminal = null

  const panels = {
    Logs: () => logPanel(file, name),
    Exec: () => (terminal ??= execPanel(file, name)),
    Files: () => fileBrowser({ replica: { file, name } }),
    Stats: () => statsPanel(app, file, name),
    Volumes: () => volumesPanel(app, file, name),
  }

  async function show(t) {
    if (panel?.leave && !(await panel.leave())) return
    tab = t
    panel = panels[t]()
    body.replaceChildren(panel.el)
    panel.shown?.()
    draw()
    panel.tick?.()
  }

  function draw() {
    const p = app.project(file)
    const r = p?.replicas.find(r => r.name === name)
    redraw(head, [p?.project, p?.running, r?.state, r?.image, r?.pid, [...app.busy]], () => [
      button('back', 'Containers', { 'data-key': 'back', onclick: () => app.go('containers') }),
      h('div', { class: 'grow' }, h('h2', {}, name ?? p?.project ?? ''),
        h('p', { class: 'muted' }, name
          ? [p?.project, r?.image, r ? `${r.state}, pid ${r.pid}` : 'not running'].filter(Boolean).join(' · ')
          : `${file} · ${p?.running ? 'running' : 'stopped'}`)),
      r && button('restart', 'Restart', { 'data-key': 'restart', disabled: !p.running || app.busy.has(`${file} ${name}`), onclick: () => app.restart(p, r) }),
      r && button('stop', 'Stop service', { 'data-key': 'stop', disabled: !p.running || app.busy.has(`${file} ${r.service}`), onclick: () => app.scale(p, r.service, 0) }),
    ].filter(Boolean))
    if (name) redraw(tabs, [tab], () => Object.entries(TABS).map(([t, i]) => button(i, t, { 'data-key': t, 'aria-current': t === tab ? 'page' : null, onclick: () => show(t) })))
    panel?.draw?.()
  }

  show('Logs')
  return {
    el: h('div', { class: 'detail' }, head, name ? tabs : '', body),
    draw,
    tick: () => panel?.tick?.(),
    leave: () => panel?.leave?.() ?? true,
    close: () => terminal?.close(),
  }
}

function logPanel(file, replica) {
  const log = h('pre', { class: 'log scroll', tabindex: 0, role: 'region', 'aria-label': 'Log' })
  let busy = false
  return {
    el: log,
    async tick() {
      if (busy) return
      busy = true
      let text
      try {
        text = plain(await invoke('logs', { file, replica })) || 'The log is empty.'
      } catch (e) {
        text = plain(String(e))
      }
      busy = false
      if (log.textContent === text) return
      const atEnd = log.scrollHeight - log.scrollTop - log.clientHeight < 8
      log.textContent = text
      if (atEnd) log.scrollTop = log.scrollHeight
    },
  }
}

function execPanel(file, replica) {
  const screen = h('div', { class: 'screen' })
  const again = button('terminal', 'Start a new shell', { hidden: true, onclick: () => start() })
  const term = new window.Terminal({ fontSize: textSize(), cursorBlink: true, theme: { background: '#17181a' } })
  const fit = new window.FitAddon.FitAddon()
  term.loadAddon(fit)
  // Ctrl+Shift+C and V stay with the browser, which copies and pastes.
  term.attachCustomKeyEventHandler(e => !(e.ctrlKey && e.shiftKey && ['C', 'V'].includes(e.key.toUpperCase())))
  let id = null, opened = false, closed = false
  let sending = Promise.resolve() // one write at a time, so keys arrive in order
  term.onData(data => {
    const to = id
    if (to !== null) sending = sending.then(() => invoke('term_write', { id: to, data })).catch(() => {})
  })
  term.onResize(({ rows, cols }) => { if (id !== null) invoke('term_resize', { id, rows, cols }) })
  const resize = new ResizeObserver(() => { if (screen.clientWidth) fit.fit() })

  async function start() {
    again.hidden = true
    term.reset()
    const output = new Channel()
    let ended = false
    output.onmessage = data => {
      const chunk = new Uint8Array(data)
      if (chunk.length) return term.write(chunk)
      ended = true
      id = null
      term.write('\r\n[the shell ended]\r\n')
      again.hidden = false
    }
    try {
      const got = await invoke('term_open', { file, replica, rows: term.rows, cols: term.cols, output })
      if (closed) invoke('term_close', { id: got })
      else if (!ended) id = got
    } catch (e) {
      again.hidden = false
      fail('Cannot open a shell', e)
    }
    term.focus()
  }
  return {
    el: h('div', { class: 'exec' }, screen, again),
    shown() {
      if (!opened) {
        opened = true
        term.open(screen)
        fit.fit()
        resize.observe(screen)
        start()
      }
      term.focus()
    },
    close() {
      closed = true
      if (id !== null) invoke('term_close', { id })
      resize.disconnect()
      term.dispose()
    },
  }
}

function statsPanel(app, file, name) {
  const charts = [
    chart('CPU (100% is one core)', [{ name: 'CPU', key: 'cpu' }], v => `${v < 10 ? +v.toFixed(1) : Math.round(v)}%`),
    chart('Memory', [{ name: 'Memory', key: 'memory' }], bytes, 1024),
    chart('Network', [{ name: 'received', key: 'rx' }, { name: 'sent', key: 'tx' }], v => `${bytes(v)}/s`, 1024),
  ]
  const recent = h('tbody', {})
  return {
    el: h('div', { class: 'stats' }, charts.map(c => c.el),
      h('details', {}, h('summary', {}, 'Recent samples as a table'),
        h('table', {}, h('thead', {}, h('tr', {}, ['Time', 'CPU', 'Memory', 'Received', 'Sent'].map(t => h('th', { scope: 'col' }, t)))), recent))),
    draw() {
      const samples = app.history(file, name)
      charts.forEach(c => c.update(samples))
      recent.replaceChildren(...samples.slice(-10).reverse().map(s => h('tr', {},
        [new Date(s.at).toLocaleTimeString(), `${s.cpu.toFixed(1)}%`, bytes(s.memory), `${bytes(s.rx)}/s`, `${bytes(s.tx)}/s`].map(t => h('td', {}, t)))))
    },
  }
}

function volumesPanel(app, file, name) {
  const el = h('div', {})
  return {
    el,
    draw() {
      const mounts = (app.project(file)?.replicas.find(r => r.name === name)?.volumes ?? []).map(mount)
      redraw(el, mounts, () => mounts.length ? table(['Mounted at', 'Source', 'Type', 'Access', ''], mounts.map(m => h('tr', {},
        h('td', {}, m.to), h('td', { class: 'wrap' }, m.volume ?? m.from), h('td', {}, m.volume ? 'Volume' : 'Host path'), h('td', {}, m.ro ? 'Read only' : 'Read and write'),
        h('td', { class: 'actions' }, m.volume && button('folder', 'Browse', { 'data-key': m.volume, onclick: () => app.go('volumes', m.volume) }))))) : empty('This container mounts no volumes.', 'disk'))
    },
  }
}
