import { usePreferences } from "../preferences";
import { observeRefresh } from "../refresh";
import { CompactTime } from "./CompactTime";
import { ModalFrame, DialogTitle } from "./ModalFrame";
import { Input } from "./ui/input";
import { Button } from "./ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "./ui/dropdown-menu";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { FilePreview } from "./FilePreview";
import { useEffect, useState, useRef, type DragEvent } from "react";
import {
  Folder,
  FileText,
  ArrowUp,
  RefreshCw,
  Upload,
  FolderPlus,
  Plus,
  Download,
  Trash2,
  Pencil,
  ChevronRight,
  ChevronDown,
  Files as FilesIcon,
  Search,
  MoreHorizontal,
  Copy,
} from "lucide-react";
import { api, desktop, operate } from "../api";
import { listenForNativeDrops, nativeDragDropAvailable } from "../native-drop";
import { TransferPanel } from "./TransferPanel";
import { chooseBrowserSave } from "../save-file";
import type { FileTransfer } from "../transfers";
import { formatBytes } from "../transfers";
import type { RuntimeSettings } from "../runtime-settings";
import type {
  Server,
  FileEntry,
  FilePreview as Preview,
  Operation,
} from "../types";

type BatchResult = {
  tasks: unknown[];
  queued?: number;
  rejected?: number;
};

function batchSubmitted(batch: BatchResult, noun: string) {
  return `已提交 ${batch.queued ?? batch.tasks.length} 个${noun}任务${batch.rejected ? `，${batch.rejected} 项未能提交` : ""}`;
}

async function base64Content(file: File) {
  const bytes = new Uint8Array(await file.arrayBuffer());
  let binary = "";
  for (let i = 0; i < bytes.length; i += 8192)
    binary += String.fromCharCode(...bytes.subarray(i, i + 8192));
  return btoa(binary);
}

const filePathsKey = "remote-desk.files.paths.v1";

function savedFilePath(serverId: string) {
  try {
    const paths = JSON.parse(
      localStorage.getItem(filePathsKey) || "{}",
    ) as Record<string, unknown>;
    const path = paths[serverId];
    return typeof path === "string" && path.startsWith("/") ? path : "";
  } catch {
    return "";
  }
}

function rememberFilePath(serverId: string, path: string) {
  try {
    const paths = JSON.parse(
      localStorage.getItem(filePathsKey) || "{}",
    ) as Record<string, string>;
    paths[serverId] = path;
    localStorage.setItem(filePathsKey, JSON.stringify(paths));
  } catch {}
}

export function getAbsolutePath(entry: FileEntry): string {
  return entry.path;
}

export function getRelativePath(currentDir: string, entry: FileEntry): string {
  const base = currentDir === "/" ? "/" : currentDir.replace(/\/+$/, "") + "/";
  const relative = entry.path.startsWith(base)
    ? entry.path.slice(base.length)
    : entry.name;
  return "./" + (relative || entry.name);
}

