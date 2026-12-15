// DOM helpers shared by the views. All text goes in through textContent.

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

/** An error the user has to dismiss; the same one is shown once. */
export function fail(title, error) {
  const text = `${title}: ${plain(String(error))}`
  if ([...$('notices').children].some(n => n.firstChild.textContent === text)) return
  const box = h('div', { class: 'notice' }, h('span', {}, text), h('button', { 'aria-label': 'Dismiss', onclick: () => box.remove() }, '×'))
  $('notices').append(box)
}

/** Asks in a modal dialog; resolves to whether the user went ahead. */
export function ask(title, text, action) {
  return new Promise(done => {
    const box = h('dialog', { class: 'ask', 'aria-labelledby': 'ask-title', onclose: () => { box.remove(); done(box.returnValue === 'yes') } },
      h('form', { method: 'dialog' },
        h('h2', { id: 'ask-title' }, title), h('p', {}, text),
        h('div', { class: 'bar end' }, h('button', { value: 'no', autofocus: true }, 'Cancel'), h('button', { value: 'yes', class: 'danger' }, action))))
    document.body.append(box)
    box.showModal()
  })
}

export const empty = text => h('p', { class: 'empty muted' }, text)

/** A table: heads are column names, rows are <tr> elements. */
export const table = (heads, rows) => h('div', { class: 'scroll' }, h('table', {},
  h('thead', {}, h('tr', {}, heads.map(t => h('th', { scope: 'col' }, t)))), h('tbody', {}, rows)))
