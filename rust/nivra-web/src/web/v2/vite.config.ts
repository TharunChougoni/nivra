import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import type { PluginOption } from "vite";
// Dev-only fixture API (`npm run dev:mock`). Never registered for `vite build`.
async function mockPlugins(
  command: "build" | "serve",
): Promise<PluginOption[]> {
  if (command !== "serve" || process.env.NIVRA_MOCK !== "1") return [];
  return [(await import("./scripts/mock-api")).mockApi()];
}
// The bundle is exactly what web/mod.rs embeds: index.html, app.js, app.css,
// inter.woff2 and the lazy uPlot.esm.js and Charts.js chunks.
export default defineConfig(async ({ command }) => ({
  base: "/",
  plugins: [react(), tailwindcss(), ...(await mockPlugins(command))],
  build: {
    outDir: "bundle",
    emptyOutDir: true,
    sourcemap: false,
    cssCodeSplit: false,
    assetsInlineLimit: 0,
    rollupOptions: {
      output: {
        entryFileNames: "app.js",
        chunkFileNames: "[name].js",
        assetFileNames: (asset: { names?: string[] }) =>
          asset.names?.some((name) => name.endsWith(".woff2"))
            ? "inter.woff2"
            : "app.[ext]",
      },
    },
  },
}));
