import { afterEach, expect, test, vi } from "vitest";
import { act, cleanup, render } from "@testing-library/react";
import * as remoteApi from "../api";
import { GPU_REFRESH_INTERVAL_MS, useGpuMonitor } from "../gpu";
import type { GpuStatus, Server } from "../types";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function server(id: string, enabled = true): Server {
  return {
    id,
    name: id,
    host: "127.0.0.1",
    port: 22,
    username: "root",
    auth: "key",
    key_path: "",
    fingerprint: "",
    group: "",
    color: "",
    enabled,
    allow_exec: true,
    allow_write: false,
    allow_terminal: false,
    root: "/workspace",
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function ok(id: string, used = 1024): GpuStatus {
  return {
    server_id: id,
    status: "ok",
    gpus: [
      {
        index: 0,
        name: "NVIDIA L20",
        memory_total_mib: 46068,
        memory_used_mib: used,
        utilization_percent: 12,
        temperature_c: 45,
      },
    ],
    updated_at: "2026-12-01T00:00:00Z",
  };
}

let monitor: ReturnType<typeof useGpuMonitor>;

function Harness({
  active,
  servers,
}: {
  active: boolean;
  servers: Server[];
}) {
  monitor = useGpuMonitor(active, servers);
  return null;
}

async function flush() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

test("caps concurrent queries at two and merges duplicate refreshes", async () => {
  vi.useFakeTimers();
  const pending = new Map<string, ReturnType<typeof deferred<GpuStatus>>>();
  const calls: string[] = [];
  vi.spyOn(remoteApi, "api").mockImplementation((command, args) => {
    expect(command).toBe("gpu_status");
    const id = String((args as { id: string }).id);
    calls.push(id);
    const request = deferred<GpuStatus>();
    pending.set(id, request);
    return request.promise as never;
  });
  const servers = [server("s1"), server("s2"), server("s3")];
  render(<Harness active={true} servers={servers} />);
  await flush();
  expect(calls).toEqual(["s1", "s2"]);
  act(() => {
    monitor.refresh("s1");
    monitor.refresh("s2");
  });
  await flush();
  expect(calls).toEqual(["s1", "s2"]);
  await act(async () => {
    pending.get("s1")!.resolve(ok("s1"));
    await Promise.resolve();
  });
  await flush();
  expect(calls).toEqual(["s1", "s2", "s3"]);
  await act(async () => {
    pending.get("s2")!.resolve(ok("s2"));
    pending.get("s3")!.resolve(ok("s3"));
    await Promise.resolve();
  });
  await flush();
  expect(monitor.statuses.s1?.gpus[0]?.memory_used_mib).toBe(1024);
  expect(monitor.statuses.s3?.stale).toBe(false);
});

test("refreshes every minute only while active and stops for unsupported hosts", async () => {
  vi.useFakeTimers();
  const queries = new Map<string, number>();
  vi.spyOn(remoteApi, "api").mockImplementation(async (command, args) => {
    const id = String((args as { id: string }).id);
    queries.set(id, (queries.get(id) ?? 0) + 1);
    if (id === "s2") {
      return {
        server_id: id,
        status: "unsupported",
        gpus: [],
        updated_at: "2026-12-01T00:00:00Z",
      } satisfies GpuStatus;
    }
    return ok(id);
  });
  const { rerender } = render(
    <Harness active={true} servers={[server("s1"), server("s2")]} />,
  );
  await flush();
  expect(queries.get("s1")).toBe(1);
  expect(queries.get("s2")).toBe(1);
  expect(monitor.statuses.s2?.unsupported).toBe(true);
  await act(async () => {
    await vi.advanceTimersByTimeAsync(GPU_REFRESH_INTERVAL_MS);
  });
  expect(queries.get("s1")).toBe(2);
  expect(queries.get("s2")).toBe(1);
  act(() => {
    monitor.refresh("s2");
  });
  await flush();
  expect(queries.get("s2")).toBe(2);
  rerender(<Harness active={false} servers={[server("s1"), server("s2")]} />);
  await act(async () => {
    await vi.advanceTimersByTimeAsync(GPU_REFRESH_INTERVAL_MS * 3);
  });
  expect(queries.get("s1")).toBe(2);
});

test("keeps the previous data marked stale when a refresh fails", async () => {
  vi.useFakeTimers();
  let fail = false;
  vi.spyOn(remoteApi, "api").mockImplementation(async (command, args) => {
    const id = String((args as { id: string }).id);
    if (fail) throw new Error("connection lost");
    return ok(id, 4096);
  });
  render(<Harness active={true} servers={[server("s1")]} />);
  await flush();
  expect(monitor.statuses.s1?.gpus[0]?.memory_used_mib).toBe(4096);
  fail = true;
  await act(async () => {
    monitor.refresh("s1");
  });
  await flush();
  expect(monitor.statuses.s1?.stale).toBe(true);
  expect(monitor.statuses.s1?.gpus[0]?.memory_used_mib).toBe(4096);
  expect(monitor.statuses.s1?.error).toContain("connection lost");
});
