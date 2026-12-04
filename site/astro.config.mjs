import { defineConfig } from "astro/config";
import react from "@astrojs/react";

// Served by GitHub Pages as a project site: https://iiinno.github.io/RustScrapling/
export default defineConfig({
  site: "https://iiinno.github.io",
  base: "/RustScrapling",
  trailingSlash: "always",
  integrations: [react()],
});
