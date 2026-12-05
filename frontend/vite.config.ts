import path from "node:path";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: {
      "@": path.resolve(import.meta.dirname, "./src"),
    },
  },
  build: {
    // Cargo's build.rs points this at its OUT_DIR for every build; a
    // standalone `bun run build` writes frontend/dist.
    outDir: process.env.MDVIEWER_FRONTEND_OUT_DIR ?? "dist",
    // Vite won't empty an outDir outside the project root by default; stale
    // content-hashed assets must not linger in Cargo's directory.
    emptyOutDir: true,
  },
  server: {
    port: 5173,
    proxy: {
      "/api": {
        target: "http://localhost:3000",
        changeOrigin: true,
      },
    },
  },
});
