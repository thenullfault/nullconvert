const { invoke } = window.__TAURI__.core, { listen } = window.__TAURI__.event
const $ = id => document.getElementById(id)
const REDIRECT = 'http://127.0.0.1:8898/callback'

/** How to sign in. `code` marks text to type or copy, `start` opens the service's page. */
const GUIDES = {
  spotify: { steps: [['Open ', { start: 'the Spotify dashboard' }, ' and press Create app.'], ['Name it anything. As redirect URI, enter ', { code: REDIRECT }], ['Tick Web API, save, and copy the Client ID.']], ask: 'Client ID', note: 'You do this once. Spotify only allows it if the account that makes the app has Premium.', browser: true },
  tidal: { steps: [['Open ', { start: 'the Tidal dashboard' }, ', log in and press Create app.'], ['In its settings, add the redirect URI ', { code: REDIRECT }], ['Enable the scopes for user, collection, playlists and search.'], ['Save, and copy the Client ID.']], ask: 'Client ID', note: 'You do this once. Tidal has no private playlists: anyone with the link can open them.', browser: true },
  deezer: { steps: [['Log in at ', { start: 'deezer.com' }, ' in your browser.'], ['Press F12, then open Application › Cookies. In Firefox it is Storage › Cookies.'], ['Copy the value of the cookie called ', { code: 'arl' }]], ask: 'arl', hide: true, note: 'Treat this value like a password. It stays on this computer and only goes to Deezer. This is unofficial: Deezer has no way in for new apps, and its terms may not allow it.' },
  youtube: { steps: [['Open ', { start: 'music.youtube.com' }, ' and make sure you are logged in.'], ['Press F12, open Network, and type ', { code: 'browse' }, ' in its filter.'], ['Click Library on the page, then the first line that appears in the list.'], ['Under Request Headers, copy the whole value of ', { code: 'cookie' }]], ask: 'cookie', hide: true, note: 'This value gives access to your Google account, so never share it. It stays on this computer and only goes to YouTube Music. This is unofficial too.' },
  listenbrainz: { steps: [['Log in at ', { start: 'listenbrainz.org' }, '.'], ['Copy your user token.']], ask: 'User token', hide: true, note: 'It stays on this computer and only goes to ListenBrainz.' },
}

const names = {}
const about = {}          // slug → who's signed in and what the service can do
let rows = []             // what can be moved: { id, name, count, picked, state… }
let busy = false
let round = 0             // so a slow answer for an earlier choice is ignored

const from = $('from'), to = $('to')
const plural = (n, one, many = one + 's') => `${n} ${n === 1 ? one : many}`

function el(tag, props = {}, ...children) {
  const node = Object.assign(document.createElement(tag), props)
  node.append(...children.filter(c => c != null))
  return node
}

function notice(text, action, fine = false) {
  $('notice').hidden = !text
  $('notice').classList.toggle('fine', fine)
  $('notice').replaceChildren(text ?? '', ...(action ? [action] : []))
}

/** Show what went wrong. Returns whether signing in might fix it. */
function problem(e) {
  const text = e.message ?? String(e)
  if (e.kind === 'login') {
    delete about[e.service]
    notice(`${text}.`, el('button', { className: 'link', textContent: 'Sign in', onclick: () => signIn(e.service) }))
  } else if (e.kind === 'cancelled') notice('Stopped. What was already moved stays, and you can go on later.', null, true)
  else notice(text)
  who()
}

// Who's who

function dress() {
  for (const [select, slot] of [[from, $('from-slot')], [to, $('to-slot')]]) {
    slot.className = `slot ${select.value}`
    slot.querySelector('b').textContent = names[select.value]
  }
}

function who() {
  for (const [select, place] of [[from, $('from-who')], [to, $('to-who')]]) {
    const service = select.value, known = about[service]
    const button = el('button', { className: 'link', textContent: known ? 'change' : `Sign in to ${names[service]}`, disabled: busy, onclick: () => signIn(service) })
    place.replaceChildren(...(known ? [`${names[service]}: ${known.account} (`, button, ')'] : known === null ? ['Connecting…'] : [button]))
  }
  footer()
}

