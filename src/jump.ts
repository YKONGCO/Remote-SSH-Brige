import type { Server } from "./types";

export const MAX_JUMP_HOPS = 3;

/** Resolve a connection path from the first hop to the target server. */
export function resolveJumpPath(
  servers: Server[],
  target: Server,
): Server[] | null {
  const byId = new Map(servers.map((server) => [server.id, server]));
  const path: Server[] = [];
  const seen = new Set<string>();
  let current: Server | undefined = target;
  while (current) {
    if (seen.has(current.id)) return null;
    seen.add(current.id);
    path.push(current);
    if (!current.jump_server_id) break;
    current = byId.get(current.jump_server_id);
  }
  if (path.length > MAX_JUMP_HOPS + 1) return null;
  return path.reverse();
}

/** Check whether a server can be selected as the upstream jump for `editingId`. */
export function canUseAsJump(
  servers: Server[],
  candidate: Server,
  editingId: string,
): { ok: boolean; reason?: string } {
  if (candidate.id === editingId) {
    return { ok: false, reason: "不能选择当前服务器" };
  }
  if (!candidate.enabled) {
    return { ok: false, reason: "服务器已禁用" };
  }
  if (!candidate.fingerprint) {
    return { ok: false, reason: "主机指纹尚未验证" };
  }
  const path = resolveJumpPath(servers, candidate);
  if (!path) {
    return { ok: false, reason: "连接路径不合法" };
  }
  if (path.some((server) => server.id === editingId)) {
    return { ok: false, reason: "会造成循环引用" };
  }
  if (path.length >= MAX_JUMP_HOPS + 1) {
    return { ok: false, reason: "超过最大跳板层数" };
  }
  return { ok: true };
}

export function formatJumpPath(servers: Server[], target: Server): string {
  const path = resolveJumpPath(servers, target);
  if (!path) return "连接路径无效";
  return ["本地设备", ...path.map((server) => server.name || server.host)].join(
    " → ",
  );
}
