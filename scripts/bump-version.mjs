#!/usr/bin/env node
// Bumps the patch version everywhere it is stored, so installing a new build never overwrites the
// previous one with the same number. tauri.conf.json is the source of truth: the other files,
// including the server's buildVersion, are set to whatever it says plus one patch.
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const files = [
  "desktop-tauri/src-tauri/tauri.conf.json",
  "desktop-tauri/package.json",
  "desktop-tauri/src-tauri/Cargo.toml",
].map((p) => join(root, p));

const source = readFileSync(files[0], "utf8");
const current = /"version"\s*:\s*"([^"]+)"/.exec(source)?.[1];
if (!current) {
  console.error(`No "version" field in ${files[0]}`);
  process.exit(1);
}

const parts = current.split(".").map(Number);
if (parts.length !== 3 || parts.some(Number.isNaN)) {
  console.error(`Unsupported version "${current}"; expected major.minor.patch`);
  process.exit(1);
}
const next = [parts[0], parts[1], parts[2] + 1].join(".");

for (const file of files) {
  const text = readFileSync(file, "utf8");
  const pattern = file.endsWith(".toml")
    ? /^version\s*=\s*"[^"]*"/m
    : /"version"\s*:\s*"[^"]*"/;
  if (!pattern.test(text)) {
    console.error(`No version field matched in ${file}`);
    process.exit(1);
  }
  writeFileSync(file, text.replace(pattern, (m) => m.replace(current, next)));
}

// The lockfiles mirror these versions. Left stale they show up as dirty during a build. Both
// entries in package-lock.json sit right after the package name, so anchor on that instead of the
// old number: a lockfile that drifted must still be corrected.
const lock = join(root, "desktop-tauri/package-lock.json");
let npmLock = readFileSync(lock, "utf8");
let seen = 0;
npmLock = npmLock.replace(
  /("name": "nodrive-desktop",\r?\n\s*"version": )"[^"]*"/g,
  (_m, prefix) => (seen++, `${prefix}"${next}"`),
);
if (seen !== 2) {
  console.error(`Expected 2 root version fields in ${lock}, found ${seen}`);
  process.exit(1);
}
writeFileSync(lock, npmLock);

const cargoLock = join(root, "desktop-tauri/src-tauri/Cargo.lock");
const cargoText = readFileSync(cargoLock, "utf8");
const cargoPattern = /(name = "nodrive"\r?\nversion = )"[^"]*"/;
if (cargoPattern.test(cargoText)) {
  writeFileSync(cargoLock, cargoText.replace(cargoPattern, `$1"${next}"`));
} else {
  // No lockfile entry yet: the next cargo build writes it.
  console.warn("Cargo.lock has no nodrive entry; it will be regenerated on build.");
}

console.log(`Client version ${current} -> ${next}`);

// The server reports the same release number, so a change that ships without a new client build
// still moves /api/health and the version stamp in the UI forward.
writeFileSync(join(root, "server/VERSION"), `${next}\n`);
console.log(`Server version -> ${next}`);
