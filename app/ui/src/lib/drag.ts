// Moving the frameless window by its bar on Linux.
//
// Tauri's own script starts the drag on the first press. On Linux that hands the mouse to the window manager at once, so
// a double click never arrives as one and the window did not maximize. Here the drag starts when the mouse moves, and a
// second press maximizes. Windows and macOS keep Tauri's script.
import { inTauri } from './ipc'

const MOVED = 4 // px before a press counts as a drag

const win = async () => (await import('@tauri-apps/api/window')).getCurrentWindow()

export function startWindowDrag() {
  if (!inTauri || !navigator.userAgent.includes('Linux')) return
  let from: { x: number; y: number } | null = null
  // On <body>, so the event never reaches Tauri's listener on the document.
  document.body.addEventListener('mousedown', (e) => {
    from = null
    if (e.button !== 0 || !(e.target instanceof HTMLElement) || !e.target.hasAttribute('data-tauri-drag-region')) return
    e.preventDefault()
    e.stopPropagation()
    if (e.detail === 2) void win().then((w) => w.toggleMaximize())
    else from = { x: e.screenX, y: e.screenY }
  })
  window.addEventListener('mousemove', (e) => {
    if (!from) return
    if (!(e.buttons & 1)) { from = null; return }
    if (Math.hypot(e.screenX - from.x, e.screenY - from.y) < MOVED) return
    from = null
    void win().then((w) => w.startDragging())
  })
  window.addEventListener('mouseup', () => { from = null })
}