/** Look up both sides again. */
async function refresh() {
  const mine = ++round
  rows = []; notice()
  about[from.value] = about[to.value] = null
  dress(); who(); draw('Reading your playlists…')
  const [source, target] = [from.value, to.value]
  try {
    const found = await invoke('library', { service: source })
    if (mine !== round) return
    about[source] = found.about
    rows = found.playlists.map(p => ({ ...p, count: plural(p.count, 'song') }))
  } catch (e) {
    if (mine !== round) return
    delete about[source]
    if (e.kind !== 'login') problem(e)
  }
  who()
  try {
    const found = await invoke('account', { service: target })
    if (mine !== round) return
    about[target] = found
  } catch (e) {
    if (mine !== round) return
    delete about[target]
    if (e.kind !== 'login') problem(e)
  }
  const [a, b] = [about[source], about[target]]
  if (a) {
    rows.unshift({ id: 'liked', name: 'Liked songs', count: '' })
    if (!b || b.artists) if (a.artists) rows.splice(1, 0, { id: 'artists', name: 'Followed artists', count: '' })
    if (!b || b.albums) if (a.albums) rows.splice(1, 0, { id: 'albums', name: 'Saved albums', count: '' })
  }
  who(); draw(); lastRun()
}

// The list

function draw(waiting) {
  const wanted = $('search').value.trim().toLowerCase()
  const shown = rows.filter(r => r.name.toLowerCase().includes(wanted))
  $('tools').hidden = !rows.length
  $('list').replaceChildren(...shown.map(line))
  const empty = $('empty'), source = names[from.value]
  empty.hidden = shown.length > 0
  if (waiting) empty.textContent = waiting
  else if (!about[from.value]) empty.replaceChildren(`Sign in to ${source} to see your playlists.`, el('button', { className: 'main', textContent: `Sign in to ${source}`, onclick: () => signIn(from.value) }))
  else if (!shown.length) empty.textContent = 'No playlist has that in its name.'
  footer()
}

function line(row) {
  const box = el('input', { type: 'checkbox', checked: !!row.picked, disabled: busy, onchange: () => { row.picked = box.checked; footer() } })
  row.state = el('span', { className: 'state' })
  row.bar = el('i')
  row.track = el('div', { className: `bar ${to.value}`, hidden: true }, row.bar)
  row.more = el('div', { className: 'more', hidden: true })
  const item = el('li', {}, el('label', { className: 'row' }, box, el('span', { className: 'name', textContent: row.name, title: row.name }), row.state), row.track, row.more)
  progress(row); outcome(row)
  return item
}

function progress(row) {
  if (!row.state) return
  const now = row.now
  row.track.hidden = !now
  row.state.className = 'state'
  if (!now) return void (row.state.textContent = row.waiting ? 'waiting' : row.count)
  row.bar.style.setProperty('--p', now.total ? now.done / now.total : now.stage === 'read' ? 0 : 1)
  row.state.textContent = { read: 'reading', find: `finding ${now.done} of ${now.total}`, save: 'saving' }[now.stage]
}

function outcome(row) {
  const r = row.result
  if (!r || !row.state || row.now) return
  if (r.error) {
    row.state.textContent = 'did not work'; row.state.classList.add('bad')
    row.more.hidden = false
    row.more.replaceChildren(el('p', { textContent: r.error }))
    return
  }
  const left = r.lost.length + r.unsure.length
  row.state.textContent = [r.added || !r.present ? `${r.added} added` : 'nothing new', left && `${left} left out`].filter(Boolean).join(', ')
  const parts = []
  if (r.made.length) parts.push(el('p', {}, ...r.made.flatMap((id, i) => [i ? ', ' : null, el('button', { className: 'link', textContent: r.made.length > 1 ? `Open part ${i + 1}` : `Open it on ${names[to.value]}`, onclick: () => invoke('show', { what: 'playlist', service: to.value, id }) })])))
  if (r.unsure.length) parts.push(maybes(row))
  if (r.lost.length) parts.push(el('details', {}, el('summary', { textContent: `${plural(r.lost.length, 'song')} not found on ${names[to.value]}` }), el('ul', {}, ...r.lost.map(l => el('li', { textContent: l.why === 'not found' ? l.song.label : `${l.song.label} (${l.why})` })))))
  row.more.hidden = !parts.length
  row.more.replaceChildren(...parts)
}

