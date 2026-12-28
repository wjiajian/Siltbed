import path from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

const __dirname = path.dirname(fileURLToPath(import.meta.url));

export default defineConfig(({ mode }) => {
  const isMock = mode === "mock";
  const transportEntry = isMock
    ? path.resolve(__dirname, "src/mock/mockTransport.ts")
    : path.resolve(__dirname, "src/api/tauriTransport.ts");

  return {
    plugins: [react()],
    resolve: {
      alias: {
        "@app-transport": transportEntry,
      },
    },
    define: {
      __SILTBED_MOCK_MODE__: JSON.stringify(isMock),
    },
    clearScreen: false,
    server: {
      host: "127.0.0.1",
      port: isMock ? 1421 : 1420,
      strictPort: !isMock,
    },
    build: {
      target: "safari16",
      cssCodeSplit: false,
      sourcemap: false,
      assetsInlineLimit: 0,
      outDir: "dist",
      emptyOutDir: true,
    },
  };
});
