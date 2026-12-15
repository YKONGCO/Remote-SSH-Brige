import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, extname, join, relative, resolve } from "node:path";

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url));
const DEFAULT_ROOT = resolve(SCRIPT_DIR, "..");

const LANGUAGES = new Map([
  [".rs", "rust"],
  [".ts", "js"],
  [".tsx", "js"],
  [".js", "js"],
  [".mjs", "js"],
  [".cjs", "js"],
  [".css", "css"],
  [".html", "html"],
  [".htm", "html"],
]);

const SKIPPED_DIRECTORIES = new Set([
  "node_modules",
  ".git",
  ".tools",
  ".artifacts",
  ".workbuddy",
  ".vscode",
  "artifacts",
  "target",
  "dist",
  "build",
  "coverage",
]);

function lineStarts(source) {
  const starts = [0];
  for (let index = 0; index < source.length; index++) {
    if (source[index] === "\n") starts.push(index + 1);
  }
  return starts;
}

function locate(starts, index) {
  let low = 0;
  let high = starts.length - 1;
  while (low < high) {
    const middle = Math.ceil((low + high) / 2);
    if (starts[middle] <= index) low = middle;
    else high = middle - 1;
  }
  return { line: low + 1, column: index - starts[low] + 1 };
}

function skipQuoted(source, start, quote, multiline) {
  let index = start + 1;
  while (index < source.length) {
    const char = source[index];
    if (char === "\\") {
      index += 2;
      continue;
    }
    if (char === quote) return index + 1;
    if (!multiline && char === "\n") return -1;
    index++;
  }
  return multiline ? source.length : -1;
}

function rustRawString(source, index) {
  let cursor = index;
  if (source[cursor] === "b") cursor++;
  if (source[cursor] !== "r") return null;
  cursor++;
  let hashes = 0;
  while (source[cursor] === "#") {
    hashes++;
    cursor++;
  }
  if (source[cursor] !== '"') return null;
  const closing = `"${"#".repeat(hashes)}`;
  const end = source.indexOf(closing, cursor + 1);
  return end === -1 ? source.length : end + closing.length;
}

function rustCharLiteralEnd(source, index) {
  if (source[index] !== "'") return null;
  const limit = Math.min(source.length, index + 14);
  let cursor = index + 1;
  if (cursor >= source.length) return null;
  if (source[cursor] === "\\") {
    cursor++;
    if (source[cursor] === "u" && source[cursor + 1] === "{") {
      const close = source.indexOf("}", cursor + 2);
      if (close === -1 || close >= limit) return null;
      cursor = close + 1;
    } else if (source[cursor] === "x") {
      cursor += 3;
    } else {
      cursor += 1;
    }
  } else {
    if (source[cursor] === "\n" || source[cursor] === "'") return null;
    cursor++;
  }
  return source[cursor] === "'" && cursor + 1 <= limit ? cursor + 1 : null;
}

