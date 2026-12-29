// Grapple's own games (src-tauri/src/games.rs): the ones grapple installs and updates itself. They can be on offer
// without being in the library, so what the UI needs of them comes from `grapple_games`.
import { gameById, useGames } from './games'
import { api, events } from './ipc'
import { createStore, useStore } from './store'
import type { Game, GameId, OwnGame } from './types'

export const ownStore = createStore<{ games: OwnGame[] }>({ games: [] })
export const useOwn = <S>(select: (s: { games: OwnGame[] }) => S) => useStore(ownStore, select)

export const isOwn = (id: GameId) => id.startsWith('grapple:')

const refresh = () => api.grappleGames().then((games) => ownStore.set({ games: games ?? [] }), () => {})

let started = false
export function startOwn() {
  if (started) return
  started = true
  void refresh()
  void events.gamesChanged(() => void refresh())
  void events.gameLink(() => void refresh())
}

/** As the rest of the UI knows games: its library entry, or one made from the offer. */
const asGame = (o: OwnGame): Game => ({
  id: o.id, store: 'grapple', name: o.name, sort_name: o.name.toLowerCase(), installed: o.installed, size_bytes: o.size_bytes,
  art: o.art, art_v: o.art_v, playtime_min: 0, last_played: null, status: null, favourite: false, hidden: false,
})

/** A game of the library, or one grapple offers. */
export function anyGame(id: GameId | null | undefined): Game | undefined {
  const o = ownStore.get().games.find((g) => g.id === id)
  return gameById(id) ?? (o && asGame(o))
}

export function useAnyGame(id: GameId | null | undefined): Game | undefined {
  const lib = useGames((s) => s.all.find((g) => g.id === id))
  const o = useOwn((s) => s.games.find((g) => g.id === id))
  return lib ?? (o && asGame(o))
}
