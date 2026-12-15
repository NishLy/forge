// The Settings page. Choices live in localStorage; theme.js applies them at start.

import { button, fail, h, invoke } from './ui.js'

const root = document.documentElement

/** Text size of logs, the file editor and the terminal, in px. */
export const textSize = () => Number(root.dataset.text) || 13

function save(key, value) {
  if (value) {
    localStorage.setItem(key, value)
    root.dataset[key] = value
  } else {
    localStorage.removeItem(key)
    delete root.dataset[key]
  }
}

/** A row of buttons of which one is pressed; choices are [value, label, icon]. The first is the default, ''. */
function pick(label, key, choices) {
  const buttons = choices.map(([value, text, name]) => button(name, text, { onclick: () => { save(key, value); mark() } }))
  const mark = () => buttons.forEach((b, i) => b.setAttribute('aria-pressed', choices[i][0] === (root.dataset[key] ?? '')))
  mark()
  return h('div', { class: 'choices', role: 'group', 'aria-label': label }, buttons)
}

const row = (title, hint, control) => h('div', { class: 'setting' }, h('div', { class: 'grow' }, h('strong', {}, title), h('p', { class: 'muted' }, hint)), control)

export function settingsView() {
  const about = h('dl', { class: 'about' })
  invoke('about').then(a => about.replaceChildren(...[['App', a.app], ['forge', a.forge], ['Uses', a.path]].flatMap(([k, v]) => [h('dt', {}, k), h('dd', {}, v)])),
    e => fail('Cannot read the forge version', e))
  return {
    el: h('div', { class: 'page settings' }, h('h2', {}, 'Settings'),
      h('section', {}, h('h3', {}, 'Appearance'),
        row('Theme', "System follows the desktop's setting.", pick('Theme', 'theme', [['', 'System', 'system'], ['light', 'Light', 'light'], ['dark', 'Dark', 'dark']])),
        row('Text size', 'Logs, the file editor and the terminal.', pick('Text size', 'text', [['', 'Normal', 'text'], ['16', 'Large', 'text'], ['19', 'Larger', 'text']]))),
      h('section', {}, h('h3', {}, 'About'), about)),
  }
}
