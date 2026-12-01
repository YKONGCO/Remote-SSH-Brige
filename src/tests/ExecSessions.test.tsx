import { afterEach, beforeAll, expect, test, vi } from "vitest";
import {
  act,
  cleanup,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ExecSessions } from "../components/ExecSessions";
import { api } from "../api";
import type { ExecSessionInfo } from "../exec-sessions";

vi.mock("../api", () => ({ api: vi.fn() }));
beforeAll(() => {
  Element.prototype.scrollIntoView = vi.fn();
  Element.prototype.hasPointerCapture = () => false;
  Element.prototype.setPointerCapture = () => {};
  Element.prototype.releasePointerCapture = () => {};
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.resetAllMocks();
  localStorage.clear();
});
const running: ExecSessionInfo = {
  session_id: "exec_running",
  server_id: "server-a",
  server_name: "生产服务器",
  command: "tail -f /var/log/app.log",
  source: "mcp",
  created_at: "2026-11-01T10:00:00Z",
  status: "running",
  exit_code: null,
  error: null,
  duration_ms: 32000,
  stdout_end_cursor: 0,
  stderr_end_cursor: 0,
};
const exited: ExecSessionInfo = {
  ...running,
  session_id: "exec_exited",
  server_id: "server-b",
  server_name: "开发服务器",
  command: "sleep 40 && echo completed",
  status: "exited",
  exit_code: 7,
};

test("polls running sessions only while visible and backs off when they exit", async () => {
  vi.useFakeTimers();
  const visibility = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  vi.mocked(api)
    .mockResolvedValueOnce({ sessions: [running] })
    .mockResolvedValueOnce({ sessions: [running] })
    .mockResolvedValue({ sessions: [{ ...running, status: "exited" }] });
  await act(async () => {
    render(<ExecSessions notify={vi.fn()} />);
  });
  expect(api).toHaveBeenCalledTimes(1);
  expect(screen.getByText(running.command)).toBeTruthy();
  await act(async () => {
    await vi.advanceTimersByTimeAsync(3000);
  });
  expect(api).toHaveBeenCalledTimes(2);

  visibility.mockReturnValue(true);
  await act(async () => {
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.advanceTimersByTimeAsync(10000);
  });
  expect(api).toHaveBeenCalledTimes(2);

  visibility.mockReturnValue(false);
  await act(async () => {
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.advanceTimersByTimeAsync(1000);
  });
  expect(api).toHaveBeenCalledTimes(3);
  expect(screen.queryByText(running.command)).toBeNull();
  await act(async () => {
    await vi.advanceTimersByTimeAsync(10000);
  });
  expect(api).toHaveBeenCalledTimes(3);
});

test("执行会话 list starts with running sessions and filters retained history by status and search", async () => {
  vi.mocked(api).mockResolvedValue({ sessions: [running, exited] });
  const user = userEvent.setup();
  render(<ExecSessions notify={vi.fn()} />);
  await screen.findByText(running.command);
  expect(screen.queryByText(exited.command)).toBeNull();
  await user.click(screen.getByRole("tab", { name: "全部" }));
  expect(screen.getByText(exited.command)).toBeTruthy();
  await user.type(
    screen.getByRole("textbox", { name: "搜索执行会话" }),
    "开发服务器",
  );
  expect(screen.getByText(exited.command)).toBeTruthy();
  expect(screen.queryByText(running.command)).toBeNull();
});

