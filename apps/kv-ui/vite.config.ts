import { defineConfig } from "vite";

// Окно настроек грузится с локального диска и ходит в сеть только через
// фоновый агент, поэтому никаких внешних адресов здесь быть не должно.
export default defineConfig({
  clearScreen: false,
  server: {
    port: 5183,
    strictPort: true,
    // Каталог сборки Tauri не нужен интерфейсу, а watcher на нём падает
    // с EBUSY, пока cargo держит свои файлы открытыми.
    watch: {
      ignored: ["**/src-tauri/**"],
    },
  },
  build: {
    target: "chrome110",
    minify: "esbuild",
    sourcemap: false,
    outDir: "dist",
  },
});