export function findComments(source, language) {
  const comments = [];
  const starts = lineStarts(source);
  const length = source.length;
  let index = 0;
  const record = (start, end, kind) => {
    const position = locate(starts, start);
    comments.push({
      start,
      end,
      kind,
      line: position.line,
      column: position.column,
      text: source.slice(start, end),
    });
  };
  while (index < length) {
    if (language === "html") {
      if (source.startsWith("<!--", index)) {
        const close = source.indexOf("-->", index + 4);
        const end = close === -1 ? length : close + 3;
        record(index, end, "html");
        index = end;
        continue;
      }
      index++;
      continue;
    }
    if (language === "css") {
      if (source.startsWith("/*", index)) {
        const close = source.indexOf("*/", index + 2);
        const end = close === -1 ? length : close + 2;
        record(index, end, "block");
        index = end;
        continue;
      }
      const char = source[index];
      if (char === '"' || char === "'") {
        const end = skipQuoted(source, index, char, false);
        if (end !== -1) {
          index = end;
          continue;
        }
      }
      index++;
      continue;
    }
    if (language === "rust") {
      if (source.startsWith("//", index)) {
        const newline = source.indexOf("\n", index);
        const end = newline === -1 ? length : newline;
        record(index, end, "line");
        index = end;
        continue;
      }
      if (source.startsWith("/*", index)) {
        let depth = 1;
        let cursor = index + 2;
        while (cursor < length && depth > 0) {
          if (source.startsWith("/*", cursor)) {
            depth++;
            cursor += 2;
          } else if (source.startsWith("*/", cursor)) {
            depth--;
            cursor += 2;
          } else {
            cursor++;
          }
        }
        record(index, cursor, "block");
        index = cursor;
        continue;
      }
      if (
        source[index] === "r" ||
        (source[index] === "b" && source[index + 1] === "r")
      ) {
        const end = rustRawString(source, index);
        if (end !== null) {
          index = end;
          continue;
        }
      }
      if (source[index] === '"') {
        const end = skipQuoted(source, index, '"', true);
        index = end;
        continue;
      }
      if (source[index] === "'") {
        const end = rustCharLiteralEnd(source, index);
        if (end !== null) {
          index = end;
          continue;
        }
      }
      index++;
      continue;
    }
    if (source.startsWith("//", index)) {
      const newline = source.indexOf("\n", index);
      const end = newline === -1 ? length : newline;
      record(index, end, "line");
      index = end;
      continue;
    }
    if (source.startsWith("/*", index)) {
      const close = source.indexOf("*/", index + 2);
      const end = close === -1 ? length : close + 2;
      record(index, end, "block");
      index = end;
      continue;
    }
    const char = source[index];
    if (char === '"' || char === "'") {
      const end = skipQuoted(source, index, char, false);
      if (end !== -1) {
        index = end;
        continue;
      }
      index++;
      continue;
    }
    if (char === "`") {
      const end = skipQuoted(source, index, "`", true);
      index = end;
      continue;
    }
    index++;
  }
  return comments;
}

function standaloneSuffix(source, comment) {
  const newline = source.indexOf("\n", comment.end);
  const lineEnd = newline === -1 ? source.length : newline;
  const lineStart = source.lastIndexOf("\n", comment.start - 1) + 1;
  const prefix = source.slice(lineStart, comment.start);
  const suffix = source.slice(comment.end, lineEnd);
  return {
    lineStart,
    lineEnd,
    lineEndWithNewline: newline === -1 ? source.length : newline + 1,
    standalone: /^[ \t]*$/.test(prefix) && /^[ \t]*$/.test(suffix),
  };
}

function inlineReplacement(source, comment) {
  const previous = source[comment.start - 1];
  const next = source[comment.end];
  if (previous === undefined || next === undefined) return "";
  if (/\s/.test(previous) || /\s/.test(next)) return "";
  if ("([{".includes(previous) || ")]};,".includes(next)) return "";
  return " ";
}

export function stripComments(source, language) {
  const comments = findComments(source, language);
  let code = source;
  for (let index = comments.length - 1; index >= 0; index--) {
    const comment = comments[index];
    const layout = standaloneSuffix(source, comment);
    if (layout.standalone) {
      code =
        code.slice(0, layout.lineStart) + code.slice(layout.lineEndWithNewline);
      continue;
    }
    if (comment.kind === "line") {
      let cutStart = comment.start;
      while (
        cutStart > layout.lineStart &&
        (source[cutStart - 1] === " " || source[cutStart - 1] === "\t")
      ) {
        cutStart--;
      }
      code = code.slice(0, cutStart) + code.slice(comment.end);
      continue;
    }
    const newlineCount = (comment.text.match(/\n/g) ?? []).length;
    const replacement =
      newlineCount > 0
        ? "\n".repeat(newlineCount)
        : inlineReplacement(source, comment);
    code = code.slice(0, comment.start) + replacement + code.slice(comment.end);
  }
  return { code, comments };
}

