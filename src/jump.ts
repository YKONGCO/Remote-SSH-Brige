import type { Server } from "./types";

export const MAX_JUMP_HOPS = 3;

export type PathProblem =
  "missing" | "cycle" | "disabled" | "untrusted" | "depth";

export interface PathCheck {
  /** Ordered path from the first hop to `target`, or null when invalid. */
  path: Server[] | null;
  problem: PathProblem | null;
  nodeId?: string;
}

/**
 * Resolve and validate a connection path from a snapshot of all servers.
 * Unlike a simple walk, a dangling `jump_server_id` is treated as an error
 * instead of silently truncating the path.
 */
export function checkJumpPath(servers: Server[], target: Server): PathCheck {
  const byId = new Map(servers.map((server) => [server.id, server]));
  const path: Server[] = [];
  const seen = new Set<string>();
  let current: Server | undefined = target;
  while (current) {
    if (seen.has(current.id)) {
      return { path: null, problem: "cycle", nodeId: current.id };
    }
    seen.add(current.id);
    path.push(current);
    if (!current.jump_server_id) break;
    const upstream: Server | undefined = byId.get(current.jump_server_id);
    if (!upstream) {
      return { path: null, problem: "missing", nodeId: current.jump_server_id };
    }
    current = upstream;
  }
  if (path.length > MAX_JUMP_HOPS + 1) {
    return { path: null, problem: "depth", nodeId: path[path.length - 1]?.id };
  }
  // `path` is still in target-first order. Every upstream node must be usable:
  // disabled or untrusted hops would fail at connect time even if the selected
  // jump itself looks fine.
  const resolved = path.slice().reverse();
  for (const node of resolved.slice(0, -1)) {
    if (!node.enabled) {
      return { path: null, problem: "disabled", nodeId: node.id };
    }
    if (!node.fingerprint) {
      return { path: null, problem: "untrusted", nodeId: node.id };
    }
  }
  return { path: resolved, problem: null };
}

/** Resolve a connection path from the first hop to the target server. */
export function resolveJumpPath(
  servers: Server[],
  target: Server,
): Server[] | null {
  return checkJumpPath(servers, target).path;
}

const problemText: Record<PathProblem, string> = {
  missing: "上游跳板机不存在",
  cycle: "会造成循环引用",
  disabled: "上游跳板机已禁用",
  untrusted: "上游跳板机主机指纹尚未验证",
  depth: "超过最大跳板层数",
};

/** Check whether a server can be selected as the upstream jump for `editingId`. */
export function canUseAsJump(
  servers: Server[],
  candidate: Server,
  editingId: string,
): { ok: boolean; reason?: string } {
  if (candidate.id === editingId) {
    return { ok: false, reason: "不能选择当前服务器" };
  }
  const edited = servers.find((s) => s.id === editingId) ?? {
    ...candidate,
    id: "__new__",
  };
  const snapshot = [...servers.filter((s) => s.id !== candidate.id), candidate];
  const check = checkJumpPath(snapshot, {
    ...edited,
    jump_server_id: candidate.id,
  });
  if (!check.path && check.problem) {
    return { ok: false, reason: problemText[check.problem] };
  }
  return { ok: true };
}

export function formatJumpPath(servers: Server[], target: Server): string {
  const check = checkJumpPath(servers, target);
  if (!check.path) {
    return `连接路径无效：${problemText[check.problem ?? "missing"]}`;
  }
  return ["本地设备", ...check.path.map((s) => s.name || s.host)].join(" → ");
}
