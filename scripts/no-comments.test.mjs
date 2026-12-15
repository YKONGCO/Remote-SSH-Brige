import assert from "node:assert/strict";
import {
  mkdtempSync,
  mkdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  findComments,
  fixDirectory,
  scanDirectory,
  stripComments,
} from "./no-comments.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

test("rust scanner ignores strings, raw strings, char literals and lifetimes", () => {
  const source = [
    'let url = "https://example.com/*not*/";',
    'let raw = r#"// raw"#;',
    'let bytes = br##"/* bytes */"##;',
    "let quote = '\"';",
    "let escaped = '\\'';",
    "let unicode = '\\u{1F600}';",
    'let lifetime: &\'static str = "x";',
    "/* outer /* inner */ end */",
    "let tail = 1; // tail",
  ].join("\n");
  const comments = findComments(source, "rust");
  assert.deepEqual(
    comments.map((comment) => [comment.kind, comment.line]),
    [
      ["block", 8],
      ["line", 9],
    ],
  );
  assert.equal(comments[1].text, "// tail");
});

test("javascript scanner ignores strings, templates and quoted slashes", () => {
  const source = [
    'const url = "https://example.com/a//b";',
    "const tpl = `/* not */ // not`;",
    "const single = '/not-a-comment';",
    "const block = 1 /* inline */ + 2;",
    "/**",
    " * doc",
    " */",
    "function f() {}",
    "const trailing = 1; // tail",
  ].join("\n");
  const comments = findComments(source, "js");
  assert.deepEqual(
    comments.map((comment) => [comment.kind, comment.line]),
    [
      ["block", 4],
      ["block", 5],
      ["line", 9],
    ],
  );
});

test("css and html scanners only match their own comment syntax", () => {
  const css = 'a { content: "//"; color: red; /* note */ }';
  assert.deepEqual(
    findComments(css, "css").map((comment) => comment.kind),
    ["block"],
  );
  const html = "<p>text</p><!-- note --><script>const x = 1;</script>";
  const htmlComments = findComments(html, "html");
  assert.equal(htmlComments.length, 1);
  assert.equal(htmlComments[0].kind, "html");
  assert.equal(htmlComments[0].text, "<!-- note -->");
});

test("stripComments removes comments while preserving code and literals", () => {
  const source = [
    'const value = "http://a";',
    "const total = 1; // keep code",
    "/* block",
    "comment */",
    "const x = 2;",
  ].join("\n");
  const { code, comments } = stripComments(source, "js");
  assert.equal(comments.length, 2);
  assert.equal(
    code,
    'const value = "http://a";\nconst total = 1;\nconst x = 2;',
  );

  const rust = 'fn main() {\n    let url = "//kept"; // gone\n}\n';
  assert.equal(
    stripComments(rust, "rust").code,
    'fn main() {\n    let url = "//kept";\n}\n',
  );
});

test("fixDirectory cleans a temporary tree and reports every finding", () => {
  const directory = mkdtempSync(join(tmpdir(), "no-comments-"));
  try {
    mkdirSync(join(directory, "nested"));
    writeFileSync(
      join(directory, "main.rs"),
      '// header\nfn main() {\n    let text = "// kept";\n}\n',
    );
    writeFileSync(
      join(directory, "nested/app.ts"),
      'const a = 1; /* inline */\nconst b = "https://kept";\n',
    );
    writeFileSync(
      join(directory, "style.css"),
      "/* theme */\nbody { color: red; }\n",
    );
    writeFileSync(
      join(directory, "index.html"),
      "<!-- shell -->\n<div>ok</div>\n",
    );

    const report = fixDirectory(directory);
    assert.equal(report.removed.length, 4);
    assert.equal(report.changedFiles.length, 4);
    assert.equal(scanDirectory(directory).findings.length, 0);
    assert.match(
      readFileSync(join(directory, "main.rs"), "utf8"),
      /let text = "\/\/ kept";/,
    );
    assert.match(
      readFileSync(join(directory, "nested/app.ts"), "utf8"),
      /https:\/\/kept/,
    );
    assert.equal(
      readFileSync(join(directory, "style.css"), "utf8"),
      "body { color: red; }\n",
    );
    assert.equal(
      readFileSync(join(directory, "index.html"), "utf8"),
      "<div>ok</div>\n",
    );
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test("repository sources are comment free", () => {
  const { findings, fileCount } = scanDirectory(ROOT);
  assert.ok(
    fileCount > 50,
    `expected to scan the project, scanned ${fileCount}`,
  );
  assert.deepEqual(
    findings.map(
      (finding) => `${finding.relativePath}:${finding.line}:${finding.column}`,
    ),
    [],
  );
});
