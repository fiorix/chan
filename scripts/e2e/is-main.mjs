// Resolve symlinks on both sides so direct invocations through symlinked paths
// (such as macOS /tmp -> /private/tmp) match Node's canonical import.meta.url.
import { realpathSync } from "node:fs";
import { fileURLToPath } from "node:url";

export function isMain(metaUrl, ...rest) {
  const argv1 = rest.length > 0 ? rest[0] : process.argv[1];
  if (!argv1) return false;
  try {
    return realpathSync(argv1) === realpathSync(fileURLToPath(metaUrl));
  } catch {
    return false;
  }
}
