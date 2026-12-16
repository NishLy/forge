// Pure helpers; checked by `node ui/check.mjs`.

/** Text without ANSI escape codes (colours, cursor moves, window titles). */
export function plain(text) {
  return text
    .replace(/\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)?|[ -/]*[0-~])/g, '')
    .replace(/\r\n?/g, '\n')
}

/** A path from a Windows dialog, as the Linux engine names it; other paths stay. */
export const enginePath = path => /^[a-z]:[\\/]/i.test(path) ? `/mnt/${path[0].toLowerCase()}${path.slice(2).replaceAll('\\', '/')}` : path

/** What the project list shows: the projects forge knows, then the added files it does not. */
export function merge(known, added) {
  const files = new Set(known.map(p => p.file))
  return [
    ...known,
    ...added.filter(f => !files.has(f)).map(file => ({
      project: file.split('/').at(-2) || file, file, running: false, created: false, services: {}, replicas: [], addedOnly: true,
    })),
  ]
}

/** 1536 -> "1.5 KiB" */
export function bytes(n) {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB']
  let i = 0
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++ }
  return `${i && n < 100 ? n.toFixed(1) : Math.round(n)} ${units[i]}`
}

/** "127.0.0.1:18090->127.0.0.1:4242->8080" -> { host: "127.0.0.1:18090", label: "18090:8080" } */
export function port(text) {
  const hops = text.split('->')
  return { host: hops[0], label: `${hops[0].split(':').at(-1)}:${hops.at(-1)}` }
}

/** A `-v` argument -> its parts; `volume` is PROJECT/NAME for a named volume. */
export function mount(text) {
  const [, from, to, mode] = text.match(/^(.*?):(\/.*?)(?::(ro|rw))?$/) ?? [null, text, '', '']
  return { from, to, ro: mode === 'ro', volume: from.match(/\/forge\/volumes\/([^/]+\/[^/]+)$/)?.[1] ?? null }
}

/** Two `forge stats` rows of a replica, `ms` apart -> one sample for the charts. */
export function sample(prev, row, ms) {
  const rate = key => prev && ms > 0 ? Math.max(0, row[key] - prev[key]) / (ms / 1000) : 0
  return { cpu: rate('cpu_usec') / 1e4, memory: row.memory, rx: rate('rx'), tx: rate('tx') }
}

/** Splits a command line like a shell does, with quotes and backslashes but no expansion. */
export function words(text) {
  const out = []
  let word = null, quote = ''
  for (let i = 0; i < text.length; i++) {
    const c = text[i]
    if (quote ? c === quote : c === '"' || c === "'") { quote = quote ? '' : c; word ??= '' }
    else if (c === '\\' && quote !== "'" && i + 1 < text.length) word = (word ?? '') + text[++i]
    else if (!quote && /\s/.test(c)) { if (word !== null) out.push(word); word = null }
    else word = (word ?? '') + c
  }
  if (quote) throw new Error(`The command has an unclosed ${quote}`)
  if (word !== null) out.push(word)
  return out
}

/** A round number at or above `max`, for the top of a chart's axis. */
export function ceiling(max, base = 10) {
  if (max <= 0) return 1
  const unit = base ** Math.floor(Math.log(max) / Math.log(base))
  return unit * [1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 1024].find(m => m * unit >= max)
}
