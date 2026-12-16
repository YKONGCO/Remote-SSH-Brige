#!/usr/bin/env node

import { createHash } from "node:crypto";
import { appendFileSync, readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const projectRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const read = (file) =>
  readFileSync(resolve(projectRoot, file), "utf8").replace(/\r\n/g, "\n");
const digest = (value) =>
  createHash("sha256").update(value).digest("hex").slice(0, 32);

const packageName = JSON.parse(read("package.json")).name;

function normalizeCargoToml(text) {
  let inPackage = false;
  return text
    .split("\n")
    .map((line) => {
      if (line.startsWith("[") && line.endsWith("]")) {
        inPackage = line === "[package]";
        return line;
      }
      if (inPackage && line.startsWith('version = "')) return 'version = "*"';
      return line;
    })
    .join("\n");
}

function normalizeCargoLock(text) {
  let inLocalPackage = false;
  return text
    .split("\n")
    .map((line) => {
      if (line === "[[package]]") {
        inLocalPackage = false;
        return line;
      }
      if (line === `name = "${packageName}"`) {
        inLocalPackage = true;
        return line;
      }
      if (inLocalPackage && line.startsWith('version = "')) {
        inLocalPackage = false;
        return 'version = "*"';
      }
      return line;
    })
    .join("\n");
}

function normalizePackageLock(text) {
  const lock = JSON.parse(text);
  delete lock.version;
  if (lock.packages?.[""]) delete lock.packages[""].version;
  return JSON.stringify(lock);
}

const cargo = digest(
  [
    normalizeCargoToml(read("src-tauri/Cargo.toml")),
    normalizeCargoLock(read("src-tauri/Cargo.lock")),
  ].join("\n"),
);
const npm = digest(normalizePackageLock(read("package-lock.json")));

const outputs = [`cargo=${cargo}`, `npm=${npm}`].join("\n") + "\n";
if (process.env.GITHUB_OUTPUT) {
  appendFileSync(process.env.GITHUB_OUTPUT, outputs);
} else {
  process.stdout.write(outputs);
}