export function Files({
  server,
  notify,
  refresh,
}: {
  server?: Server;
  notify: (s: string, error?: boolean) => void;
  refresh: () => void;
}) {
  const preferences = usePreferences();
  const [preview, setPreview] = useState<{
    entry: FileEntry;
    data?: Preview;
    loading: boolean;
    error: string;
  } | null>(null);
  const [security, setSecurity] = useState<RuntimeSettings>();
  const [path, setPath] = useState(() =>
      server ? savedFilePath(server.id) || server.root || "/" : "/",
    ),
    [input, setInput] = useState(path),
    [entries, setEntries] = useState<FileEntry[]>([]),
    [busy, setBusy] = useState(false),
    [error, setError] = useState(""),
    [filter, setFilter] = useState("");
  const [saving, setSaving] = useState(false);
  const [dragActive, setDragActive] = useState(false);
  const previewRequest = useRef(0);
  const serverRequest = useRef(0);
  const dropTarget = useRef({ serverId: "", path: "/", readOnly: false });
  const dragDepth = useRef(0);
  const dropping = useRef(false);
  const [dialog, setDialog] = useState<{
    kind: string;
    name: string;
    entry?: FileEntry;
  } | null>(null);
  const downloading = useRef(new Set<string>());
  const upload = useRef<HTMLInputElement>(null);
  const listingRequest = useRef(0);
  const pendingListing = useRef<Promise<{
    path: string;
    entries: FileEntry[];
  }> | null>(null);
  const load = async (p = path, quiet = false) => {
    if (!server) return;
    const request = ++listingRequest.current;
    if (!quiet) {
      setBusy(true);
      setError("");
    }
    if (pendingListing.current) await pendingListing.current.catch(() => {});
    if (request !== listingRequest.current) return;
    const listing = operate<{ path: string; entries: FileEntry[] }>({
      kind: "list_files",
      server_id: server.id,
      path: p,
    });
    pendingListing.current = listing;
    try {
      const r = await listing;
      if (request !== listingRequest.current) return;
      setEntries(r.entries);
      setError("");
      if (!quiet) {
        setPath(r.path);
        setInput(r.path);
        rememberFilePath(server.id, r.path);
        refresh();
      }
    } catch (e) {
      if (request === listingRequest.current) setError(String(e));
    } finally {
      if (pendingListing.current === listing) pendingListing.current = null;
      if (request === listingRequest.current) setBusy(false);
    }
  };
  useEffect(() => {
    ++listingRequest.current;
    setBusy(false);
    setEntries([]);
    ++previewRequest.current;
    const securityRequest = ++serverRequest.current;
    setPreview(null);
    setSecurity(undefined);
    if (!server) return;
    void api<RuntimeSettings>("runtime_settings")
      .then((settings) => {
        if (serverRequest.current === securityRequest) setSecurity(settings);
      })
      .catch(() => {});
    setPath(server ? savedFilePath(server.id) || server.root || "/" : "/");
    setInput(server ? savedFilePath(server.id) || server.root || "/" : "/");
    if (server) void load(savedFilePath(server.id) || server.root || "/");
  }, [server?.id]);
  useEffect(() => {
    if (!server?.enabled || busy || saving) return;
    return observeRefresh(() => {
      if (!pendingListing.current) void load(path, true);
    });
  }, [server?.id, server?.enabled, path, busy, saving]);
  useEffect(
    () => () => {
      ++listingRequest.current;
      ++previewRequest.current;
      ++serverRequest.current;
    },
    [],
  );
  const join = (name: string) => (path === "/" ? "" : path) + "/" + name;
  const act = async (
    kind: string,
    extra: Omit<Operation, "kind" | "server_id"> = {},
  ) => {
    if (!server) return;
    await operate({ kind, server_id: server.id, ...extra });
    refresh();
  };
  const uploadBrowserFiles = async (files: File[]) => {
    if (!files.length) return;
    setBusy(true);
    try {
      const limits = await api<RuntimeSettings>("runtime_settings");
      const limitMib = Math.min(limits.upload_limit_mib || 256, 256);
      const limit = limitMib * 1024 * 1024;
      const names = new Set(entries.map((entry) => entry.name));
      const skipped: string[] = [];
      const oversized: string[] = [];
      let uploaded = 0;
      for (const file of files) {
        if (file.size > limit) {
          oversized.push(file.name);
          continue;
        }
        if (names.has(file.name)) {
          skipped.push(file.name);
          continue;
        }
        await act("upload", {
          path: join(file.name),
          content: await base64Content(file),
        });
        names.add(file.name);
        uploaded += 1;
      }
      await load();
      const messages: string[] = [];
      if (uploaded) messages.push(`已上传 ${uploaded} 个文件`);
      if (skipped.length) messages.push(`已跳过 ${skipped.length} 个同名文件`);
      if (oversized.length)
        messages.push(
          `${oversized.length} 个文件超过 ${limitMib} MiB 上传限制`,
        );
      if (messages.length)
        notify(messages.join("；"), skipped.length + oversized.length > 0);
    } catch (e) {
      notify(String(e), true);
    } finally {
      setBusy(false);
    }
  };
  const uploadPaths = async (paths: string[]) => {
    if (dropping.current) return;
    const { serverId, path: target, readOnly } = dropTarget.current;
    if (readOnly) {
      notify("只读模式下不能上传文件", true);
      return;
    }
    if (!serverId || !paths.length) return;
    if (paths.length > 100) {
      notify("一次最多拖拽 100 个文件或文件夹", true);
      return;
    }
    dropping.current = true;
    setBusy(true);
    setDragActive(false);
    try {
      const batch = await api<BatchResult>("upload_paths", {
        serverId,
        remoteDir: target,
        paths,
      });
      notify(batchSubmitted(batch, "传输"), !!batch.rejected);
    } catch (e) {
      notify(String(e), true);
    } finally {
      dropping.current = false;
      setBusy(false);
    }
  };
  useEffect(() => {
    dropTarget.current = {
      serverId: server?.id ?? "",
      path,
      readOnly: security?.remote_read_only ?? false,
    };
  }, [server?.id, path, security?.remote_read_only]);
  useEffect(() => {
    if (!desktop || !nativeDragDropAvailable() || !server) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listenForNativeDrops({
      onEnter: (paths) => {
        if (paths.length && !dropTarget.current.readOnly) setDragActive(true);
      },
      onLeave: () => setDragActive(false),
      onDrop: (paths) => {
        setDragActive(false);
        if (paths.length) void uploadPaths(paths);
      },
    })
      .then((stop) => {
        if (disposed) stop();
        else unlisten = stop;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [server?.id]);
  const draggingFiles = (event: DragEvent<HTMLDivElement>) =>
    Array.from(event.dataTransfer.types).includes("Files");
  const dragEnter = (event: DragEvent<HTMLDivElement>) => {
    if (desktop || !draggingFiles(event)) return;
    event.preventDefault();
    dragDepth.current += 1;
    if (!security?.remote_read_only) setDragActive(true);
  };
  const dragOver = (event: DragEvent<HTMLDivElement>) => {
    if (desktop || !draggingFiles(event)) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = security?.remote_read_only
      ? "none"
      : "copy";
  };
  const dragLeave = () => {
    if (desktop) return;
    dragDepth.current = Math.max(0, dragDepth.current - 1);
    if (!dragDepth.current) setDragActive(false);
  };
  const dropFiles = (event: DragEvent<HTMLDivElement>) => {
    if (desktop || !draggingFiles(event)) return;
    event.preventDefault();
    dragDepth.current = 0;
    setDragActive(false);
    if (security?.remote_read_only) {
      notify("只读模式下不能上传文件", true);
      return;
    }
    void uploadBrowserFiles(Array.from(event.dataTransfer.files));
  };
  const open = async (entry: FileEntry) => {
    if (entry.is_dir) {
      void load(entry.path);
      return;
    }
    if (!server) return;
    const request = ++previewRequest.current;
    setPreview({ entry, loading: true, error: "" });
    try {
      const data = await operate<Preview>({
        kind: "read_file",
        server_id: server.id,
        path: entry.path,
        file_request: { type: "preview" },
      });
      if (request !== previewRequest.current) return;
      setPreview({ entry, data, loading: false, error: "" });
      refresh();
    } catch (e) {
      if (request === previewRequest.current)
        setPreview({ entry, loading: false, error: String(e) });
    }
  };
  const copyPath = async (value: string, message: string) => {
    try {
      if (desktop) {
        await writeText(value);
      } else if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(value);
      } else {
        throw new Error("当前环境不支持剪贴板");
      }
      notify(message);
    } catch (e) {
      notify(String(e), true);
    }
  };
  const download = async (entry: FileEntry) => {
    if (downloading.current.has(entry.path)) return;
    downloading.current.add(entry.path);
    try {
      if (!desktop) {
        const save = await chooseBrowserSave(entry.name);
        if (!save) return;
        const data = await operate<{ base64: string }>({
          kind: "download",
          server_id: server!.id,
          path: entry.path,
        });
        await save(
          new Blob([
            Uint8Array.from(atob(data.base64), (c) => c.charCodeAt(0)),
          ]),
        );
        notify("文件已保存");
        return;
      }
      const transfer = await api<FileTransfer | null>("download_file", {
        serverId: server!.id,
        path: entry.path,
        name: entry.name,
      });
      if (transfer) notify("下载任务已开始，进度见文件传输列表");
    } catch (e) {
      notify(String(e), true);
    } finally {
      downloading.current.delete(entry.path);
      refresh();
    }
  };
  const visibleEntries = entries.filter(
    (e) =>
      (preferences.showHidden || !e.name.startsWith(".")) &&
      e.name.toLowerCase().includes(filter.toLowerCase()),
  );
  const removingDirectory =
    dialog?.kind === "remove" &&
    !!dialog.entry?.is_dir &&
    !dialog.entry?.is_symlink;
  const confirmLabel = dialog?.kind === "remove" ? "删除" : "确认";
  if (!server)
    return (
      <div className="empty-panel">
        <Folder size={38} />
        <h3>选择一台服务器</h3>
        <p>请先在右上方选择服务器，再查看远程文件。</p>
      </div>
    );
  return (
    <div
      className="files-workspace"
      onDragEnter={dragEnter}
      onDragOver={dragOver}
      onDragLeave={dragLeave}
      onDrop={dropFiles}
    >
      <div className="toolbar file-toolbar">
        <div className="button-group">
          <Button
            variant="ghost"
            size="icon"
            className="icon-btn"
            title="上级目录"
            onClick={() =>
              void load(path.split("/").slice(0, -1).join("/") || "/")
            }
          >
            <ArrowUp size={17} />
          </Button>
          <Button
            variant="ghost"
            size="icon"
            className="icon-btn"
            title="刷新目录"
            onClick={() => void load()}
          >
            <RefreshCw size={16} className={busy ? "spinning" : ""} />
          </Button>
        </div>
        <form
          className="path-input"
          onSubmit={(e) => {
            e.preventDefault();
            void load(input);
          }}
        >
          <Folder size={16} />
          <Input
            aria-label="远程目录"
            value={input}
            onChange={(e) => setInput(e.target.value)}
          />
          <Button
            variant="ghost"
            size="icon"
            className="icon-btn"
            title="打开目录"
          >
            <ChevronRight size={16} />
          </Button>
        </form>
        <div className="inline-search file-filter">
          <Search size={14} />
          <Input
            aria-label="筛选文件"
            placeholder="筛选文件…"
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
          />
        </div>
        <TransferPanel
          serverId={server.id}
          onComplete={() => void load()}
          notify={notify}
        />
        <Button
          variant="outline"
          size="sm"
          className="btn"
          disabled={security?.remote_read_only}
          onClick={() => setDialog({ kind: "mkdir", name: "" })}
        >
          <FolderPlus size={15} />
          新建目录
        </Button>
        <Button
          variant="outline"
          size="sm"
          className="btn"
          disabled={security?.remote_read_only}
          onClick={() => setDialog({ kind: "write_file", name: "" })}
        >
          <Plus size={15} />
          新建文件
        </Button>
        {desktop ? (
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button
                variant="default"
                size="sm"
                className="btn primary"
                disabled={security?.remote_read_only}
              >
                <Upload size={15} />
                上传
                <ChevronDown size={13} />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="min-w-40">
              <DropdownMenuItem
                disabled={security?.remote_read_only}
                onSelect={() => {
                  void api<FileTransfer | null>("upload_file", {
                    serverId: server.id,
                    remoteDir: path,
                  })
                    .then((transfer) => {
                      if (transfer)
                        notify("上传任务已开始，进度见文件传输列表");
                    })
                    .catch((e) => notify(String(e), true));
                }}
              >
                <FileText size={15} />
                上传文件
              </DropdownMenuItem>
              {[false, true].map((directory) => (
                <DropdownMenuItem
                  key={String(directory)}
                  disabled={security?.remote_read_only}
                  onSelect={() =>
                    void api<BatchResult | null>("pick_transfer_batch", {
                      serverId: server.id,
                      remotePath: path,
                      direction: "upload",
                      directory,
                    })
                      .then((batch) => {
                        if (batch)
                          notify(
                            batchSubmitted(batch, "传输"),
                            !!batch.rejected,
                          );
                      })
                      .catch((e) => notify(String(e), true))
                  }
                >
                  {directory ? <Folder size={15} /> : <FilesIcon size={15} />}
                  {directory ? "上传文件夹" : "批量上传"}
                </DropdownMenuItem>
              ))}
            </DropdownMenuContent>
          </DropdownMenu>
        ) : (
          <Button
            variant="default"
            size="sm"
            className="btn primary"
            disabled={security?.remote_read_only}
            onClick={() => upload.current?.click()}
          >
            <Upload size={15} />
            上传
          </Button>
        )}
        {!desktop && (
          <input
            hidden
            type="file"
            ref={upload}
            onChange={async (e) => {
              const f = e.target.files?.[0];
              if (!f) return;
              try {
                const limits = await api<RuntimeSettings>("runtime_settings");
                const limitMib = Math.min(limits.upload_limit_mib || 256, 256);
                if (f.size > limitMib * 1024 * 1024) {
                  notify(`文件超过 ${limitMib} MiB 上传限制`, true);
                  return;
                }
                if (entries.some((x) => x.name === f.name)) {
                  setDialog({ kind: "upload-conflict", name: f.name });
                  return;
                }
                setBusy(true);
                await act("upload", {
                  path: join(f.name),
                  content: await base64Content(f),
                });
                notify("文件已上传");
                await load();
              } catch (e) {
                notify(String(e), true);
              } finally {
                setBusy(false);
                e.target.value = "";
              }
            }}
          />
        )}
      </div>
      {error && (
        <div className="error-inline">
          {error}
          <Button
            variant="outline"
            size="sm"
            className="text-btn"
            onClick={() => void load()}
          >
            重试
          </Button>
        </div>
      )}
      <div className={`file-surface${dragActive ? " is-drop-target" : ""}`}>
        <div className="file-list-scroll">
          <table className="data-table file-table">
            <colgroup>
              <col className="file-col-name" />
              <col className="file-col-size" />
              <col className="file-col-permission" />
              <col className="file-col-time" />
              <col className="file-col-actions" />
            </colgroup>
            <thead>
              <tr>
                <th>名称</th>
                <th className="file-col-size">文件大小</th>
                <th className="file-col-permission">权限</th>
                <th>修改时间</th>
                <th>操作</th>
              </tr>
            </thead>
            <tbody>
              {visibleEntries.map((e) => (
                <tr key={e.path}>
                  <td>
                    <button
                      className="file-name"
                      title={e.name}
                      aria-label={e.name}
                      onClick={() => void open(e)}
                    >
                      {e.is_dir ? (
                        <Folder size={19} className="folder-icon" />
                      ) : (
                        <FileText size={18} className="muted" />
                      )}
                      <span className="file-name-label">{e.name}</span>
                      {e.is_symlink && <span className="tag">链接</span>}
                    </button>
                  </td>
                  <td className="mono muted file-col-size">
                    {e.is_dir ? "—" : formatSize(e.size)}
                  </td>
                  <td className="mono muted file-col-permission">
                    {e.permissions}
                  </td>
                  <td className="muted">
                    <CompactTime value={e.modified * 1000} />
                  </td>
                  <td>
                    <div className="row-actions">
                      {!e.is_dir && (
                        <Button
                          variant="ghost"
                          size="icon"
                          className="icon-btn"
                          title="下载"
                          onClick={() => void download(e)}
                        >
                          <Download size={15} />
                        </Button>
                      )}
                      {desktop && e.is_dir && !e.is_symlink && (
                        <Button
                          variant="ghost"
                          size="icon"
                          className="icon-btn"
                          title="下载文件夹"
                          onClick={() =>
                            void api<BatchResult | null>(
                              "pick_transfer_batch",
                              {
                                serverId: server.id,
                                remotePath: e.path,
                                direction: "download",
                                directory: true,
                              },
                            )
                              .then((batch) => {
                                if (batch)
                                  notify(
                                    batchSubmitted(batch, "下载"),
                                    !!batch.rejected,
                                  );
                              })
                              .catch((err) => notify(String(err), true))
                          }
                        >
                          <Download size={15} />
                        </Button>
                      )}
                      <DropdownMenu>
                        <DropdownMenuTrigger asChild>
                          <Button
                            variant="ghost"
                            size="icon"
                            className="icon-btn"
                            title="更多操作"
                            aria-label={`更多操作 ${e.name}`}
                          >
                            <MoreHorizontal size={16} />
                          </Button>
                        </DropdownMenuTrigger>
                        <DropdownMenuContent
                          align="end"
                          className="min-w-40 text-left"
                        >
                          <DropdownMenuItem
                            className="justify-start"
                            onSelect={() =>
                              void copyPath(
                                getRelativePath(path, e),
                                "已复制相对路径",
                              )
                            }
                          >
                            <Copy size={14} />
                            复制相对路径
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            className="justify-start"
                            onSelect={() =>
                              void copyPath(
                                getAbsolutePath(e),
                                "已复制绝对路径",
                              )
                            }
                          >
                            <Copy size={14} />
                            复制绝对路径
                          </DropdownMenuItem>
                          <DropdownMenuSeparator />
                          <DropdownMenuItem
                            className="justify-start"
                            disabled={security?.remote_read_only}
                            title={
                              security?.remote_read_only
                                ? "只读保护已开启"
                                : "重命名"
                            }
                            onSelect={() =>
                              setDialog({
                                kind: "rename",
                                name: e.name,
                                entry: e,
                              })
                            }
                          >
                            <Pencil size={14} />
                            重命名
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            className="danger justify-start"
                            disabled={
                              security?.deletion_protection ||
                              security?.remote_read_only
                            }
                            title={
                              security?.deletion_protection
                                ? "删除保护已开启"
                                : security?.remote_read_only
                                  ? "只读保护已开启"
                                  : "删除"
                            }
                            onSelect={() =>
                              setDialog({
                                kind: "remove",
                                name: e.name,
                                entry: e,
                              })
                            }
                          >
                            <Trash2 size={15} />
                            删除
                          </DropdownMenuItem>
                        </DropdownMenuContent>
                      </DropdownMenu>
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          {!visibleEntries.length && !busy && !error && (
            <div className="empty-small">
              {security?.remote_read_only
                ? "这个目录还是空的"
                : "这个目录还是空的，可将文件拖拽到此处上传"}
            </div>
          )}
        </div>
        {dragActive && (
          <div className="file-drop-overlay" role="status" aria-live="polite">
            <Upload size={30} />
            <strong>松开鼠标上传</strong>
            <span>上传到 {path}</span>
          </div>
        )}
      </div>
      {preview && (
        <FilePreview
          key={server.id + ":" + preview.entry.path}
          entry={preview.entry}
          data={preview.data}
          loading={preview.loading}
          error={preview.error}
          readOnly={security?.remote_read_only ?? true}
          onClose={() => {
            ++previewRequest.current;
            setPreview(null);
          }}
          onRetry={() => void open(preview.entry)}
          onLoadFull={async () => {
            const request = previewRequest.current;
            const result = await operate<{ content: string }>({
              kind: "read_file",
              server_id: server.id,
              path: preview.entry.path,
            });
            if (request !== previewRequest.current)
              throw new Error("文件已关闭或服务器已切换");
            if (
              typeof result.content !== "string" ||
              result.content.includes("\0")
            )
              throw new Error("文件不是 UTF-8 文本，请下载后查看");
            const data: Preview = {
              kind: "text",
              content: result.content,
              bytes: new TextEncoder().encode(result.content).length,
              truncated: false,
            };
            setPreview({ ...preview, data });
            refresh();
            return data;
          }}
          onSave={async (content) => {
            const request = previewRequest.current;
            await operate({
              kind: "write_file",
              server_id: server.id,
              path: preview.entry.path,
              content,
            });
            if (request === previewRequest.current) {
              notify("文件已保存");
              refresh();
              void load(path, true);
            }
          }}
          onDownload={() => void download(preview.entry)}
        />
      )}
      {dialog && (
        <ModalFrame
          onClose={() => {
            if (!saving) setDialog(null);
          }}
          className="compact-modal"
        >
          <form
            className="modal-form"
            onSubmit={async (e) => {
              e.preventDefault();
              if (dialog.kind === "upload-conflict") {
                setDialog(null);
                return;
              }
              const name = dialog.name.trim();
              if (
                dialog.kind !== "remove" &&
                (!name || name === "." || name === ".." || /[\\/\0]/.test(name))
              ) {
                notify("请输入不含路径分隔符的名称", true);
                return;
              }
              setSaving(true);
              try {
                if (dialog.kind === "remove")
                  await act("remove_path", {
                    path: dialog.entry!.path,
                    file_request: {
                      type: "remove",
                      recursive: removingDirectory,
                      missing_ok: true,
                    },
                  });
                else if (dialog.kind === "rename")
                  await act("rename", {
                    path: dialog.entry!.path,
                    target: join(name),
                  });
                else await act(dialog.kind, { path: join(name), content: "" });
                setDialog(null);
                notify(dialog.kind === "remove" ? "已删除" : "操作完成");
                await load();
              } catch (e) {
                if (dialog.kind === "remove") await load(path, true);
                notify(String(e), true);
              } finally {
                setSaving(false);
              }
            }}
          >
            <div className="modal-head">
              <DialogTitle asChild>
                <h2>
                  {dialog.kind === "remove"
                    ? removingDirectory
                      ? "删除文件夹"
                      : "删除文件"
                    : (
                        {
                          rename: "重命名",
                          mkdir: "新建目录",
                          write_file: "新建文件",
                          "upload-conflict": "同名文件已存在",
                        } as Record<string, string>
                      )[dialog.kind]}
                </h2>
              </DialogTitle>
            </div>
            <div className="modal-body">
              {dialog.kind === "remove" ? (
                <>
                  <p>
                    <strong>{dialog.name}</strong>
                  </p>
                  <p>
                    确定永久删除此
                    {removingDirectory ? "文件夹及其全部内容" : "文件"}
                    ？此操作无法撤销。
                  </p>
                </>
              ) : dialog.kind === "upload-conflict" ? (
                <p>请先重命名或删除远程同名文件，再上传「{dialog.name}」。</p>
              ) : (
                <label>
                  名称
                  <Input
                    autoFocus
                    required
                    value={dialog.name}
                    onChange={(e) =>
                      setDialog({ ...dialog, name: e.target.value })
                    }
                  />
                </label>
              )}
            </div>
            <div className="modal-foot">
              <Button
                variant="outline"
                size="sm"
                type="button"
                className="btn"
                disabled={saving}
                onClick={() => setDialog(null)}
              >
                取消
              </Button>
              <Button
                variant={dialog.kind === "remove" ? "destructive" : "default"}
                size="sm"
                className={
                  "btn " +
                  (dialog.kind === "remove" ? "danger-fill" : "primary")
                }
                disabled={saving}
              >
                {saving ? "处理中…" : confirmLabel}
              </Button>
            </div>
          </form>
        </ModalFrame>
      )}
    </div>
  );
}
export const formatSize = formatBytes;
