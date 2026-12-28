const names = { spotify: 'Spotify', deezer: 'Deezer', youtube: 'YouTube Music', tidal: 'Tidal', apple: 'Apple Music', listenbrainz: 'ListenBrainz' }
const from = document.getElementById('from'), to = document.getElementById('to'), main = document.getElementById('copy-main')
let last = ['spotify', 'deezer']

for (const [select, chosen] of [[from, last[0]], [to, last[1]]])
  for (const [slug, name] of Object.entries(names)) select.add(new Option(name, slug, false, slug === chosen))

function choose(changed) {
  // Choosing the service that's on the other side swaps them.
  if (from.value === to.value) (changed === from ? to : from).value = last[changed === from ? 0 : 1]
  last = [from.value, to.value]
  for (const select of [from, to]) {
    select.parentElement.className = `slot ${select.value}`
    select.nextElementSibling.textContent = select.value
  }
  main.dataset.copy = `nullconvert ${from.value} ${to.value}`
  for (const slug in names) document.getElementById(slug).open = last.includes(slug)
}
from.addEventListener('change', () => choose(from))
to.addEventListener('change', () => choose(to))

for (const button of document.querySelectorAll('.copy')) {
  const label = button.textContent
  button.addEventListener('click', async () => {
    try {
      await navigator.clipboard.writeText(button.dataset.copy ?? button.previousElementSibling.textContent)
      button.textContent = 'Copied'
    } catch {
      button.textContent = 'Select it by hand'
    }
    setTimeout(() => (button.textContent = label), 1600)
  })
}

const video = document.querySelector('video')
if (matchMedia('(prefers-reduced-motion: reduce)').matches) { video.autoplay = false; video.pause() }
