import { defineConfig } from "vite";

// Compile the same dictionaries checked by check-locales into local chunks.
// The browser loads a language only when selected. Dev and Node use the
// source assembler directly, with no generated files in the source tree.
function localeChunks() {
  const index = "\0zerotick:locales";
  const prefix = "zerotick:locale/";
  let bundles;
  return {
    name: "zerotick-locales",
    apply: "build",
    enforce: "pre",
    resolveId(id) {
      if (id === "./locales/assemble.js?lazy") return index;
      if (id.startsWith(prefix)) return "\0" + id;
    },
    async load(id) {
      if (id === index) {
        const { assembleOptionalBundles } = await import("./src/locales/assemble.js");
        bundles = assembleOptionalBundles();
        const loaders = Object.keys(bundles).map((code) =>
          `${JSON.stringify(code)}: () => import(${JSON.stringify(prefix + code + ".js")})`);
        return `const loaders = { ${loaders.join(",")} };
          export async function assembleLocaleBundle({code}) {
            return (await loaders[code]()).default;
          }`;
      }
      if (id.startsWith("\0" + prefix)) {
        const code = id.slice(prefix.length + 1, -3);
        if (!bundles?.[code]) throw new Error(`Unknown locale chunk: ${code}`);
        return `export default ${JSON.stringify(bundles[code])};`;
      }
    },
  };
}

export default defineConfig({
  plugins: [localeChunks()],
  clearScreen: false,
  server: {
    // 避开 Win 保留端口段，且不与常见 Vite 5173 冲突（须与 tauri.conf.json devUrl 同步）
    host: "127.0.0.1",
    port: 55555,
    strictPort: true,
    watch: {
      ignored: ["**/src-tauri/**"],
    },
  },
  build: {
    target: "esnext",
    minify: !process.env.TAURI_DEBUG ? "oxc" : false,
    sourcemap: !!process.env.TAURI_DEBUG,
    outDir: "dist",
    emptyOutDir: true,
  },
});
