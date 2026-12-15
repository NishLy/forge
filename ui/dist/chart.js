// One small line chart per measure, for the Stats tab.

import { ceiling } from './lib.js'
import { h } from './ui.js'

const H = 120, TOP = 8, KEEP = 60
export const MAX_SAMPLES = KEEP

const svg = (tag, attrs) => {
  const el = document.createElementNS('http://www.w3.org/2000/svg', tag)
  for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v)
  return el
}

/** series: [{ name, key }]; samples are { at, [key]: number }. Returns { el, update(samples) }. */
export function chart(title, series, format, base) {
  let samples = [], at = null // the inspected sample's index, or null for the latest
  const plot = h('div', { class: 'plot', tabindex: 0, role: 'img' })
  const value = h('p', { class: 'value' })
  const top = h('span', { class: 'top muted' })

  const draw = () => {
    const width = plot.clientWidth || 300
    const max = ceiling(Math.max(...samples.flatMap(s => series.map(l => s[l.key])), 0), base)
    const x = i => width - (samples.length - 1 - i) * (width / (KEEP - 1))
    const y = v => H - (v / max) * (H - TOP)
    const root = svg('svg', { width, height: H + 1 })
    for (const g of [0, max / 2, max]) root.append(svg('line', { class: 'grid', x1: 0, x2: width, y1: y(g), y2: y(g) }))
    series.forEach((l, n) => {
      const points = samples.map((s, i) => `${x(i)},${y(s[l.key])}`).join(' ')
      if (series.length === 1 && samples.length > 1) root.append(svg('polygon', { class: `wash s${n + 1}`, points: `${x(0)},${H} ${points} ${width},${H}` }))
      root.append(svg('polyline', { class: `line s${n + 1}`, points }))
    })
    const i = at === null ? samples.length - 1 : Math.min(at, samples.length - 1)
    const s = samples[i]
    if (s && at !== null) {
      root.append(svg('line', { class: 'cross', x1: x(i), x2: x(i), y1: 0, y2: H }))
      series.forEach((l, n) => root.append(svg('circle', { class: `dot s${n + 1}`, cx: x(i), cy: y(s[l.key]), r: 4 })))
    }
    top.textContent = format(max)
    plot.replaceChildren(top, root)
    value.replaceChildren(...(s ? series : []).flatMap((l, n) => [
      series.length > 1 ? h('i', { class: `key s${n + 1}` }) : '', h('strong', {}, format(s[l.key])), series.length > 1 ? ` ${l.name}  ` : '',
    ]), s && at !== null ? h('span', { class: 'muted' }, ` at ${new Date(s.at).toLocaleTimeString()}`) : '')
    plot.setAttribute('aria-label', s ? `${title}: ${series.map(l => `${l.name} ${format(s[l.key])}`).join(', ')} at ${new Date(s.at).toLocaleTimeString()}. Left and right arrows inspect the last two minutes.` : title)
  }
  plot.onpointermove = e => {
    const r = plot.getBoundingClientRect()
    const back = Math.round((r.right - e.clientX) / (r.width / (KEEP - 1)))
    at = Math.max(0, samples.length - 1 - back)
    draw()
  }
  plot.onpointerleave = plot.onblur = () => { at = null; draw() }
  plot.onkeydown = e => {
    const step = { ArrowLeft: -1, ArrowRight: 1 }[e.key]
    if (!step) return
    e.preventDefault()
    at = Math.min(samples.length - 1, Math.max(0, (at ?? samples.length - 1) + step))
    draw()
  }
  return { el: h('section', { class: 'chart' }, h('h3', {}, title), value, plot), update: s => { samples = s; draw() } }
}
