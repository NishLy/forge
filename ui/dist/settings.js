// The Settings page. Choices live in localStorage; theme.js applies them at start.

import { ask, button, fail, h, invoke } from './ui.js'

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

/** On Windows: which engine runs the Linux containers. */
function engineSection() {
  const section = h('section', { hidden: true })
  const draw = async () => {
    const found = await invoke('engine')
    if (!found) return
    const [engine, allowed] = found
    const choices = [['vm', 'forge VM', 'system'], ['wsl', 'WSL 2', 'terminal']].map(([value, text, name]) => button(name, text, {
      'aria-pressed': String(engine === value),
      onclick: () => invoke('choose_engine', { engine: value }).then(draw).catch(e => fail('Cannot change the engine', e)),
    }))
    section.replaceChildren(h('h3', {}, 'Linux engine'),
      row('Run containers in', 'Each engine has its own images, volumes and projects. What runs in the other one keeps running.',
        h('div', { class: 'choices', role: 'group', 'aria-label': 'Linux engine' }, choices)),
      engine === 'vm' && !allowed ? row('Set up the forge VM', 'Windows asks for an administrator once. Then sign out of Windows and in again.', button('settings', 'Set up', { onclick: setUp })) : '')
    section.hidden = false
  }
  const setUp = async () => {
    if (!(await ask('Set up the forge VM?', 'This turns on Virtual Machine Platform and adds you to the Hyper-V Administrators group. Every program you run can then control virtual machines on this PC, which is close to being an administrator. WSL 2 does not need this.', 'Set up', 'settings'))) return
    try {
      await invoke('set_up_vm')
      section.append(h('p', { role: 'status' }, 'Done. Sign out of Windows and in again, or restart if the VM still does not start.'))
    } catch (e) {
      fail('Cannot set up the forge VM', e)
    }
  }
  draw().catch(e => fail('Cannot read the engine', e))
  return section
}

/** The licenses of the software in forge.exe. */
function licensesSection() {
  const text = h('pre', { class: 'licenses', tabindex: 0, 'aria-label': 'Licenses' })
  const section = h('details', { hidden: true }, h('summary', {}, 'Licenses of the software in forge'), text)
  invoke('licenses').then(t => {
    text.textContent = t
    section.hidden = !t
  }).catch(e => fail('Cannot read the licenses', e))
  return section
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
      engineSection(),
      h('section', {}, h('h3', {}, 'About'), about, licensesSection())),
  }
}
