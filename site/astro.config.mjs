import { defineConfig } from 'astro/config'

export default defineConfig({
  site: 'https://primexz.github.io',
  base: '/anki/',
  output: 'static',
  devToolbar: { enabled: false },
})
