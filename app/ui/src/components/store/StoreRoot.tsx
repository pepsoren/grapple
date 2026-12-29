// The Store route: one scroller, three pages (front, game, wishlist) with a way back. Store settings are in
// Settings › Store.
import { useEffect, useLayoutEffect } from 'react'
import { isPageKey } from '../../lib/keys'
import { registerStoreScroller, storeBack, storeNav, useStoreNav } from '../../lib/store-nav'
import { OwnPage } from '../Own'
import { Front } from './Front'
import { GamePage } from './GamePage'
import { WishlistPage } from './WishlistPage'
import '../../styles/store-page.css'

export default function StoreRoot({ scroller }: { scroller: React.RefObject<HTMLDivElement | null> }) {
  const page = useStoreNav((s) => s.page)
  const tick = useStoreNav((s) => s.tick)

  useLayoutEffect(() => {
    registerStoreScroller(scroller.current)
    return () => registerStoreScroller(null)
  }, [scroller])

  // After a page change: the saved position on the way back, else the top.
  useLayoutEffect(() => {
    scroller.current?.scrollTo({ top: storeNav.get().y })
  }, [tick, scroller])

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || !isPageKey(e) || storeNav.get().page.kind === 'front') return
      e.preventDefault()
      storeBack()
    }
    document.addEventListener('keydown', onKey)
    return () => document.removeEventListener('keydown', onKey)
  }, [])

  return (
    <div className="app st-page" ref={scroller}>
      {page.kind === 'front' && <Front />}
      {page.kind === 'game' && <GamePage gameKey={page.key} />}
      {page.kind === 'own' && <OwnPage id={page.id} />}
      {page.kind === 'wishlist' && <WishlistPage />}
    </div>
  )
}
