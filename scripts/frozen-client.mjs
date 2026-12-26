import { pathToFileURL } from "node:url";

export function refuseFrozenClient() {
  console.error("GUI command unavailable. EmuChef and Config Editor are frozen. Use make build or make test for the Engine and CLI.");
  process.exit(1);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  refuseFrozenClient();
}
