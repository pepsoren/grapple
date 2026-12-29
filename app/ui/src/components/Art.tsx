import { useState } from 'react'
import { artUrl } from '../lib/ipc'
import type { ArtKind, Game } from '../lib/types'

type G = Pick<Game, 'id' | 'art' | 'art_v'>

export const url = (g: G, kind: ArtKind) => (g.art[kind] ? artUrl(g, kind) : null)

const TINTS = 8 // tokens.css: --avatar-0 to --avatar-7
/** Always the same soft colour for the same game. */
const tint = (id: string) => `var(--avatar-${[...id].reduce((h, c) => (h * 31 + c.charCodeAt(0)) >>> 0, 7) % TINTS})`

/** Cover. Without one: the game's own soft colour (`plain`), with its name on it (`name`), or nothing. `lazy` for long lists. */
export function Cover({ g, lazy, alt = '', none, name }: { g: G; lazy?: boolean; alt?: string; none?: 'plain'; name?: string }) {
  const u = url(g, 'cover')
  const [broken, setBroken] = useState<string | null>(null)
  if (u && u !== broken) return <img src={u} alt={alt} loading={lazy ? 'lazy' : undefined} decoding="async" draggable={false} onError={() => setBroken(u)} />
  if (!none && !name) return null
  return <span className="noart" style={{ '--tint': tint(g.id) } as React.CSSProperties}>{name}</span>
}

export function Icon({ g }: { g: G }) {
  const u = url(g, 'icon') ?? url(g, 'cover')
  return u ? <img src={u} alt="" loading="lazy" decoding="async" draggable={false} /> : <span className="ph" />
}

/** The wide image to put behind things: hero if there is one, else the cover (blurred by the caller). */
export function backdrop(g: G): { url: string | null; blur: boolean } {
  const h = url(g, 'hero')
  if (h) return { url: h, blur: false }
  return { url: url(g, 'cover'), blur: true }
}
