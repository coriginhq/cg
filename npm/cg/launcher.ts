#!/usr/bin/env node
import { spawn } from "node:child_process";
import { createRequire } from "node:module";
import { format } from "node:util";

const packageRequire = createRequire(import.meta.url);
const packages: Readonly<Record<string, Readonly<Record<string, string | undefined>> | undefined>> =
  {
    darwin: { arm64: "@corigin/cg-darwin-arm64", x64: "@corigin/cg-darwin-x64" },
    linux: { arm64: "@corigin/cg-linux-arm64", x64: "@corigin/cg-linux-x64" },
  };

async function launch() {
  const packageName = packages[process.platform]?.[process.arch];
  if (packageName === undefined) {
    throw new Error(`Unsupported cg platform: ${process.platform} ${process.arch}`);
  }
  const binaryPath = await Promise.resolve()
    .then(() => packageRequire.resolve(`${packageName}/bin/cg`))
    .catch((error: unknown) => {
      throw new Error(
        `Missing ${packageName}; reinstall @corigin/cg with optional dependencies enabled.`,
        { cause: error },
      );
    });
  const child = spawn(binaryPath, process.argv.slice(2), { stdio: "inherit" });
  const signals = ["SIGINT", "SIGTERM", "SIGHUP"] as const;
  for (const signal of signals) {
    process.on(signal, () => {
      if (!child.killed) {
        child.kill(signal);
      }
    });
  }
  const result = await new Promise<{ code: number | null; signal: NodeJS.Signals | null }>(
    (resolve, reject) => {
      child.on("error", reject);
      child.on("exit", (code, signal) => {
        resolve({ code, signal });
      });
    },
  );
  if (result.signal === null) {
    process.exitCode = result.code ?? 1;
  } else {
    process.kill(process.pid, result.signal);
  }
}

await launch().catch((error: unknown) => {
  const [message = "undefined"] = format("%s", error)
    .replace(/^Error: /u, "")
    .split("\n", 1);
  process.stderr.write(`cg: ${message}\n`);
  process.exitCode = 1;
});
