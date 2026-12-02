import { defineConfig } from 'vitepress'
import llmstxt from 'vitepress-plugin-llms'
import { sidebar } from './sidebar'

export default defineConfig({
  title: 'scpm',
  description: 'A fast, Cargo-like build and workspace tool for Scala',
  lang: 'en-US',
  cleanUrls: true,
  ignoreDeadLinks: false,

  head: [
    ['link', { rel: 'icon', type: 'image/svg+xml', href: '/favicon.svg' }],
    ['meta', { name: 'theme-color', content: '#f06449' }],
  ],

  themeConfig: {
    logo: '/logo.svg',

    nav: [
      { text: 'Guide', link: '/getting-started', activeMatch: '^/(what-is-scpm|getting-started|guide/)' },
      { text: 'Configuration', link: '/configuration/', activeMatch: '^/configuration/' },
      { text: 'CLI', link: '/cli/', activeMatch: '^/cli/' },
      { text: 'IDEs & Agents', link: '/ide/', activeMatch: '^/ide/' },
      { text: 'Status', link: '/status' },
    ],

    sidebar,

    search: {
      provider: 'local',
    },

    outline: {
      level: [2, 3],
    },

    socialLinks: [
      { icon: 'github', link: 'https://github.com/gatorcse/scpm' },
    ],

    editLink: {
      pattern: 'https://github.com/gatorcse/scpm/edit/main/docs/:path',
      text: 'Edit this page on GitHub',
    },

    footer: {
      message: 'Dual-licensed under Apache-2.0 or MIT. Early work in progress.',
      copyright: 'scpm contributors',
    },
  },

  vite: {
    plugins: [
      llmstxt({
        generateLLMsTxt: true,
        generateLLMsFullTxt: true,
        generateLLMFriendlyDocsForEachPage: true,
        stripHTML: true,
        excludeIndexPage: true,
      }),
    ],
  },
})
