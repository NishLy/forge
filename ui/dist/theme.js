// Runs before the first paint, so a chosen theme doesn't flash the other one.
// No choice stored: follow the desktop. The colours are light-dark() pairs in style.css.
const theme = localStorage.getItem('theme')
if (theme) document.documentElement.dataset.theme = theme
