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
  exit_signal: null,
  error: null,
  duration_ms: 32000,
  output_end_cursor: 0,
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

test("执行会话 状态显示终止信号而不是退出码", async () => {
  vi.mocked(api).mockResolvedValue({
    sessions: [{ ...exited, exit_code: null, exit_signal: "SIGTERM" }],
  });
  const user = userEvent.setup();
  render(<ExecSessions notify={vi.fn()} />);
  await user.click(await screen.findByRole("tab", { name: "全部" }));
  expect(screen.getByText(/已退出 · SIGTERM/)).toBeTruthy();
});
test("执行会话 output continues from the returned cursor and shows the final exit code", async () => {
  const user = userEvent.setup();
  const chunks = [
    {
      output: "first\n",
      cursor: 6,
      end_cursor: 13,
      has_more: true,
      omitted: 0,
      status: "running",
      exit_code: null,
    },
    {
      output: "second\n",
      cursor: 13,
      end_cursor: 13,
      has_more: false,
      omitted: 0,
      status: "exited",
      exit_code: 7,
    },
  ];
  vi.mocked(api).mockImplementation(async (command, args) => {
    if (command === "list_exec_sessions")
      return { sessions: [running] } as never;
    expect(command).toBe("exec_session");
    expect(args?.action).toBe("read");
    return { error: null, ...chunks.shift() } as never;
  });
  render(<ExecSessions notify={vi.fn()} />);
  await screen.findByText(running.command);
  await user.click(
    screen.getByRole("button", { name: "查看执行会话 exec_running" }),
  );
  await waitFor(() =>
    expect(screen.getByLabelText("执行会话日志").textContent).toBe(
      "first\nsecond\n",
    ),
  );
  expect(
    within(screen.getByRole("dialog")).getByText(/已退出.*7/),
  ).toBeTruthy();
  expect(api).toHaveBeenCalledWith("exec_session", {
    serverId: "server-a",
    sessionId: "exec_running",
    action: "read",
    cursor: 6,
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
      output: "",
      cursor: 0,
      end_cursor: 12,
      has_more: true,
      omitted: 0,
      status: "running",
      exit_code: null,
      error: null,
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
