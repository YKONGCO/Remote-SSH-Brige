import { useState } from "react";
import {
  formatGpuMemory,
  formatGpuUpdated,
  memoryRatio,
  memoryTone,
  type GpuCacheEntry,
} from "../gpu";

export function GpuBars({
  serverName,
  entry,
  onRefresh,
}: {
  serverName: string;
  entry?: GpuCacheEntry;
  onRefresh: () => void;
}) {
  const [hovered, setHovered] = useState<number | null>(null);
  if (!entry || entry.gpus.length === 0) return null;
  return (
    <div
      className={"server-gpu" + (entry.stale ? " stale" : "")}
      role="group"
      aria-label={`${serverName} GPU 状态`}
    >
      {entry.gpus.map((gpu) => {
        const ratio = memoryRatio(gpu);
        const percent = ratio == null ? 0 : Math.round(ratio * 100);
        const tone = memoryTone(ratio);
        const active = hovered === gpu.index;
        return (
          <div className="gpu-slot" key={gpu.index}>
            <button
              type="button"
              className="gpu-bar"
              aria-label={`刷新 ${serverName} GPU ${gpu.index} 状态`}
              onClick={onRefresh}
              onMouseEnter={() => setHovered(gpu.index)}
              onMouseLeave={() =>
                setHovered((current) => (current === gpu.index ? null : current))
              }
              onFocus={() => setHovered(gpu.index)}
              onBlur={() =>
                setHovered((current) => (current === gpu.index ? null : current))
              }
            >
              <span
                className={`gpu-bar-fill ${tone}`}
                style={{
                  height: ratio == null ? "18%" : `${percent}%`,
                  minHeight: ratio != null && ratio > 0 ? "2px" : undefined,
                }}
              />
            </button>
            {active && (
              <div className={`gpu-tooltip ${tone}`} role="tooltip">
                <div className="gpu-tooltip-title">
                  GPU {gpu.index}
                  {gpu.name ? ` · ${gpu.name}` : ""}
                </div>
                <div className="gpu-tooltip-row">
                  <span>显存占用</span>
                  <strong>{formatGpuMemory(gpu)}</strong>
                </div>
                <div className="gpu-tooltip-meter" aria-hidden="true">
                  <span className={tone} style={{ width: `${percent}%` }} />
                </div>
                <div className="gpu-tooltip-row gpu-tooltip-metrics">
                  <span>
                    利用率{" "}
                    {gpu.utilization_percent != null
                      ? `${gpu.utilization_percent}%`
                      : "—"}
                  </span>
                  <span>
                    {gpu.temperature_c != null
                      ? `${gpu.temperature_c}°C`
                      : "—"}
                  </span>
                </div>
                <div className="gpu-tooltip-updated">
                  {formatGpuUpdated(entry.updatedAt, Date.now(), entry.stale)}
                </div>
              </div>
            )}
          </div>
        );
      })}
    </div>
  );
}
