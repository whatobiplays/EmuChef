import { existsSync, realpathSync } from "node:fs";
import { pathToFileURL } from "node:url";

export function isFrozenClientEntry(meta) {
  if (meta.main !== undefined) return meta.main;
  // Older Node versions resolve the module URL but keep the launch symlink in argv.
  const entry = process.argv[1];
  if (!entry || !existsSync(entry)) return false;
  return meta.url === pathToFileURL(entry).href || meta.url === pathToFileURL(realpathSync(entry)).href;
}

export function refuseFrozenClient() {
  console.error("GUI command unavailable. EmuChef and Config Editor are frozen. Use make build or make test for the Engine and CLI.");
  process.exit(1);
}

if (isFrozenClientEntry(import.meta)) {
  refuseFrozenClient();
}
