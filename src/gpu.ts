import { useCallback, useEffect, useRef, useState } from "react";
import { api } from "./api";
import type { GpuDevice, GpuStatus, Server } from "./types";

export const GPU_REFRESH_INTERVAL_MS = 60_000;
export const GPU_MAX_CONCURRENT = 2;

export interface GpuCacheEntry {
  gpus: GpuDevice[];
  updatedAt: string | null;
  stale: boolean;
  unsupported: boolean;
  error: string | null;
}

export function memoryRatio(gpu: GpuDevice): number | null {
  if (
    gpu.memory_total_mib == null ||
    gpu.memory_total_mib <= 0 ||
    gpu.memory_used_mib == null
  ) {
    return null;
  }
  return Math.max(0, Math.min(1, gpu.memory_used_mib / gpu.memory_total_mib));
}

export function memoryTone(ratio: number | null): "low" | "medium" | "high" | "unknown" {
  if (ratio == null) return "unknown";
  if (ratio >= 0.85) return "high";
  if (ratio >= 0.6) return "medium";
  return "low";
}

export function formatGib(mib: number): string {
  const gib = mib / 1024;
  const text =
    gib >= 100 ? gib.toFixed(0) : gib.toFixed(1).replace(/\.0$/, "");
  return `${text} GB`;
}

export function formatGpuMemory(gpu: GpuDevice): string {
  if (gpu.memory_used_mib == null && gpu.memory_total_mib == null) return "—";
  const used =
    gpu.memory_used_mib == null ? "—" : formatGib(gpu.memory_used_mib);
  const total =
    gpu.memory_total_mib == null ? "—" : formatGib(gpu.memory_total_mib);
  return `${used} / ${total}`;
}

export function formatGpuUpdated(
  updatedAt: string | null,
  now: number,
  stale: boolean,
): string {
  const parsed = updatedAt ? Date.parse(updatedAt) : NaN;
  if (!Number.isFinite(parsed)) return stale ? "数据已过期" : "更新时间未知";
  const seconds = Math.max(0, Math.floor((now - parsed) / 1000));
  let relative: string;
  if (seconds < 5) relative = "刚刚更新";
  else if (seconds < 60) relative = `${seconds} 秒前更新`;
  else if (seconds < 3600) relative = `${Math.floor(seconds / 60)} 分钟前更新`;
  else
    relative = new Date(parsed).toLocaleString("zh-CN", {
      month: "2-digit",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
      hour12: false,
    });
  return stale ? `数据已过期 · ${relative}` : relative;
}

export function useGpuMonitor(active: boolean, servers: Server[]) {
  const [statuses, setStatuses] = useState<Record<string, GpuCacheEntry>>({});
  const queueRef = useRef<string[]>([]);
  const inFlightRef = useRef(new Map<string, Promise<void>>());
  const activeTasksRef = useRef(0);
  const mountedRef = useRef(true);
  const unsupportedRef = useRef(new Set<string>());
  const enabledIds = servers
    .filter((server) => server.enabled)
    .map((server) => server.id);
  const idsKey = enabledIds.join("|");

  const pump = useCallback(() => {
    while (
      activeTasksRef.current < GPU_MAX_CONCURRENT &&
      queueRef.current.length > 0
    ) {
      const id = queueRef.current.shift()!;
      if (inFlightRef.current.has(id)) continue;
      activeTasksRef.current += 1;
      const task = api<GpuStatus>("gpu_status", { id })
        .then((result) => {
          if (!mountedRef.current) return;
          if (result.status === "ok") {
            unsupportedRef.current.delete(id);
            const gpus = Array.isArray(result.gpus) ? result.gpus : [];
            setStatuses((previous) => ({
              ...previous,
              [id]: {
                gpus,
                updatedAt: result.updated_at,
                stale: false,
                unsupported: false,
                error: null,
              },
            }));
          } else if (result.status === "unsupported") {
            unsupportedRef.current.add(id);
            setStatuses((previous) => ({
              ...previous,
              [id]: {
                gpus: [],
                updatedAt: result.updated_at,
                stale: false,
                unsupported: true,
                error: result.error ?? null,
              },
            }));
          } else {
            unsupportedRef.current.delete(id);
            setStatuses((previous) => {
              const old = previous[id];
              return {
                ...previous,
                [id]: {
                  gpus: old?.gpus ?? [],
                  updatedAt: old?.updatedAt ?? null,
                  stale: true,
                  unsupported: false,
                  error: result.error ?? "GPU 状态查询失败",
                },
              };
            });
          }
        })
        .catch((error: unknown) => {
          if (!mountedRef.current) return;
          unsupportedRef.current.delete(id);
          setStatuses((previous) => {
            const old = previous[id];
            return {
              ...previous,
              [id]: {
                gpus: old?.gpus ?? [],
                updatedAt: old?.updatedAt ?? null,
                stale: true,
                unsupported: false,
                error: error instanceof Error ? error.message : String(error),
              },
            };
          });
        })
        .finally(() => {
          inFlightRef.current.delete(id);
          activeTasksRef.current -= 1;
          pump();
        });
      inFlightRef.current.set(id, task);
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      queueRef.current = [];
    };
  }, []);

  useEffect(() => {
    if (!active) {
      queueRef.current = [];
      return;
    }
    const ids = idsKey ? idsKey.split("|") : [];
    const schedule = (id: string, manual = false) => {
      if (!manual && unsupportedRef.current.has(id)) return;
      if (inFlightRef.current.has(id) || queueRef.current.includes(id)) return;
      queueRef.current.push(id);
      pump();
    };
    for (const id of ids) schedule(id);
    const timer = window.setInterval(() => {
      for (const id of ids) schedule(id);
    }, GPU_REFRESH_INTERVAL_MS);
    return () => {
      window.clearInterval(timer);
      queueRef.current = [];
    };
  }, [active, idsKey, pump]);

  const refresh = useCallback(
    (id: string) => {
      if (inFlightRef.current.has(id) || queueRef.current.includes(id)) return;
      queueRef.current.push(id);
      pump();
    },
    [pump],
  );

  return { statuses, refresh };
}