test("执行会话 output continues from returned cursors and shows the final exit code", async () => {
  const user = userEvent.setup();
  const chunks = [
    {
      stdout: "first\n",
      stderr: "warn\n",
      next_stdout_cursor: 6,
      next_stderr_cursor: 5,
      status: "running",
      exit_code: null,
      stdout_has_more: true,
    },
    {
      stdout: "second\n",
      stderr: "",
      next_stdout_cursor: 13,
      next_stderr_cursor: 5,
      status: "exited",
      exit_code: 7,
      stdout_has_more: false,
    },
  ];
  vi.mocked(api).mockImplementation(async (command, args) => {
    if (command === "list_exec_sessions")
      return { sessions: [running] } as never;
    expect(command).toBe("exec_session");
    expect(args?.action).toBe("read");
    return {
      error: null,
      stdout_truncated: false,
      stderr_truncated: false,
      stderr_has_more: false,
      ...chunks.shift(),
    } as never;
  });
  render(<ExecSessions notify={vi.fn()} />);
  await screen.findByText(running.command);
  await user.click(
    screen.getByRole("button", { name: "查看执行会话 exec_running" }),
  );
  await waitFor(() =>
    expect(screen.getByLabelText("执行会话标准输出").textContent).toBe(
      "first\nsecond\n",
    ),
  );
  expect(screen.getByLabelText("执行会话错误输出").textContent).toBe("warn\n");
  expect(
    within(screen.getByRole("dialog")).getByText(/已退出.*7/),
  ).toBeTruthy();
  expect(api).toHaveBeenCalledWith("exec_session", {
    serverId: "server-a",
    sessionId: "exec_running",
    action: "read",
    stdoutCursor: 6,
    stderrCursor: 5,
  });
});

test("closing a 执行会话 requires confirmation and refreshes the list after closing", async () => {
  const user = userEvent.setup(),
    notify = vi.fn();
  let closed = false;
  vi.mocked(api).mockImplementation(async (command, args) => {
    if (command === "list_exec_sessions")
      return {
        sessions: [closed ? { ...running, status: "closed" } : running],
      } as never;
    expect(args).toEqual({
      serverId: "server-a",
      sessionId: "exec_running",
      action: "close",
    });
    closed = true;
    return { status: "closed" } as never;
  });
  render(<ExecSessions notify={notify} />);
  await screen.findByText(running.command);
  await user.click(
    screen.getByRole("button", { name: "关闭执行会话 exec_running" }),
  );
  await user.click(screen.getByRole("button", { name: "取消" }));
  expect(closed).toBe(false);
  await user.click(
    screen.getByRole("button", { name: "关闭执行会话 exec_running" }),
  );
  await user.click(screen.getByRole("button", { name: "关闭会话" }));
  await waitFor(() => expect(notify).toHaveBeenCalledWith("执行会话已关闭"));
  expect(closed).toBe(true);
  expect(screen.queryByRole("dialog")).toBeNull();
});

test("failed 执行会话 loading can be retried", async () => {
  const user = userEvent.setup();
  vi.mocked(api)
    .mockRejectedValueOnce(new Error("读取失败"))
    .mockResolvedValue({ sessions: [running] });
  render(<ExecSessions notify={vi.fn()} />);
  expect((await screen.findByRole("alert")).textContent).toContain("读取失败");
  await user.click(screen.getByRole("button", { name: "重试加载" }));
  await screen.findByText(running.command);
});

test("incomplete UTF-8 output waits for more bytes instead of spinning on the same cursor", async () => {
  const user = userEvent.setup();
  vi.mocked(api).mockImplementation(async (command) => {
    if (command === "list_exec_sessions")
      return { sessions: [running] } as never;
    return {
      stdout: "",
      stderr: "",
      next_stdout_cursor: 0,
      next_stderr_cursor: 0,
      status: "running",
      exit_code: null,
      error: null,
      stdout_truncated: false,
      stderr_truncated: false,
      stdout_has_more: true,
      stderr_has_more: false,
    } as never;
  });
  render(<ExecSessions notify={vi.fn()} />);
  await screen.findByText(running.command);
  await user.click(
    screen.getByRole("button", { name: "查看执行会话 exec_running" }),
  );
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(
    vi.mocked(api).mock.calls.filter(([command]) => command === "exec_session"),
  ).toHaveLength(1);
});
