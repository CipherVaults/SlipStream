import { cp, copyFile, readFile, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "vite";

const path = (relative) => fileURLToPath(new URL(relative, import.meta.url));
const root = path(".");
const outDir = path("dist/chrome");
const firefoxDir = path("dist/firefox");
const readJson = async (file) => JSON.parse(await readFile(path(file), "utf8"));
const { version } = await readJson("package.json");
const workspacePackage = await readJson("../../package.json");
const manifests = await Promise.all(["manifest.json", "manifest.firefox.json"].map(readJson));
if (version !== workspacePackage.version || manifests.some((manifest) => manifest.version !== version)) {
  throw new Error("Browser manifest, extension package, and workspace versions must match.");
}
const options = { root, configFile: path("vite.config.ts"), configLoader: "runner", base: "./" };

await build({
  ...options,
  build: { outDir, rollupOptions: { input: path("popup.html") } },
});
for (const entry of ["early", "background", "content"]) {
  await build({
    ...options,
    build: {
      outDir,
      emptyOutDir: false,
      lib: { entry: path("src/" + entry + ".ts"), name: "SlipStream", formats: ["iife"], fileName: () => entry + ".js" },
    },
  });
}
await cp(path("icons"), path("dist/chrome/icons"), { recursive: true });
const tldtsPackage = createRequire(import.meta.url).resolve("tldts/package.json");
const corePackage = createRequire(tldtsPackage).resolve("tldts-core/package.json");
await copyFile(join(dirname(tldtsPackage), "LICENSE"), path("dist/chrome/tldts-LICENSE.txt"));
await copyFile(join(dirname(corePackage), "LICENSE"), path("dist/chrome/tldts-core-LICENSE.txt"));
await rm(firefoxDir, { recursive: true, force: true });
await cp(outDir, firefoxDir, { recursive: true });
await Promise.all([outDir, firefoxDir].map((dir, index) =>
  writeFile(join(dir, "manifest.json"), JSON.stringify(manifests[index], null, 2) + "\n"),
));
