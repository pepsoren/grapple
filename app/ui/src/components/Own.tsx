// Grapple's own games (mockups/10-desiri.html): the button that is always the next step (Install, Installing, Update
// and play, Play), on Home and in the store, and the game's page.
import type { ReactNode } from 'react'
import type { DlItem } from '../lib/download-types'
import { cancelItem, left, ofTotal, pauseItem, progress, resumeItem, size, startNow, useDownloads } from '../lib/downloads'
import { useGames } from '../lib/games'
import { installGame } from '../lib/library'
import { useAnyGame, useOwn } from '../lib/own'
import { ownPage } from '../lib/own-pages'
import { play, useSession } from '../lib/session'
import { openOwnGame, storeBack } from '../lib/store-nav'
import { openGameMenu } from '../lib/ui'
import type { Game } from '../lib/types'
import { useTether } from '../tether'
import { BrandMark } from './Brand'
import { CloseIcon, DotsIcon, PauseIcon, PlayIcon } from './Icons'
import { InviteButton } from './Invites'
import '../styles/own.css'

/** Its row in the downloads, unless that is over. */
const useRow = (id: string): DlItem | undefined =>
  useDownloads((s) => (s.snap ? [s.snap.active, ...s.snap.queued, ...s.snap.updates].find((i) => i?.game === id) : undefined))

/** On its way now: a first install, whatever its state, or an update that moves. */
const moving = (i: DlItem | undefined): boolean =>
  !!i && i.state !== 'error' && i.state !== 'done' && (i.kind === 'install' || (i.state !== 'queued' && i.state !== 'paused'))

function Progress({ item }: { item: DlItem }) {
  const paused = item.state === 'paused'
  const word = paused ? 'Paused' : item.state === 'queued' ? 'Waiting' : item.kind === 'update' ? 'Updating' : 'Installing'
  return (
    <>
      <div className="own-prog" role="progressbar" aria-label={word} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(progress(item) * 100)}>
        <u style={{ width: `${progress(item) * 100}%` }} />
        <span>{word}</span>
        {item.bytesTotal != null && <span>{ofTotal(item.bytesDone, item.bytesTotal)}</span>}
      </div>
      {paused
        ? <button className="btn ghost" title="Resume" onClick={() => void resumeItem(item.game)}><PlayIcon /></button>
        : item.canPause && <button className="btn ghost" title="Pause" onClick={() => void pauseItem(item.game)}><PauseIcon /></button>}
      {paused && item.canCancel && <button className="btn ghost" title="Cancel" onClick={() => void cancelItem(item.game)}><CloseIcon /></button>}
    </>
  )
}

/** The main button, or how far it is. `children`: what stands next to it while nothing is on its way. */
export function OwnActions({ g, onInstall, children }: { g: Game; onInstall?: () => void; children?: ReactNode }) {
  const row = useRow(g.id)
  const running = useSession((s) => s.phase === 'playing' && s.game === g.id)
  if (row && moving(row)) return <Progress item={row} />
  let main: ReactNode
  if (!g.installed) {
    main = row
      ? <button className="btn play own-go" onClick={() => void startNow(g.id)}>Try again</button>
      : <button className="btn play own-go" onClick={() => { onInstall?.(); installGame(g) }}>Install</button>
  } else if (running) {
    main = <button className="btn play neutral own-go" disabled>Playing</button>
  } else {
    main = (
      <button className="btn play own-go" onClick={() => play(g.id)}>
        <PlayIcon />{row ? <>Update and play{row.bytesTotal != null && <small>{size(row.bytesTotal)}</small>}</> : 'Play'}
      </button>
    )
  }
  return <>{main}{children}</>
}

/** One short line under the buttons, when there is something to say. */
export function OwnNote({ g }: { g: Game }) {
  const row = useRow(g.id)
  const link = useOwn((s) => s.games.find((o) => o.id === g.id)?.link)
  const note = useTether((s) => (s.signedIn ? s.notes[g.id] : undefined))
  let text: string | undefined
  if (row?.state === 'error') text = row.error
  else if (row && moving(row)) text = row.note ?? (row.secondsLeft != null && row.state === 'downloading' ? `${left(row.secondsLeft)} left` : undefined)
  else text = link?.text || note
  return <div className="own-note" role="status">{text}</div>
}

export const Original = () => <div className="own-label"><BrandMark size={22} />Grapple Original</div>

/** The game's page in the store. */
export function OwnPage({ id }: { id: string }) {
  const g = useAnyGame(id)
  const known = useGames((s) => s.all.some((x) => x.id === id))
  const p = ownPage(id)
  if (!g || !p) return null
  return (
    <section className="own own-page">
      <div className="own-bg"><img src={p.page} alt="" draggable={false} /></div>
      <button className="st-crumb own-back" onClick={storeBack}>‹ Store</button>
      <div className="own-info">
        <img className="own-logo" src={p.logo} alt={g.name} />
        <Original />
        <p className="own-line">{p.kind}</p>
        <div className="own-acts">
          <OwnActions g={g}>
            {g.installed && <InviteButton game={g.id} />}
            {known && <button className="btn ghost" title="More" onClick={(e) => openGameMenu(e, g.id)}><DotsIcon /></button>}
          </OwnActions>
        </div>
        <OwnNote g={g} />
      </div>
      <div className="own-faces">{p.faces.map((f) => <img key={f.name} src={f.src} alt={f.name} title={f.name} draggable={false} />)}</div>
    </section>
  )
}

/** The game as the first picture of the store. `on`: it is the one showing. */
export function OwnSlide({ id, on }: { id: string; on: boolean }) {
  const g = useAnyGame(id)
  const p = ownPage(id)
  if (!g || !p) return null
  return (
    <div className={`own own-front${on ? ' on' : ''}`} inert={!on}>
      <div className="own-bg"><img src={p.front} alt="" draggable={false} /></div>
      <div className="own-info">
        <img className="own-logo" src={p.logo} alt={g.name} />
        <Original />
        <p className="own-line">{p.line}</p>
        <div className="own-acts">
          <OwnActions g={g} onInstall={() => openOwnGame(id)} />
          <button className="btn ghost own-view" onClick={() => openOwnGame(id)}>View game</button>
        </div>
      </div>
      <div className="own-shots">{p.shots.map((s) => <img key={s} src={s} alt="" draggable={false} />)}</div>
    </div>
  )
}
