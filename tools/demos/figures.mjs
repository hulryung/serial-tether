// Save the sections of figures.html as PNGs in assets/.
// usage: node tools/demos/figures.mjs   (needs playwright, and the Inter and
// JetBrains Mono fonts)
import { createRequire } from 'node:module'
import { fileURLToPath } from 'node:url'

const { chromium } = createRequire(import.meta.url)('playwright')
const here = (path) => fileURLToPath(new URL(path, import.meta.url))

const browser = await chromium.launch()
const page = await browser.newPage({ viewport: { width: 1280, height: 800 }, deviceScaleFactor: 2 })
await page.goto('file://' + here('figures.html'))
await page.evaluate(() => document.fonts.ready)
for (const id of ['banner', 'usage-model', 'why', 'og'])
  await page.locator('#' + id).screenshot({ path: here(`../../assets/${id === 'og' ? 'og@2x' : id}.png`) })
// Link previews want exactly 1200x630.
const small = await browser.newPage({ viewport: { width: 1280, height: 800 } })
await small.goto('file://' + here('figures.html'))
await small.locator('#og').screenshot({ path: here('../../assets/og.png') })
await browser.close()
