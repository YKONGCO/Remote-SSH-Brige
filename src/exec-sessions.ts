export type ExecSessionStatus =
  "running" | "exited" | "closed" | "disconnected";
export interface ExecSessionInfo {
  session_id: string;
  server_id: string;
  server_name: string;
  command: string;
  workdir?: string;
  source: string;
  created_at: string;
  status: ExecSessionStatus;
  exit_code: number | null;
  exit_signal: string | null;
  error: string | null;
  duration_ms: number;
  output_end_cursor: number;
}
export interface ExecSessionOutput {
  status: ExecSessionStatus;
  exit_code: number | null;
  exit_signal: string | null;
  error: string | null;
  output: string;
  cursor: number;
  end_cursor: number;
  has_more: boolean;
  omitted: number;
}
export const execSessionStatusLabels: Record<ExecSessionStatus, string> = {
  running: "运行中",
  exited: "已退出",
  closed: "已关闭",
  disconnected: "已断线",
};
