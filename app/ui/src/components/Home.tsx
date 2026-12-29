import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { ago, hm, hoursLong, storeLabel } from '../lib/format'
import { byRecent, gamesStore, refreshGames, select, useGames } from '../lib/games'
import { api } from '../lib/ipc'
import { asButton } from '../lib/keys'
import { play } from '../lib/session'
import { openAddGame, openGameMenu, setDrawer, toast, uiStore } from '../lib/ui'
import type { Game } from '../lib/types'
import { tether, useTether } from '../tether'
import { Avatar } from './Avatar'
import { Cover, backdrop, url } from './Art'
import { DotsIcon, PlayIcon, PlusIcon, TetherIcon } from './Icons'
import { InviteButton } from './Invites'
import { OwnActions } from './Own'
import { HomePicks } from './store/HomePicks'
import { PlayButton } from './PlayButton'
import { settingsStore, useSettings } from '../lib/settings'

const SHELF = 10
/** home.css: the selected tile's width, and the room at the row's sides. */
const TILE_ON = 122
const SIDE = 44

/** Installed games, most recently played first: what Home shows. */
export function useInstalled(): Game[] {
  const games = useGames((s) => s.games)
  return useMemo(() => games.filter((g) => g.installed).sort(byRecent), [games])
}

/** The "Jump back in" list: the most recent, with the selected game kept in view. */
export function useShelf(): Game[] {
  const installed = useInstalled()
  const sel = useGames((s) => s.selected)
  return useMemo(() => {
    const top = installed.slice(0, SHELF)
    if (sel && !top.some((g) => g.id === sel)) {
      const g = installed.find((x) => x.id === sel)
      if (g) return [g, ...top.slice(0, SHELF - 1)]
    }
    return top
  }, [installed, sel])
}

