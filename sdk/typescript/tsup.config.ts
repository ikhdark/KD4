import { defineConfig } from "tsup";

export default defineConfig({
  entry: ["src/index.ts"],
  // Staging owns private output; ordinary builds and watch still use dist.
  outDir: process.env.CODEX_SDK_STAGE_OUT_DIR ?? "dist",
  format: ["esm"],
  dts: true,
  sourcemap: true,
  clean: true,
  minify: false,
  target: "node18",
  shims: false,
});
