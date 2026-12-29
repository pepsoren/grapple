// Launch / playing state, driven by the backend's events. The UI never decides a game is running.
import { api, events } from './ipc'
import { createStore, useStore } from './store'
import { gameById, refreshGames } from './games'
import { settingsStore } from './settings'
import type { GameId, LaunchEvent } from './types'
import { toast } from './ui'

export interface Step {
  label: string
  done: boolean
}

interface SessionState {
  phase: 'idle' | 'launching' | 'playing' | 'failed'
  game: GameId | null
  steps: Step[]
  startedAt: number | null
  message: string | null
  /** True when this window shrank to the playing card for the session (we started the game). */
  compact: boolean
  /** True when grapple hid itself for the session ("When a game starts: Hide grapple"). */
  hid: boolean
  /** The "starting" card was put away with its X: a small pill is left. */
  away: boolean
}

const idle: SessionState = { phase: 'idle', game: null, steps: [], startedAt: null, message: null, compact: false, hid: false, away: false }
export const sessionStore = createStore<SessionState>(idle)
export const useSession = <S>(select: (s: SessionState) => S) => useStore(sessionStore, select)

/** The shown game is over: another one may still run. Only when none does, grapple comes back (or stays hidden). */
async function gameOver(game: GameId) {
  const rest = (await api.running().catch(() => [])).filter(([id]) => id !== game)
  const s = sessionStore.get()
  if (s.phase !== 'playing' || s.game !== game) return // something else started meanwhile
  const next = rest[rest.length - 1]
  if (next) return sessionStore.set({ game: next[0], startedAt: next[1] })
  const back = settingsStore.get().on_game_exit !== 'stay'
  if (s.compact) {
    void api.setCompact(false).then(() => { if (!back) void api.hideMain() })
  }
  if (s.hid && back) void api.showMain()
  sessionStore.set(idle)
}

export function handleLaunchEvent(e: LaunchEvent) {
  const s = sessionStore.get()
  // Several games can run at once; one is shown.
  const other = 'game' in e && (s.phase === 'launching' || s.phase === 'playing') && s.game !== null && e.game !== s.game
  switch (e.kind) {
    case 'step': {
      const steps = s.steps.some((x) => x.label === e.label)
        ? s.steps.map((x) => (x.label === e.label ? { ...x, done: e.done } : x))
        : [...s.steps, { label: e.label, done: e.done }]
      sessionStore.set({ steps, phase: s.phase === 'idle' ? 'launching' : s.phase })
      break
    }
    case 'running': {
      // Seen while another game is starting: that one stays on screen.
      if (other && s.phase === 'launching') break
      // Only a game grapple started changes the window (Settings › General › When a game starts).
      const mode = s.phase === 'launching' ? settingsStore.get().on_game_start : 'keep'
      sessionStore.set({
        phase: 'playing', game: e.game, startedAt: e.started_at, compact: s.compact || mode === 'card', hid: s.hid || mode === 'hide', steps: [],
      })
      if (mode === 'card') void api.setCompact(true)
      if (mode === 'hide') void api.hideMain()
      break
    }
    case 'exited':
      if (!other && s.phase === 'playing') void gameOver(e.game)
      void refreshGames()
      break
    case 'failed':
      if (other) break
      if (s.compact) void api.setCompact(false)
      if (s.hid) void api.showMain() // the failure needs to be seen
      sessionStore.set({ ...idle, phase: 'failed', game: e.game, message: e.message })
      break
  }
}

export function dismissFailure() {
  sessionStore.set(idle)
  void showRunning()
}

/** Put the "starting" card away, or bring it back. */
export const putAway = (away: boolean) => sessionStore.set({ away })

export function play(id: GameId) {
  const s = sessionStore.get()
  if (s.phase === 'launching') {
    if (s.away) toast(`${gameById(s.game)?.name ?? 'A game'} is still starting`)
    return
  }
  if (s.phase === 'playing') {
    const name = gameById(s.game)?.name ?? 'your game'
    toast(s.game === id ? `${name} is already running` : `Close ${name} first`)
    return
  }
  api.launch(id).catch((e) => sessionStore.set({ ...idle, phase: 'failed', game: id, message: String(e) }))
}

export function stop() {
  const g = sessionStore.get().game
  if (g) void api.stop(g)
}

/** Back to the full window while the game keeps running. */
export function expand() {
  if (sessionStore.get().compact) {
    sessionStore.set({ compact: false })
    void api.setCompact(false)
  }
}

/** A game that already runs (grapple was restarted, the watcher saw it, or another one failed to start next to it). */
async function showRunning() {
  const [first] = await api.running()
  if (first && sessionStore.get().phase === 'idle') {
    sessionStore.set({ phase: 'playing', game: first[0], startedAt: first[1], compact: false, hid: false })
  }
}

let started = false
export function startSession() {
  if (started) return
  started = true
  // The window may still be the card, or hidden, for the game before: that stays until it is put back.
  void events.launchStarted((e) => sessionStore.set((s) => ({ ...idle, compact: s.compact, hid: s.hid, phase: 'launching', game: e.game })))
  void events.launchEvent(handleLaunchEvent)
  void showRunning()
}
