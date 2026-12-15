import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { createHash } from "node:crypto";
import {
  mkdir,
  readFile,
  writeFile,
  open,
  readdir,
  symlink,
} from "node:fs/promises";
import { resolve } from "node:path";
import { spawn } from "node:child_process";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import { runRecoveryChecks } from "./transfer-recovery-checks.mjs";
import { createTransferReadGate } from "./transfer-read-gate.mjs";

const mcpEnv = {
  ...process.env,
  REMOTE_SSH_BRIGE_MCP_TOKEN: "remote-ssh-brige-e2e-token",
};

export async function runTransferChecks({
  binary,
  work,
  server,
  entries,
  fixture,
  check,
}) {
  const dir = resolve(work, "file-transfers"),
    uploads = resolve(dir, "sources"),
    downloads = resolve(dir, "downloads");
  await mkdir(uploads, { recursive: true });
  await mkdir(downloads, { recursive: true });
  const databasePath = resolve(dir, "remote-desk.sqlite3");
  const db = new DatabaseSync(databasePath);
  db.exec(
    await readFile(
      new URL("../src-tauri/src/schema.sql", import.meta.url),
      "utf8",
    ),
  );
  db.exec("PRAGMA user_version=8");
  const insert = db.prepare(
    "INSERT INTO servers (id,name,host,port,username,auth,key_path,fingerprint,group_name,color,enabled,allow_exec,allow_write,allow_terminal,root,mcp_enabled,mcp_permissions_json) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
  );
  for (const [id, grants] of [
    ["test-host", ["upload_file", "download_file", "transfer"]],
    ["other-host", ["upload_file", "download_file", "transfer"]],
    ["no-manager", ["upload_file"]],
    ["no-roots", ["upload_file", "download_file", "transfer"]],
    ["delete-protected", ["remove_path"]],
  ]) {
    insert.run(
      id,
      server.name,
      server.host,
      server.port,
      server.username,
      server.auth,
      server.key_path,
      server.fingerprint,
      server.group,
      server.color,
      1,
      0,
      0,
      0,
      server.root,
      1,
      JSON.stringify(grants),
    );
  }
  db.prepare(
    "INSERT INTO metadata(key,value) VALUES('runtime_settings',?)",
  ).run(
    JSON.stringify({
      upload_limit_mib: 0,
      download_limit_mib: 0,
      local_upload_roots: [uploads],
      local_download_roots: [downloads],
      io_timeout_secs: 5,
    }),
  );
  db.close();
  let proc = spawn(binary, [dir, "18930"], {
    windowsHide: true,
    stdio: ["ignore", "pipe", "pipe"],
    env: mcpEnv,
  });
  let stderr = "";
  proc.stderr.on("data", (b) => (stderr += b));
  proc.on("error", (e) => (stderr += e.message));
  const started = Date.now();
  while (!stderr.includes('"token"')) {
    if (proc.exitCode !== null || Date.now() - started > 15000)
      throw Error("Transfer service failed: " + stderr);
    await new Promise((r) => setTimeout(r, 25));
  }
  const status = JSON.parse(
    stderr.split("\n").find((l) => l.includes('"token"')),
  );
  let client = new Client({ name: "streamed-file-tests", version: "1" });
  const url = new URL(`http://127.0.0.1:${status.port}/mcp`);
  let transport = new StreamableHTTPClientTransport(url, {
    requestInit: { headers: { Authorization: "Bearer " + status.token } },
  });
  const call = async (name, args) =>
    client.callTool({ name, arguments: { server_id: "test-host", ...args } });
  const value = async (name, args) => {
    const r = await call(name, args);
    assert.ok(!r.isError, r.content[0].text);
    const text = r.content[0].text;
    if (name === "upload_file" || name === "download_file") {
      const parsed = JSON.parse(text);
      assert.ok(
        Object.hasOwn(parsed, "transfer_id") ||
          Object.hasOwn(parsed, "group_id"),
        text,
      );
      return parsed;
    }
    return text.startsWith("{") ? JSON.parse(text) : text;
  };
  const readTask = (id) => {
    const db = new DatabaseSync(databasePath, { readOnly: true });
    try {
      db.exec("PRAGMA busy_timeout=5000");
      const row = db
        .prepare("SELECT record_json FROM transfer_tasks WHERE id=?")
        .get(id);
      return row ? JSON.parse(row.record_json) : undefined;
    } finally {
      db.close();
    }
  };
  const readSavedSnapshot = async (id, status) => {
    const deadline = Date.now() + 5000;
    for (;;) {
      const snapshot = readTask(id)?.snapshot;
      if (snapshot?.status === status) return snapshot;
      assert.ok(
        Date.now() < deadline,
        `Task ${id} did not persist status ${status}`,
      );
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
  };
  const wait = async (
    id,
    predicate = (s) => ["completed", "failed", "cancelled"].includes(s.status),
  ) => {
    const deadline = Date.now() + 180000;
    let current = await value("transfer", { action: "read", transfer_id: id });
    let lastPrinted = Date.now();
    while (!predicate(current)) {
      assert.ok(
        Date.now() < deadline,
        "Transfer did not reach expected state: " + JSON.stringify(current),
      );
      current = await value("transfer", {
        action: "read",
        transfer_id: id,
        version: current.version,
        wait_secs: 10,
      });
      if (
        process.env.REMOTE_SSH_TEST_LARGE_FILES === "1" &&
        Date.now() - lastPrinted > 10000
      ) {
        console.log(
          `TRANSFER ${id}: ${current.transferred_bytes}/${current.total_bytes} bytes (${current.status})`,
        );
        lastPrinted = Date.now();
      }
    }
    return current;
  };
  let rssTimer,
    peakRss = 0,
    baselineRss = 0;
  const readRss = async () => {
    if (process.platform !== "linux") return 0;
    const text = await readFile(`/proc/${proc.pid}/status`, "utf8");
    return Number(text.match(/^VmRSS:\s+(\d+)/m)?.[1] || 0) * 1024;
  };
  try {
    await client.connect(transport);
    const discovered = await client.callTool({
      name: "list_servers",
      arguments: {},
    });
    const protectedServer = JSON.parse(
      (
        await client.callTool({
          name: "server_info",
          arguments: { server_id: "delete-protected", topic: "permissions" },
        })
      ).content[0].text,
    );
    check(
      "Deletion protection hides effective MCP deletion permission",
      protectedServer.deletion_protected &&
        !protectedServer.permissions.includes("delete") &&
        !Object.hasOwn(protectedServer, "partial_permissions"),
    );
    const tools = await client.listTools();
    check(
      "Protected deletion tool stays registered for stable client discovery",
      tools.tools.some((tool) => tool.name === "remove_path"),
    );
    entries.set("/workspace/protected-delete.txt", Buffer.from("keep"));
    const deleteCalls = fixture.deleteCalls;
    const protectedResult = await call("remove_path", {
      server_id: "delete-protected",
      path: "/workspace/protected-delete.txt",
    });
    check(
      "Deletion protection rejects previously authorized MCP deletion before SFTP",
      protectedResult.isError &&
        entries.has("/workspace/protected-delete.txt") &&
        fixture.deleteCalls === deleteCalls,
    );
    const tinySource = resolve(uploads, "tiny.bin");
    await writeFile(tinySource, Buffer.alloc(28, 65));
    const tiny = await value("upload_file", {
      items: [
        { local_path: tinySource, remote_path: "/workspace/tiny-upload.bin" },
      ],
    });
    const tinyCompleted = await value("transfer", {
      action: "read",
      transfer_id: tiny.transfer_id,
      wait_secs: 10,
    });
    check(
      "Unversioned transfer.read waits for tiny upload completion",
      tinyCompleted.status === "completed" &&
        tinyCompleted.transferred_bytes === 28 &&
        (await readSavedSnapshot(tiny.transfer_id, "completed"))
          .bytes_per_second > 0,
    );
    const relativeSource = resolve(uploads, "relative.bin");
    await writeFile(relativeSource, Buffer.from("relative transfer"));
    const relativeUpload = await value("upload_file", {
      items: [
        {
          local_path: relativeSource,
          remote_path: "relative-dir/upload.bin",
        },
      ],
      recursive: true,
    });
    const relativeUploaded = await wait(relativeUpload.transfer_id);
    const relativeUploadTask = readTask(relativeUpload.transfer_id);
    check(
      "Relative upload resolves against the server root and persists the absolute path",
      relativeUploaded.status === "completed" &&
        entries.get("/workspace/relative-dir/upload.bin")?.toString() ===
          "relative transfer" &&
        relativeUploadTask?.snapshot?.remote_path ===
          "/workspace/relative-dir/upload.bin" &&
        relativeUploadTask?.operation?.transfer_request?.remote_path ===
          "/workspace/relative-dir/upload.bin",
    );
    const relativeDestination = resolve(downloads, "relative-download.bin");
    const relativeDownload = await value("download_file", {
      items: [
        {
          remote_path: "relative-dir/upload.bin",
          local_path: relativeDestination,
        },
      ],
    });
    const relativeDownloaded = await wait(relativeDownload.transfer_id);
    const relativeDownloadTask = readTask(relativeDownload.transfer_id);
    check(
      "Relative download resolves against the server root",
      relativeDownloaded.status === "completed" &&
        relativeDownloadTask?.snapshot?.remote_path ===
          "/workspace/relative-dir/upload.bin" &&
        (await readFile(relativeDestination, "utf8")) === "relative transfer",
    );
    const source = resolve(uploads, "source.bin"),
      destination = resolve(downloads, "saved.bin");
    const size =
      process.env.REMOTE_SSH_TEST_LARGE_FILES === "1"
        ? 272 * 1024 * 1024
        : 512 * 1024;
    const fd = await open(source, "w");
    await fd.truncate(size);
    const marker = Buffer.from("FILE_CONTENT_MUST_NOT_ENTER_AUDIT");
    await fd.write(marker, 0, marker.length, 0);
    await fd.close();
    baselineRss = await readRss();
    peakRss = baselineRss;
    if (process.platform === "linux")
      rssTimer = setInterval(
        () =>
          void readRss()
            .then((r) => (peakRss = Math.max(peakRss, r)))
            .catch(() => {}),
        100,
      );
    const upload = await value("upload_file", {
      items: [
        { local_path: source, remote_path: "/workspace/stream-upload.bin" },
      ],
    });
    check(
      "MCP upload starts with metadata only",
      Boolean(upload.transfer_id) &&
        !Object.hasOwn(upload, "content") &&
        !Object.hasOwn(upload, "base64"),
    );
    const uploaded = await wait(upload.transfer_id);
    check(
      "Streamed upload commits the complete file",
      uploaded.status === "completed" &&
        uploaded.transferred_bytes === size &&
        entries.get("/workspace/stream-upload.bin").length === size,
    );
    const expectedHash = createHash("sha256")
      .update(entries.get("/workspace/stream-upload.bin"))
      .digest("hex");
    const download = await value("download_file", {
      items: [
        {
          remote_path: "/workspace/stream-upload.bin",
          local_path: destination,
        },
      ],
    });
    const downloaded = await wait(download.transfer_id);
    const read = await open(destination, "r");
    const hash = createHash("sha256");
    for await (const chunk of read.createReadStream()) hash.update(chunk);
    await read.close();
    check(
      "Download streams to the requested disk location with matching content",
      downloaded.status === "completed" &&
        downloaded.transferred_bytes === size &&
        hash.digest("hex") === expectedHash,
    );
    if (size > 256 * 1024 * 1024)
      check(
        "Real files over 256 MiB transfer with bounded Rust memory",
        process.platform !== "linux" ||
          peakRss - baselineRss < 64 * 1024 * 1024,
      );
    check(
      "Transfer listing contains final metadata",
      (await value("transfer", { action: "list" })).transfers.some(
        (t) =>
          t.transfer_id === download.transfer_id && t.status === "completed",
      ),
    );
    check(
      "SFTP sessions are reused across consecutive transfers",
      (await readSavedSnapshot(upload.transfer_id, "completed"))
        .session_reuse_count > 0 ||
        (await readSavedSnapshot(download.transfer_id, "completed"))
          .session_reuse_count > 0,
    );
    check(
      "Existing local destination is refused by default",
      (
        await call("download_file", {
          items: [
            {
              remote_path: "/workspace/stream-upload.bin",
              local_path: destination,
            },
          ],
        })
      ).isError,
    );
    const noOverwrite = await value("upload_file", {
      items: [
        { local_path: source, remote_path: "/workspace/stream-upload.bin" },
      ],
    });
    check(
      "Existing remote destination is refused by default",
      (await wait(noOverwrite.transfer_id)).status === "failed",
    );
    const small = resolve(uploads, "small.txt");
    await writeFile(small, "replacement");
    const replace = await value("upload_file", {
      items: [
        { local_path: small, remote_path: "/workspace/stream-upload.bin" },
      ],
      overwrite: true,
    });
    check(
      "Explicit remote overwrite commits atomically",
      (await wait(replace.transfer_id)).status === "completed" &&
        entries.get("/workspace/stream-upload.bin").toString() ===
          "replacement",
    );
    const saveAgain = await value("download_file", {
      items: [
        {
          local_path: destination,
          remote_path: "/workspace/stream-upload.bin",
        },
      ],
      overwrite: true,
    });
    check(
      "Explicit local overwrite commits atomically",
      (await wait(saveAgain.transfer_id)).status === "completed" &&
        (await readFile(destination, "utf8")) === "replacement",
    );
    check(
      "Upload cannot read outside local upload roots",
      (
        await call("upload_file", {
          items: [
            {
              local_path: server.key_path,
              remote_path: "/workspace/denied.bin",
            },
          ],
        })
      ).isError,
    );
    check(
      "Download cannot write outside local download roots",
      (
        await call("download_file", {
          items: [
            {
              local_path: resolve(dir, "denied.bin"),
              remote_path: "/workspace/stream-upload.bin",
            },
          ],
        })
      ).isError,
    );
    check(
      "Transfer start requires direction and management grants",
      (
        await call("upload_file", {
          server_id: "no-manager",
          items: [{ local_path: small, remote_path: "/workspace/denied.bin" }],
        })
      ).isError,
    );
    check(
      "Transfer IDs are scoped to their server",
      (
        await call("transfer", {
          server_id: "other-host",
          action: "read",
          transfer_id: upload.transfer_id,
        })
      ).isError,
    );
    check(
      "Future transfer versions are rejected",
      (
        await call("transfer", {
          action: "read",
          transfer_id: upload.transfer_id,
          version: uploaded.version + 100,
        })
      ).isError,
    );
    for (const [name, args] of [
      [
        "upload_file",
        {
          items: [{ local_path: small, remote_path: "/workspace/bad" }],
          content: "forbidden",
        },
      ],
      [
        "download_file",
        {
          items: [{ local_path: destination, remote_path: "/workspace/bad" }],
          base64: "forbidden",
        },
      ],
      ["transfer", { action: "status", transfer_id: upload.transfer_id }],
      [
        "transfer",
        { action: "read", transfer_id: upload.transfer_id, wait_secs: 31 },
      ],
      [
        "transfer",
        { action: "cancel", transfer_id: upload.transfer_id, version: 1 },
      ],
    ]) {
      check(
        "Transfer schemas reject unrelated or invalid fields: " +
          name +
          " " +
          JSON.stringify(args),
        (await call(name, args)).isError,
      );
    }
    check(
      "Transfer rejects overwrite together with skip_existing",
      (
        await call("upload_file", {
          items: [{ local_path: small, remote_path: "/workspace/both.bin" }],
          overwrite: true,
          skip_existing: true,
        })
      ).isError,
    );
    if (process.platform !== "win32") {
      const escaped = resolve(uploads, "escaped");
      await symlink(server.key_path, escaped);
      check(
        "Local upload symlink escape is rejected",
        (
          await call("upload_file", {
            items: [
              { local_path: escaped, remote_path: "/workspace/denied.bin" },
            ],
          })
        ).isError,
      );
      const escapedDownload = resolve(downloads, "escaped");
      await symlink(small, escapedDownload);
      check(
        "Local download symlink is never overwritten",
        (
          await call("download_file", {
            items: [
              {
                local_path: escapedDownload,
                remote_path: "/workspace/stream-upload.bin",
              },
            ],
            overwrite: true,
          })
        ).isError,
      );
    }
    entries.set(
      "/workspace/stream-slow.bin",
      Buffer.alloc(2 * 1024 * 1024, 0x5a),
    );
    const cancelGate = createTransferReadGate(
      "/workspace/stream-slow.bin",
      1024 * 1024,
    );
    fixture.transferReadGate = cancelGate;
    const cancelled = await value("download_file", {
      items: [
        { local_path: destination, remote_path: "/workspace/stream-slow.bin" },
      ],
      overwrite: true,
    });
    const running = await wait(
      cancelled.transfer_id,
      (s) => s.transferred_bytes > 0 || s.status === "failed",
    );
    check(
      "Waiting read returns a new version and streamed byte counts",
      running.status === "running" &&
        running.version > 0 &&
        running.transferred_bytes > 0,
    );
    await cancelGate.waitUntilBlocked();
    check(
      "Cancel acknowledges the request",
      (await value("transfer", {
        action: "cancel",
        transfer_id: cancelled.transfer_id,
      })) === "Cancellation requested",
    );
    fixture.transferReadGate = null;
    cancelGate.release();
    check(
      "Cancelled download preserves the original local destination",
      (await wait(cancelled.transfer_id)).status === "cancelled" &&
        (await readFile(destination, "utf8")) === "replacement",
    );
    check(
      "Failed and cancelled downloads clean up local temporary files",
      (await readdir(downloads)).every((name) => !name.startsWith(".tmp")),
    );
    fixture.transferReadDelay = 0;
    fixture.dropTransferRead = true;
    const disconnected = await value("download_file", {
      items: [
        { local_path: destination, remote_path: "/workspace/stream-slow.bin" },
      ],
      overwrite: true,
    });
    check(
      "Disconnect retries and commits the complete local file",
      (await wait(disconnected.transfer_id)).status === "completed" &&
        (await readFile(destination)).equals(
          entries.get("/workspace/stream-slow.bin"),
        ),
    );
    fixture.rejectCommit = true;
    await writeFile(small, "THIS_REPLACEMENT_MUST_NOT_BE_COMMITTED");
    const failedUpload = await value("upload_file", {
      items: [
        { local_path: small, remote_path: "/workspace/stream-upload.bin" },
      ],
      overwrite: true,
    });
    check(
      "Rejected remote commit preserves the destination",
      (await wait(failedUpload.transfer_id)).status === "failed" &&
        entries.get("/workspace/stream-upload.bin").toString() ===
          "replacement",
    );
    fixture.rejectCommit = false;
    const failedTempFileId =
      readTask(failedUpload.transfer_id)?.checkpoint?.temp_file_id;
    check(
      "Failed upload retains only its task-owned temporary file for retry",
      [...entries.keys()]
        .filter((k) => k.startsWith("/workspace/.remote-ssh-brige-"))
        .every((k) => k.includes(failedTempFileId)),
    );
    await runRecoveryChecks({
      value,
      wait,
      entries,
      fixture,
      uploads,
      downloads,
      check,
      readTask,
      readSavedSnapshot,
      restart: async () => {
        await client.close();
        const exited = new Promise((r) => proc.once("exit", r));
        proc.kill();
        await exited;
        let log = "";
        proc = spawn(binary, [dir, "18930"], {
          windowsHide: true,
          stdio: ["ignore", "pipe", "pipe"],
          env: mcpEnv,
        });
        proc.stderr.on("data", (b) => (log += b));
        proc.on("error", (e) => (log += e.message));
        const until = Date.now() + 15000;
        while (!log.includes('"token"')) {
          assert.ok(
            proc.exitCode === null && Date.now() < until,
            "Restart failed: " + log,
          );
          await new Promise((r) => setTimeout(r, 25));
        }
        const restarted = JSON.parse(
          log.split("\n").find((l) => l.includes('"token"')),
        );
        client = new Client({ name: "restarted-transfer-tests", version: "1" });
        transport = new StreamableHTTPClientTransport(url, {
          requestInit: {
            headers: { Authorization: "Bearer " + restarted.token },
          },
        });
        await client.connect(transport);
      },
    });
    await new Promise((r) => setTimeout(r, 100));
    const audit = new DatabaseSync(databasePath, { readOnly: true });
    const logs = audit
      .prepare("SELECT response_json FROM audit_entries")
      .all()
      .map((row) => JSON.parse(row.response_json).data);
    audit.close();
    check(
      "Database stores transfer parameters and final results",
      logs.some(
        (l) =>
          l.transfer_id === download.transfer_id &&
          l.status === "completed" &&
          l.transferred_bytes === size &&
          l.local_path === destination,
      ),
    );
    check(
      "Database never stores file content, Base64 or chunks",
      !JSON.stringify(logs).includes("FILE_CONTENT_MUST_NOT_ENTER_AUDIT") &&
        logs.every(
          (l) =>
            !["base64", "content", "chunks"].some((k) => Object.hasOwn(l, k)),
        ),
    );
  } finally {
    clearInterval(rssTimer);
    fixture.transferReadDelay = 0;
    fixture.transferWriteDelay = 0;
    fixture.dropTransferRead = false;
    fixture.transferReadGate?.release();
    fixture.transferReadGate = null;
    fixture.rejectCommit = false;
    await client.close().catch(() => {});
    proc.kill();
  }
}
