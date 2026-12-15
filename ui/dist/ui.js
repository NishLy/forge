// DOM helpers shared by the views. All text goes in through textContent.

import { ICONS } from './icons.js'
import { plain } from './lib.js'

const { core, dialog } = window.__TAURI__
export const invoke = core.invoke
export const Channel = core.Channel
export const pickFile = dialog.open
export const pickSave = dialog.save
export const $ = id => document.getElementById(id)

/** h('button', { onclick, class: 'x' }, 'Text', child, …); null and false children are skipped. */
export function h(tag, props = {}, ...children) {
  const el = document.createElement(tag)
  for (const [k, v] of Object.entries(props)) {
    if (k.startsWith('on')) el[k] = v
    else if (v === true) el.setAttribute(k, '')
    else if (v !== null && v !== undefined && v !== false) el.setAttribute(k, v)
  }
  el.append(...children.flat(Infinity).filter(c => c !== null && c !== undefined && c !== false))
  return el
}

export function svg(tag, attrs) {
  const el = document.createElementNS('http://www.w3.org/2000/svg', tag)
  for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v)
  return el
}

/** An icon next to a text label, so hidden from screen readers. */
export function icon(name) {
  const el = svg('svg', { class: 'icon', viewBox: '0 0 24 24', 'aria-hidden': 'true' })
  el.append(svg('path', { d: ICONS[name] }))
  return el
}

/** button('play', 'Start', { onclick }); without a label, give an aria-label. */
export const button = (name, label, props) => h('button', props, icon(name), label)

/**
 * Rebuilds el's children only when `state` changed, and keeps focus on the element with the same data-key,
 * so polling doesn't disturb the keyboard or a text selection.
 */
export function redraw(el, state, build) {
  const now = JSON.stringify(state)
  if (el.drawn === now) return
  el.drawn = now
  const key = el.contains(document.activeElement) ? document.activeElement.dataset.key : null
  el.replaceChildren(...[build()].flat())
  if (key) [...el.querySelectorAll('[data-key]')].find(e => e.dataset.key === key)?.focus()
}

/** Runs fn every ms while the window is visible; calls made during a run share it. */
export function poll(fn, ms) {
  let job = null
  const tick = async () => {
    if (!document.hidden) await (job ??= fn().finally(() => (job = null)))
  }
  setInterval(tick, ms)
  document.addEventListener('visibilitychange', tick)
  return tick
}

/** Reports an error in the console, and opens it. A repeat of the last one only moves its time. */
export function fail(title, error) {
  const text = `${title}: ${plain(String(error))}`
  const list = $('errors')
  if (list.lastChild?.lastChild.textContent === text) list.lastChild.remove()
  list.append(h('li', {}, h('time', {}, new Date().toLocaleTimeString()), '  ', h('span', {}, text)))
  if (list.childElementCount > 200) list.firstChild.remove()
  showConsole(true)
  list.scrollTop = list.scrollHeight
}

export function showConsole(open) {
  $('console').hidden = !open
  $('console-toggle').setAttribute('aria-expanded', open)
  const count = $('errors').childElementCount
  $('error-count').textContent = count
  $('error-count').hidden = !count
}

/** Asks in a modal dialog; resolves to whether the user went ahead. */
export function ask(title, text, action, actionIcon = 'trash') {
  return new Promise(done => {
    const box = h('dialog', { class: 'ask', 'aria-labelledby': 'ask-title', onclose: () => { box.remove(); done(box.returnValue === 'yes') } },
      h('form', { method: 'dialog' },
        h('h2', { id: 'ask-title' }, title), h('p', {}, text),
        h('div', { class: 'bar end' }, button('close', 'Cancel', { value: 'no', autofocus: true }), button(actionIcon, action, { value: 'yes', class: 'danger' }))))
    document.body.append(box)
    box.showModal()
  })
}

export const empty = (text, name) => h('p', { class: 'empty muted' }, name && icon(name), text)

/** A table: heads are column names, rows are <tr> elements. */
export const table = (heads, rows) => h('div', { class: 'scroll' }, h('table', {},
  h('thead', {}, h('tr', {}, heads.map(t => h('th', { scope: 'col' }, t)))), h('tbody', {}, rows)))
