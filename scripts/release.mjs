/** Windows release steps, using the same Node.js installation as the build. */
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { constants, createReadStream } from "node:fs";
import { appendFile, copyFile, mkdir, readdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { pathToFileURL } from "node:url";

export function releaseGate(version, run = spawnSync) {
  if (typeof version !== "string" || !/^\d+\.\d+\.\d+$/.test(version)) {
    throw new Error("Invalid package version");
  }
  const tag = "v" + version;
  const ref = "refs/tags/" + tag;
  const result = run("git", ["ls-remote", "--exit-code", "--refs", "--tags", "origin", ref],
    { encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] });
  if (result.error) throw result.error;
  if (result.status === 2) return { version, tag, skip: false };
  if (result.status !== 0 || result.stdout.trim().split("\t")[1] !== ref) {
    throw new Error("Could not confirm remote release tag status");
  }
  return { version, tag, skip: true };
}

async function listInstallers(dir, files) {
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const file = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      await listInstallers(file, files);
    } else if (entry.isFile() && /\.(exe|msi)$/i.test(entry.name)) {
      const key = entry.name.toLowerCase();
      if (files.has(key)) throw new Error("Duplicate installer name: " + entry.name);
      files.set(key, file);
    }
  }
}

export async function collectAssets(bundle, destination) {
  const files = new Map();
  await listInstallers(bundle, files);
  if (!files.size) throw new Error("No .exe or .msi artifacts found");
  // Never publish stale files from a previous or partial build.
  await mkdir(destination);
  const lines = [];
  for (const key of [...files.keys()].sort()) {
    const file = files.get(key);
    const name = path.basename(file);
    const output = path.join(destination, name);
    await copyFile(file, output, constants.COPYFILE_EXCL);
    const hash = createHash("sha256");
    for await (const chunk of createReadStream(output)) hash.update(chunk);
    lines.push(hash.digest("hex") + "  " + name);
    console.log("Asset:", name);
  }
  await writeFile(path.join(destination, "SHA256SUMS.txt"), lines.join("\n") + "\n", { flag: "wx" });
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  if (process.argv[2] === "gate") {
    const { version } = JSON.parse(await readFile("package.json", "utf8"));
    const gate = releaseGate(version);
    const output = Object.entries(gate).map(([k, v]) => k + "=" + v).join("\n");
    await appendFile(process.env.GITHUB_OUTPUT, output + "\n");
    console.log(gate.tag, gate.skip ? "already exists, skipping release" : "not found, preparing release");
  } else if (process.argv[2] === "collect") {
    await collectAssets("src-tauri/target/release/bundle", "release-assets");
  } else {
    throw new Error("Usage: node scripts/release.mjs gate|collect");
  }
}
