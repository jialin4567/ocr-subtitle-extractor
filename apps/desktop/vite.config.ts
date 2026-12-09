import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";

// Tauri 期望固定端口；本地浏览器开发也可直接访问。
export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  server: { port: 1420, strictPort: true },
  test: {
    environment: "jsdom",
    setupFiles: ["./src/test-setup.ts"],
    globals: true,
  },
});
