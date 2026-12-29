import { useEffect, useState } from 'react'
import { inTauri } from '../lib/ipc'
import { useWindowButtons } from '../lib/platform'

const win = async () => (await import('@tauri-apps/api/window')).getCurrentWindow()

/** Whether the window is maximized (Win+Up, a snap or a double click on the bar change it too). */
function useMaximized(on: boolean): boolean {
  const [max, setMax] = useState(false)
  useEffect(() => {
    if (!on || !inTauri) return
    let gone = false
    let stop: (() => void) | undefined
    void win().then(async (w) => {
      const look = () => void w.isMaximized().then((m) => { if (!gone) setMax(m) })
      look()
      const un = await w.onResized(look)
      if (gone) un()
      else stop = un
    })
    return () => { gone = true; stop?.() }
  }, [on])
  return max
}

/** Minimize, maximize and close, for a frameless window on a desktop that expects them (`platform`'s
 *  `window_buttons`). Above dialogs, so the window can always be moved out of the way. Close does what closing
 *  the window does: Settings › General, "Closing the window". */
export function WindowButtons() {
  const on = useWindowButtons()
  const max = useMaximized(on)
  if (!on) return null
  const act = (f: (w: Awaited<ReturnType<typeof win>>) => Promise<void>) => () => { if (inTauri) void win().then(f) }
  // Not in the Tab order, as on any window: Alt+F4, Win+Up and Win+Down do the same from the keyboard.
  return <>
    {/* The bar moves the window, but a dialog covers the bar: its top edge still moves it. */}
    <div className="winedge" data-tauri-drag-region />
    <div className="winbtns">
      <button tabIndex={-1} aria-label="Minimize" title="Minimize" onClick={act((w) => w.minimize())}>
        <svg viewBox="0 0 10 10"><path d="M0 5h10" /></svg>
      </button>
      <button tabIndex={-1} aria-label={max ? 'Restore' : 'Maximize'} title={max ? 'Restore' : 'Maximize'} onClick={act((w) => w.toggleMaximize())}>
        <svg viewBox="0 0 10 10">{max ? <path d="M.5 2.5h7v7h-7zM2.5 2.5v-2h7v7h-2" /> : <path d="M.5.5h9v9h-9z" />}</svg>
      </button>
      <button tabIndex={-1} className="close" aria-label="Close" title="Close" onClick={act((w) => w.close())}>
        <svg viewBox="0 0 10 10"><path d="M.5.5l9 9M9.5.5l-9 9" /></svg>
      </button>
    </div>
  </>
}
