// @ts-check
// Kiln's documentation site. The pages are the Markdown in ../docs; this folder holds only the site.
import { themes as prismThemes } from 'prism-react-renderer';

const repository = 'https://github.com/landovskis/kiln';

/** @type {import('@docusaurus/types').Config} */
const config = {
  title: 'Kiln',
  tagline: "The software factory's coordinator",
  favicon: 'img/favicon.svg',

  // The site is not published. Set both to the host's address before publishing it.
  url: 'http://localhost:3000',
  baseUrl: '/',

  onBrokenLinks: 'throw',
  onBrokenAnchors: 'throw',

  markdown: {
    // `.md` files are CommonMark, so that `<placeholders>` in them stay text; `.mdx` files would be MDX.
    format: 'detect',
    mermaid: true,
    hooks: { onBrokenMarkdownLinks: 'throw' },
  },
  themes: ['@docusaurus/theme-mermaid'],

  presets: [
    [
      'classic',
      /** @type {import('@docusaurus/preset-classic').Options} */
      ({
        docs: {
          path: '../docs',
          routeBasePath: '/',
          sidebarPath: './sidebars.js',
          // The dated designs and plans are the record of how Kiln was built, not its documentation.
          exclude: ['superpowers/**'],
          editUrl: `${repository}/edit/main/website/`,
        },
        blog: false,
        theme: { customCss: './src/css/custom.css' },
      }),
    ],
  ],

  themeConfig:
    /** @type {import('@docusaurus/preset-classic').ThemeConfig} */
    ({
      colorMode: { respectPrefersColorScheme: true },
      navbar: {
        title: 'Kiln',
        logo: { alt: '', src: 'img/favicon.svg' },
        items: [{ href: repository, label: 'GitHub', position: 'right' }],
      },
      prism: {
        theme: prismThemes.github,
        darkTheme: prismThemes.dracula,
        additionalLanguages: ['bash', 'toml', 'json'],
      },
    }),
};

export default config;