function HeroBg({ game }: { game: Game | undefined }) {
  const bd = game ? backdrop(game) : { url: null, blur: false }
  const [slots, setSlots] = useState<{ url: string | null; blur: boolean }[]>([bd, { url: null, blur: false }])
  const [front, setFront] = useState(0)
  useEffect(() => {
    if (slots[front].url === bd.url) return
    const back = 1 - front
    const img = new Image()
    const swap = () => {
      setSlots((s) => s.map((x, i) => (i === back ? bd : x)))
      setFront(back)
    }
    img.onload = img.onerror = swap
    if (bd.url) img.src = bd.url
    else swap()
    // Another game was picked before this picture came: it must not swap in any more.
    return () => { img.onload = img.onerror = null }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [bd.url])
  return (
    <>
      {slots.map((s, i) => (
        <div
          key={i}
          className={`bgl${i === front ? ' front' : ''}${s.blur ? ' blur' : ''}`}
          style={s.url ? { backgroundImage: `url("${s.url}")` } : undefined}
        />
      ))}
    </>
  )
}

function Bars({ days, h }: { days: number[] | undefined; h: number }) {
  const d = days ?? Array(14).fill(0)
  const max = Math.max(60, ...d)
  return (
    <div className="bars" style={{ height: h }}>
      {d.map((v, i) => (
        <div key={i} className={v ? '' : 'zero'} style={v ? { height: Math.max(6, (v / max) * h) } : undefined} />
      ))}
    </div>
  )
}
export { Bars }

/** Nothing is installed: what to do about it. */
function NoGames() {
  // The first look through the stores can still be going on.
  const [looking, setLooking] = useState(true)
  useEffect(() => {
    let gone = false
    const ask = () => void api.libraryInfo().then((i) => { if (!gone) setLooking(i.last_scan === null) }, () => { if (!gone) setLooking(false) })
    ask()
    const t = setInterval(ask, 1000)
    const stop = setTimeout(() => { clearInterval(t); if (!gone) setLooking(false) }, 15_000)
    return () => { gone = true; clearInterval(t); clearTimeout(stop) }
  }, [])
  const [again, setAgain] = useState(false)
  const look = () => {
    setAgain(true)
    api.rescan().then(refreshGames).then(
      () => { if (!gamesStore.get().games.some((g) => g.installed)) toast('No games found') },
      (e) => toast(String(e)),
    ).finally(() => setAgain(false))
  }
  return (
    <div className="no-games">
      <b>{looking ? 'Looking for your games' : 'No games yet'}</b>
      {!looking && <>
        <span>Install one with Steam or Epic, or add any game you have.</span>
        <div>
          <button className="btn play" onClick={openAddGame}>Add a game</button>
          <button className="btn again" disabled={again} onClick={look}>{again ? 'Looking…' : 'Look again'}</button>
        </div>
      </>}
    </div>
  )
}

function Hero({ game }: { game: Game }) {
  const stats = useGames((s) => s.stats[game.id])
  const showFriends = useSettings((s) => s.friends_on_home)
  const note = useTether((s) => (s.signedIn ? s.notes[game.id] : undefined))
  const logo = url(game, 'logo')
  const total = stats?.total_min ?? game.playtime_min
  const avg = stats && stats.sessions ? Math.round(stats.total_min / stats.sessions) : 0
  return (
    <section className="hero">
      <HeroBg game={game} />
      <div className="shade" />
      <div className="info">
        <div className="logo-box">{logo ? <img src={logo} alt={game.name} /> : <div className="logo-text">{game.name}</div>}</div>
        <div className="stats">
          <span><b>{total ? hoursLong(total) : '—'}</b><br />played</span>
          <span><b>{ago(game.last_played)}</b><br />last played</span>
          <span><b>{stats ? hm(stats.this_week_min) : '—'}</b><br />this week</span>
        </div>
        <div className="actions">
          {game.store === 'grapple'
            ? <OwnActions g={game}><InviteButton game={game.id} /></OwnActions>
            : <><PlayButton g={game} /><InviteButton game={game.id} /></>}
          <button className="btn ghost" title="Details (Tab)" onClick={() => setDrawer(!uiStore.get().drawer)}><DotsIcon /></button>
          {note && showFriends && <span className="friend-note"><TetherIcon className="accent" />{note}</span>}
        </div>
      </div>
      <div className="side glass">
        <div className="head">Last 14 days<span>{stats?.sessions ?? 0} sessions</span></div>
        <Bars days={stats?.last_14_days} h={56} />
        <div className="foot">
          <span>Longest <b>{stats ? hm(stats.longest_min) : '—'}</b></span>
          <span>Avg <b>{avg ? hm(avg) : '—'}</b></span>
        </div>
      </div>
    </section>
  )
}

function Shelf({ shelf, sel }: { shelf: Game[]; sel: string | null }) {
  const friends = useTether((s) => s)
  const showFriends = useSettings((s) => s.friends_on_home)
  // Warm the hero images of the shelf so arrow keys crossfade without waiting.
  useEffect(() => {
    shelf.forEach((g) => {
      const u = backdrop(g).url
      if (u) new Image().src = u
    })
  }, [shelf])
  // In a small window the row scrolls: the selected tile stays in sight (only sideways; the page does not move).
  const row = useRef<HTMLDivElement>(null)
  const seen = useRef(false)
  useLayoutEffect(() => {
    const r = row.current
    const t = r?.querySelector<HTMLElement>('.tile.on')
    if (!r || !t) return
    const x = t.offsetLeft - r.offsetLeft
    const left = Math.min(Math.max(r.scrollLeft, x + TILE_ON + SIDE - r.clientWidth), x - SIDE)
    const smooth = seen.current && !settingsStore.get().reduce_motion
    seen.current = true
    if (left !== r.scrollLeft) r.scrollTo({ left, behavior: smooth ? 'smooth' : 'auto' })
  }, [shelf, sel])
  return (
    <section className="shelf">
      <div className="h2">Jump back in</div>
      <div className="row" ref={row}>
        {shelf.map((g) => {
          const live = friends.signedIn && showFriends ? tether.friendsIn(friends, g.id) : []
          return (
            <button key={g.id} data-game={g.id} aria-label={g.name} aria-current={g.id === sel} className={`tile${g.id === sel ? ' on' : ''}`} onClick={() => select(g.id)} onContextMenu={(e) => openGameMenu(e, g.id)} title={g.name}>
              <Cover g={g} name={g.name} />
              {g.store !== 'steam' && <span className="src">{storeLabel(g).toUpperCase()}</span>}
              {live.length > 0 && <span className="live">{live.map((f) => <Avatar key={f.id} f={f} />)}</span>}
            </button>
          )
        })}
        <button className="add-circle" title="Add any game" onClick={openAddGame}><PlusIcon /></button>
      </div>
    </section>
  )
}

/** Other: added by hand, or grapple's own. */
type Filter = 'All' | 'steam' | 'epic' | 'other'
const tabOf = (g: Game): Filter => (g.store === 'steam' || g.store === 'epic' ? g.store : 'other')

function Library({ games, sel }: { games: Game[]; sel: string | null }) {
  const [filter, setFilter] = useState<Filter>('All')
  const lib = useGames((s) => s.library)
  const top = useGames((s) => (lib?.most_played ? s.games.find((g) => g.id === lib.most_played) : undefined))
  const count = (f: Filter) => games.filter((g) => tabOf(g) === f).length
  const list = filter === 'All' ? games : games.filter((g) => tabOf(g) === filter)
  const tabs: [Filter, string, number][] = [
    ['All', 'All', games.length], ['steam', 'Steam', count('steam')], ['epic', 'Epic', count('epic')], ['other', 'Other', count('other')],
  ]
  return (
    <section className="lib" id="lib">
      <div className="head">
        <div className="title">Library</div>
        {tabs.map(([k, label, n]) => (
          <button key={k} className={`tab${filter === k ? ' on' : ''}`} onClick={() => setFilter(k)}>{label} {n}</button>
        ))}
        <span className="sub">Sort: recently played</span>
      </div>
      <div className="grid">
        {list.map((g) => (
          <div
            key={g.id}
            data-game={g.id}
            className={`card${g.id === sel ? ' on' : ''}`}
            aria-label={g.name}
            aria-current={g.id === sel}
            onContextMenu={(e) => openGameMenu(e, g.id)}
            {...asButton(() => {
              select(g.id)
              document.querySelector('.app')?.scrollTo({ top: 0, behavior: 'smooth' })
            })}
          >
            <div className="cv">
              <Cover g={g} lazy none="plain" />
              {g.store !== 'steam' && <span className="src">{storeLabel(g).toUpperCase()}</span>}
              <div className="ov">
                {/* For the mouse: with the keyboard, Enter on the selected card plays it. */}
                <button
                  className="pb"
                  tabIndex={-1}
                  title={`Play ${g.name}`}
                  onClick={(e) => {
                    e.stopPropagation()
                    select(g.id)
                    play(g.id)
                  }}
                >
                  <PlayIcon size={16} />
                </button>
              </div>
            </div>
            <div className="t">{g.name}</div>
            <div className="sub">{g.playtime_min ? hoursLong(g.playtime_min) : 'Never played'} · {ago(g.last_played)}</div>
          </div>
        ))}
        <div className="card add" {...asButton(openAddGame)}>
          <div className="cv">
            <PlusIcon size={26} />
            Add any game
            <span>.exe, AppImage,<br />emulator</span>
          </div>
        </div>
      </div>
      <div className="totals">
        <div className="stat"><span className="sub">Played this week</span><b>{lib ? hm(lib.this_week_min) : '—'}</b></div>
        <div className="stat"><span className="sub">Played in the last 14 days</span><b>{lib ? hm(lib.last_14_days_min) : '—'}</b></div>
        <div className="stat"><span className="sub">Most played</span><b>{top?.name ?? '—'}</b></div>
        <div className="stat"><span className="sub">All time, all stores</span><b>{lib ? `${Math.round(lib.all_time_min / 60)}h` : '—'}</b></div>
      </div>
    </section>
  )
}

export function Home({ scroller }: { scroller: React.RefObject<HTMLDivElement | null> }) {
  const installed = useInstalled()
  const shelf = useShelf()
  const sel = useGames((s) => s.selected)
  const game = useGames((s) => s.games.find((g) => g.id === s.selected)) ?? installed[0]
  const loaded = useGames((s) => s.loaded)
  const raf = useRef(0)
  // The page starts at the top, wherever it was left.
  useLayoutEffect(() => uiStore.set({ scrolled: false, onLibrary: false, nearTop: true }), [])
  const onScroll = () => {
    if (raf.current) return
    raf.current = requestAnimationFrame(() => {
      raf.current = 0
      const y = scroller.current?.scrollTop ?? 0
      uiStore.set({ scrolled: y >= 40, onLibrary: y >= 380, nearTop: y <= 300 })
    })
  }
  if (!loaded) return <div className="app" ref={scroller} />
  if (!installed.length || !game) return <div className="app" ref={scroller}><NoGames /></div>
  return (
    <div className="app" ref={scroller} onScroll={onScroll}>
      <Hero game={game} />
      <Shelf shelf={shelf} sel={sel} />
      <HomePicks />
      <Library games={installed} sel={sel} />
    </div>
  )
}
