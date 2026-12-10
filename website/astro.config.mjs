import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';

export default defineConfig({
  site: 'https://slimemu.dev',
  integrations: [
    starlight({
      title: 'SlimEmu',
      description:
        'Fast, snapshot-restored Android emulators built for hermetic CI and parallel AI agent sessions over MCP.',
      favicon: '/favicon.svg',
      customCss: ['./src/styles/custom.css'],
      social: [
        {
          icon: 'github',
          label: 'GitHub',
          href: 'https://github.com/mrmike/slimemu',
        },
      ],
      editLink: {
        baseUrl: 'https://github.com/mrmike/slimemu/edit/main/website/',
      },
      sidebar: [
        {
          label: 'Start Here',
          items: [
            { label: 'Getting Started', slug: 'docs/getting-started' },
            { label: 'Supported Images', slug: 'docs/supported-images' },
            { label: 'Snapshots & Networking', slug: 'docs/snapshots-and-networking' },
            { label: 'Live Viewer', slug: 'docs/live-viewer' },
          ],
        },
        {
          label: 'Workflows',
          items: [
            { label: 'AI Agents & MCP', slug: 'docs/ai-agents-mcp' },
            { label: 'CI Integration', slug: 'docs/ci-integration' },
          ],
        },
        {
          label: 'Reference & Internals',
          items: [
            { label: 'CLI Reference', slug: 'docs/cli-reference' },
            { label: 'Components & Internals', slug: 'docs/components' },
            { label: 'Building AOSP Images', slug: 'docs/building-images' },
          ],
        },
      ],
      head: [
        {
          tag: 'meta',
          attrs: {
            property: 'og:title',
            content: 'SlimEmu — Fast Android Emulators for CI & AI Agents',
          },
        },
        {
          tag: 'meta',
          attrs: {
            property: 'og:description',
            content:
              'Restore 8 isolated Android emulators in ~8 seconds. Built-in 19-tool MCP server, fast snapshots, mid-session checkpoints, and rootless Linux CI.',
          },
        },
        {
          tag: 'meta',
          attrs: {
            name: 'theme-color',
            content: '#090b0f',
          },
        },
      ],
    }),
  ],
});
