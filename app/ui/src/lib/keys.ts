// Whose key press is it? One rule for every page that takes keys (App, Collection, the store): a layer over the page,
// a text field or a focused button comes first. Whoever handles a key calls preventDefault, so nobody else does.
import type { KeyboardEvent as ReactKeyboardEvent } from 'react'
import { uiStore } from './ui'

/** What lies over the page and takes the keys; the topmost is the last one in the document. */
export const LAYERS = '.pal, [role="dialog"], [aria-modal="true"], .modal, [role="menu"], .dl-pop, .menu, .launch'
const FIELDS = 'input, textarea, select'
const CONTROLS = 'button, a[href], [role="button"]'

export function topLayer(): Element | null {
  const all = document.querySelectorAll(LAYERS)
  return all[all.length - 1] ?? null
}

/** The player moves the focus with Tab; until then Tab is free for the page (Details on Home). */
let tabbing = false
window.addEventListener('keydown', (e) => { if (e.key === 'Tab' && !e.defaultPrevented) tabbing = true })
window.addEventListener('pointerdown', () => { tabbing = false }, true)

/** The page may act on this key. `own`: a field whose keys the page handles itself. */
export function isPageKey(e: KeyboardEvent, own?: Element | null): boolean {
  const ui = uiStore.get()
  if (e.defaultPrevented || ui.palette || ui.addGame || ui.gameSheet || topLayer()) return false
  const at = e.target instanceof Element ? e.target : document.body
  if (at.matches(FIELDS)) return at === own
  // A controller's keys (lib/padnav.ts) are always meant for the page: its A presses buttons itself.
  if (!e.isTrusted) return true
  const control = at.closest(CONTROLS)
  if (e.key === 'Tab') return !e.shiftKey && !(control && tabbing)
  // Enter on the selected game plays it; on any other button it presses that.
  if (e.key === 'Enter') return !control || control.getAttribute('aria-current') === 'true'
  return e.key !== ' ' || !control
}

/** Tab stays inside the topmost layer instead of walking through the page behind it. */
export function keepTabInside(e: KeyboardEvent) {
  const layer = topLayer()
  if (e.key !== 'Tab' || e.defaultPrevented || !e.isTrusted || !layer) return
  const list = [...layer.querySelectorAll<HTMLElement>('button, a[href], input, select, textarea, [tabindex]')]
    .filter((el) => el.tabIndex >= 0 && !el.matches(':disabled') && el.getClientRects().length > 0)
  const i = list.indexOf(document.activeElement as HTMLElement)
  const edge = e.shiftKey ? i <= 0 : i < 0 || i === list.length - 1
  if (!edge) return
  e.preventDefault()
  list[e.shiftKey ? list.length - 1 : 0]?.focus()
}

/** A row or card that acts as a button: click, Enter and Space. Enter on the selected one is the page's (Play). */
export const asButton = (press: () => void) => ({
  role: 'button' as const,
  tabIndex: 0,
  onClick: press,
  onKeyDown: (e: ReactKeyboardEvent) => {
    if (e.target !== e.currentTarget || (e.key !== 'Enter' && e.key !== ' ')) return
    if (e.key === 'Enter' && e.currentTarget.getAttribute('aria-current') === 'true') return
    e.preventDefault()
    press()
  },
})
