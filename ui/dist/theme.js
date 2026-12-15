// Runs before the first paint, so a chosen theme doesn't flash the other one.
// Nothing stored: the defaults. settings.js changes these; style.css uses them.
for (const key of ['theme', 'text']) {
  const value = localStorage.getItem(key)
  if (value) document.documentElement.dataset[key] = value
}
