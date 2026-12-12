import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";
import { fileURLToPath } from "node:url";
import rehypeSlug from "rehype-slug";
import rehypeAutolinkHeadings from "rehype-autolink-headings";

export default defineConfig({
  markdown: {
    rehypePlugins: [
      rehypeSlug,
      [rehypeAutolinkHeadings, { behavior: "wrap" }],
    ],
  },
  vite: {
    resolve: {
      alias: [
        { find: "@site", replacement: fileURLToPath(new URL("./src", import.meta.url)) },
        {
          find: /^@astrojs\/starlight\/components$/,
          replacement: fileURLToPath(new URL("./node_modules/@astrojs/starlight/components.ts", import.meta.url)),
        },
      ],
    },
  },
  site: "https://docs.laminara.dev",
  trailingSlash: "always",
  integrations: [
    starlight({
      title: "Laminara",
      description: "Лаунчер Minecraft и сервер, который готовит для него сборки",
      favicon: "/favicon.svg",
      logo: {
        light: "../docs/logo/light.svg",
        dark: "../docs/logo/dark.svg",
        replacesTitle: true,
      },
      social: [{ icon: "github", label: "GitHub", href: "https://github.com/laminara/laminara" }],
      editLink: { baseUrl: "https://github.com/laminara/laminara/edit/main/docs/" },
      lastUpdated: true,
      pagination: true,
      defaultLocale: "root",
      locales: { root: { label: "Русский", lang: "ru" } },
      customCss: ["./src/styles/docs.css"],
      sidebar: [
        { label: "Знакомство", items: ["index", "quickstart", "console", "architecture"] },
        { label: "Сервер", items: ["server/install", "server/pterodactyl", "server/configuration", "server/production", "server/kubernetes", "server/administration", "server/updates", "server/maintenance", "server/signing", "server/machines", "server/roles"] },
        { label: "Сборки", items: ["builds/preparing", "builds/loaders", "builds/compat", "builds/publishing", "builds/ci", "builds/settings", "builds/features", "builds/access", "builds/custom-runtime"] },
        { label: "Лаунчер", items: ["launcher", "launcher/building", "launcher/custom-design", "launcher/updates", "launcher/news", "launcher/crashes", "launcher/game-console"] },
        { label: "Вход игроков", items: ["auth/adapters", "auth/yggdrasil"] },
        { label: "Хранилище", items: ["storage"] },
        { label: "Модули", items: ["modules"] },
        { label: "Справочник", items: ["reference/cli", "reference/config"] },
        { label: "План развития", items: ["development/roadmap", "development/quality"] },
      ],
    }),
  ],
});
