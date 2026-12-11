import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

// Tauri expects a fixed port and never clears the screen when Rust logs appear.
export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  server: {
    port: 5173,
    strictPort: true,
    host: "127.0.0.1",
  },
  build: {
    target: "chrome110",
    outDir: "dist",
    emptyOutDir: true,
    // Release privacy mechanism: source maps can embed absolute source paths, and the
    // release wrapper rejects any *.map file in the embedded bundle.
    sourcemap: false,
  },
});