export function collectFiles(root) {
  const files = [];
  const visit = (directory) => {
    for (const entry of readdirSync(directory, { withFileTypes: true })) {
      if (entry.isDirectory()) {
        if (!SKIPPED_DIRECTORIES.has(entry.name))
          visit(join(directory, entry.name));
        continue;
      }
      if (!entry.isFile()) continue;
      const language = LANGUAGES.get(extname(entry.name));
      if (language) files.push({ path: join(directory, entry.name), language });
    }
  };
  visit(root);
  files.sort((left, right) => left.path.localeCompare(right.path));
  return files;
}

export function scanDirectory(root) {
  const findings = [];
  let fileCount = 0;
  for (const file of collectFiles(root)) {
    fileCount++;
    const source = readFileSync(file.path, "utf8");
    for (const comment of findComments(source, file.language)) {
      findings.push({
        path: file.path,
        relativePath: relative(root, file.path).replaceAll("\\", "/"),
        language: file.language,
        ...comment,
      });
    }
  }
  return { findings, fileCount };
}

export function fixDirectory(root) {
  const removed = [];
  const changedFiles = [];
  for (const file of collectFiles(root)) {
    const source = readFileSync(file.path, "utf8");
    const { code, comments } = stripComments(source, file.language);
    if (!comments.length || code === source) continue;
    writeFileSync(file.path, code);
    changedFiles.push(file.path);
    for (const comment of comments) {
      removed.push({
        path: file.path,
        relativePath: relative(root, file.path).replaceAll("\\", "/"),
        ...comment,
      });
    }
  }
  return { removed, changedFiles };
}

function formatLocation(root, finding) {
  const relativePath =
    finding.relativePath ?? relative(root, finding.path).replaceAll("\\", "/");
  const preview = finding.text.split("\n")[0].trim();
  return `${relativePath}:${finding.line}:${finding.column}: ${finding.kind} comment: ${preview}`;
}

function parseArguments(argv) {
  let fix = false;
  let root = DEFAULT_ROOT;
  let json = false;
  for (let index = 0; index < argv.length; index++) {
    const argument = argv[index];
    if (argument === "--fix") fix = true;
    else if (argument === "--json") json = true;
    else if (argument === "--root") {
      const value = argv[++index];
      if (!value) throw new Error("--root requires a directory");
      root = resolve(value);
    } else if (argument === "--help" || argument === "-h") {
      return { help: true };
    } else {
      throw new Error(`Unknown argument: ${argument}`);
    }
  }
  return { fix, root, json };
}

function main() {
  const options = parseArguments(process.argv.slice(2));
  if (options.help) {
    console.log(
      "Usage: node scripts/no-comments.mjs [--fix] [--json] [--root <dir>]",
    );
    return 0;
  }
  if (options.fix) {
    const { removed, changedFiles } = fixDirectory(options.root);
    if (options.json) {
      console.log(JSON.stringify({ removed, changedFiles }, null, 2));
      return 0;
    }
    for (const finding of removed)
      console.log(formatLocation(options.root, finding));
    console.log(
      `Removed ${removed.length} comment(s) from ${changedFiles.length} file(s).`,
    );
    return 0;
  }
  const { findings, fileCount } = scanDirectory(options.root);
  if (options.json) {
    console.log(JSON.stringify({ findings, fileCount }, null, 2));
    return findings.length ? 1 : 0;
  }
  for (const finding of findings)
    console.log(formatLocation(options.root, finding));
  if (findings.length) {
    console.log(
      `Found ${findings.length} comment(s) in ${fileCount} scanned file(s). Run with --fix to remove them.`,
    );
    return 1;
  }
  console.log(`No comments found in ${fileCount} scanned file(s).`);
  return 0;
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  try {
    process.exitCode = main();
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 2;
  }
}