/** Songs with only a similar match: let the user pick. */
function maybes(row) {
  const long = s => s.length ? `${s.label} (${s.length})` : s.label
  const choices = row.result.unsure.map(({ song, maybe }) => {
    const select = el('select', { disabled: busy }, el('option', { value: 'later', textContent: 'Decide later' }), ...maybe.map(m => el('option', { value: `=${m.id}`, textContent: long(m) })), el('option', { value: 'none', textContent: 'None of these, leave it out' }))
    return { song, select, label: el('label', {}, el('b', { textContent: long(song) }), select) }
  })
  const save = el('button', { type: 'button', textContent: 'Add my choices', disabled: busy, onclick: async () => {
    const made = choices.filter(c => c.select.value !== 'later').map(c => ({ song: c.song.id, pick: c.select.value === 'none' ? null : c.select.value.slice(1) }))
    if (!made.length) return
    try { await invoke('choose', { from: from.value, to: to.value, choices: made }) } catch (e) { return problem(e) }
    move([row])
  } })
  return el('div', { className: 'maybe' }, el('p', { textContent: `For ${plural(choices.length, 'song')} there is only something similar, like a live version or a cover. Is one of these right?` }), ...choices.map(c => c.label), save)
}

// Moving

function footer() {
  const picked = rows.filter(r => r.picked).length
  const ready = about[from.value] && about[to.value] && from.value !== to.value
  $('go').textContent = busy ? 'Stop' : picked ? `Move ${picked} to ${names[to.value]}` : 'Move playlists'
  $('go').disabled = !busy && !(picked && ready)
  const visible = rows.filter(r => r.name.toLowerCase().includes($('search').value.trim().toLowerCase()))
  $('all').textContent = visible.length && visible.every(r => r.picked) ? 'Select none' : 'Select all'
  for (const control of [from, to, $('swap'), $('all'), $('undo'), $('public')]) control.disabled = busy
  const exposes = !!about[to.value]?.exposes
  $('public-label').hidden = exposes
  $('exposed').hidden = !exposes
  $('exposed').textContent = `${names[to.value]} has no private playlists: anyone with the link can open the new ones.`
}

async function move(which) {
  busy = true; notice()
  for (const row of rows) if (which.includes(row)) { row.result = null; row.now = null; row.waiting = true }
  who(); draw()
  let failed
  try {
    await invoke('convert', { from: from.value, to: to.value, ids: which.map(r => r.id), public: !about[to.value]?.exposes && $('public').checked })
  } catch (e) { failed = e }
  busy = false
  for (const row of rows) { row.now = null; row.waiting = false; if (row.result && !row.result.error) row.picked = false }
  who(); draw()
  if (failed) problem(failed)
  else {
    const added = which.reduce((n, r) => n + (r.result?.added ?? 0), 0)
    notice(added ? `Done. ${added} added to ${names[to.value]}.` : 'Done. There was nothing new to add.', null, true)
  }
  lastRun()
}

listen('progress', ({ payload }) => {
  const row = rows.find(r => r.id === payload.id)
  if (row) { row.waiting = false; row.now = payload; progress(row) }
})
listen('moved', ({ payload }) => {
  const row = rows.find(r => r.id === payload.id)
  if (row) { row.now = null; row.result = payload; progress(row); outcome(row) }
})
// These stay until they're closed: nothing else may hide them.
listen('warning', ({ payload }) => {
  const text = payload.replace(/[^.!?]$/, '$&.')
  if ([...$('warnings').children].some(w => w.firstChild.textContent === text)) return
  const warning = el('div', { className: 'warning' }, el('span', { textContent: text }), el('button', { className: 'link', textContent: 'Close', onclick: () => warning.remove() }))
  $('warnings').append(warning)
})

$('go').onclick = () => busy ? invoke('cancel') : move(rows.filter(r => r.picked))
$('search').oninput = () => draw()
$('all').onclick = () => {
  const wanted = $('search').value.trim().toLowerCase(), visible = rows.filter(r => r.name.toLowerCase().includes(wanted))
  const pick = !visible.every(r => r.picked)
  for (const row of visible) row.picked = pick
  draw()
}

