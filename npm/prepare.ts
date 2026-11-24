import { chmodSync, copyFileSync, existsSync, mkdirSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const packages = path.join(root, "npm");
const targets = [
  ["aarch64-apple-darwin", "darwin-arm64"],
  ["x86_64-apple-darwin", "darwin-x64"],
  ["aarch64-unknown-linux-gnu", "linux-arm64"],
  ["x86_64-unknown-linux-gnu", "linux-x64"],
] as const;

for (const name of ["cg", ...targets.map(([, platform]) => `cg-${platform}`)]) {
  copyFileSync(path.join(root, "LICENSE"), path.join(packages, name, "LICENSE"));
}
copyFileSync(path.join(root, "README.md"), path.join(packages, "cg", "README.md"));
const launcherDirectory = path.join(packages, "cg", "bin");
mkdirSync(launcherDirectory, { recursive: true });
const launcher = path.join(launcherDirectory, "cg");
const launcherModule = fileURLToPath(new URL("cg/launcher.ts", import.meta.url));
copyFileSync(
  path.join(
    root,
    "target",
    "npm",
    path.relative(packages, launcherModule).replace(/\.ts$/u, ".js"),
  ),
  launcher,
);
chmodSync(launcher, 0o755);

for (const [target, platform] of targets) {
  let artifact = path.join(root, "target", target, "release", "cg");
  if (!existsSync(artifact) && platform === `${process.platform}-${process.arch}`) {
    artifact = path.join(root, "target", "release", "cg");
  }
  if (!existsSync(artifact)) {
    process.stdout.write(
      `@corigin/cg-${platform}: manifest prepared; build ${target} to stage its binary.\n`,
    );
    continue;
  }
  const directory = path.join(packages, `cg-${platform}`, "bin");
  mkdirSync(directory, { recursive: true });
  const destination = path.join(directory, "cg");
  copyFileSync(artifact, destination);
  chmodSync(destination, 0o755);
  process.stdout.write(`Staged @corigin/cg-${platform}\n`);
}
