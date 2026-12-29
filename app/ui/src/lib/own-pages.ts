// What the store shows of grapple's own games: words and pictures that belong to the game.
import derij from '../assets/desiri/derij.webp'
import front from '../assets/desiri/front.webp'
import logo from '../assets/desiri/logo.svg'
import monastery from '../assets/desiri/monastery.webp'
import page from '../assets/desiri/page.webp'
import town from '../assets/desiri/sundays-town.webp'
import theria from '../assets/desiri/theria.webp'

export interface OwnPageData {
  logo: string
  /** Wide pictures with the character in the middle: the store's front, and the game's page. */
  front: string
  page: string
  line: string
  kind: string
  shots: string[]
  faces: { name: string; src: string }[]
}

const icons = import.meta.glob<string>('../assets/desiri/icon-*.webp', { eager: true, import: 'default' })
const face = (name: string) => ({ name, src: icons[`../assets/desiri/icon-${name.toLowerCase()}.webp`] })

const PAGES: Record<string, OwnPageData> = {
  'grapple:desiri': {
    logo, front, page,
    line: 'Two crews, one cart of lost tech. Haul it home, or steal it.',
    kind: '5v5 hero shooter',
    shots: [town, theria, derij, monastery],
    faces: ['Ines', 'Morra', 'Sunday', 'Reva', 'Azza', 'Koshen', 'Merjensy', 'Moda', 'Sella', 'Anka', 'Korda', 'Mender', 'Bali'].map(face),
  },
}

export const ownPage = (id: string): OwnPageData | undefined => PAGES[id]
