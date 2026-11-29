import { expect, test } from "vitest";
import { canUseAsJump, formatJumpPath, resolveJumpPath } from "../jump";
import { newServer } from "../types";
import type { Server } from "../types";

function server(id: string, jump: string | null = null): Server {
  return {
    ...newServer(),
    id,
    name: `server-${id}`,
    host: `${id}.internal`,
    fingerprint: "SHA256:trusted",
    jump_server_id: jump,
  };
}

test("new servers use a direct connection", () => {
  expect(newServer().jump_server_id).toBeNull();
});

test("resolves single and multi hop paths from local to target", () => {
  const servers = [server("a"), server("b", "a"), server("target", "b")];
  const path = resolveJumpPath(servers, server("target", "b"))!;
  expect(path.map((s) => s.id)).toEqual(["a", "b", "target"]);
  expect(formatJumpPath(servers, server("target", "b"))).toBe(
    "本地设备 → server-a → server-b → server-target",
  );
});

test("rejects cycles and paths deeper than three jumps", () => {
  expect(
    resolveJumpPath([server("a", "b"), server("b", "a")], server("a", "b")),
  ).toBeNull();
  const servers = [
    server("a"),
    server("b", "a"),
    server("c", "b"),
    server("d", "c"),
    server("e", "d"),
  ];
  expect(resolveJumpPath(servers, server("d", "c"))).not.toBeNull();
  expect(resolveJumpPath(servers, server("e", "d"))).toBeNull();
  expect(
    resolveJumpPath([server("target", "gone")], server("target", "gone")),
  ).toBeNull();
});

test("jump candidates are filtered by identity state and cycles", () => {
  const servers = [
    server("self"),
    server("disabled"),
    server("untrusted"),
    server("upstream", "self"),
  ];
  servers[1].enabled = false;
  servers[2].fingerprint = "";
  expect(canUseAsJump(servers, servers[0], "self").reason).toBe(
    "不能选择当前服务器",
  );
  expect(canUseAsJump(servers, servers[1], "self").reason).toBe(
    "上游跳板机已禁用",
  );
  expect(canUseAsJump(servers, servers[2], "self").reason).toBe(
    "上游跳板机主机指纹尚未验证",
  );
  expect(canUseAsJump(servers, servers[3], "self").reason).toBe(
    "会造成循环引用",
  );
  expect(canUseAsJump(servers, server("fresh"), "self").ok).toBe(true);
});
