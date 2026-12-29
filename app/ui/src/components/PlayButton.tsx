import { canPlay, playOrInstall } from '../lib/library'
import type { Game } from '../lib/types'
import { DownloadIcon, PlayIcon } from './Icons'

/** Play, or Install for a game that is not on this computer. */
export function PlayButton({ g }: { g: Game }) {
  const ready = canPlay(g)
  return (
    <button className={`btn play${ready ? '' : ' neutral'}`} onClick={() => playOrInstall(g)}>
      {ready ? <><PlayIcon />Play</> : <><DownloadIcon />Install</>}
    </button>
  )
}