let previous = []
function choose(changed) {
  // Choosing what's on the other side swaps them.
  if (from.value === to.value) (changed === from ? to : from).value = previous[changed === from ? 0 : 1]
  previous = [from.value, to.value]
  localStorage.setItem('last', previous.join())
  $('search').value = ''
  refresh()
}
from.onchange = () => choose(from)
to.onchange = () => choose(to)
$('swap').onclick = () => { [from.value, to.value] = [to.value, from.value]; choose() }

// Undo

let last
async function lastRun() {
  try { last = await invoke('last_run') } catch { last = null }
  $('undo').hidden = !last
}
$('undo').onclick = () => {
  $('sure-text').textContent = `On ${last.on}: ${last.summary}. Songs you added yourself stay.`
  $('sure').returnValue = 'no'
  $('sure').showModal()
}
$('sure').onclose = async () => {
  if ($('sure').returnValue !== 'yes') return
  busy = true; who(); draw(); notice('Taking it back…', null, true)
  let failed, remarks
  try { remarks = await invoke('undo', { started: last.started }) } catch (e) { failed = e }
  busy = false
  for (const row of rows) row.result = null
  who(); draw(); lastRun()
  if (failed) problem(failed)
  else notice(['Undone.', ...remarks.map(r => `${r}.`)].join(' '), null, true)
}

// Signing in

let service, knownApp, waiting
async function signIn(which) {
  service = which
  const guide = GUIDES[which]
  try { knownApp = guide.browser && await invoke('known_app', { service: which }) } catch (e) { return problem(e) }
  $('login-title').textContent = `Sign in to ${names[which]}`
  $('steps').replaceChildren(...(knownApp ? [] : guide.steps).map(step => el('li', {}, ...step.map(part =>
    typeof part === 'string' ? part : part.code ? el('code', { textContent: part.code }) : el('button', { type: 'button', className: 'link', textContent: part.start, onclick: () => invoke('show', { what: 'start', service: which }) })))))
  $('login-note').textContent = knownApp ? `Your browser opens, and ${names[which]} asks whether nullconvert may see and change your playlists.` : guide.note
  $('secret-row').hidden = knownApp; $('guide').hidden = knownApp
  $('secret-label').textContent = guide.ask
  $('secret').type = guide.hide ? 'password' : 'text'
  $('secret').value = ''
  $('login-problem').textContent = ''
  $('approve').hidden = true
  pending(false)
  $('login').showModal()
  ;(knownApp ? $('login-go') : $('secret')).focus()
}

function pending(yes) {
  waiting = yes
  $('login-go').disabled = $('secret').disabled = yes
  $('login-go').textContent = yes ? 'Signing in…' : 'Sign in'
}

$('login').querySelector('form').onsubmit = async e => {
  e.preventDefault()
  $('login-problem').textContent = ''
  if (!knownApp && !$('secret').value.trim()) return void ($('login-problem').textContent = `Paste the ${GUIDES[service].ask} first.`)
  pending(true)
  const which = service
  try {
    await invoke('login', { service: which, secret: knownApp ? null : $('secret').value })
    $('login').close()
    refresh()
  } catch (error) {
    if (error.kind !== 'cancelled') $('login-problem').textContent = `${error.message}.`
  }
  $('approve').hidden = true
  $('secret').value = ''
  pending(false)
}
$('login').onclose = () => { if (waiting) invoke('cancel') }
$('login-stop').onclick = () => $('login').close()
$('guide').onclick = () => invoke('show', { what: 'guide', service })
listen('approve', ({ payload }) => {
  $('approve').hidden = false
  $('approve').replaceChildren(payload.opened ? 'Approve it in your browser. If nothing opened, go to: ' : 'Open this in your browser: ', el('code', { textContent: payload.url }))
})

async function start() {
  for (const s of await invoke('services')) {
    names[s.slug] = s.name
    from.add(new Option(s.name, s.slug)); to.add(new Option(s.name, s.slug))
  }
  const [a, b] = (localStorage.getItem('last') ?? '').split(',')
  from.value = names[a] ? a : 'spotify'
  to.value = names[b] && b !== a ? b : from.value === 'deezer' ? 'spotify' : 'deezer'
  previous = [from.value, to.value]
  refresh()
}
start()
