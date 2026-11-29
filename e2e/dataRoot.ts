import { createHash } from "node:crypto";
import { lstatSync, readdirSync } from "node:fs";
import { homedir, userInfo } from "node:os";
import { join } from "node:path";

// Compare metadata, including overwritten files, without opening session
// contents or following links. Only the digest crosses into the WDIO worker.
export function realDataFingerprint(): string {
  // Rust uses the profile Known Folder on Windows, even with a different
  // USERPROFILE in the launcher environment. os.homedir() follows that override.
  const home = process.platform === "win32" ? userInfo().homedir : homedir();
  const root = join(home, ".audiograph");
  const digest = createHash("sha256");
  function visit(relative: string): void {
    const path = join(root, relative);
    const stat = lstatSync(path, { bigint: true, throwIfNoEntry: false });
    if (!stat) {
      if (relative) throw new Error("Session storage changed during the check");
      digest.update("absent");
      return;
    }
    digest.update(
      JSON.stringify([
        relative,
        ...[
          stat.dev,
          stat.ino,
          stat.mode,
          stat.size,
          stat.mtimeNs,
          stat.ctimeNs,
        ].map(String),
      ]),
    );
    if (stat.isDirectory()) {
      for (const name of readdirSync(path).sort()) visit(join(relative, name));
    }
  }
  visit("");
  return digest.digest("hex");
}
